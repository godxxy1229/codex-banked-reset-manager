//! Keyboard focus, work-area limits and screen reader text for the one window.
use super::*;
#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;

/// Top of the part of Details that scrolls, just below its divider.
pub(super) const TOP: i32 = COMPACT - 3;
/// One text row, also the step for a scroll arrow.
const ROW: i32 = 25;
/// Keep at least one whole button row visible on very small work areas.
const MIN_ROOM: i32 = COMPACT + 64;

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
    /// How far Details can scroll, in logical units.
    pub(super) fn overflow(&self) -> i32 {
        if self.details {
            EXPANDED - self.target()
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
    let s = view();
    if s.focus == 0 {
        return;
    }
    let current = GetFocus();
    if current != h {
        if !current.is_null() && GetParent(current) == h {
            edit(|v| v.focus = 0);
        }
        return;
    }
    let target = landing(s.focus, s.busy, |id| usable(h, GetDlgItem(h, id)));
    if let Some(id) = target {
        edit(|v| v.focus = 0);
        SetFocus(GetDlgItem(h, id));
    }
}
/// Fall back to Details or Refresh. Never move focus onto Start or Pause.
fn landing(saved: i32, busy: bool, usable: impl Fn(i32) -> bool) -> Option<i32> {
    if busy {
        return usable(saved).then_some(saved);
    }
    [saved, 3, 1].into_iter().find(|id| usable(*id))
}

// WS_VISIBLE stays set even for a button clipped entirely by the divider or
// the client edge. Keep those buttons in the Tab order, but never activate one.
fn in_view(s: &View, id: i32, r: RECT, client: RECT) -> bool {
    let mut top = client.top;
    if !s.setup && id >= 4 {
        if !s.details || s.slide.is_some() {
            return false;
        }
        top = top.max(s.px(TOP));
    }
    r.left.max(client.left) < r.right.min(client.right)
        && r.top.max(top) < r.bottom.min(client.bottom)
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
    let mut r: RECT = std::mem::zeroed();
    let mut client: RECT = std::mem::zeroed();
    if !(1..=LAST_BUTTON).contains(&id)
        || GetWindowRect(ctl, &mut r) == 0
        || GetClientRect(h, &mut client) == 0
    {
        return false;
    }
    MapWindowPoints(null_mut(), h, (&mut r as *mut RECT).cast(), 2);
    UI.with_borrow(|s| in_view(s, id, r, client))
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
    let target = [3, 1]
        .into_iter()
        .map(|id| GetDlgItem(h, id))
        .find(|&c| usable(h, c));
    edit(|s| s.focus = 0);
    SetFocus(target.unwrap_or(h));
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
    let y = bounds.top.min(nearest.bottom - height).max(nearest.top);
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
    let Some(work) = work_area(h) else { return 0 };
    let mut frame: RECT = std::mem::zeroed();
    AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, scale as _);
    logical_room(work.bottom - work.top - (frame.bottom - frame.top), scale)
}
/// The largest value that View::px still maps inside `pixels`.
fn logical_room(pixels: i32, scale: i32) -> i32 {
    ((pixels * 96 + 47) / scale.max(1)).max(MIN_ROOM)
}
/// Moved to a monitor of another size, or the resolution changed.
pub(super) unsafe fn refit(h: HWND) {
    ensure_reachable(h);
    let s = view();
    if room(h, s.scale) != s.room {
        stop_slide(h);
        layout(h);
        reveal(h);
    }
}
pub(super) unsafe fn scroll_to(h: HWND, y: i32) {
    let s = view();
    let y = y.clamp(0, s.overflow());
    if s.slide.is_none() && y != s.scroll {
        edit(|v| v.scroll = y);
        layout_controls(h, true);
        keep_focus_visible(h);
    }
}
/// Bring a focused Details button into view.
pub(super) unsafe fn reveal(h: HWND) {
    let s = view();
    let ctl = GetFocus();
    if s.overflow() == 0 || ctl.is_null() || GetParent(ctl) != h || GetDlgCtrlID(ctl) < 4 {
        return;
    }
    let mut r: RECT = std::mem::zeroed();
    GetWindowRect(ctl, &mut r);
    MapWindowPoints(null_mut(), h, (&mut r as *mut RECT).cast(), 2);
    let step = nudge(r.top, r.bottom, s.px(TOP), s.px(s.target()), s.scale);
    scroll_to(h, s.scroll + step);
}
/// Logical distance that brings top..bottom inside from..to, plus a margin.
fn nudge(top: i32, bottom: i32, from: i32, to: i32, scale: i32) -> i32 {
    let logical = |pixels: i32| (pixels * 96 + scale - 1) / scale + 4;
    if top < from {
        -logical(from - top)
    } else if bottom > to {
        logical(bottom - to)
    } else {
        0
    }
}
/// Page Up and Page Down. False when there is nothing to scroll.
pub(super) unsafe fn page(h: HWND, down: bool) -> bool {
    let s = view();
    if s.overflow() == 0 {
        return false;
    }
    let step = page_step(&s);
    scroll_to(h, s.scroll + if down { step } else { -step });
    true
}
fn page_step(s: &View) -> i32 {
    (s.target() - TOP - ROW).max(ROW)
}
pub(super) unsafe fn on_scroll(h: HWND, w: WPARAM) {
    let s = view();
    let to = match (w & 0xffff) as i32 {
        SB_LINEUP => s.scroll - ROW,
        SB_LINEDOWN => s.scroll + ROW,
        SB_PAGEUP => s.scroll - page_step(&s),
        SB_PAGEDOWN => s.scroll + page_step(&s),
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
    scroll_to(h, view().scroll - wheel_step((w >> 16) as u16 as i16));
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
    info.nMax = EXPANDED - TOP - 1;
    info.nPage = (s.target() - TOP) as _;
    info.nPos = s.scroll;
    SetScrollInfo(bar, SB_CTL, &info, 1);
    // The bar fits in the empty margin right of the buttons.
    let width = GetSystemMetricsForDpi(SM_CXVSCROLL, s.scale as _);
    let top = s.px(TOP);
    MoveWindow(bar, s.px(W) - width, top, width, s.px(s.target()) - top, 0);
    ShowWindow(bar, SW_SHOWNA);
}
/// Cut the part of a Details button that scrolled above the divider. The
/// button stays visible to Windows, so Tab can still reach it.
pub(super) unsafe fn clip(ctl: HWND, s: &View, y: i32, w: i32, height: i32) {
    let cut = s.px(TOP) - s.px(y);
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
