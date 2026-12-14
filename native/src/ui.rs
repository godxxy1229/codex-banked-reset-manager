//! Native, event-driven Windows front end. No network work on the UI thread.
#![allow(unsafe_op_in_unsafe_fn)]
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
        Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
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
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const W: i32 = 452;
#[derive(Clone, Default)]
struct View {
    data: Value,
    l: usize,
    pref: usize,
    details: bool,
    setup: bool,
    preview: bool,
    busy: bool,
    icon: bool,
    msg: &'static str,
    taskbar: u32,
    scale: i32,
    slide: Option<(Instant, i32)>,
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
    for (a, b) in [(518, 326), (326, 518)] {
        assert_eq!(interpolate(a, b, 0), a);
        assert_eq!(interpolate(a, b, 150), b);
        assert_eq!(interpolate(a, b, 500), b);
        for t in 0..150 {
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
            "busy"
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
            518
        } else {
            326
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
unsafe fn colors() -> Colors {
    let mut hc: HIGHCONTRASTW = std::mem::zeroed();
    hc.cbSize = size_of_val(&hc) as _;
    SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        hc.cbSize,
        (&mut hc as *mut HIGHCONTRASTW).cast(),
        0,
    );
    if hc.dwFlags & HCF_HIGHCONTRASTON != 0 {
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
unsafe fn paint(hwnd: HWND, s: &View) {
    let mut ps = std::mem::zeroed();
    let dst = BeginPaint(hwnd, &mut ps);
    let c = colors();
    let r = s.rect(0, 0, W, s.height());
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
    let warn = !ok && !matches!(key, "waiting" | "busy" | "off" | "setup");
    let tone = if warn {
        c.warn
    } else if ok {
        c.good
    } else {
        c.sub
    };
    if s.setup {
        txt(26, 19, 400, 35, s.t("installer"), 23, true, c.fg, 0);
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
        txt(26, 18, 226, 35, s.t("title"), 21, true, c.fg, 0);
        txt(
            248,
            21,
            177,
            30,
            s.t(if s.on() { "on" } else { "off" }),
            14,
            true,
            if s.on() { c.good } else { c.sub },
            DT_RIGHT,
        );
        block(26, 69, 400, 1, c.line);
        let (start, day) = s.due();
        let (end, expires) = date(val(&s.data["schedule"], "expiresAtUtc"));
        txt(26, 89, 157, 22, s.t("next"), 14, false, c.sub, 0);
        txt(268, 89, 158, 22, s.t("expires"), 14, false, c.sub, DT_RIGHT);
        txt(
            24,
            111,
            161,
            53,
            &start,
            41,
            true,
            if start == "—" { c.sub } else { c.accent },
            0,
        );
        txt(268, 111, 159, 53, &end, 36, true, c.fg, DT_RIGHT);
        txt(27, 166, 159, 21, &day, 14, false, c.sub, 0);
        txt(267, 166, 159, 21, &expires, 14, false, c.sub, DT_RIGHT);
        if start != "—" {
            block(168, 140, 116, 2, c.line);
            dot(dc, s, 157, 137, c.accent, c.bg);
            dot(dc, s, 287, 137, c.sub, c.bg);
            txt(
                158,
                110,
                135,
                23,
                s.t("minutes"),
                13,
                true,
                c.sub,
                DT_CENTER,
            );
        }
        dot(dc, s, 27, 219, tone, c.bg);
        let phrase = if warn {
            format!("{} · {}", s.t(key), key)
        } else if key == "waiting" {
            format!("{} · {}", s.t(key), s.t("auto"))
        } else {
            s.t(key).into()
        };
        txt(44, 209, 297, 27, &phrase, 14, true, tone, 0);
        if s.details || s.slide.is_some() {
            block(26, 314, 400, 1, c.line);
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
                let y = 329 + idx as i32 * 28;
                txt(26, y, 142, 25, k, 14, false, c.sub, 0);
                txt(172, y, 254, 25, v, 14, true, c.fg, DT_RIGHT);
            }
        }
    }
    BitBlt(dst, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
    SelectObject(dc, prev);
    DeleteObject(bmp);
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}
unsafe fn button(d: &DRAWITEMSTRUCT, s: &View) {
    let c = colors();
    let id = d.CtlID;
    let dc = d.hDC;
    let off = d.itemState & ODS_DISABLED != 0;
    let primary = id == 2 && !off;
    let down = d.itemState & ODS_SELECTED != 0;
    let fill = if down || off {
        c.line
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
    shape(dc, d.rcItem, fill, border, s.px(14));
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
    label(
        dc,
        d.rcItem,
        &String::from_utf16_lossy(&buf[..n as usize]),
        s.px(14),
        id < 3,
        col,
        DT_CENTER,
    );
    if d.itemState & ODS_FOCUS != 0
        && SendMessageW(d.hwndItem, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0
    {
        let mut focus = d.rcItem;
        InflateRect(&mut focus, -4, -4);
        DrawFocusRect(dc, &focus);
    }
}
unsafe fn layout(h: HWND) {
    let s = view();
    let mut r = s.rect(0, 0, W, s.height());
    AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, s.scale as _);
    SetWindowPos(
        h,
        null_mut(),
        0,
        0,
        r.right - r.left,
        r.bottom - r.top,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
    let palette = colors();
    let dark = palette.dark as i32;
    DwmSetWindowAttribute(h, 20, (&dark as *const i32).cast(), 4);
    // Unsupported attributes fall back to the system caption on older Windows.
    let caption = if palette.bg == palette.white && palette.line != palette.fg {
        rgb(0xe9f0ff)
    } else if palette.dark {
        rgb(0x202c42)
    } else {
        palette.bg
    };
    for (attr, col) in [
        (DWMWA_CAPTION_COLOR as u32, caption),
        (DWMWA_TEXT_COLOR as u32, palette.fg),
    ] {
        DwmSetWindowAttribute(h, attr, (&col as *const u32).cast(), 4);
    }
    let y = if s.setup { 187 } else { 256 };
    let mut buttons = vec![
        (
            1,
            26,
            y,
            176,
            43,
            s.t(if s.setup { "cancel" } else { "check" }),
        ),
        (2, 215, y, 211, 43, s.primary()),
    ];
    if s.setup {
        buttons.push((3, 26, 137, 150, 31, s.t("help")));
        buttons.push((6, 295, 137, 131, 31, s.t("lang")))
    } else {
        buttons.push((
            3,
            340,
            205,
            91,
            34,
            s.t(if s.details { "hide" } else { "details" }),
        ));
        if s.details || s.slide.is_some() {
            buttons.extend([
                (4, 14, 456, 122, 37, s.t("doctor")),
                (5, 137, 456, 72, 37, s.t("logs")),
                (6, 209, 456, 124, 37, s.t("lang")),
                (7, 333, 456, 102, 37, s.t("remove")),
            ]);
        }
    }
    for i in 1..=7 {
        let ctl = GetDlgItem(h, i);
        if let Some(&(_, x, y, w, ht, t)) = buttons.iter().find(|v| v.0 == i) {
            SetWindowTextW(ctl, wide(t).as_ptr());
            MoveWindow(ctl, s.px(x), s.px(y), s.px(w), s.px(ht), 1);
            EnableWindow(ctl, (!s.busy || i == 3 || i == 5 || i == 6) as i32);
            ShowWindow(ctl, SW_SHOWNA);
        } else {
            ShowWindow(ctl, SW_HIDE);
        }
    }
    RedrawWindow(h, null(), null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN);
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
unsafe fn worker(h: HWND, op: &'static str) {
    let s = view();
    if s.busy || s.preview {
        return;
    }
    edit(|v| {
        v.busy = true;
        v.msg = ""
    });
    layout(h);
    let hwnd = h as usize;
    std::thread::spawn(move || {
        let r = crate::command(&[op]);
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
    let left = 1.0 - ms.min(150) as f64 / 150.0;
    to + ((from - to) as f64 * left.powi(3)).round() as i32
}
unsafe fn toggle(h: HWND) {
    let mut allow = 0i32;
    let animate = SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        (&mut allow as *mut i32).cast(),
        0,
    ) != 0
        && allow != 0;
    KillTimer(h, 1);
    let start = view().height();
    let smooth = animate && SetTimer(h, 1, 16, None) != 0;
    edit(|v| {
        v.details = !v.details;
        v.slide = smooth.then(|| (Instant::now(), start))
    });
    layout(h)
}
unsafe fn action(h: HWND, i: usize) {
    let s = view();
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
        1 => worker(h, "check"),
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
            layout(h);
            tray(h, false, None);
        }
        _ => {}
    }
}
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if w == 1 => {
            if view()
                .slide
                .is_none_or(|(t, _)| t.elapsed().as_millis() >= 150)
            {
                KillTimer(h, 1);
                edit(|s| s.slide = None)
            }
            layout(h)
        }
        WM_NCHITTEST => {
            let hit = DefWindowProcW(h, msg, w, l);
            if hit == HTCLIENT as isize {
                let mut pt = POINT {
                    x: l as i16 as i32,
                    y: (l >> 16) as i16 as i32,
                };
                if ScreenToClient(h, &mut pt) != 0 && pt.y >= 0 && pt.y < view().px(64) {
                    return HTCAPTION as isize;
                }
            }
            return hit;
        }
        WM_PAINT => paint(h, &view()),
        WM_ERASEBKGND => return 1,
        WM_DRAWITEM if l != 0 => {
            button(&*(l as *const DRAWITEMSTRUCT), &view());
            return 1;
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
            edit(|v| v.l = language(v.pref));
            layout(h)
        }
        WM_DPICHANGED => {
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
            layout(h)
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
                edit(|v| {
                    v.busy = false;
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
        for i in 1..=7 {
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
            check(!ctl.is_null(), "WINDOW")?;
        }
        focus_cue(h, false);
        layout(h);
        ShowWindow(h, SW_SHOWNORMAL);
        tray(h, false, None);
        if setup {
            worker(h, "preflight")
        } else if !preview {
            watch(h)?
        }
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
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
