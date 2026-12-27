//! Keyboard focus, work-area limits and screen reader text for the one window.
use super::*;
#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;

// SS_OWNERDRAW is reported as a graphic by default. Override just the role
// when an accessibility client asks for the control. Its changing name still
// comes from the native static. No accessibility services on the paint path.
pub(super) unsafe extern "system" fn status_access(
    h: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    com_started: usize,
) -> LRESULT {
    use windows::Win32::{
        Foundation::HWND as Handle,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::{CLSID_AccPropServices, IAccPropServices, PROPID_ACC_ROLE},
    };
    let services = || {
        CoCreateInstance::<_, IAccPropServices>(&CLSID_AccPropServices, None, CLSCTX_INPROC_SERVER)
    };
    let control = Handle(h);
    if msg == WM_GETOBJECT
        && com_started == 0
        && CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok()
    {
        // Both S_OK and S_FALSE need a matching CoUninitialize. Remember it
        // on the control before calling COM, which can reenter this procedure.
        if SetWindowSubclass(h, Some(status_access), id, 1) == 0 {
            CoUninitialize();
        } else if let Ok(props) = services() {
            let _ = props.SetHwndProp(
                control,
                OBJID_CLIENT as _,
                CHILDID_SELF,
                PROPID_ACC_ROLE,
                &(ROLE_SYSTEM_STATICTEXT as i32).into(),
            );
        }
    } else if msg == WM_NCDESTROY {
        RemoveWindowSubclass(h, Some(status_access), id);
        if com_started != 0 {
            if let Ok(props) = services() {
                let _ = props.ClearHwndProps(
                    control,
                    OBJID_CLIENT as _,
                    CHILDID_SELF,
                    &[PROPID_ACC_ROLE],
                );
            }
            CoUninitialize();
        }
    }
    DefSubclassProc(h, msg, w, l)
}

/// Top of the part of Details that scrolls, just below its divider.
const TOP: i32 = COMPACT - 3;
/// One text row, also the step for a scroll arrow.
const ROW: i32 = 25;
/// Leave two units below the main buttons (191 + 43), then one whole
/// Details button. Its top and height round separately at fractional DPI.
const MIN_TOP: i32 = 236;
const MIN_ROOM: i32 = MIN_TOP + DETAIL_H + 1;

impl View {
    pub(super) fn detail_rows(&self) -> [(&'static str, String); 4] {
        let d = &self.data;
        let (time, day) = date(val(d, "lastSync"));
        let clock = d["time"].as_str().map_or("—", |v| self.t(v));
        [
            (self.t("last"), format!("{day} {time}")),
            (self.t("result"), self.result_line()),
            (self.t("time"), clock.into()),
            ("Codex CLI", val(d, "cli").replace("codex-cli ", "")),
        ]
    }
    /// Pin the header only if the main buttons and one detail row both fit.
    pub(super) fn whole_page(&self) -> bool {
        (1..MIN_ROOM).contains(&self.room)
    }
    pub(super) fn header_offset(&self) -> i32 {
        if self.whole_page() { self.scroll } else { 0 }
    }
    pub(super) fn main_y(&self) -> i32 {
        if self.setup { 133 } else { 191 }
    }
    /// Divider in page coordinates. Borrow the gap below the main buttons
    /// only when the header is pinned.
    pub(super) fn detail_top(&self) -> i32 {
        if self.room >= MIN_ROOM {
            (self.room - DETAIL_H - 1).clamp(MIN_TOP, TOP)
        } else {
            TOP
        }
    }
    pub(super) fn scroll_top(&self) -> i32 {
        if self.whole_page() {
            0
        } else {
            self.detail_top()
        }
    }
    pub(super) fn detail_offset(&self) -> i32 {
        self.scroll + TOP - self.detail_top()
    }
    fn viewport(&self, mut client: RECT) -> RECT {
        client.top = client.top.max(self.px(self.scroll_top()));
        client.bottom = client.bottom.min(self.px(self.target()));
        client
    }
    /// Stop at the last whole row if there is no room for the bottom margin.
    pub(super) fn overflow(&self) -> i32 {
        let last = if self.details && !self.setup {
            MORE_Y - if self.whole_page() { 0 } else { TOP }
        } else {
            self.main_y()
        };
        (self.content_height() - self.target()).min(last)
    }
    pub(super) fn clamp_scroll(&mut self) {
        // Keep the old offset while the Details closing animation runs.
        if self.slide.is_none() || self.details {
            self.scroll = self.scroll.clamp(0, self.overflow());
        }
    }
    /// Everything the window paints as text, one item per line.
    pub(super) fn spoken(&self) -> String {
        let key = self.effective();
        let mut parts = Vec::new();
        if self.setup {
            parts.extend([self.t(key).to_string(), self.setup_hint().into()]);
            parts.extend(self.runner_note().map(String::from));
        } else {
            parts.push(self.tooltip());
            if self.scheduled() {
                let (time, day) = date(val(&self.data["schedule"], "expiresAtUtc"));
                parts.push(format!("{} {day} {time}", self.t("expires")));
                parts.extend(next_step(self.l, key).map(String::from));
            } else {
                let (title, hint) = self.message();
                parts.extend([title.into(), hint]);
                if key == "off" {
                    parts.push(self.status_line());
                }
            }
            if self.details {
                for (name, value) in self.detail_rows() {
                    if !value.trim().is_empty() {
                        parts.push(format!("{name} {}", value.trim()));
                    }
                }
                if let Some(code) = self.detail_code() {
                    parts.push(format!("{} {code}", self.code_label()));
                }
            }
        }
        let mut out = String::new();
        for part in parts {
            if part.is_empty() || out.contains(&part) {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&part);
        }
        out
    }
}

/// Unchanged text stays untouched, so screen readers see real changes only.
pub(super) unsafe fn set_text(ctl: HWND, text: &str) {
    let mut buf = vec![0; GetWindowTextLengthW(ctl).max(0) as usize + 1];
    let n = GetWindowTextW(ctl, buf.as_mut_ptr(), buf.len() as _);
    if !buf[..n as usize].iter().copied().eq(text.encode_utf16()) {
        SetWindowTextW(ctl, wide(text).as_ptr());
    }
}

// Focus. A disabled or hidden control cannot keep it, and without a focused
// window Tab, F5 and Esc no longer arrive as WM_KEYDOWN.

/// Hold focus on the window after control `id` became unavailable.
pub(super) unsafe fn park(h: HWND, id: i32) {
    edit(|v| v.focus = id);
    SetFocus(h);
}
/// Note the focused control before the window loses activation.
pub(super) unsafe fn remember(h: HWND) {
    let ctl = GetFocus();
    if !ctl.is_null() && GetParent(ctl) == h {
        let id = GetDlgCtrlID(ctl);
        edit(|v| v.focus = id);
    }
}
/// Return focus only while this window has it and the user has not moved on.
/// An inactive window keeps the note until it is activated again.
pub(super) unsafe fn restore(h: HWND) {
    let (saved, busy) = UI.with_borrow(|s| (s.focus, s.busy));
    if saved == 0 {
        return;
    }
    let current = GetFocus();
    if current != h {
        if !current.is_null() && GetParent(current) == h {
            edit(|v| v.focus = 0);
        }
        return;
    }
    let target = landing(saved, busy, |id| usable(h, GetDlgItem(h, id)));
    if let Some(id) = target {
        edit(|v| v.focus = 0);
        SetFocus(GetDlgItem(h, id));
    }
}
/// Fall back to Details or Refresh. Never move focus onto Start or Pause.
fn landing(saved: i32, busy: bool, usable: impl Fn(i32) -> bool) -> Option<i32> {
    if usable(saved) {
        Some(saved)
    } else if busy {
        None
    } else {
        fallback(usable)
    }
}
fn fallback(usable: impl Fn(i32) -> bool) -> Option<i32> {
    [3, 1].into_iter().find(|id| usable(*id))
}

// WS_VISIBLE also covers partially clipped controls. Keep them in the Tab
// order so reveal can scroll to them, but require the whole button to act.
fn in_view(s: &View, id: i32, r: RECT, mut client: RECT) -> bool {
    if !s.setup && id >= 4 {
        if !s.details || s.slide.is_some() {
            return false;
        }
        client = s.viewport(client);
    }
    contains(client, r)
}

fn contains(area: RECT, r: RECT) -> bool {
    r.left < r.right
        && r.top < r.bottom
        && r.left >= area.left
        && r.top >= area.top
        && r.right <= area.right
        && r.bottom <= area.bottom
}

fn visible_client(client: RECT, work: RECT) -> RECT {
    RECT {
        left: client.left.max(work.left),
        top: client.top.max(work.top),
        right: client.right.min(work.right),
        bottom: client.bottom.min(work.bottom),
    }
}

// Return the continuous vertical bands where the entire width is on screen.
// Coverage can only change at a work-area edge. Adjacent displays join, but
// even a one-pixel gap or taskbar splits the band. No pixel or scroll scan.
fn bands(r: RECT, areas: &[RECT]) -> impl Iterator<Item = (i32, i32)> {
    let mut y = r.top;
    std::iter::from_fn(move || {
        if y >= r.bottom || r.left >= r.right {
            return None;
        }
        if let [work] = areas {
            y = r.bottom;
            let band = visible_client(r, *work);
            return (band.left == r.left && band.right == r.right && band.top < band.bottom)
                .then_some((band.top, band.bottom));
        }
        let mut top = y;
        while y < r.bottom {
            let row = y;
            y = areas
                .iter()
                .flat_map(|a| [a.top, a.bottom])
                .filter(|&edge| edge > row && edge < r.bottom)
                .min()
                .unwrap_or(r.bottom);
            let mut x = r.left;
            while x < r.right {
                let Some(end) = areas
                    .iter()
                    .filter(|a| a.top <= row && row < a.bottom && a.left <= x && x < a.right)
                    .map(|a| a.right)
                    .max()
                else {
                    break;
                };
                x = end;
            }
            if x < r.right {
                if top < row {
                    return Some((top, row));
                }
                top = y;
            }
        }
        (top < y).then_some((top, y))
    })
}

fn covered(r: RECT, areas: &[RECT]) -> bool {
    areas.iter().any(|&a| contains(a, r))
        || (areas.len() > 1 && bands(r, areas).next() == Some((r.top, r.bottom)))
}

fn to_client(r: RECT, origin: POINT) -> RECT {
    RECT {
        left: r.left.saturating_sub(origin.x),
        right: r.right.saturating_sub(origin.x),
        top: r.top.saturating_sub(origin.y),
        bottom: r.bottom.saturating_sub(origin.y),
    }
}

struct Client {
    bounds: RECT,
    origin: POINT,
    nearest: RECT,
    areas: Option<Vec<RECT>>,
}
impl Client {
    unsafe fn new(h: HWND) -> Option<Self> {
        let mut bounds = std::mem::zeroed();
        let mut origin = POINT { x: 0, y: 0 };
        if GetClientRect(h, &mut bounds) == 0 || ClientToScreen(h, &mut origin) == 0 {
            return None;
        }
        Some(Self {
            bounds,
            origin,
            nearest: to_client(work_area(h)?, origin),
            areas: None,
        })
    }
    unsafe fn button(&self, ctl: HWND) -> Option<RECT> {
        let mut r = std::mem::zeroed();
        (GetWindowRect(ctl, &mut r) != 0).then(|| to_client(r, self.origin))
    }
    // Reuse one enumeration while looking for a Tab stop. On failure,
    // trust only the known work area.
    unsafe fn work(&mut self, span: RECT) -> &[RECT] {
        if !contains(self.nearest, span) {
            let areas = self.areas.get_or_insert_with(|| {
                let mut areas = work_areas().unwrap_or_default();
                for area in &mut areas {
                    *area = to_client(*area, self.origin);
                }
                areas
            });
            if !areas.is_empty() {
                return areas;
            }
        }
        std::slice::from_ref(&self.nearest)
    }
}

pub(super) unsafe fn usable(h: HWND, ctl: HWND) -> bool {
    if ctl.is_null()
        || GetParent(ctl) != h
        || IsWindowVisible(ctl) == 0
        || IsWindowEnabled(ctl) == 0
    {
        return false;
    }
    let id = GetDlgCtrlID(ctl);
    let Some(mut client) = Client::new(h) else {
        return false;
    };
    let Some(r) = client.button(ctl) else {
        return false;
    };
    (1..=LAST_BUTTON).contains(&id)
        && UI.with_borrow(|s| in_view(s, id, r, client.bounds))
        && covered(r, client.work(r))
}

unsafe fn keep_focus_visible(h: HWND) {
    let ctl = GetFocus();
    if ctl.is_null()
        || GetParent(ctl) != h
        || !(1..=LAST_BUTTON).contains(&GetDlgCtrlID(ctl))
        || usable(h, ctl)
    {
        return;
    }
    // The user deliberately scrolled. Moving focus must not undo that scroll.
    let target = fallback(|id| usable(h, GetDlgItem(h, id)));
    edit(|s| s.focus = 0);
    SetFocus(target.map_or(h, |id| GetDlgItem(h, id)));
}

// Work area and native frame.

#[cfg(test)]
thread_local! {
    pub(super) static PREVIEW_WORK_AREA: std::cell::Cell<Option<RECT>> = const { std::cell::Cell::new(None) };
}

pub(super) unsafe fn work_area(h: HWND) -> Option<RECT> {
    #[cfg(test)]
    if let Some(work) = PREVIEW_WORK_AREA.get() {
        return Some(work);
    }
    monitor_work(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST))
}
unsafe fn monitor_work(monitor: HMONITOR) -> Option<RECT> {
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    (GetMonitorInfoW(monitor, &mut info) != 0).then_some(info.rcWork)
}

/// Fit the outer frame to this monitor without changing the horizontal position.
pub(super) fn fit_top(top: i32, height: i32, work: RECT) -> i32 {
    top.min(work.bottom.saturating_sub(height)).max(work.top)
}
pub(super) fn fit_left(left: i32, width: i32, work: RECT) -> i32 {
    left.min(work.right.saturating_sub(width)).max(work.left)
}

// A window can straddle two displays or sit in a gap in the virtual desktop.
// Leave it alone if any work area still offers a piece of draggable caption.
fn recovery_position(
    bounds: RECT,
    caption: RECT,
    areas: &[RECT],
    nearest: RECT,
) -> Option<(i32, i32)> {
    if areas.is_empty()
        || areas.iter().any(|r| {
            r.left < caption.right
                && r.right > caption.left
                && r.top < caption.bottom
                && r.bottom > caption.top
        })
    {
        return None;
    }
    let width = bounds.right.saturating_sub(bounds.left);
    let height = bounds.bottom.saturating_sub(bounds.top);
    let x = fit_left(bounds.left, width, nearest);
    let y = fit_top(bounds.top, height, nearest);
    ((x, y) != (bounds.left, bounds.top)).then_some((x, y))
}

unsafe extern "system" fn collect_work(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let Some(area) = monitor_work(monitor) else {
        return 0;
    };
    (*(data as *mut Vec<RECT>)).push(area);
    1
}

unsafe fn work_areas() -> Option<Vec<RECT>> {
    #[cfg(test)]
    if let Some(work) = PREVIEW_WORK_AREA.get() {
        return Some(vec![work]);
    }
    let mut areas = Vec::new();
    let ok = EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(collect_work),
        (&mut areas as *mut Vec<RECT>) as _,
    );
    (ok != 0).then_some(areas)
}

/// Repair an unreachable normal position without activating or showing the window.
pub(super) unsafe fn ensure_reachable(h: HWND) {
    let mut bounds: RECT = std::mem::zeroed();
    if IsIconic(h) != 0 || GetWindowRect(h, &mut bounds) == 0 {
        return;
    }
    let Some(nearest) = work_area(h) else { return };
    let mut origin = POINT { x: 0, y: 0 };
    if ClientToScreen(h, &mut origin) == 0 {
        return;
    }
    // Exclude the frame, system menu and caption buttons. A close button
    // remaining on screen does not let the user drag the window back.
    let dpi = GetDpiForWindow(h);
    let height = GetSystemMetricsForDpi(SM_CYCAPTION, dpi);
    let mut title: TITLEBARINFOEX = std::mem::zeroed();
    title.cbSize = size_of_val(&title) as _;
    SendMessageW(
        h,
        WM_GETTITLEBARINFOEX,
        0,
        (&mut title as *mut TITLEBARINFOEX) as _,
    );
    let caption = RECT {
        left: origin.x.saturating_add(height),
        top: origin.y.saturating_sub(height),
        right: title.rgrect[2..]
            .iter()
            .filter(|r| r.right > r.left && r.left > origin.x)
            .map(|r| r.left)
            .min()
            .unwrap_or_else(|| {
                bounds
                    .right
                    .saturating_sub(3 * GetSystemMetricsForDpi(SM_CXSIZE, dpi))
            }),
        bottom: origin.y,
    };
    let Some(areas) = work_areas() else { return };
    if let Some((x, y)) = recovery_position(bounds, caption, &areas, nearest) {
        SetWindowPos(
            h,
            null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}
#[cfg(test)]
pub(super) unsafe fn room(h: HWND, scale: i32) -> i32 {
    available(work_area(h), scale).0
}
/// Keep the frame at the monitor DPI. Only reduce the client scale if the
/// normal window would be wider than the work area, and never below 100%.
pub(super) unsafe fn available(work: Option<RECT>, scale: i32) -> (i32, Option<i32>) {
    let Some(work) = work else { return (0, None) };
    let mut frame: RECT = std::mem::zeroed();
    AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, scale as _);
    let width = work
        .right
        .saturating_sub(work.left)
        .saturating_sub(frame.right - frame.left);
    let height = work
        .bottom
        .saturating_sub(work.top)
        .saturating_sub(frame.bottom - frame.top);
    client_size(width, height, scale)
}
fn client_size(width: i32, height: i32, scale: i32) -> (i32, Option<i32>) {
    let cap = units(width, W).max(96);
    (
        logical_room(height, scale.min(cap)),
        (cap < scale).then_some(cap),
    )
}
fn logical_room(pixels: i32, scale: i32) -> i32 {
    // Zero is reserved for an unknown work area.
    units(pixels, scale).max(1)
}
/// The largest value that View::px still maps inside `pixels`.
fn units(pixels: i32, scale: i32) -> i32 {
    (i64::from(pixels) * 96 + 47)
        .div_euclid(i64::from(scale.max(1)))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}
/// Moved to a monitor of another size, or the resolution changed.
pub(super) unsafe fn refit(h: HWND) {
    ensure_reachable(h);
    let (scale, previous) = UI.with_borrow(|s| (s.scale, (s.room, s.width_scale)));
    if available(work_area(h), scale) != previous {
        stop_slide(h);
        layout_controls(h, Layout::Fit);
        reveal(h);
    } else {
        keep_focus_visible(h);
    }
}
pub(super) unsafe fn scroll_to(h: HWND, y: i32) {
    let (sliding, scroll, limit) = UI.with_borrow(|s| (s.slide.is_some(), s.scroll, s.overflow()));
    if sliding {
        return;
    }
    let y = y.clamp(0, limit);
    if y != scroll {
        edit(|v| v.scroll = y);
        layout_controls(h, Layout::Scroll);
    }
    keep_focus_visible(h);
}
/// Bring a focused button into view, including the header on short displays.
pub(super) unsafe fn reveal(h: HWND) {
    reveal_focus(h, false);
}
pub(super) unsafe fn reveal_focus(h: HWND, tab: bool) {
    let focus = GetFocus();
    if focus.is_null() || GetParent(focus) != h {
        return;
    }
    let Some(mut client) = Client::new(h) else {
        keep_focus_visible(h);
        return;
    };
    let mut ctl = focus;
    for _ in 0..LAST_BUTTON {
        let id = GetDlgCtrlID(ctl);
        if !(1..=LAST_BUTTON).contains(&id) {
            return;
        }
        let Some(r) = client.button(ctl) else {
            break;
        };
        let bounds = client.bounds;
        let areas = client.work(RECT {
            top: bounds.top,
            bottom: bounds.bottom,
            ..r
        });
        if let Some(y) = UI.with_borrow(|s| focus_target(s, id, r, bounds, areas)) {
            if ctl != focus {
                SetFocus(ctl);
            }
            if y != UI.with_borrow(|s| s.scroll) {
                scroll_to(h, y);
            }
            return;
        }
        // Even a whole-page scroll cannot fit a button taller than the
        // visible client. Only an explicit Tab may advance to another action.
        if !tab {
            break;
        }
        ctl = GetNextDlgTabItem(h, ctl, (GetKeyState(VK_SHIFT as _) < 0) as _);
        if ctl.is_null() || ctl == focus {
            break;
        }
    }
    keep_focus_visible(h);
}
fn focus_target(s: &View, id: i32, r: RECT, client: RECT, areas: &[RECT]) -> Option<i32> {
    if in_view(s, id, r, client) && covered(r, areas) {
        return Some(s.scroll);
    }
    let details = !s.setup && id >= 4;
    if s.slide.is_some() || (details && !s.details) || (!details && !s.whole_page()) {
        return None;
    }
    scroll_ranges(s, r, client, areas)
        .map(|(lo, hi)| {
            let margin = ((hi - lo) / 2).min(4);
            s.scroll
                .clamp(lo + margin, hi - margin)
                .clamp(0, s.overflow())
        })
        .min_by_key(|&y| y.abs_diff(s.scroll))
}

// Inclusive offsets that put the entire moving button in a single visible band.
fn scroll_ranges(
    s: &View,
    r: RECT,
    client: RECT,
    areas: &[RECT],
) -> impl Iterator<Item = (i32, i32)> {
    let mut span = s.viewport(client);
    if r.left < span.left || r.right > span.right || r.top >= r.bottom {
        span.bottom = span.top;
    }
    span.left = r.left;
    span.right = r.right;
    // Invert the rounded positions separately. Rounding a delta can hide a
    // pixel at the opposite edge when the viewport is only one button tall.
    bands(span, areas).filter_map(move |(top, bottom)| {
        let scale = s.client_scale();
        let first = units(top - 1, scale) + 1;
        let last = units(bottom - r.bottom.checked_sub(r.top)?, scale);
        let origin = s.scroll.checked_add(units(r.top, scale))?;
        let lo = origin.checked_sub(last)?;
        let hi = origin.checked_sub(first)?;
        (lo <= hi && hi >= 0 && lo <= s.overflow()).then_some((lo, hi))
    })
}

// Only shorten a relative movement when it would skip an entire usable range.
fn relative_target(s: &View, requested: i32, client: RECT, areas: &[RECT]) -> i32 {
    let mut to = requested.clamp(0, s.overflow());
    // On an unobscured client, buttons in the same row share a range.
    let (rows, areas): (&[i32], _) =
        if client.left <= 0 && client.right >= s.px(W) && covered(client, areas) {
            (&[1, 3, 4, 7], std::slice::from_ref(&client))
        } else {
            (&BUTTON_ORDER, areas)
        };
    for &id in rows {
        if !s.whole_page() && (id < 4 || s.setup) {
            continue;
        }
        let Some(r) = s.button_rect(id) else { continue };
        for (lo, hi) in scroll_ranges(s, r, client, areas) {
            if s.scroll < lo && to > hi {
                to = lo;
            } else if s.scroll > hi && to < lo {
                to = hi;
            }
        }
    }
    to
}

unsafe fn scroll_by(h: HWND, requested: i32) {
    let moving = UI.with_borrow(|s| {
        s.slide.is_none() && s.scroll.abs_diff(requested.clamp(0, s.overflow())) > 1
    });
    let mut to = requested;
    if moving && let Some(mut client) = Client::new(h) {
        let bounds = client.bounds;
        let areas = client.work(bounds);
        to = UI.with_borrow(|s| relative_target(s, requested, bounds, areas));
    }
    scroll_to(h, to);
}
/// Page Up and Page Down. False when there is nothing to scroll.
pub(super) unsafe fn page(h: HWND, down: bool) -> bool {
    let next = UI.with_borrow(|s| (s.overflow() > 0).then(|| page_target(s, down)));
    let Some(y) = next else {
        return false;
    };
    scroll_by(h, y);
    true
}
fn page_target(s: &View, down: bool) -> i32 {
    let step = (s.target() - s.scroll_top() - ROW).max(ROW);
    s.scroll + if down { step } else { -step }
}
pub(super) unsafe fn on_scroll(h: HWND, w: WPARAM) {
    let to = match (w & 0xffff) as i32 {
        SB_LINEUP => return scroll_by(h, UI.with_borrow(|s| s.scroll - ROW)),
        SB_LINEDOWN => return scroll_by(h, UI.with_borrow(|s| s.scroll + ROW)),
        SB_PAGEUP => return scroll_by(h, UI.with_borrow(|s| page_target(s, false))),
        SB_PAGEDOWN => return scroll_by(h, UI.with_borrow(|s| page_target(s, true))),
        SB_TOP => 0,
        SB_BOTTOM => UI.with_borrow(View::overflow),
        SB_THUMBTRACK | SB_THUMBPOSITION => {
            let mut info: SCROLLINFO = std::mem::zeroed();
            info.cbSize = size_of_val(&info) as _;
            info.fMask = SIF_TRACKPOS;
            if GetScrollInfo(GetDlgItem(h, SCROLL), SB_CTL, &mut info) == 0 {
                return;
            }
            info.nTrackPos
        }
        _ => return,
    };
    scroll_to(h, to);
}
pub(super) unsafe fn on_wheel(h: HWND, w: WPARAM) {
    let scroll = UI.with_borrow(|s| s.scroll);
    scroll_by(h, scroll - wheel_step((w >> 16) as u16 as i16));
}
/// Three rows per notch. Precision touchpads send small deltas.
fn wheel_step(delta: i16) -> i32 {
    let step = i32::from(delta) * 3 * ROW / 120;
    if step == 0 {
        i32::from(delta.signum())
    } else {
        step
    }
}
pub(super) unsafe fn scrollbar(h: HWND, s: &View) {
    let bar = GetDlgItem(h, SCROLL);
    if s.slide.is_some() || s.overflow() == 0 {
        ShowWindow(bar, SW_HIDE);
        return;
    }
    let mut info: SCROLLINFO = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    info.fMask = SIF_RANGE | SIF_PAGE | SIF_POS;
    let page = s.target() - s.scroll_top();
    info.nMax = page + s.overflow() - 1;
    info.nPage = page as _;
    info.nPos = s.scroll;
    SetScrollInfo(bar, SB_CTL, &info, 1);
    // The bar fits in the empty margin right of the buttons.
    let width = GetSystemMetricsForDpi(SM_CXVSCROLL, s.client_scale() as _);
    let top = s.px(s.scroll_top());
    MoveWindow(bar, s.px(W) - width, top, width, s.px(s.target()) - top, 0);
    ShowWindow(bar, SW_SHOWNA);
}
/// Cut the part of a Details button that scrolled above the divider. The
/// button stays visible to Windows, so Tab can still reach it.
pub(super) unsafe fn clip(ctl: HWND, s: &View, r: RECT) {
    let cut = s.px(s.scroll_top()) - r.top;
    let mut old: RECT = std::mem::zeroed();
    if cut > 0 {
        let bottom = r.bottom - r.top;
        let region = CreateRectRgn(0, cut.min(bottom), r.right - r.left, bottom);
        if !region.is_null() && SetWindowRgn(ctl, region, 0) == 0 {
            DeleteObject(region);
        }
    } else if GetWindowRgnBox(ctl, &mut old) != 0 {
        SetWindowRgn(ctl, null_mut(), 0);
    }
}
