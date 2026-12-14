//! Native, event-driven Windows front end. No network work on the UI thread.
#![allow(unsafe_op_in_unsafe_fn)]
#[cfg(test)]
mod tests;
use crate::{
    common::*,
    controller,
    lang::{NAMES, language, tr},
    model::*,
};
use serde_json::{Value, json};
use std::time::Instant;
use std::{
    cell::RefCell,
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    Storage::FileSystem::*,
    System::{LibraryLoader::*, Registry::*, Threading::*},
    UI::{
        Accessibility::*,
        Controls::{
            DRAWITEMSTRUCT, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, TOOLTIPS_CLASSW, TTF_IDISHWND, TTF_SUBCLASS,
            TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH, TTS_ALWAYSTIP, TTTOOLINFOW, WM_MOUSELEAVE,
        },
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::*,
        WindowsAndMessaging::*,
    },
};

const TITLE: &str = "Codex Usage Limit Reset Manager";
const ICON: u32 = WM_APP + 1;
const RESTORE: u32 = WM_APP + 2;
const DONE: u32 = WM_APP + 3;
const UPDATE: u32 = WM_APP + 4;
const STAGE: u32 = WM_APP + 5;
const PROGRESS_TIMER: usize = 713;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
// A caption style can cause USER32 to repaint a classic frame over the
// client area during a resize, even if WM_NCCALCSIZE returned zero.
const FRAMELESS: u32 = WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const W: i32 = 452;
const HEADER: i32 = 54;
const SLIDE_MS: u128 = 100;
const MINIMIZE: i32 = 8;
const CLOSE: i32 = 9;
const COMPACT: i32 = 308;
const EXPANDED: i32 = 538;
#[derive(Clone, Default)]
struct View {
    data: Value,
    l: usize,
    pref: usize,
    details: bool,
    setup: bool,
    preview: bool,
    busy: bool,
    progress: Option<Instant>,
    starting: bool,
    stage: &'static str,
    moving: bool,
    custom: bool,
    hovered: i32,
    icon: bool,
    msg: &'static str,
    taskbar: u32,
    scale: i32,
    slide: Option<(Instant, i32)>,
    timer: HANDLE,
}

#[test]
fn indicators() {
    for d in [8, 10, 12, 16] {
        let mut blends = 0;
        for x in 0..d {
            for y in 0..d {
                let a = coverage(x, y, d);
                assert_eq!(a, coverage(d - 1 - x, y, d));
                assert_eq!(a, coverage(y, x, d));
                if a > 0 && a < 255 {
                    blends += 1
                }
            }
        }
        assert!(blends > 4);
        assert_eq!(coverage(0, 0, d), 0);
        assert_eq!(coverage(d / 2, d / 2, d), 255)
    }
    assert_eq!(mix(0xabcdef, 0x123456, 0), 0xabcdef);
    assert_eq!(mix(0xabcdef, 0x123456, 255), 0x123456)
}
#[test]
fn animation() {
    for (a, b) in [(EXPANDED, COMPACT), (COMPACT, EXPANDED)] {
        assert_eq!(interpolate(a, b, 0), a);
        assert_eq!(interpolate(a, b, SLIDE_MS), b);
        assert_eq!(interpolate(a, b, 500), b);
        for t in 0..SLIDE_MS {
            assert!((interpolate(a, b, t + 1) - b).abs() <= (interpolate(a, b, t) - b).abs())
        }
    }
}
thread_local! {static UI:RefCell<View>=RefCell::default();}
static RESULT: Mutex<Option<(&'static str, R<Value>)>> = Mutex::new(None);
fn view() -> View {
    UI.with_borrow(Clone::clone)
}
fn edit(f: impl FnOnce(&mut View)) {
    UI.with_borrow_mut(f)
}
fn val<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn date(s: &str) -> (String, String) {
    let Ok(d) = epoch(s).and_then(local) else {
        return ("—".into(), "".into());
    };
    (
        format!("{:02}:{:02}", d.wHour, d.wMinute),
        format!("{}.{:02}.{:02}", d.wYear, d.wMonth, d.wDay),
    )
}
impl View {
    fn t(&self, k: &str) -> &'static str {
        tr(self.l, k)
    }
    fn on(&self) -> bool {
        self.data["enabled"] == true
    }
    fn due(&self) -> (String, String) {
        date(val(&self.data["schedule"], "processAtUtc"))
    }
    fn effective(&self) -> &str {
        if self.busy {
            if self.progress.is_some() {
                self.stage
            } else {
                "busy"
            }
        } else if !self.msg.is_empty() {
            self.msg
        } else if let Some(s) = self.data["blocked"].as_str() {
            s
        } else if self.setup {
            if self.data["ready"] == true {
                "ok"
            } else {
                "setup"
            }
        } else if !self.on() {
            "off"
        } else if self.data["schedule"].is_object() {
            "ready"
        } else {
            "waiting"
        }
    }
    fn primary(&self) -> &'static str {
        self.t(if self.setup {
            if self.data["ready"] != true {
                "retry"
            } else if self.data["migration"] == true {
                "update"
            } else {
                "install"
            }
        } else if self.on() {
            "pause"
        } else {
            "start"
        })
    }
    fn target(&self) -> i32 {
        if self.setup {
            254
        } else if self.details {
            EXPANDED
        } else {
            COMPACT
        }
    }
    fn height(&self) -> i32 {
        let Some((start, from)) = self.slide else {
            return self.target();
        };
        interpolate(from, self.target(), start.elapsed().as_millis())
    }
    fn px(&self, x: i32) -> i32 {
        (x * self.scale + 48) / 96
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
    fn tooltip(&self) -> String {
        format!("Codex · {}  {}", self.t(self.effective()), self.due().0)
    }
}
#[derive(Clone, Copy)]
struct Colors {
    bg: u32,
    fg: u32,
    sub: u32,
    line: u32,
    accent: u32,
    white: u32,
    good: u32,
    warn: u32,
    dark: bool,
}
fn rgb(c: u32) -> u32 {
    c.swap_bytes() >> 8
}
unsafe fn high_contrast() -> bool {
    let mut hc: HIGHCONTRASTW = std::mem::zeroed();
    hc.cbSize = size_of_val(&hc) as _;
    let ok = SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        hc.cbSize,
        (&mut hc as *mut HIGHCONTRASTW).cast(),
        0,
    );
    ok == 0 || hc.dwFlags & HCF_HIGHCONTRASTON != 0
}
unsafe fn colors() -> Colors {
    if high_contrast() {
        let fg = GetSysColor(COLOR_WINDOWTEXT);
        return Colors {
            bg: GetSysColor(COLOR_WINDOW),
            fg,
            sub: fg,
            line: fg,
            accent: GetSysColor(COLOR_HIGHLIGHT),
            white: GetSysColor(COLOR_HIGHLIGHTTEXT),
            good: fg,
            warn: fg,
            dark: false,
        };
    }
    let mut light = 1u32;
    let mut len = 4;
    RegGetValueW(
        HKEY_CURRENT_USER,
        wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
        wide("AppsUseLightTheme").as_ptr(),
        RRF_RT_REG_DWORD,
        null_mut(),
        (&mut light as *mut u32).cast(),
        &mut len,
    );
    if light == 0 {
        Colors {
            bg: rgb(0x171a20),
            fg: rgb(0xf1f4fc),
            sub: rgb(0xa6b3c7),
            line: rgb(0x3b4555),
            accent: rgb(0x95baff),
            white: rgb(0x101e39),
            good: rgb(0x66dbbc),
            warn: rgb(0xffb45a),
            dark: true,
        }
    } else {
        Colors {
            bg: rgb(0xffffff),
            fg: rgb(0x192338),
            sub: rgb(0x59677e),
            line: rgb(0xdde4ee),
            accent: rgb(0x2458ce),
            white: rgb(0xffffff),
            good: rgb(0x00785b),
            warn: rgb(0xa84d16),
            dark: false,
        }
    }
}
unsafe fn shape(dc: HDC, r: RECT, fill: u32, border: u32, radius: i32) {
    let b = CreateSolidBrush(fill);
    let p = CreatePen(PS_SOLID, 1, border);
    let ob = SelectObject(dc, b);
    let op = SelectObject(dc, p);
    RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(dc, op);
    SelectObject(dc, ob);
    DeleteObject(b);
    DeleteObject(p);
}
unsafe fn label(dc: HDC, mut r: RECT, s: &str, height: i32, bold: bool, color: u32, align: u32) {
    let f = CreateFontW(
        -height,
        0,
        0,
        0,
        if bold { 600 } else { 400 },
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        wide("Segoe UI").as_ptr(),
    );
    let prev = SelectObject(dc, f);
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    DrawTextW(
        dc,
        wide(s).as_ptr(),
        -1,
        &mut r,
        DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | align,
    );
    SelectObject(dc, prev);
    DeleteObject(f);
}
// Compute circular coverage only inside each tiny indicator's physical bounds.
fn coverage(x: i32, y: i32, d: i32) -> u32 {
    let dx = (2 * x + 1 - d) as f64;
    let dy = (2 * y + 1 - d) as f64;
    (((d as f64 - dx.hypot(dy) + 1.) * 0.5).clamp(0., 1.) * 255.).round() as u32
}
fn mix(a: u32, b: u32, alpha: u32) -> u32 {
    let mut out = 0;
    for shift in [0, 8, 16] {
        let x = (a >> shift) & 255;
        let y = (b >> shift) & 255;
        out |= ((x * (255 - alpha) + y * alpha + 127) / 255) << shift;
    }
    out
}
unsafe fn dot(dc: HDC, s: &View, x: i32, y: i32, fg: u32, bg: u32) {
    let d = s.px(8);
    for dy in 0..d {
        for dx in 0..d {
            SetPixelV(
                dc,
                s.px(x) + dx,
                s.px(y) + dy,
                mix(bg, fg, coverage(dx, dy, d)),
            );
        }
    }
}
fn strip(s: &View) -> RECT {
    s.rect(18, 232, 416, 3)
}
// A moving segment signals activity, never a fabricated percentage.
fn segment(ms: u128) -> i32 {
    let t = (ms % 2000) as f64 / 1000.0;
    (156.0 * (1.0 - (std::f64::consts::PI * t).cos())).round() as i32
}
unsafe fn progress_strip(dst: HDC, s: &View, c: &Colors) {
    let Some(start) = s.progress else { return };
    let area = strip(s);
    let width = area.right - area.left;
    let height = area.bottom - area.top;
    let dc = CreateCompatibleDC(dst);
    let bmp = CreateCompatibleBitmap(dst, width, height);
    let old = SelectObject(dc, bmp);
    let offset = if s.moving {
        segment(start.elapsed().as_millis())
    } else {
        156
    };
    for (x, w, color) in [(0, 416, c.line), (offset, 104, c.accent)] {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &s.rect(x, 0, w, 3), brush);
        DeleteObject(brush);
    }
    BitBlt(dst, area.left, area.top, width, height, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
}
unsafe fn paint(hwnd: HWND, s: &View) {
    let mut ps = std::mem::zeroed();
    let dst = BeginPaint(hwnd, &mut ps);
    let c = colors();
    if s.progress.is_some()
        && ps.rcPaint.top >= strip(s).top
        && ps.rcPaint.bottom <= strip(s).bottom
        && ps.rcPaint.left >= strip(s).left
        && ps.rcPaint.right <= strip(s).right
    {
        progress_strip(dst, s, &c);
        EndPaint(hwnd, &ps);
        return;
    }
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut r);
    let dc = CreateCompatibleDC(dst);
    let bmp = CreateCompatibleBitmap(dst, r.right, r.bottom);
    let prev = SelectObject(dc, bmp);
    let bg = CreateSolidBrush(c.bg);
    FillRect(dc, &r, bg);
    DeleteObject(bg);
    let txt = |x, y, w, h, v: &str, size, bold, col, align| {
        label(dc, s.rect(x, y, w, h), v, s.px(size), bold, col, align)
    };
    let block = |x, y, w, h, col| shape(dc, s.rect(x, y, w, h), col, col, s.px(h));
    let key = s.effective();
    let ok = matches!(key, "ok" | "ready");
    let warn = !s.busy && !ok && !matches!(key, "waiting" | "off" | "setup");
    let tone = if warn {
        c.warn
    } else if ok {
        c.good
    } else {
        c.sub
    };
    if s.custom {
        DrawIconEx(
            dc,
            s.px(15),
            s.px(13),
            GetClassLongPtrW(hwnd, GCLP_HICON) as HICON,
            s.px(28),
            s.px(28),
            0,
            null_mut(),
            DI_NORMAL,
        );
        txt(
            54,
            0,
            if s.setup { 298 } else { 174 },
            HEADER,
            s.t(if s.setup { "installer" } else { "title" }),
            17,
            true,
            c.fg,
            0,
        );
        block(0, HEADER - 1, W, 1, c.line);
    } else if s.setup {
        txt(26, 8, 400, 35, s.t("installer"), 21, true, c.fg, 0);
    } else {
        txt(26, 8, 226, 35, s.t("title"), 19, true, c.fg, 0);
        block(26, HEADER - 1, 400, 1, c.line);
    }
    if s.setup {
        txt(26, 71, 402, 25, s.t(key), 17, true, tone, 0);
        let hint = if warn {
            key
        } else if s.data["migration"] == true {
            s.t("keep")
        } else {
            s.t("new")
        };
        txt(26, 100, 402, 22, hint, 14, false, c.sub, 0);
    } else {
        txt(
            if s.custom { 228 } else { 250 },
            0,
            if s.custom { 125 } else { 176 },
            HEADER,
            if s.starting {
                ""
            } else {
                s.t(if s.on() { "on" } else { "off" })
            },
            13,
            true,
            if s.on() { c.good } else { c.sub },
            DT_RIGHT,
        );
        let paused = s.data["enabled"] == false && !s.data["schedule"].is_object();
        if paused {
            let active = s.starting;
            if !active {
                for x in [217, 229] {
                    shape(dc, s.rect(x, 79, 6, 19), c.accent, c.accent, s.px(3));
                }
            }
            let title = if active { "starting" } else { "pausedTitle" };
            let hint = if active { "startHint" } else { "pausedHint" };
            let y = if active { 96 } else { 106 };
            txt(16, y, 420, 34, s.t(title), 23, true, c.fg, DT_CENTER);
            txt(12, y + 37, 428, 24, s.t(hint), 14, false, c.sub, DT_CENTER);
        } else {
            let (start, day) = s.due();
            let (end, expires) = date(val(&s.data["schedule"], "expiresAtUtc"));
            txt(26, 77, 157, 22, s.t("next"), 14, false, c.sub, 0);
            txt(268, 77, 158, 22, s.t("expires"), 14, false, c.sub, DT_RIGHT);
            txt(
                24,
                98,
                161,
                53,
                &start,
                41,
                true,
                if start == "—" { c.sub } else { c.accent },
                0,
            );
            txt(268, 98, 159, 53, &end, 41, true, c.fg, DT_RIGHT);
            txt(27, 156, 159, 21, &day, 14, false, c.sub, 0);
            txt(267, 156, 159, 21, &expires, 14, false, c.sub, DT_RIGHT);
            if start != "—" {
                block(189, 137, 74, 2, c.line);
                dot(dc, s, 179, 134, c.accent, c.bg);
                dot(dc, s, 265, 134, c.sub, c.bg);
                txt(
                    158,
                    105,
                    135,
                    23,
                    s.t("minutes"),
                    13,
                    true,
                    c.sub,
                    DT_CENTER,
                );
            }
        }
        dot(
            dc,
            s,
            24,
            210,
            if s.progress.is_some() { c.accent } else { tone },
            c.bg,
        );
        let phrase = if warn {
            format!("{} · {}", s.t(key), key)
        } else if paused && key == "off" {
            s.t("waiting").into()
        } else if key == "waiting" {
            format!("{} · {}", s.t(key), s.t("auto"))
        } else {
            s.t(key).into()
        };
        txt(41, 200, 280, 27, &phrase, 14, true, tone, 0);
        if s.details || s.slide.is_some() {
            block(22, 304, 408, 1, c.line);
            let d = &s.data;
            let (a, b) = date(val(d, "lastSync"));
            let last = if d["lastResult"].is_string() {
                s.t(val(d, "lastResult"))
            } else {
                "—"
            };
            let time = if d["time"].is_string() {
                s.t(val(d, "time"))
            } else {
                "—"
            };
            for (idx, (k, v)) in [
                ("Codex CLI", val(d, "cli").replace("codex-cli ", "")),
                (s.t("time"), time.into()),
                (s.t("last"), format!("{b} {a}")),
                (s.t("result"), last.into()),
            ]
            .iter()
            .enumerate()
            {
                let y = 318 + idx as i32 * 28;
                txt(26, y, 142, 25, k, 14, false, c.sub, 0);
                txt(172, y, 254, 25, v, 14, true, c.fg, DT_RIGHT);
            }
        }
    }
    let dirty = ps.rcPaint;
    progress_strip(dc, s, &c);
    if s.custom {
        let outline = CreateSolidBrush(if c.dark { rgb(0x617087) } else { rgb(0x99a9be) });
        FrameRect(dc, &r, outline);
        DeleteObject(outline);
    }
    BitBlt(
        dst,
        dirty.left,
        dirty.top,
        dirty.right - dirty.left,
        dirty.bottom - dirty.top,
        dc,
        dirty.left,
        dirty.top,
        SRCCOPY,
    );
    SelectObject(dc, prev);
    DeleteObject(bmp);
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}
unsafe fn button(d: &DRAWITEMSTRUCT, s: &View) {
    let c = colors();
    let id = d.CtlID;
    let dc = CreateCompatibleDC(d.hDC);
    let bitmap = CreateCompatibleBitmap(d.hDC, d.rcItem.right, d.rcItem.bottom);
    let previous = SelectObject(dc, bitmap);
    let off = d.itemState & ODS_DISABLED != 0;
    let primary = id == 2 && !off;
    let down = d.itemState & ODS_SELECTED != 0;
    let hot = s.hovered == id as i32;
    let caption = id == MINIMIZE as u32 || id == CLOSE as u32;
    let danger = caption && id == CLOSE as u32 && (hot || down);
    let fill = if danger {
        if down { rgb(0xb71e2b) } else { rgb(0xc42b1c) }
    } else if down || off {
        c.line
    } else if caption && hot {
        mix(c.bg, c.fg, 26)
    } else if primary {
        c.accent
    } else {
        c.bg
    };
    let border = if primary || id == 3 || id >= 4 {
        fill
    } else {
        c.line
    };
    let b = CreateSolidBrush(c.bg);
    FillRect(dc, &d.rcItem, b);
    DeleteObject(b);
    if caption {
        let bg = CreateSolidBrush(fill);
        FillRect(dc, &d.rcItem, bg);
        DeleteObject(bg);
    } else {
        shape(dc, d.rcItem, fill, border, s.px(14));
    }
    let col = if off {
        c.sub
    } else if primary && !down {
        c.white
    } else if id >= 3 {
        c.accent
    } else {
        c.fg
    };
    let mut buf = [0; 100];
    let n = GetWindowTextW(d.hwndItem, buf.as_mut_ptr(), 100);
    if caption {
        let color = if danger { rgb(0xffffff) } else { c.fg };
        let cx = d.rcItem.right / 2;
        let cy = d.rcItem.bottom / 2;
        let close = id == CLOSE as u32;
        let rad = s.px(6);
        for x in -rad..=rad {
            for y in -rad..=rad {
                let dist = if close {
                    (x.abs() - y.abs()).abs() as f64 / 2f64.sqrt()
                } else {
                    y.abs() as f64
                };
                let alpha = ((s.scale as f64 / 144. + 0.5 - dist).clamp(0., 1.) * 255.) as u32;
                if alpha > 0 {
                    SetPixelV(dc, cx + x, cy + y, mix(fill, color, alpha));
                }
            }
        }
    } else {
        let mut area = d.rcItem;
        if id == 3 && !s.setup {
            area.right -= s.px(16);
            let cx = area.right + s.px(2);
            let cy = area.bottom / 2;
            let pen = CreatePen(PS_SOLID, s.px(2), col);
            let prev = SelectObject(dc, pen);
            let dy = if s.details { -s.px(2) } else { s.px(2) };
            MoveToEx(dc, cx - s.px(5), cy - dy, null_mut());
            LineTo(dc, cx, cy + dy);
            LineTo(dc, cx + s.px(5), cy - dy);
            SelectObject(dc, prev);
            DeleteObject(pen);
        }
        if id == 1 && !s.setup {
            let mut bounds = area;
            DrawTextW(
                dc,
                buf.as_ptr(),
                n,
                &mut bounds,
                DT_SINGLELINE | DT_CALCRECT,
            );
            let x = ((area.right - bounds.right) / 2 - s.px(13)).max(s.px(15));
            label(
                dc,
                RECT {
                    left: x - s.px(11),
                    right: x + s.px(11),
                    ..area
                },
                "⟳",
                s.px(19),
                true,
                col,
                DT_CENTER,
            );
            area.left += s.px(24);
        }
        label(
            dc,
            area,
            &String::from_utf16_lossy(&buf[..n as usize]),
            s.px(14),
            id < 3,
            col,
            DT_CENTER,
        );
    }
    if d.itemState & ODS_FOCUS != 0
        && SendMessageW(d.hwndItem, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0
    {
        let mut focus = d.rcItem;
        InflateRect(&mut focus, -4, -4);
        DrawFocusRect(dc, &focus);
    }
    BitBlt(
        d.hDC,
        0,
        0,
        d.rcItem.right,
        d.rcItem.bottom,
        dc,
        0,
        0,
        SRCCOPY,
    );
    SelectObject(dc, previous);
    DeleteObject(bitmap);
    DeleteDC(dc);
}
unsafe fn resize(h: HWND, s: &View, frame_change: bool) -> bool {
    if IsIconic(h) != 0 {
        return true;
    }
    let mut r = s.rect(0, 0, W, s.height());
    if !s.custom {
        AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, s.scale as _);
    }
    let mut bounds: RECT = std::mem::zeroed();
    GetWindowRect(h, &mut bounds);
    let width = r.right - r.left;
    let height = r.bottom - r.top;
    if !frame_change && bounds.right - bounds.left == width && bounds.bottom - bounds.top == height
    {
        return true;
    }
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    let mut y = bounds.top;
    if GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut info) != 0 {
        y = y.min(info.rcWork.bottom - height).max(info.rcWork.top);
    }
    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE | if frame_change { SWP_FRAMECHANGED } else { 0 };
    if y == bounds.top {
        flags |= SWP_NOMOVE;
    }
    let ok = SetWindowPos(h, null_mut(), bounds.left, y, width, height, flags) != 0;
    if ok && s.custom {
        // Include the previous bottom outline when the window grows.
        let new_band = RECT {
            left: 0,
            top: ((bounds.bottom - bounds.top).min(height) - 1).max(0),
            right: width,
            bottom: height,
        };
        RedrawWindow(
            h,
            &new_band,
            null_mut(),
            RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW | RDW_NOCHILDREN,
        );
    }
    ok
}
unsafe fn set_style(h: HWND, custom: bool) -> bool {
    let current = GetWindowLongW(h, GWL_STYLE) as u32;
    let style = (current & !(STYLE | WS_POPUP)) | if custom { FRAMELESS } else { STYLE };
    if current != style && SetWindowLongW(h, GWL_STYLE, style as i32) == 0 {
        return false;
    }
    edit(|v| v.custom = custom);
    resize(h, &view(), true)
}
unsafe fn configure_frame(h: HWND) {
    let mut enabled = 0;
    let custom = !high_contrast()
        && DwmIsCompositionEnabled(&mut enabled) >= 0
        && enabled != 0
        && !GetDlgItem(h, MINIMIZE).is_null()
        && !GetDlgItem(h, CLOSE).is_null();
    if !set_style(h, custom) && custom {
        set_style(h, false);
    }
    let palette = colors();
    let dark = palette.dark as i32;
    DwmSetWindowAttribute(h, 20, (&dark as *const i32).cast(), 4);
}
unsafe fn layout(h: HWND) {
    layout_controls(h, false)
}
unsafe fn layout_controls(h: HWND, details_only: bool) {
    let s = view();
    resize(h, &s, false);
    let y = if s.setup { 187 } else { 245 };
    let mut buttons = vec![
        (
            1,
            18,
            y,
            203,
            43,
            s.t(if s.setup { "cancel" } else { "check" }),
        ),
        (2, 231, y, 203, 43, s.primary()),
    ];
    if s.setup {
        buttons.push((3, 26, 137, 150, 31, s.t("help")));
        buttons.push((6, 295, 137, 131, 31, s.t("lang")))
    } else {
        buttons.push((
            3,
            321,
            196,
            112,
            34,
            s.t(if s.details { "hide" } else { "details" }),
        ));
        if s.details || s.slide.is_some() {
            buttons.extend([
                (4, 18, 438, 203, 39, s.t("doctor")),
                (5, 231, 438, 203, 39, s.t("logs")),
                (6, 18, 480, 203, 39, s.t("lang")),
                (7, 231, 480, 203, 39, s.t("remove")),
            ]);
        }
    }
    if s.custom {
        buttons.extend([
            (MINIMIZE, W - 89, 1, 44, HEADER - 2, s.t("minimize")),
            (
                CLOSE,
                W - 45,
                1,
                44,
                HEADER - 2,
                s.t(if s.setup || s.preview {
                    "close"
                } else {
                    "tray"
                }),
            ),
        ]);
    }
    for i in 1..=CLOSE {
        if details_only && !(3..=7).contains(&i) {
            continue;
        }
        let ctl = GetDlgItem(h, i);
        if ctl.is_null() {
            continue;
        }
        if let Some(&(_, x, y, w, ht, t)) = buttons.iter().find(|v| v.0 == i) {
            let mut buf = [0; 128];
            let n = GetWindowTextW(ctl, buf.as_mut_ptr(), 128);
            if !buf[..n as usize].iter().copied().eq(t.encode_utf16()) {
                SetWindowTextW(ctl, wide(t).as_ptr());
            }
            MoveWindow(ctl, s.px(x), s.px(y), s.px(w), s.px(ht), 0);
            let available =
                !s.busy || matches!(i, 3 | 5 | 6 | MINIMIZE) || (i == CLOSE && !s.setup);
            EnableWindow(ctl, available as _);
            ShowWindow(ctl, SW_SHOWNA);
        } else {
            ShowWindow(ctl, SW_HIDE);
        }
    }
    if details_only {
        InvalidateRect(GetDlgItem(h, 3), null(), 0);
        // Keep the header, times and primary actions intact across a slide.
        let details = s.rect(0, COMPACT - 5, W, EXPANDED - COMPACT + 5);
        RedrawWindow(
            h,
            &details,
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE | RDW_UPDATENOW,
        );
    } else {
        RedrawWindow(
            h,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE,
        );
    }
}
fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (to, ch) in dst[..n].iter_mut().zip(s.encode_utf16()) {
        *to = ch
    }
}
unsafe fn tray(h: HWND, remove: bool, notice: Option<&str>) -> bool {
    let s = view();
    if s.setup || s.preview {
        return false;
    }
    let mut n: NOTIFYICONDATAW = std::mem::zeroed();
    n.cbSize = size_of_val(&n) as _;
    n.hWnd = h;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    n.uCallbackMessage = ICON;
    n.hIcon = GetClassLongPtrW(h, GCLP_HICON) as HICON;
    copy_wide(&mut n.szTip, &s.tooltip());
    if let Some(msg) = notice {
        n.uFlags |= NIF_INFO;
        n.dwInfoFlags = NIIF_INFO;
        copy_wide(&mut n.szInfoTitle, TITLE);
        copy_wide(&mut n.szInfo, msg)
    }
    let ok = Shell_NotifyIconW(
        if remove {
            NIM_DELETE
        } else if s.icon {
            NIM_MODIFY
        } else {
            NIM_ADD
        },
        &n,
    ) != 0;
    edit(|v| v.icon = ok && !remove);
    ok
}
unsafe fn popup(h: HWND, langs: bool) {
    let s = view();
    let m = CreatePopupMenu();
    if langs {
        for (i, n) in NAMES.iter().enumerate() {
            AppendMenuW(
                m,
                if i == s.pref { MF_CHECKED } else { MF_STRING },
                20 + i,
                wide(if i == 0 { s.t("system") } else { n }).as_ptr(),
            );
        }
    } else {
        for (i, t) in [
            (10, s.t("open")),
            (1, s.t("check")),
            (2, s.primary()),
            (11, s.t("exit")),
        ] {
            AppendMenuW(
                m,
                if s.busy && i < 3 {
                    MF_GRAYED
                } else {
                    MF_STRING
                },
                i,
                wide(t).as_ptr(),
            );
        }
    }
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(h);
    TrackPopupMenu(m, TPM_RIGHTBUTTON, pt.x, pt.y, 0, h, null());
    DestroyMenu(m);
    PostMessageW(h, WM_NULL, 0, 0);
}
unsafe extern "system" fn caption_button(
    h: HWND,
    m: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if m == WM_MOUSEMOVE && UI.with_borrow(|v| v.hovered != id as i32) {
        let mut t = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as _,
            dwFlags: TME_LEAVE,
            hwndTrack: h,
            dwHoverTime: 0,
        };
        if TrackMouseEvent(&mut t) != 0 {
            edit(|v| v.hovered = id as i32);
            InvalidateRect(h, null(), 0);
        }
    } else if m == WM_MOUSELEAVE {
        edit(|v| {
            if v.hovered == id as i32 {
                v.hovered = 0
            }
        });
        InvalidateRect(h, null(), 0);
    }
    DefSubclassProc(h, m, w, l)
}
thread_local! {static TIPS:RefCell<(HWND,Vec<u16>)>=const{RefCell::new((null_mut(),Vec::new()))};}
unsafe fn refresh_tip(h: HWND) {
    if view().setup {
        return;
    }
    let mut tip = CreateWindowExW(
        WS_EX_TOPMOST,
        TOOLTIPS_CLASSW,
        null(),
        WS_POPUP | TTS_ALWAYSTIP,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        h,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if tip.is_null() {
        return;
    }
    let mut value = wide(view().t("checkTip"));
    let mut info: TTTOOLINFOW = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    info.hwnd = h;
    info.uId = GetDlgItem(h, 1) as _;
    info.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
    info.lpszText = value.as_mut_ptr();
    SendMessageW(tip, TTM_SETMAXTIPWIDTH, 0, view().px(320) as _);
    let old = TIPS.with_borrow_mut(|v| std::mem::replace(v, (null_mut(), Vec::new())));
    if !old.0.is_null() {
        DestroyWindow(old.0);
    }
    if SendMessageW(tip, TTM_ADDTOOLW, 0, (&info as *const TTTOOLINFOW) as _) == 0 {
        DestroyWindow(tip);
        tip = null_mut();
    }
    TIPS.with_borrow_mut(|v| *v = (tip, value));
}
unsafe fn animate_progress(h: HWND, visible: bool) {
    let running = visible
        && UI.with_borrow(|s| s.progress.is_some())
        && animations_enabled()
        && SetTimer(h, PROGRESS_TIMER, 33, None) != 0;
    if !running {
        KillTimer(h, PROGRESS_TIMER);
    }
    edit(|s| s.moving = running);
}
unsafe fn worker(h: HWND, op: &'static str) {
    let s = view();
    if s.busy || s.preview {
        return;
    }
    edit(|v| {
        v.busy = true;
        v.progress = matches!(op, "check" | "enable").then(Instant::now);
        v.starting = op == "enable";
        v.stage = if v.starting { "verifying" } else { "checking" };
        v.msg = ""
    });
    animate_progress(h, IsWindowVisible(h) != 0 && IsIconic(h) == 0);
    layout(h);
    UpdateWindow(h);
    let hwnd = h as usize;
    std::thread::spawn(move || {
        let r = crate::command(&[op], &|stage| {
            PostMessageW(hwnd as _, STAGE, stage as usize, 0);
        });
        *RESULT.lock().unwrap() = Some((op, r));
        PostMessageW(hwnd as _, DONE, 0, 0);
    });
}
fn read_view() -> Value {
    controller::status().unwrap_or_else(|e| json!({"blocked":e}))
}
unsafe fn refresh(h: HWND) {
    let s = view();
    if s.preview || s.setup || s.busy {
        return;
    }
    let d = read_view();
    if s.data != d {
        edit(|v| {
            v.data = d;
            v.msg = ""
        });
        let new = view();
        let changed = ["blocked", "lastResult", "schedule"]
            .iter()
            .any(|&k| s.data[k] != new.data[k]);
        let note = if s.data["lastResult"] != new.data["lastResult"] {
            new.t(val(&new.data, "lastResult")).to_string()
        } else {
            new.tooltip()
        };
        tray(h, false, changed.then_some(note.as_str()));
        layout(h)
    }
}
unsafe fn show(h: HWND) {
    ShowWindow(h, SW_RESTORE);
    SetForegroundWindow(h);
    refresh(h);
}
unsafe fn link(h: HWND, path: &str) {
    ShellExecuteW(
        h,
        wide("open").as_ptr(),
        wide(path).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    );
}
fn interpolate(from: i32, to: i32, ms: u128) -> i32 {
    let left = 1.0 - ms.min(SLIDE_MS) as f64 / SLIDE_MS as f64;
    to + ((from - to) as f64 * left.powi(2)).round() as i32
}
unsafe fn animations_enabled() -> bool {
    let mut allow = 0i32;
    SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        (&mut allow as *mut i32).cast(),
        0,
    ) != 0
        && allow != 0
}
unsafe fn toggle(h: HWND) {
    let animate = animations_enabled();
    stop_timer();
    let mut bounds: RECT = std::mem::zeroed();
    GetClientRect(h, &mut bounds);
    let start = (bounds.bottom * 96 + view().scale / 2) / view().scale;
    let smooth = animate && start_timer();
    edit(|v| {
        v.details = !v.details;
        v.slide = smooth.then(|| (Instant::now(), start))
    });
    layout_controls(h, true)
}
// Per-window timer only while sliding. Never change the system timer period.
unsafe fn start_timer() -> bool {
    let timer = CreateWaitableTimerExW(
        null(),
        null(),
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
        TIMER_ALL_ACCESS,
    );
    if !timer.is_null() {
        if SetWaitableTimer(timer, &-160000, 16, None, null(), 0) != 0 {
            edit(|s| s.timer = timer);
            return true;
        }
        CloseHandle(timer);
    }
    false
}
unsafe fn stop_timer() {
    let timer = UI.with_borrow_mut(|s| std::mem::replace(&mut s.timer, null_mut()));
    if !timer.is_null() {
        CancelWaitableTimer(timer);
        CloseHandle(timer);
    }
}
unsafe fn tick(h: HWND) {
    let s = view();
    if s.slide
        .is_none_or(|(t, _)| t.elapsed().as_millis() >= SLIDE_MS)
        || IsWindowVisible(h) == 0
        || IsIconic(h) != 0
    {
        stop_timer();
        edit(|s| s.slide = None);
        layout_controls(h, true)
    } else {
        resize(h, &s, false);
    }
}
unsafe fn action(h: HWND, i: usize) {
    if i == MINIMIZE as usize {
        ShowWindow(h, SW_MINIMIZE);
        return;
    }
    if i == CLOSE as usize {
        PostMessageW(h, WM_CLOSE, 0, 0);
        return;
    }
    let s = view();
    if s.slide.is_some() && (4..=7).contains(&i) {
        return;
    }
    if s.preview {
        if i == 3 {
            toggle(h)
        }
        return;
    }
    match i {
        1 if s.setup => {
            DestroyWindow(h);
        }
        1 => {
            if !s.busy {
                let latest = read_view();
                edit(|v| v.data = latest);
                worker(h, "check")
            }
        }
        2 if s.setup => worker(
            h,
            if s.data["ready"] == true {
                "install"
            } else {
                "preflight"
            },
        ),
        2 => worker(h, if s.on() { "pause" } else { "enable" }),
        3 if s.setup => link(h, "https://developers.openai.com/codex/cli/"),
        3 => toggle(h),
        4 => worker(h, "doctor"),
        5 => {
            if let Ok(dir) = root() {
                link(h, &dir.join("logs").to_string_lossy())
            }
        }
        6 => popup(h, true),
        7 => {
            if MessageBoxW(
                h,
                wide(s.t("confirm")).as_ptr(),
                wide(TITLE).as_ptr(),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
            ) == IDYES
            {
                worker(h, "uninstall")
            }
        }
        10 => show(h),
        11 => {
            if !s.busy {
                DestroyWindow(h);
            }
        }
        20..=25 => {
            edit(|v| {
                v.pref = i - 20;
                v.l = language(v.pref)
            });
            if let Ok(path) = state("language.json") {
                let _ = save(&path, &json!(i - 20));
            }
            refresh_tip(h);
            layout(h);
            tray(h, false, None);
        }
        _ => {}
    }
}
unsafe fn window_menu(h: HWND, pt: POINT) {
    let menu = GetSystemMenu(h, 0);
    if menu.is_null() {
        return;
    }
    for id in [SC_MAXIMIZE, SC_SIZE, SC_RESTORE] {
        EnableMenuItem(menu, id, MF_BYCOMMAND | MF_GRAYED);
    }
    let id = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        h,
        null(),
    );
    if id != 0 {
        PostMessageW(h, WM_SYSCOMMAND, id as usize, 0);
    }
}
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if UI.with_borrow(|v| v.custom) => return 0,
        WM_NCPAINT if UI.with_borrow(|v| v.custom) => return 0,
        WM_NCACTIVATE if UI.with_borrow(|v| v.custom) => return DefWindowProcW(h, msg, w, -1),
        WM_NCRBUTTONUP if w == HTCAPTION as usize && view().custom => window_menu(
            h,
            POINT {
                x: l as i16 as i32,
                y: (l >> 16) as i16 as i32,
            },
        ),
        WM_SYSCOMMAND
            if w & 0xfff0 == SC_KEYMENU as usize && l == VK_SPACE as isize && view().custom =>
        {
            let mut pt = POINT {
                x: 0,
                y: view().px(HEADER),
            };
            ClientToScreen(h, &mut pt);
            window_menu(h, pt)
        }
        WM_SYSCOMMAND if matches!((w & 0xfff0) as u32, SC_MAXIMIZE | SC_SIZE) && view().custom => {
            return 0;
        }
        WM_NCHITTEST => {
            let hit = DefWindowProcW(h, msg, w, l);
            if hit == HTCLIENT as isize {
                let mut pt = POINT {
                    x: l as i16 as i32,
                    y: (l >> 16) as i16 as i32,
                };
                let s = view();
                if ScreenToClient(h, &mut pt) != 0
                    && s.custom
                    && pt.y >= 0
                    && pt.y < s.px(HEADER)
                    && pt.x < s.px(W - 89)
                {
                    return HTCAPTION as isize;
                }
            }
            return hit;
        }
        WM_PAINT => paint(h, &view()),
        WM_SHOWWINDOW | WM_SIZE => {
            if UI.with_borrow(|s| s.progress.is_some()) {
                let visible = if msg == WM_SHOWWINDOW {
                    w != 0 && IsIconic(h) == 0
                } else {
                    w != SIZE_MINIMIZED as usize && IsWindowVisible(h) != 0
                };
                animate_progress(h, visible);
            }
            return DefWindowProcW(h, msg, w, l);
        }
        WM_TIMER if w == PROGRESS_TIMER => {
            if UI.with_borrow(|v| v.moving) {
                InvalidateRect(h, &strip(&view()), 0);
            }
        }
        STAGE if UI.with_borrow(|v| v.progress.is_some()) => {
            let key = match w {
                n if n == controller::Stage::Verifying as usize => "verifying",
                n if n == controller::Stage::Registering as usize => "registering",
                n if n == controller::Stage::Confirming as usize => "confirming",
                _ => return 0,
            };
            edit(|v| v.stage = key);
            InvalidateRect(h, &view().rect(20, 198, 301, 31), 0);
        }
        WM_ERASEBKGND => return 1,
        WM_DRAWITEM if l != 0 => {
            button(&*(l as *const DRAWITEMSTRUCT), &view());
            return 1;
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_DWMCOMPOSITIONCHANGED => {
            animate_progress(h, IsWindowVisible(h) != 0 && IsIconic(h) == 0);
            edit(|v| v.l = language(v.pref));
            configure_frame(h);
            refresh_tip(h);
            layout(h)
        }
        WM_DPICHANGED if l != 0 => {
            let r = &*(l as *const RECT);
            edit(|v| v.scale = (w & 65535) as _);
            SetWindowPos(
                h,
                null_mut(),
                r.left,
                r.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER,
            );
            refresh_tip(h);
            layout(h)
        }
        WM_SYSCOMMAND if w & 0xfff0 == SC_RESTORE as usize => {
            let result = DefWindowProcW(h, msg, w, l);
            layout(h);
            return result;
        }
        WM_COMMAND => action(h, w & 65535),
        WM_CLOSE => {
            let s = view();
            if s.preview || s.setup && !s.busy {
                DestroyWindow(h);
            } else if !s.setup {
                if tray(h, false, None) {
                    ShowWindow(h, SW_HIDE);
                } else if !s.busy {
                    DestroyWindow(h);
                }
            }
        }
        WM_DESTROY => {
            animate_progress(h, false);
            stop_timer();
            tray(h, true, None);
            PostQuitMessage(0);
        }
        ICON => match l as u32 {
            WM_LBUTTONDBLCLK => show(h),
            WM_RBUTTONUP => popup(h, false),
            _ => {}
        },
        RESTORE => show(h),
        UPDATE => refresh(h),
        DONE => {
            let result = RESULT.lock().unwrap().take();
            if let Some((op, r)) = result {
                animate_progress(h, false);
                edit(|v| {
                    v.busy = false;
                    v.progress = None;
                    v.starting = false;
                    v.msg =
                        r.as_ref()
                            .err()
                            .copied()
                            .unwrap_or(if op == "doctor" { "ok" } else { "" });
                });
                if op == "uninstall" && r.is_ok() {
                    DestroyWindow(h);
                    return 0;
                }
                if op == "install" && r.is_ok() {
                    if let Ok(bin) = policy().and_then(|p| read(&p)).and_then(|p| binding(&p))
                        && hidden(&bin).arg("ui").spawn().is_ok()
                    {
                        DestroyWindow(h);
                        return 0;
                    }
                    edit(|v| v.msg = "INSTALL")
                } else if op == "preflight" {
                    edit(|v| v.data = r.unwrap_or_default())
                } else if !view().setup {
                    let data = read_view();
                    edit(|v| v.data = data);
                    tray(h, false, None);
                }
                layout(h)
            }
        }
        _ if msg >= 0xc000 && msg == view().taskbar => {
            edit(|v| v.icon = false);
            if !tray(h, false, None) {
                show(h)
            }
        }
        _ => return DefWindowProcW(h, msg, w, l),
    }
    0
}
fn watch(h: HWND) -> R<()> {
    let dir = wide(string(&root()?)?);
    let hwnd = h as usize;
    std::thread::spawn(move || unsafe {
        let ev = FindFirstChangeNotificationW(
            dir.as_ptr(),
            1,
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
        );
        if ev == INVALID_HANDLE_VALUE {
            return;
        }
        while WaitForSingleObject(ev, INFINITE) == WAIT_OBJECT_0 {
            if FindNextChangeNotification(ev) == 0 || PostMessageW(hwnd as _, UPDATE, 0, 0) == 0 {
                break;
            }
        }
        FindCloseChangeNotification(ev);
    });
    Ok(())
}
// The caption and notification area share a small clock glyph, created once.
unsafe fn clock_icon(instance: HINSTANCE) -> HICON {
    let mut pixels = [0u32; 32 * 32];
    for y in 0..32 {
        for x in 0..32 {
            let a = coverage(x, y, 32);
            let hand = (14..=17).contains(&x) && (6..=17).contains(&y)
                || (14..=24).contains(&x) && (14..=17).contains(&y);
            let color = if hand { 0xffffff } else { 0x2458ce };
            pixels[(y * 32 + x) as usize] = (a << 24) | mix(0, color, a)
        }
    }
    let icon = CreateIcon(
        instance,
        32,
        32,
        1,
        32,
        [0u8; 128].as_ptr(),
        pixels.as_ptr().cast(),
    );
    if icon.is_null() {
        LoadIconW(null_mut(), IDI_APPLICATION)
    } else {
        icon
    }
}
unsafe fn focus_cue(h: HWND, keyboard: bool) {
    let mode = if keyboard { UIS_CLEAR } else { UIS_SET };
    SendMessageW(h, WM_CHANGEUISTATE, (mode | (UISF_HIDEFOCUS << 16)) as _, 0);
}
pub fn run(preview: bool) -> R<()> {
    let setup = !preview
        && policy()
            .and_then(|p| read(&p))
            .and_then(|p| {
                check(p["uninstalled"] != true, "UNINSTALLED")?;
                binding(&p)
            })
            .ok()
            != Some(exe()?);
    let class = wide(if preview {
        "CodexReset.Preview"
    } else if setup {
        "CodexReset.Setup"
    } else {
        "CodexReset.Manager"
    });
    let _lock = if !preview && !setup {
        match lock(&state("manager-ui.lock")?) {
            Ok(f) => Some(f),
            Err("BUSY") => unsafe {
                for _ in 0..20 {
                    let other = FindWindowW(class.as_ptr(), null());
                    if !other.is_null() {
                        let mut pid = 0;
                        GetWindowThreadProcessId(other, &mut pid);
                        if pid != 0 {
                            AllowSetForegroundWindow(pid);
                        }
                        PostMessageW(other, RESTORE, 0, 0);
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                return Err("CLOSE_UI");
            },
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let data = if preview {
        json!({"enabled":true,"schedule":{"processAtUtc":"2030-01-01T00:55:00Z","expiresAtUtc":"2030-01-01T01:00:00Z"},"cli":"codex-cli 0.163.0","time":"synchronized","lastResult":"SUCCEEDED"})
    } else if setup {
        Value::Null
    } else {
        read_view()
    };
    let pref = if preview {
        1
    } else {
        state("language.json")
            .and_then(|p| read(&p))
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.hInstance = instance;
        wc.lpfnWndProc = Some(proc);
        wc.hIcon = clock_icon(instance);
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        check(RegisterClassW(&wc) != 0, "WINDOW")?;
        edit(|v| {
            *v = View {
                pref,
                l: language(pref),
                scale: GetDpiForSystem() as _,
                data,
                setup,
                preview,
                taskbar: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                ..View::default()
            }
        });
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(TITLE).as_ptr(),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            500,
            400,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        check(!h.is_null(), "WINDOW")?;
        edit(|v| v.scale = GetDpiForWindow(h) as _);
        let ic = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
            dwICC: ICC_WIN95_CLASSES,
        };
        InitCommonControlsEx(&ic);
        for i in 1..=CLOSE {
            let ctl = CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                null(),
                WS_TABSTOP | WS_CHILD | BS_OWNERDRAW as u32,
                0,
                0,
                1,
                1,
                h,
                i as _,
                instance,
                null(),
            );
            if i >= MINIMIZE {
                if ctl.is_null() {
                    break;
                }
                if SetWindowSubclass(ctl, Some(caption_button), i as _, 0) == 0 {
                    DestroyWindow(ctl);
                    break;
                }
            } else {
                check(!ctl.is_null(), "WINDOW")?;
            }
        }
        configure_frame(h);
        refresh_tip(h);
        focus_cue(h, false);
        layout(h);
        ShowWindow(h, SW_SHOWNORMAL);
        #[cfg(test)]
        if preview {
            tests::exercise(h);
            DestroyWindow(h);
        }
        tray(h, false, None);
        if setup {
            worker(h, "preflight")
        } else if !preview {
            watch(h)?
        }
        let mut msg = std::mem::zeroed();
        loop {
            let timer = UI.with_borrow(|v| v.timer);
            if timer.is_null() {
                if GetMessageW(&mut msg, null_mut(), 0, 0) <= 0 {
                    break;
                }
            } else {
                match MsgWaitForMultipleObjectsEx(
                    1,
                    &timer,
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                ) {
                    WAIT_OBJECT_0 => {
                        tick(h);
                        continue;
                    }
                    WAIT_FAILED => {
                        stop_timer();
                        edit(|s| s.slide = None);
                        layout(h);
                        continue;
                    }
                    _ => {}
                }
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    continue;
                }
                if msg.message == WM_QUIT {
                    break;
                }
            }
            if matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
                focus_cue(h, false)
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_TAB as usize {
                focus_cue(h, true)
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_ESCAPE as usize {
                PostMessageW(h, WM_CLOSE, 0, 0);
                continue;
            }
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}
