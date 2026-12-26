//! Keyboard focus, work-area limits and screen reader text for the one window.
use super::*;
#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;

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
    /// Only borrow the gap under the main buttons on very short displays.
    pub(super) fn detail_top(&self) -> i32 {
        if self.room > 0 {
            (self.room - DETAIL_H - 1).clamp(MIN_TOP, TOP)
        } else {
            TOP
        }
    }
    pub(super) fn detail_offset(&self) -> i32 {
        self.scroll + TOP - self.detail_top()
    }
    fn detail_viewport(&self, mut client: RECT) -> RECT {
        client.top = client.top.max(self.px(self.detail_top()));
        client.bottom = client.bottom.min(self.px(self.target()));
        client
    }
    /// Stop at the last whole row if there is no room for the bottom margin.
    pub(super) fn overflow(&self) -> i32 {
        if self.details && !self.setup {
            (EXPANDED - self.target()).min(MORE_Y - TOP)
        } else {
            0
        }
    }
    pub(super) fn clamp_scroll(&mut self) {
        if !self.showing_details() {
            self.scroll = 0;
        } else if self.details {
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
                    parts.push(format!("{} {code}", self.t("errorCode")));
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
        client = s.detail_viewport(client);
    }
    r.left < r.right
        && r.top < r.bottom
        && r.left >= client.left
        && r.top >= client.top
        && r.right <= client.right
        && r.bottom <= client.bottom
}

unsafe fn button_bounds(h: HWND, ctl: HWND) -> Option<(RECT, RECT)> {
    let mut r: RECT = std::mem::zeroed();
    let mut client: RECT = std::mem::zeroed();
    if GetWindowRect(ctl, &mut r) == 0 || GetClientRect(h, &mut client) == 0 {
        return None;
    }
    MapWindowPoints(null_mut(), h, (&mut r as *mut RECT).cast(), 2);
    Some((r, client))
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
    (1..=LAST_BUTTON).contains(&id)
        && button_bounds(h, ctl)
            .is_some_and(|(r, client)| UI.with_borrow(|s| in_view(s, id, r, client)))
}

unsafe fn keep_focus_visible(h: HWND) {
    let ctl = GetFocus();
    if ctl.is_null()
        || GetParent(ctl) != h
        || !(4..=LAST_BUTTON).contains(&GetDlgCtrlID(ctl))
        || usable(h, ctl)
    {
        return;
    }
    // The user deliberately scrolled. Moving focus must not undo that scroll.
    let target = fallback(|id| usable(h, GetDlgItem(h, id)));
    edit(|s| s.focus = 0);
    SetFocus(target.map_or(h, |id| GetDlgItem(h, id)));
}

// Work area. Text keeps the size chosen in Windows and Details scrolls.

pub(super) unsafe fn work_area(h: HWND) -> Option<RECT> {
    monitor_work(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST))
}
unsafe fn monitor_work(monitor: HMONITOR) -> Option<RECT> {
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    (GetMonitorInfoW(monitor, &mut info) != 0).then_some(info.rcWork)
}

/// Fit the outer frame to this monitor without changing the horizontal position.
pub(super) fn fit_top(top: i32, height: i32, work: RECT) -> i32 {
    top.min(work.bottom - height).max(work.top)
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
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let x = bounds.left.min(nearest.right - width).max(nearest.left);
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
        left: origin.x + height,
        top: origin.y - height,
        right: title.rgrect[2..]
            .iter()
            .filter(|r| r.right > r.left && r.left > origin.x)
            .map(|r| r.left)
            .min()
            .unwrap_or_else(|| bounds.right - 3 * GetSystemMetricsForDpi(SM_CXSIZE, dpi)),
        bottom: origin.y,
    };
    let mut areas = Vec::new();
    if EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(collect_work),
        (&mut areas as *mut Vec<RECT>) as _,
    ) == 0
    {
        return;
    }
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
/// Logical client height available on the current monitor, or 0 if unknown.
pub(super) unsafe fn room(h: HWND, scale: i32) -> i32 {
    work_area(h).map_or(0, |area| room_in(area, scale))
}
pub(super) unsafe fn room_in(work: RECT, scale: i32) -> i32 {
    let mut frame: RECT = std::mem::zeroed();
    AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, scale as _);
    logical_room(work.bottom - work.top - (frame.bottom - frame.top), scale)
}
fn logical_room(pixels: i32, scale: i32) -> i32 {
    units(pixels, scale).max(MIN_ROOM)
}
/// The largest value that View::px still maps inside `pixels`.
fn units(pixels: i32, scale: i32) -> i32 {
    (pixels * 96 + 47) / scale.max(1)
}
/// Moved to a monitor of another size, or the resolution changed.
pub(super) unsafe fn refit(h: HWND) {
    ensure_reachable(h);
    let (scale, previous) = UI.with_borrow(|s| (s.scale, s.room));
    if room(h, scale) != previous {
        stop_slide(h);
        layout_controls(h, Layout::Fit);
        reveal(h);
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
/// Bring a focused Details button into view.
pub(super) unsafe fn reveal(h: HWND) {
    let ctl = GetFocus();
    if ctl.is_null() || GetParent(ctl) != h {
        return;
    }
    let id = GetDlgCtrlID(ctl);
    if !(4..=LAST_BUTTON).contains(&id) {
        return;
    }
    let Some((r, client)) = button_bounds(h, ctl) else {
        return;
    };
    let next = UI.with_borrow(|s| reveal_target(s, id, r, client));
    if let Some(y) = next {
        scroll_to(h, y);
    }
}
fn reveal_target(s: &View, id: i32, r: RECT, client: RECT) -> Option<i32> {
    if s.setup || !s.details || s.slide.is_some() || in_view(s, id, r, client) {
        return None;
    }
    let area = s.detail_viewport(client);
    Some(s.scroll + nudge(r.top, r.bottom, area.top, area.bottom, s.scale))
}
/// Logical distance that brings top..bottom inside from..to, plus a margin.
fn nudge(top: i32, bottom: i32, from: i32, to: i32, scale: i32) -> i32 {
    if top >= from && bottom <= to {
        return 0;
    }
    // Invert the rounded positions separately. Rounding a delta can hide a
    // pixel at the opposite edge when the viewport is only one button tall.
    let first = units(from, scale);
    let last = units(to - (bottom - top), scale).max(first);
    let margin = ((last - first) / 2).min(4);
    units(top, scale)
        - if top < from {
            first + margin
        } else {
            last - margin
        }
}
/// Page Up and Page Down. False when there is nothing to scroll.
pub(super) unsafe fn page(h: HWND, down: bool) -> bool {
    let next = UI.with_borrow(|s| (s.overflow() > 0).then(|| page_target(s, down)));
    let Some(y) = next else {
        return false;
    };
    scroll_to(h, y);
    true
}
fn page_target(s: &View, down: bool) -> i32 {
    let step = (s.target() - s.detail_top() - ROW).max(ROW);
    s.scroll + if down { step } else { -step }
}
pub(super) unsafe fn on_scroll(h: HWND, w: WPARAM) {
    let s = view();
    let to = match (w & 0xffff) as i32 {
        SB_LINEUP => s.scroll - ROW,
        SB_LINEDOWN => s.scroll + ROW,
        SB_PAGEUP => page_target(&s, false),
        SB_PAGEDOWN => page_target(&s, true),
        SB_TOP => 0,
        SB_BOTTOM => s.overflow(),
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
    scroll_to(h, scroll - wheel_step((w >> 16) as u16 as i16));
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
    let page = s.target() - s.detail_top();
    info.nMax = page + s.overflow() - 1;
    info.nPage = page as _;
    info.nPos = s.scroll;
    SetScrollInfo(bar, SB_CTL, &info, 1);
    // The bar fits in the empty margin right of the buttons.
    let width = GetSystemMetricsForDpi(SM_CXVSCROLL, s.scale as _);
    let top = s.px(s.detail_top());
    MoveWindow(bar, s.px(W) - width, top, width, s.px(s.target()) - top, 0);
    ShowWindow(bar, SW_SHOWNA);
}
/// Cut the part of a Details button that scrolled above the divider. The
/// button stays visible to Windows, so Tab can still reach it.
pub(super) unsafe fn clip(ctl: HWND, s: &View, y: i32, w: i32, height: i32) {
    let cut = s.px(s.detail_top()) - s.px(y);
    let mut old: RECT = std::mem::zeroed();
    if cut > 0 {
        let bottom = s.px(height);
        let region = CreateRectRgn(0, cut.min(bottom), s.px(w), bottom);
        if !region.is_null() && SetWindowRgn(ctl, region, 0) == 0 {
            DeleteObject(region);
        }
    } else if GetWindowRgnBox(ctl, &mut old) != 0 {
        SetWindowRgn(ctl, null_mut(), 0);
    }
}
