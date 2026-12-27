//! Opt-in tests render only a window owned by this test process, with fixed
//! demo data. No access to installed settings, other windows or the scheduler.
use super::*;
use windows_sys::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
};
use windows_sys::{
    Win32::{Graphics::GdiPlus as gdip, Storage::Xps::PrintWindow},
    core::GUID,
};

unsafe fn snapshot(h: HWND, name: &str) {
    capture(h, name, true);
}
unsafe fn capture(h: HWND, name: &str, manager: bool) {
    let dir = std::env::current_dir()
        .unwrap()
        .join("../target/ui-review/system");
    assert_eq!(IsIconic(h), 0);
    RedrawWindow(
        h,
        null(),
        null_mut(),
        RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_INVALIDATE,
    );
    DwmFlush();
    std::fs::create_dir_all(&dir).unwrap();
    let mut r = std::mem::zeroed();
    assert_ne!(GetWindowRect(h, &mut r), 0);
    let screen = GetWindowDC(h);
    let dc = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, r.right - r.left, r.bottom - r.top);
    let prev = SelectObject(dc, bmp);
    assert_ne!(PrintWindow(h, dc, 2), 0);
    let mut origin = POINT { x: 0, y: 0 };
    ClientToScreen(h, &mut origin);
    let mut bounds: RECT = std::mem::zeroed();
    GetClientRect(h, &mut bounds);
    if manager {
        // PrintWindow can return an earlier client surface after rapid DPI and
        // language changes. Keep the native frame, then ask this window and its
        // visible child controls to paint the current state into the capture DC.
        let saved = SaveDC(dc);
        SetViewportOrgEx(dc, origin.x - r.left, origin.y - r.top, null_mut());
        // Printing child controls into one DC bypasses normal HWND clipping.
        // Reproduce the client and detail viewport, including negative scroll offsets.
        IntersectClipRect(dc, 0, 0, bounds.right, bounds.bottom);
        let s = view();
        paint_client(h, &s, dc, bounds, colors());
        for id in BUTTON_ORDER.into_iter().chain([STATUS, SCROLL]) {
            let ctl = GetDlgItem(h, id);
            if ctl.is_null() || IsWindowVisible(ctl) == 0 {
                continue;
            }
            let child = SaveDC(dc);
            if (4..=LAST_BUTTON).contains(&id) && !s.setup {
                IntersectClipRect(dc, 0, s.px(s.scroll_top()), bounds.right, s.px(s.target()));
            }
            let mut drawing: DRAWITEMSTRUCT = std::mem::zeroed();
            drawing.CtlID = id as u32;
            drawing.hwndItem = ctl;
            drawing.hDC = dc;
            if IsWindowEnabled(ctl) == 0 {
                drawing.itemState = ODS_DISABLED;
            }
            GetClientRect(ctl, &mut drawing.rcItem);
            let mut pos = POINT { x: 0, y: 0 };
            ClientToScreen(ctl, &mut pos);
            SetViewportOrgEx(dc, pos.x - r.left, pos.y - r.top, null_mut());
            if id == SCROLL {
                SendMessageW(ctl, WM_PRINTCLIENT, dc as _, PRF_CLIENT as _);
            } else {
                if GetFocus() == ctl {
                    drawing.itemState |= ODS_FOCUS;
                }
                draw_control(&drawing, &s);
            }
            RestoreDC(dc, child);
        }
        RestoreDC(dc, saved);
        let mut primary = POINT { x: 30, y: 16 };
        ClientToScreen(GetDlgItem(h, 2), &mut primary);
        if !s.busy && s.emphasized(2) && access::usable(h, GetDlgItem(h, 2)) {
            assert_ne!(
                GetPixel(dc, primary.x - r.left, primary.y - r.top),
                colors().bg
            );
        }
        if matches!(name, "starting" | "refreshing") {
            let x = origin.x - r.left + 18;
            let y = origin.y - r.top + 179;
            assert_ne!(GetPixel(dc, x, y), GetPixel(dc, x, y - 3));
        }
    }
    // PrintWindow includes invisible resize margins. Only export the visible frame.
    let mut visible: RECT = std::mem::zeroed();
    if DwmGetWindowAttribute(
        h,
        DWMWA_EXTENDED_FRAME_BOUNDS as _,
        (&mut visible as *mut RECT).cast(),
        size_of::<RECT>() as _,
    ) != 0
    {
        visible = RECT {
            left: origin.x,
            top: r.top,
            right: origin.x + bounds.right,
            bottom: origin.y + bounds.bottom,
        };
    }
    let width = visible.right - visible.left;
    let height = visible.bottom - visible.top;
    let output = CreateCompatibleDC(screen);
    let image = CreateCompatibleBitmap(screen, width, height);
    let old = SelectObject(output, image);
    BitBlt(
        output,
        0,
        0,
        width,
        height,
        dc,
        visible.left - r.left,
        visible.top - r.top,
        SRCCOPY,
    );
    GdiFlush();
    SelectObject(output, old);
    DeleteDC(output);
    SelectObject(dc, prev);
    let mut input: gdip::GdiplusStartupInput = std::mem::zeroed();
    input.GdiplusVersion = 1;
    let mut token = 0;
    assert_eq!(gdip::GdiplusStartup(&mut token, &input, null_mut()), 0);
    let mut img = null_mut();
    assert_eq!(
        gdip::GdipCreateBitmapFromHBITMAP(image, null_mut(), &mut img),
        0
    );
    let png = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
    let path = dir.join(format!("{name}.png"));
    assert_eq!(
        gdip::GdipSaveImageToFile(
            img.cast(),
            wide(path.to_str().unwrap()).as_ptr(),
            &png,
            null()
        ),
        0
    );
    gdip::GdipDisposeImage(img.cast());
    gdip::GdiplusShutdown(token);
    DeleteObject(image);
    DeleteObject(bmp);
    DeleteDC(dc);
    ReleaseDC(h, screen);
}
unsafe fn measure(h: HWND) {
    let (before, after) = measure_batch(h, 30);
    assert!(after.0 <= before.0 + 2);
    if after.1 > before.1 + 2 {
        // On an interactive desktop, initial USER counts can jump once even
        // after warm-up. Check for continued growth on the SAME window.
        // Keep the original GDI baseline and the two-object allowance.
        eprintln!("USER count rose. Measuring another 100 toggles without resetting the window.");
        let (second, end) = measure_batch(h, 0);
        assert!(end.0 <= before.0 + 2 && end.1 <= after.1.min(second.1) + 2);
    }
}
unsafe fn measure_batch(h: HWND, warmup: usize) -> ((u32, u32), (u32, u32)) {
    let process = GetCurrentProcess();
    let resources = || {
        (
            GetGuiResources(process, GR_GDIOBJECTS),
            GetGuiResources(process, GR_USEROBJECTS),
        )
    };
    // Count retained handles on both sides at idle. Window composition and
    // accessibility events can still own temporary USER objects after a paint.
    let settled = || {
        DwmFlush();
        let mut user = Vec::new();
        for _ in 0..30 {
            let mut msg = std::mem::zeroed();
            // The animation loop above pumps only WM_TIMER. Allow the thread
            // to service deferred messages as it would in the main UI loop.
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if (WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message)
                    || (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&msg.message)
                {
                    continue;
                }
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            user.push(resources().1);
        }
        user.sort_unstable();
        eprintln!(
            "Idle USER samples: {}..{}, median {}",
            user[0], user[29], user[15]
        );
        (resources().0, user[15])
    };
    let mut times = Vec::new();
    let mut before = (0, 0);
    let mut frames = Vec::new();
    let mut sampled = 0;
    // Probe the same window's upper content, never the desktop or another app.
    let sample = || {
        let dc = GetDC(h);
        let s = view();
        let points = [
            (5, 5),
            (26, 34),
            (33, 64),
            (54, 76),
            (75, 75),
            (226, 84),
            (360, 80),
            (384, 105),
        ];
        let pixels = points.map(|(x, y)| GetPixel(dc, s.px(x), s.px(y)));
        ReleaseDC(h, dc);
        pixels
    };
    RedrawWindow(
        h,
        null(),
        null_mut(),
        RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_INVALIDATE,
    );
    let still = sample();
    assert_ne!(still[0], still[5]);
    // First-use desktop services can initialize several seconds after the
    // window appears. Warm up with complete pairs before timing 100 toggles.
    for pass in 0..warmup + 100 {
        if pass % 25 == 0 {
            eprintln!("GDI/USER after {pass} toggles: {:?}", resources());
        }
        if pass == warmup {
            before = settled();
        }
        let t = Instant::now();
        toggle(h);
        let mut count = 0;
        let mut last = if view().details { COMPACT } else { EXPANDED };
        while view().slide.is_some() {
            let mut msg = std::mem::zeroed();
            assert!(GetMessageW(&mut msg, h, WM_TIMER, WM_TIMER) > 0);
            assert_eq!(msg.wParam, DETAILS_TIMER);
            DispatchMessageW(&msg);
            if pass < 4 {
                assert_eq!(sample(), still);
                let mut client = std::mem::zeroed();
                GetClientRect(h, &mut client);
                let dc = GetDC(h);
                let edge = GetPixel(dc, view().px(6), client.bottom - 3);
                ReleaseDC(h, dc);
                assert_eq!(edge, still[0], "unpainted lower edge");
                sampled += 1;
            }
            let v = view();
            assert!((v.target() - v.height()).abs() <= (v.target() - last).abs());
            last = v.height();
            count += 1;
            assert!(t.elapsed().as_secs() < 3);
        }
        if pass >= warmup {
            frames.push(count);
        }
        RedrawWindow(h, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
        if pass >= warmup {
            times.push(t.elapsed().as_micros());
        }
        assert_eq!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, WS_CAPTION);
        assert_eq!(IsWindowVisible(GetDlgItem(h, 4)) != 0, view().details);
        let mut r = std::mem::zeroed();
        GetClientRect(h, &mut r);
        assert_eq!(r.bottom, view().px(view().height()));
    }
    frames.sort_unstable();
    eprintln!(
        "Median timer ticks {}, stable upper-region samples {}",
        frames[49], sampled
    );
    eprintln!("GDI/USER immediately after redraw: {:?}", resources());
    let after = settled();
    times.sort_unstable();
    eprintln!(
        "100 detail toggles incl. redraw: median {} us, p95 {} us; GDI/USER {before:?} -> {after:?}",
        times[49], times[94]
    );
    (before, after)
}
unsafe fn localized_snapshots(h: HWND, name: &str) {
    for (language, suffix) in [(0, "-en"), (1, "")] {
        edit(|v| v.l = language);
        frame(h);
        layout(h);
        check_fits(h);
        snapshot(h, &format!("{name}{suffix}"));
    }
}
unsafe fn check_fits(h: HWND) {
    let s = view();
    let dc = GetDC(h);
    for i in BUTTON_ORDER {
        let ctl = GetDlgItem(h, i);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(ctl, &mut r);
        let f = CreateFontW(
            -s.px(14),
            0,
            0,
            0,
            if i < 3 { 600 } else { 400 },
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
        let mut buf = [0; 128];
        let n = GetWindowTextW(ctl, buf.as_mut_ptr(), 128);
        let mut measured = r;
        DrawTextW(
            dc,
            buf.as_ptr(),
            n,
            &mut measured,
            DT_CALCRECT | DT_NOPREFIX | DT_SINGLELINE,
        );
        SelectObject(dc, prev);
        DeleteObject(f);
        let pad = match i {
            1 => 12,
            3 => 18,
            _ => 8,
        };
        assert!(
            measured.right + s.px(pad) <= r.right && measured.bottom < r.bottom,
            "language {} dpi {} control {}: {} vs {}",
            s.l,
            s.scale,
            i,
            measured.right,
            r.right
        );
    }
    ReleaseDC(h, dc);
}
unsafe fn guide_pages(h: HWND, context: Option<&str>) {
    use windows_sys::Win32::UI::Controls::{BST_CHECKED, IsDlgButtonChecked};
    let language = view().l;
    for l in 0..5 {
        edit(|v| v.l = l);
        let expected = guide::pages(&view());
        let d = CreateDialogParamW(
            GetModuleHandleW(null()),
            guide::RESOURCE,
            h,
            Some(guide::dialog),
            0,
        );
        assert!(!d.is_null());
        ShowWindow(d, SW_SHOWNOACTIVATE);
        let initial = 101 + expected.initial as i32;
        assert_eq!(IsDlgButtonChecked(d, initial), BST_CHECKED);
        let mut texts = std::collections::HashSet::new();
        for (id, name) in [
            (101, "first"),
            (102, "scheduled"),
            (103, "late"),
            (104, "history"),
        ] {
            if context.is_none() {
                SetFocus(GetDlgItem(d, id));
                SendMessageW(GetDlgItem(d, id), BM_CLICK, 0, 0);
            } else if id != initial {
                continue;
            }
            assert_eq!(IsDlgButtonChecked(d, id), BST_CHECKED);
            for item in [id, 110, 111, IDOK] {
                let ctl = GetDlgItem(d, item);
                let mut buf = [0; 512];
                let n = GetWindowTextW(ctl, buf.as_mut_ptr(), buf.len() as i32);
                assert!((1..511).contains(&n));
                let mut bounds: RECT = std::mem::zeroed();
                GetClientRect(ctl, &mut bounds);
                let mut measured = bounds;
                let dc = GetDC(ctl);
                let prev = SelectObject(dc, SendMessageW(ctl, WM_GETFONT, 0, 0) as _);
                let wrap = if item == 110 {
                    assert!(texts.insert(buf[..n as usize].to_vec()));
                    assert_eq!(
                        String::from_utf16_lossy(&buf[..n as usize]),
                        expected.text[(id - 101) as usize]
                    );
                    DT_WORDBREAK
                } else {
                    DT_SINGLELINE
                };
                DrawTextW(
                    dc,
                    buf.as_ptr(),
                    n,
                    &mut measured,
                    DT_CALCRECT | DT_NOPREFIX | wrap,
                );
                SelectObject(dc, prev);
                ReleaseDC(ctl, dc);
                assert!(
                    measured.right <= bounds.right && measured.bottom <= bounds.bottom,
                    "guide {l} page {id} control {item}: {}x{} vs {}x{}",
                    measured.right,
                    measured.bottom,
                    bounds.right,
                    bounds.bottom
                );
            }
            if context.is_some() || l < 2 {
                // Wait for native controls to finish their first paint or tab
                // transition before PrintWindow samples the dialog surface.
                UpdateWindow(d);
                std::thread::sleep(std::time::Duration::from_millis(220));
                let suffix = ["-en", "", "-ja", "-zh-cn", "-zh-tw"][l];
                capture(
                    d,
                    &format!("guide-{}{suffix}", context.unwrap_or(name)),
                    false,
                );
            }
        }
        DestroyWindow(d);
    }
    edit(|v| v.l = language);
}
// Opt-in preview only. Send the callback to our own window without a tray icon.
unsafe fn check_details_opening(h: HWND) {
    let initial = view();
    assert!(initial.preview && !initial.details && initial.slide.is_none());
    let bounds = |ctl| {
        let mut r: RECT = std::mem::zeroed();
        assert_ne!(GetWindowRect(ctl, &mut r), 0);
        r
    };
    let original = bounds(h);
    let work = access::work_area(h).unwrap();
    let left = work.left + ((work.right - work.left - (original.right - original.left)) / 2).max(0);
    let top = work.bottom - (original.bottom - original.top) - 3;
    let place = |x, y| {
        assert_ne!(
            SetWindowPos(
                h,
                null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
            ),
            0
        );
    };

    place(left, top);
    toggle(h);
    if view().slide.is_some() {
        stop_slide(h);
        layout_controls(h, Layout::Toggle);
    }
    let expanded = bounds(h);
    assert!(expanded.top >= work.top);
    assert_eq!((expanded.left, expanded.bottom), (left, work.bottom));
    edit(|v| v.details = false);
    layout(h);
    place(left, top);
    assert_eq!(bounds(h).bottom, work.bottom - 3);
    ShowWindow(h, SW_HIDE);
    for already_open in [false, true] {
        if already_open {
            // Same requested size, only the position needs correcting.
            place(left, expanded.top + 8);
        }
        SendMessageW(h, ICON, 1, NIN_BALLOONUSERCLICK as _);
        let r = bounds(h);
        assert!(view().details && view().slide.is_none());
        assert_eq!(
            (r.left, r.top, r.right, r.bottom),
            (expanded.left, expanded.top, expanded.right, expanded.bottom)
        );
        let remove = GetDlgItem(h, 7);
        SetFocus(remove);
        access::reveal(h);
        assert_eq!(GetFocus(), remove);
        assert!(access::usable(h, remove));
        assert!(bounds(remove).bottom <= work.bottom);
    }
    SetFocus(h);
    edit(|v| *v = initial);
    layout(h);
    place(original.left, original.top);
}

unsafe fn assert_button_focus(h: HWND, ctl: HWND, id: i32) {
    let mut rect: RECT = std::mem::zeroed();
    assert_ne!(GetWindowRect(ctl, &mut rect), 0);
    let area = access::work_area(h).unwrap();
    assert_eq!(
        GetFocus(),
        ctl,
        "button {id} at {:?}, work area {:?}, focus {}, scroll {}/{}",
        (rect.left, rect.top, rect.right, rect.bottom),
        (area.left, area.top, area.right, area.bottom),
        GetDlgCtrlID(GetFocus()),
        view().scroll,
        view().overflow()
    );
    assert!(access::usable(h, ctl), "button {id} must be fully visible");
}

unsafe fn check_tab_cycle(h: HWND) {
    let count = BUTTON_ORDER.len();
    SetFocus(GetDlgItem(h, BUTTON_ORDER[0]));
    for backwards in [false, true] {
        for i in 1..=count {
            let id = BUTTON_ORDER[if backwards { count - i } else { i % count }];
            let ctl = GetNextDlgTabItem(h, GetFocus(), backwards as _);
            assert_eq!(ctl, GetDlgItem(h, id));
            SetFocus(ctl);
            access::reveal(h);
            assert_button_focus(h, ctl, id);
            if id >= 4 {
                let mut r: RECT = std::mem::zeroed();
                assert_ne!(GetWindowRect(ctl, &mut r), 0);
                MapWindowPoints(null_mut(), h, (&mut r as *mut RECT).cast(), 2);
                let s = view();
                assert!(r.top >= s.px(s.scroll_top()) && r.bottom <= s.px(s.target()));
            }
        }
    }
}

// Exercise actual child HWNDs with a smaller work area, without changing
// the user's display or relying on a particular monitor resolution.
unsafe fn check_short_desktop(h: HWND) {
    let monitor = access::work_area(h).unwrap();
    for scale in [120, 144, 168, 192] {
        let mut border: RECT = std::mem::zeroed();
        assert_ne!(AdjustWindowRectExForDpi(&mut border, STYLE, 0, 0, scale), 0);
        for room in [470, 549, 550, 553] {
            let mut area = monitor;
            area.bottom = area.top + room + border.bottom - border.top;
            access::PREVIEW_WORK_AREA.set(Some(area));
            edit(|s| {
                s.scale = scale as _;
                s.details = true;
                s.scroll = 0;
            });
            layout_controls(h, Layout::Fit);
            check_tab_cycle(h);
            let remove = GetDlgItem(h, 7);
            SetFocus(remove);
            access::reveal(h);
            let mut r: RECT = std::mem::zeroed();
            assert_ne!(GetWindowRect(remove, &mut r), 0);
            assert!(r.top >= area.top && r.bottom <= area.bottom);
            assert!(access::usable(h, remove));
            if scale == 192 && room == 470 {
                assert!(view().whole_page() && view().scroll > 0);
                focus_cue(h, true);
                snapshot(h, "short-desktop-focus");
                focus_cue(h, false);
            }
        }
    }
    access::PREVIEW_WORK_AREA.set(None);
    eprintln!("Tab and Shift+Tab across 16 short work areas passed");
}

unsafe fn check_keyboard(h: HWND) {
    let initial = view();
    edit(|s| s.details = true);
    // A passive layout intentionally preserves placement. Exercise the
    // actual DPI-change handler with a suggested origin near the bottom,
    // independent of where Windows cascaded the original compact window.
    let change_dpi = |dpi: i32| {
        let work = access::work_area(h).unwrap();
        let mut suggested = work;
        suggested.top = work.bottom - 100;
        let pair = dpi as usize | ((dpi as usize) << 16);
        SendMessageW(h, WM_DPICHANGED, pair, (&suggested as *const RECT) as isize);
        assert_eq!(view().scale, dpi);
        let mut window: RECT = std::mem::zeroed();
        assert_ne!(GetWindowRect(h, &mut window), 0);
        assert!(window.top >= work.top && window.bottom <= work.bottom);
    };
    change_dpi(192);
    for id in [1, 2, 4] {
        let ctl = GetDlgItem(h, id);
        SetFocus(ctl);
        access::reveal(h);
        assert_button_focus(h, ctl, id);
        edit(|s| s.busy = true);
        layout(h);
        assert_eq!(GetFocus(), h);
        edit(|s| s.busy = false);
        layout(h);
        assert_eq!(GetFocus(), ctl);
    }
    // Verify real tab order and button visibility, including when the
    // monitor is too short for expanded Details at this scale.
    check_tab_cycle(h);
    assert_eq!(
        IsWindowVisible(GetDlgItem(h, SCROLL)) != 0,
        view().overflow() > 0
    );
    eprintln!(
        "200% details: height {}, scroll range {}",
        view().target(),
        view().overflow()
    );
    // Force a short logical viewport even on a large monitor. Scrolling
    // away from Uninstall must leave the next key on a visible control.
    let scale = (access::room(h, 96) * 96 / 340).max(192);
    change_dpi(scale);
    check_tab_cycle(h);
    // Page Down cuts through the upper row. Do not scroll back to that row.
    access::scroll_to(h, 0);
    let tools = GetDlgItem(h, 4);
    SetFocus(tools);
    access::reveal(h);
    assert!(access::usable(h, tools));
    assert!(access::page(h, true));
    assert!(!access::usable(h, tools));
    assert_eq!(GetFocus(), GetDlgItem(h, 3));
    let remove = GetDlgItem(h, 7);
    for wheel in [false, true] {
        SetFocus(remove);
        access::reveal(h);
        assert!(access::usable(h, remove));
        for _ in 0..16 {
            if view().scroll == 0 {
                break;
            }
            if wheel {
                access::on_wheel(h, 120 << 16);
            } else {
                assert!(access::page(h, false));
            }
            assert!(access::usable(h, GetFocus()));
        }
        assert_eq!(view().scroll, 0);
        assert!(!access::usable(h, remove));
        assert_eq!(GetFocus(), GetDlgItem(h, 3));
        while view().scroll < view().overflow() {
            let before = view().scroll;
            assert!(access::page(h, true));
            assert!(view().scroll > before && access::usable(h, GetFocus()));
        }
        assert!(access::usable(h, remove));
    }
    check_short_desktop(h);
    SetFocus(h);
    edit(|s| *s = initial);
    layout(h);
}
pub(super) unsafe fn exercise(h: HWND) {
    assert!(view().preview);
    let style = GetWindowLongW(h, GWL_STYLE) as u32;
    assert_eq!(style & STYLE, STYLE);
    assert_eq!(style & (WS_POPUP | WS_MAXIMIZEBOX | WS_THICKFRAME), 0);
    assert!(!GetSystemMenu(h, 0).is_null());
    assert!(!GetDlgItem(h, 8).is_null());
    assert!(!GetDlgItem(h, SCROLL).is_null());
    for id in [ICON_SMALL, ICON_BIG] {
        let icon = SendMessageW(h, WM_GETICON, id as _, 0);
        assert_ne!(icon, 0);
        assert_ne!(icon, LoadIconW(null_mut(), IDI_APPLICATION) as isize);
    }
    for dpi in [96, 120, 144, 168, 192] {
        for small in [true, false] {
            let mut info = std::mem::zeroed();
            assert_ne!(GetIconInfo(clock_icon(dpi, small), &mut info), 0);
            let mut bitmap: BITMAP = std::mem::zeroed();
            assert_ne!(
                GetObjectW(
                    info.hbmColor,
                    size_of::<BITMAP>() as _,
                    (&mut bitmap as *mut BITMAP).cast()
                ),
                0
            );
            DeleteObject(info.hbmColor);
            DeleteObject(info.hbmMask);
            let expected = GetSystemMetricsForDpi(if small { SM_CXSMICON } else { SM_CXICON }, dpi);
            assert_eq!(
                (bitmap.bmWidth, bitmap.bmHeight),
                (expected, expected),
                "{dpi}"
            );
        }
    }
    let mut pt = POINT { x: 70, y: -12 };
    ClientToScreen(h, &mut pt);
    let hit = SendMessageW(h, WM_NCHITTEST, 0, ((pt.y << 16) | (pt.x & 65535)) as isize);
    assert_eq!(hit, HTCAPTION as isize);
    guide_pages(h, None);
    measure(h);
    check_details_opening(h);
    check_keyboard(h);
    toggle(h);
    if view().slide.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(55));
        slide_tick(h);
    }
    let mid = view().height();
    toggle(h);
    if view().slide.is_some() {
        assert_eq!(view().height(), mid);
    }
    ShowWindow(h, SW_MINIMIZE);
    show(h);
    assert!(!view().details && view().slide.is_none());
    let mut client = std::mem::zeroed();
    GetClientRect(h, &mut client);
    assert_eq!(client.bottom, view().px(COMPACT));
    focus_cue(h, true);
    assert_eq!(
        SendMessageW(h, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS,
        0
    );
    focus_cue(h, false);
    assert_ne!(
        SendMessageW(h, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS,
        0
    );
    SendMessageW(h, WM_SYSCOMMAND, SC_MINIMIZE as _, 0);
    assert_ne!(IsIconic(h), 0);
    show(h);
    assert_eq!(IsIconic(h), 0);
    edit(|v| {
        v.details = false;
        v.l = 0;
        v.scale = 96;
    });
    frame(h);
    layout(h);
    snapshot(h, "english");
    edit(|v| v.data = json!({"enabled": false}));
    layout(h);
    snapshot(h, "english-paused");
    edit(|v| v.data = sample());
    for scale in [96, 120, 144, 168, 192] {
        for lang in 0..5 {
            edit(|v| {
                v.l = lang;
                v.details = true;
                v.scale = scale
            });
            frame(h);
            layout(h);
            check_fits(h);
            if scale == 96 && lang == 0 {
                snapshot(h, "english-details");
            }
            if scale == 96 && lang == 1 {
                snapshot(h, "korean-details");
            }
            if scale == 120 && lang == 2 {
                snapshot(h, "japanese-details");
            }
        }
    }
    edit(|v| {
        v.l = 1;
        v.details = false;
        v.scale = 96
    });
    frame(h);
    layout(h);
    snapshot(h, "korean");
    let mut buf = [0; 200];
    let n = GetWindowTextW(GetDlgItem(h, STATUS), buf.as_mut_ptr(), 200);
    let summary = String::from_utf16_lossy(&buf[..n as usize]);
    assert!(
        summary.contains(&view().due().0) && summary.contains("만료"),
        "{summary}"
    );
    action(h, 2);
    assert!(!view().on());
    action(h, 2);
    assert!(view().on());
    let original = view().data;
    edit(|v| v.complete_command("pause", Some("BUSY"), original.clone()));
    localized_snapshots(h, "pause-failed");
    assert_eq!(view().effective(), "pauseFailed");
    let saved = json!({"enabled":false,"blocked":"ACCOUNT","lastResult":null});
    for (op, code, name) in [
        ("enable", "ACCOUNT", "first-account"),
        ("check", "ACCOUNT_VERIFIED", "account-checked"),
    ] {
        edit(|v| {
            v.details = true;
            v.complete_command(op, Some(code), saved.clone());
        });
        localized_snapshots(h, name);
        guide_pages(h, Some(name));
    }
    edit(|v| {
        v.details = false;
        v.msg = "";
        v.failure = None;
    });
    for (name, data) in [
        ("empty", json!({"enabled":true,"syncState":"ready"})),
        (
            "sync-missing",
            json!({"enabled":true,"syncState":"missing","lastSync":utc(now()-300)}),
        ),
        (
            "sync-disabled",
            json!({"enabled":true,"syncState":"disabled"}),
        ),
        (
            "sync-unknown",
            json!({"enabled":true,"syncState":"unknown","syncError":"TASK"}),
        ),
        (
            "paused-uncertain",
            json!({"enabled":false,"lastResult":"INDETERMINATE",
            "lastFailureCode":"CANCELLED","lastResultProvisional":false}),
        ),
        (
            "removed",
            json!({"enabled":true,"lastResult":"DISARMED","lastFailureCode":controller::REMOVED}),
        ),
        (
            "reappeared",
            json!({"enabled":true,"blocked":"QUARANTINE","lastResult":"DISARMED","lastFailureCode":controller::REMOVED}),
        ),
        (
            "delayed",
            json!({"enabled":true,"lastSync":utc(now()-7200)}),
        ),
        (
            "waiting-previous",
            json!({"enabled":true,"reservationReason":controller::WAITING_FOR_PREVIOUS,
            "reservationReasonExpiresAtUtc":"2030-01-01T01:00:00Z"}),
        ),
        (
            "consume-missing",
            json!({"enabled":true, "schedule":original["schedule"],
            "consumeState":"missing","blocked":"CONSUME_MISSING"}),
        ),
        (
            "consume-disabled",
            json!({"enabled":true, "schedule":original["schedule"],
            "consumeState":"disabled","blocked":"CONSUME_DISABLED"}),
        ),
        (
            "delayed-failure",
            json!({"enabled":true,"lastSync":utc(now()-7200),"lastResult":"FAILED",
            "lastResultExpiresAtUtc":"2030-03-21T08:00:00Z","lastFailureCode":"CLI_CHANGED"}),
        ),
        (
            "short-lead",
            json!({"enabled":true, "reservationReason":controller::TOO_LATE,
            "reservationReasonExpiresAtUtc":"2030-01-01T01:00:00Z"}),
        ),
        (
            "uncertain",
            json!({"enabled":true, "lastResult":"INDETERMINATE",
            "lastResultExpiresAtUtc":"2030-01-01T01:00:00Z","lastFailureCode":"LOST"}),
        ),
        (
            "on-hold",
            json!({"enabled":true,"blocked":"ACCOUNT","schedule":original["schedule"]}),
        ),
        (
            "earlier-hold",
            json!({"enabled":true,"blocked":controller::EARLIER_TOO_LATE,
                "schedule":original["schedule"],"consumeState":"ready","syncState":"ready"}),
        ),
        (
            "last-failure",
            json!({"enabled":true,"lastResult":"FAILED","lastResultExpiresAtUtc":"2030-03-21T08:00:00Z","lastFailureCode":"CLI_CHANGED"}),
        ),
        (
            "pause-pending",
            json!({"enabled":false,"pausePending":true}),
        ),
    ] {
        // Preview normally suppresses age warnings. Render this sample
        // synchronously without pumping the message loop or refreshing.
        edit(|v| {
            v.data = data;
            v.preview = !name.starts_with("delayed");
        });
        if name.starts_with("delayed") {
            assert_eq!(view().effective(), "delayed");
        }
        if name == "earlier-hold" {
            let held = view();
            assert_eq!(held.effective(), controller::EARLIER_TOO_LATE);
            assert!(held.scheduled() && held.emphasized(1) && !held.emphasized(2));
        }
        layout(h);
        let n = GetWindowTextW(GetDlgItem(h, STATUS), buf.as_mut_ptr(), 200);
        assert!(String::from_utf16_lossy(&buf[..n as usize]).starts_with(&view().tooltip()));
        localized_snapshots(h, name);
        edit(|v| v.preview = true);
        if matches!(
            name,
            "empty" | "waiting-previous" | "on-hold" | "paused-uncertain"
        ) || name.starts_with("sync-")
        {
            guide_pages(h, Some(name));
        }
    }
    edit(|v| {
        v.data = original.clone();
        v.data["windowClosed"] = json!(true);
        v.details = true;
    });
    layout(h);
    localized_snapshots(h, "window-closed");
    edit(|v| {
        v.data = json!({"enabled":false});
        v.msg = "ok";
        v.details = false;
    });
    layout(h);
    snapshot(h, "pause-checked");
    edit(|v| v.msg = "");
    edit(|v| v.data = json!({"enabled":true}));
    layout(h);
    snapshot(h, "waiting");
    edit(|v| {
        v.data["blocked"] = json!("ACCOUNT");
        v.details = true;
    });
    layout(h);
    snapshot(h, "error");
    for (name, data) in [
        (
            "time-kept",
            json!({"enabled":true,"blocked":"TIME","time":"unknown","lastSync":"2029-12-31T09:30:00Z","schedule":{"processAtUtc":"2030-01-01T00:55:00Z","expiresAtUtc":"2030-01-01T01:00:00Z"}}),
        ),
        (
            "time-none",
            json!({"enabled":true,"blocked":"TIME","time":"unknown","lastSync":"2029-12-31T09:30:00Z"}),
        ),
        ("no-cli", json!({"enabled":true,"blocked":"NO_CLI"})),
        ("signature", json!({"enabled":true,"blocked":"SIGNATURE"})),
        ("long-path", json!({"enabled":true,"blocked":"LONG_PATH"})),
        ("schema", json!({"enabled":true,"blocked":"SCHEMA"})),
        (
            "cli-kept",
            json!({"enabled":true,"blocked":"CLI_PATH","schedule":sample()["schedule"]}),
        ),
    ] {
        for scale in [120, 144, 192] {
            edit(|v| {
                v.data = data.clone();
                v.details = true;
                v.scale = scale;
            });
            frame(h);
            layout(h);
            check_fits(h);
            let mut client = std::mem::zeroed();
            GetClientRect(h, &mut client);
            // We can scale content in this test, but Windows still paints the
            // non-client frame at the actual monitor DPI of the HWND.
            let border = |dpi| {
                let mut frame: RECT = std::mem::zeroed();
                assert_ne!(AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, dpi), 0);
                frame.right - frame.left
            };
            let extra = border(scale as u32) - border(GetDpiForWindow(h));
            assert_eq!(client.right - extra, view().px(W), "{name} {scale}");
            assert!(client.right >= view().px(434), "{name} {scale} clipped");
        }
        edit(|v| v.scale = 96);
        localized_snapshots(h, name);
    }
    edit(|v| {
        v.details = false;
        v.data = json!({"enabled":false});
    });
    layout(h);
    snapshot(h, "paused");
    edit(|v| {
        v.busy = true;
        v.starting = true;
        v.progress = Some(Instant::now());
        v.stage = "verifying";
    });
    animate_progress(h, true);
    layout(h);
    snapshot(h, "starting");
    for (stage, key) in [
        (controller::Stage::Verifying, "verifying"),
        (controller::Stage::Registering, "registering"),
        (controller::Stage::Confirming, "confirming"),
    ] {
        SendMessageW(h, STAGE, stage as usize, 0);
        assert_eq!(view().effective(), key);
    }
    edit(|v| {
        v.data = original;
        v.starting = false;
        v.stage = "checking";
    });
    layout(h);
    snapshot(h, "refreshing");
    ShowWindow(h, SW_MINIMIZE);
    assert!(!view().moving);
    show(h);
    assert_eq!(view().moving, animations_enabled());
    animate_progress(h, false);
    assert!(!view().moving);
    edit(|v| {
        v.progress = None;
        v.busy = false;
    });
    SendMessageW(h, STAGE, controller::Stage::Confirming as usize, 0);
    assert_eq!(view().effective(), "ready");
    edit(|v| {
        v.setup = true;
        v.data = json!({"ready":true});
    });
    frame(h);
    layout(h);
    snapshot(h, "setup");
    for l in 0..5 {
        edit(|v| {
            v.l = l;
            v.msg = "PAUSE_FIRST";
        });
        layout(h);
        check_fits(h);
        let mut buf = [0; 512];
        let n = GetWindowTextW(GetDlgItem(h, STATUS), buf.as_mut_ptr(), buf.len() as _);
        let text = String::from_utf16_lossy(&buf[..n as usize]);
        assert!(text.contains(next_step(l, "PAUSE_FIRST").unwrap()));
        assert!(text.contains(tr(l, "PAUSE_FIRST")));
    }
    edit(|v| v.msg = "");
    for (repair, hint) in [("missing", "repairMissing"), ("disabled", "repairDisabled")] {
        edit(|v| v.data = json!({"ready":true, "migration":true, "repair":repair}));
        localized_snapshots(h, &format!("setup-{repair}"));
        assert_eq!(view().setup_hint(), view().t(hint));
        assert_eq!(view().primary(), view().t("update"));
    }
    edit(|v| v.data = json!({"ready":true, "migration":true, "repairRunner":true}));
    localized_snapshots(h, "setup-runner");
    assert_eq!(view().setup_hint(), view().t("repairRunner"));
    edit(|v| {
        v.data = json!({"ready":true,"migration":false,"repairRunner":true,
        "runnerOnly":true,"repair":null,"schedule":null,"syncState":"missing"})
    });
    localized_snapshots(h, "setup-runner-only");
    guide_pages(h, Some("setup-runner-only"));
    edit(|v| {
        v.msg = "MIGRATION";
        v.data = json!({"interrupted":true});
    });
    layout(h);
    assert_eq!(view().setup_action(), "checkRecovery");
    localized_snapshots(h, "recovery-check");
    edit(|v| {
        v.msg = "";
        v.data = json!({"recovery":true, "token":"preview", "schedule":sample()["schedule"]});
    });
    layout(h);
    assert_eq!(view().setup_action(), "recover");
    localized_snapshots(h, "recovery-ready");
    edit(|v| v.data["settingsOnly"] = json!(true));
    layout(h);
    assert_eq!(view().setup_action(), "recoverPaused");
    localized_snapshots(h, "recovery-paused");
    edit(|v| {
        v.data = sample();
        v.setup = false;
    });
    frame(h);
    // Exercise X and tray restore on our own HWND. Busy suppresses disk
    // refresh so this still never opens an installed policy or account.
    edit(|v| {
        v.busy = true;
        v.preview = false;
    });
    layout(h);
    assert_eq!(IsWindowEnabled(GetDlgItem(h, 1)), 0);
    assert_eq!(IsWindowEnabled(GetDlgItem(h, 2)), 0);
    let has_tray = !FindWindowW(wide("Shell_TrayWnd").as_ptr(), null()).is_null();
    SendMessageW(h, WM_SYSCOMMAND, SC_CLOSE as _, 0);
    if has_tray {
        assert_eq!(IsWindowVisible(h), 0);
        assert!(view().icon);
        SendMessageW(h, ICON, 1, WM_LBUTTONDBLCLK as isize);
        assert_ne!(IsWindowVisible(h), 0);
        assert!(tray(h, true, None));
    } else {
        // A private desktop has no Explorer. A busy window must stay reachable.
        eprintln!("No system tray on this desktop, checking close fallback");
        assert_ne!(IsWindowVisible(h), 0);
    }
    assert!(!view().icon);
    edit(|v| {
        v.preview = true;
        v.busy = false;
    });
}
#[test]
#[ignore = "requires an interactive Windows desktop; writes preview PNGs under target"]
fn windows_preview() {
    run(true).unwrap()
}
#[test]
fn segment_bounds() {
    assert_eq!(segment(0), 0);
    assert_eq!(segment(1000), 312);
    for t in 0..2000 {
        assert!((0..=312).contains(&segment(t)));
        assert_eq!(segment(t), segment(2000 - t));
    }
}
#[test]
fn elapsed_window_never_looks_like_a_future_use() {
    for l in 0..5 {
        let mut s = View {
            l,
            data: sample(),
            ..View::default()
        };
        let ready = s.clone();
        s.data["windowClosed"] = json!(true);
        assert!(!s.scheduled());
        assert_eq!(s.message().0, tr(l, "elapsed"));
        assert!(s.tooltip().contains(tr(l, "MISSED")));
        assert!(!s.result_line().contains(tr(l, "SUCCEEDED")));
        assert!(s.result_line().contains(tr(l, "pending")));
        assert_eq!(s.notice(&ready), None);
        s.data["blocked"] = json!("TIME");
        assert_eq!(s.message().0, tr(l, "clockCheck"));
        assert_eq!(s.status_line(), tr(l, "clockCheck"));
        assert!(!s.tooltip().contains(tr(l, "TIME_KEPT")));
        s.data = json!({"enabled":true,"lastResult":"MISSED","lastResultExpiresAtUtc":"2030-01-01T01:00:00Z"});
        assert_eq!(s.message().0, tr(l, "elapsed"));
        assert!(s.result_line().contains(tr(l, "pending")));
        assert_eq!(s.notice(&ready), None);
        for (result, code, key) in [
            ("DISARMED", controller::REMOVED, "removed"),
            ("DISARMED", "PAUSED", "off"),
            ("NO_ACTION", "CUTOFF", "cutoff"),
            ("NO_ACTION", "NOTHING_TO_RESET", "NO_ACTION"),
            ("NO_ACTION", "ACCOUNT", "notUsed"),
            ("FAILED", "CLI_CHANGED", "FAILED"),
        ] {
            s.data["lastResult"] = json!(result);
            s.data["lastFailureCode"] = json!(code);
            assert!(s.result_line().contains(tr(l, key)));
            assert_eq!(
                s.detail_code(),
                matches!(key, "FAILED" | "notUsed").then_some(code)
            );
        }
    }
}

#[test]
fn tray_pause_follows_the_reread_policy() {
    for l in 0..5 {
        let mut s = View {
            l,
            data: sample(),
            ..View::default()
        };
        s.complete_command("pause", Some("BUSY"), sample());
        assert_eq!(s.effective(), "pauseFailed");
        assert!(s.tooltip().contains(tr(l, "pauseFailed")));
        assert_eq!(s.detail_code(), Some("BUSY"));
        s.complete_command("pause", Some("TASK"), json!({"enabled":false}));
        assert_eq!(s.effective(), "pausePartial");
        assert!(s.tooltip().contains(tr(l, "pausePartial")));
        s.complete_command("pause", None, json!({"enabled":false}));
        assert!(s.tooltip().contains(tr(l, "off")));
        s.msg = "ok";
        assert_eq!(
            s.tooltip(),
            format!("Codex · {} · {}", tr(l, "off"), tr(l, "ok"))
        );
        s.complete_command("pause", None, json!({"blocked":"READ"}));
        assert_eq!(s.effective(), "pauseUnknown");
        assert!(s.tooltip().contains(tr(l, "pauseUnknown")));
    }
}

#[test]
fn taskbar_recreation_reuses_a_surviving_icon_without_replaying_notice() {
    for (add, modify, expected) in [
        (true, false, vec![NIM_ADD]),
        (false, true, vec![NIM_ADD, NIM_MODIFY]),
        (false, false, vec![NIM_ADD, NIM_MODIFY]),
    ] {
        let mut requests = Vec::new();
        let mut icon: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        icon.uID = 1;
        let ok = send_icon(&mut icon, false, false, None, |mode, n| {
            requests.push(mode);
            assert_eq!(n.uID, 1);
            assert_eq!(n.uFlags & NIF_INFO, 0);
            if mode == NIM_ADD { add } else { modify }
        });
        assert_eq!(ok, add || modify);
        assert_eq!(requests, expected);
    }
    let mut icon = unsafe { std::mem::zeroed() };
    let mut requests = Vec::new();
    assert!(send_icon(
        &mut icon,
        false,
        false,
        Some("test"),
        |mode, n| {
            requests.push((mode, n.uFlags & NIF_INFO != 0));
            mode == NIM_MODIFY
        }
    ));
    assert_eq!(
        requests,
        [(NIM_ADD, false), (NIM_MODIFY, false), (NIM_MODIFY, true)]
    );
}

#[test]
fn hidden_window_beyond_virtual_desktop_can_be_recovered_without_showing_it() {
    unsafe {
        // This private, hidden system control never runs the manager procedure.
        let edge = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            wide("STATIC").as_ptr(),
            null(),
            STYLE,
            edge + 500,
            80,
            470,
            300,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!h.is_null());
        let mut bounds = std::mem::zeroed();
        assert_ne!(GetWindowRect(h, &mut bounds), 0);
        assert!(bounds.left >= edge);
        let work = access::work_area(h).unwrap();
        access::ensure_reachable(h);
        assert_ne!(GetWindowRect(h, &mut bounds), 0);
        assert!(bounds.left >= work.left && bounds.left < work.right);
        assert!(bounds.top >= work.top && bounds.top < work.bottom);
        assert_eq!(IsWindowVisible(h), 0);
        assert_ne!(GetForegroundWindow(), h);
        DestroyWindow(h);
    }
}

#[test]
fn hidden_command_failure_is_silent_and_not_replayed_by_the_watcher() {
    for (op, code, data, retry) in [
        ("pause", "BUSY", sample(), TRAY_PAUSE),
        (
            "check",
            "ACCOUNT",
            json!({"enabled":true,"blocked":"ACCOUNT"}),
            TRAY_CHECK,
        ),
        (
            "enable",
            "ACCOUNT",
            json!({"enabled":false,"blocked":"ACCOUNT"}),
            TRAY_CHECK,
        ),
        (
            "enable",
            "CLI_CHANGED",
            json!({"enabled":false,"blocked":"CLI_CHANGED"}),
            TRAY_ENABLE,
        ),
        (
            "finishPause",
            "TASK",
            json!({"enabled":false,"pausePending":true}),
            TRAY_CLEANUP,
        ),
    ] {
        let mut s = View {
            l: 1,
            ..View::default()
        };
        s.complete_command(op, Some(code), data.clone());
        assert_eq!(s.detail_code(), Some(code));
        assert_eq!(s.command_notice(false), None);
        let notice = s.command_notice(true).unwrap();
        if op == "pause" {
            assert_eq!(
                notice,
                "일시정지하지 못했습니다. 자동 사용이 켜져 있습니다."
            );
        }
        let header = s.tray_status().unwrap();
        assert_eq!(s.retry_id(), Some(retry));
        assert_eq!(
            s.tray_command(retry),
            Some(if retry == TRAY_CHECK { "check" } else { op })
        );
        assert!(s.tray_label(retry, "test").starts_with("다시 시도"));
        let mut requests = 0;
        let mut send = |mode, n: &NOTIFYICONDATAW| {
            assert_eq!(mode, NIM_MODIFY);
            if n.uFlags & NIF_INFO != 0 {
                assert_ne!(n.dwInfoFlags & NIIF_NOSOUND, 0);
                requests += 1;
            }
            true
        };
        let mut icon = unsafe { std::mem::zeroed() };
        assert!(send_icon(&mut icon, true, false, Some(&notice), &mut send));
        for extra in [Value::Null, json!(true)] {
            let old = s.clone();
            let mut update = data.clone();
            update["windowClosed"] = extra;
            s.observe(update);
            let mut icon = unsafe { std::mem::zeroed() };
            assert!(send_icon(&mut icon, true, false, s.notice(&old), &mut send));
            assert_eq!(s.tray_status().as_ref(), Some(&header));
            assert_eq!(s.retry_id(), Some(retry));
        }
        assert_eq!(requests, 1);
        s.complete_command(op, None, json!({"enabled":op == "enable" || op == "check"}));
        assert!(s.command_notice(true).is_none());
        assert!(s.tray_status().is_none());
        assert!(s.retry_id().is_none());
    }
}

#[test]
fn delayed_block_is_the_same_failure_but_an_unrelated_block_still_alerts() {
    let mut s = View::default();
    s.complete_command("check", Some("ACCOUNT"), sample());
    assert!(s.command_notice(true).is_some());
    let old = s.clone();
    s.observe(json!({"enabled":true,"blocked":"ACCOUNT"}));
    assert_eq!(s.notice(&old), None);
    assert_eq!(s.retry_id(), Some(TRAY_CHECK));
    let old = s.clone();
    s.observe(json!({"enabled":true,"blocked":"CLI_CHANGED"}));
    assert_eq!(s.notice(&old), Some("CLI_CHANGED"));
    assert_eq!(s.retry_id(), None);
    assert_eq!(s.effective(), "CLI_CHANGED");
}

#[test]
fn stale_tray_retries_cannot_reverse_a_new_policy() {
    let mut s = View::default();
    s.complete_command("pause", Some("BUSY"), sample());
    let pause = s.retry_id().unwrap();
    s.observe(json!({"enabled":false}));
    assert_eq!(s.tray_command(pause), None);
    s.complete_command("enable", Some("CLI_CHANGED"), json!({"enabled":false}));
    let start = s.retry_id().unwrap();
    s.observe(sample());
    assert_eq!(s.tray_command(start), None);
    s.complete_command("check", Some("BUSY"), sample());
    let check = s.retry_id().unwrap();
    s.observe(json!({"enabled":false,"pausePending":true}));
    assert_eq!(s.tray_command(check), None);
    assert_eq!(s.tray_command(TRAY_CLEANUP), Some("finishPause"));
    s.observe(sample());
    assert_eq!(s.tray_command(TRAY_CLEANUP), None);
    s.busy = true;
    assert_eq!(s.tray_command(TRAY_PAUSE), None);
}

#[test]
fn cleanup_is_distinct_from_failure_to_turn_off() {
    let mut s = View {
        l: 1,
        ..View::default()
    };
    let pending = json!({"enabled":false,"pausePending":true});
    s.complete_command("pause", None, pending.clone());
    assert!(s.command_notice(true).is_none());
    assert_eq!(s.tray_status().unwrap(), "자동 사용 꺼짐 · 예약 정리 대기");
    s.complete_command("pause", Some("MISSING_TASK"), pending);
    assert_eq!(
        s.command_notice(true).unwrap(),
        "자동 사용 꺼짐 · 예약 정리 대기"
    );
    assert_eq!(s.detail_code(), Some("MISSING_TASK"));
    assert_eq!(s.retry_id(), Some(TRAY_CLEANUP));
    s.observe(json!({"enabled":false,"pausePending":false}));
    assert_eq!(s.effective(), "off");
    assert!(s.tray_status().is_none());
    s.complete_command("pause", Some("READ"), json!({"blocked":"READ"}));
    assert_eq!(s.effective(), "pauseUnknown");
    assert_eq!(s.retry_id(), Some(TRAY_CHECK));
    s.observe(sample());
    assert_eq!(s.retry_id(), Some(TRAY_PAUSE));
    s.observe(json!({"enabled":false}));
    assert!(s.retry_id().is_none());
}

#[test]
fn manual_success_and_transient_errors_stay_quiet() {
    let mut s = View::default();
    for op in ["pause", "check", "enable", "finishPause", "doctor"] {
        s.complete_command(
            op,
            None,
            json!({"enabled":matches!(op, "check" | "enable")}),
        );
        assert!(s.command_notice(true).is_none());
        for code in ["TIME", "RPC", "LOST", "COMMAND"] {
            s.complete_command(op, Some(code), json!({"enabled":true,"blocked":code}));
            assert!(s.command_notice(true).is_none());
            assert!(s.tray_status().is_some());
        }
    }
    s.complete_command("check", Some("ACCOUNT"), sample());
    s.preview = true;
    assert!(s.command_notice(true).is_none());
    s.preview = false;
    s.setup = true;
    assert!(s.command_notice(true).is_none());
}

#[test]
fn file_only_restore_keeps_the_install_route_and_explains_unchanged_tasks() {
    for l in 0..5 {
        for (state, note) in [
            ("ready", "runnerNoSync"),
            ("disabled", "runnerSyncDisabled"),
            ("missing", "runnerSyncMissing"),
        ] {
            let mut s = View {
                l,
                setup: true,
                data: json!({"ready":true,"migration":false,"repairRunner":true,
                    "runnerOnly":true,"repair":null,"schedule":null,"syncState":state}),
                ..View::default()
            };
            assert_eq!(s.setup_action(), "install");
            assert_eq!(s.primary(), tr(l, "restoreRunner"));
            assert_ne!(s.primary(), tr(l, "install"));
            assert_eq!(s.effective(), "repairRunnerTitle");
            assert_eq!(s.setup_hint(), tr(l, "runnerOnly"));
            assert_eq!(s.runner_note(), Some(tr(l, note)));
            let guide = guide::pages(&s);
            assert!(guide.text[guide.initial].contains(tr(l, note)));
            assert_eq!(
                s.spoken().lines().collect::<Vec<_>>(),
                [tr(l, "repairRunnerTitle"), tr(l, "runnerOnly"), tr(l, note)]
            );
            assert!(!s.spoken().contains(tr(l, "attention")));
            assert_eq!(s.tray_command(TRAY_ENABLE), None);
            s.busy = true;
            assert!(s.runner_note().is_none());
            s.busy = false;
            s.msg = "RUNNER_MISMATCH";
            assert!(s.runner_note().is_none());
            assert_eq!(s.setup_hint(), tr(l, "RUNNER_MISMATCH.next"));
        }
    }
}

#[test]
fn setup_describes_runner_repair_and_preserves_sync_task_guidance() {
    for l in 0..5 {
        let mut s = View {
            l,
            setup: true,
            data: json!({"ready":true,"migration":true,"repairRunner":true}),
            ..View::default()
        };
        for (repair, hint) in [
            (Value::Null, "repairRunner"),
            (json!("missing"), "repairMissing"),
            (json!("disabled"), "repairDisabled"),
        ] {
            s.data["repair"] = repair;
            assert!(!s.warning());
            assert_eq!(s.setup_action(), "install");
            assert_eq!(s.primary(), tr(l, "update"));
            assert_eq!(s.setup_hint(), tr(l, hint));
            assert_eq!(
                s.spoken(),
                format!("{}\n{}", tr(l, "repairRunnerTitle"), tr(l, hint))
            );
            assert_ne!(tr(l, hint), tr(l, "attention"));
        }
        s.data = json!({"ready":true,"migration":true});
        assert_eq!(s.effective(), "ok");
        assert_eq!(s.setup_hint(), tr(l, "keep"));

        s.data = Value::Null;
        s.msg = "RUNNER_MISMATCH";
        assert!(s.warning());
        assert_eq!(s.setup_action(), "preflight");
        assert_ne!(tr(l, s.effective()), tr(l, "BINARY"));
        assert_eq!(s.setup_hint(), tr(l, "RUNNER_MISMATCH.next"));
        assert!(s.spoken().contains(s.setup_hint()));
    }
}

#[test]
fn missing_scheduler_folder_and_missing_task_have_the_same_next_step() {
    for l in 0..5 {
        for code in ["MISSING_TASK", "NOT_INSTALLED"] {
            assert_eq!(tr(l, code), tr(l, "MISSING_TASK"));
            assert_eq!(next_step(l, code), Some(tr(l, "checkSetup")));
            let mut s = View {
                l,
                setup: true,
                msg: code,
                ..View::default()
            };
            assert!(s.warning());
            assert_eq!(s.setup_hint(), tr(l, "checkTaskFolder"));
            assert_ne!(s.setup_hint(), tr(l, "checkSetup"));
            assert_eq!(s.setup_action(), "preflight");
            s.setup = false;
            s.complete_command(
                "finishPause",
                Some(code),
                json!({"enabled":false,"pausePending":true}),
            );
            assert_eq!(s.detail_code(), Some(code));
            assert_eq!(s.message().1, tr(l, "checkSetup"));
            assert_eq!(s.retry_id(), Some(TRAY_CLEANUP));
        }
    }
}

#[test]
fn settings_only_recovery_requires_a_preview() {
    for l in 0..5 {
        let mut s = View {
            l,
            setup: true,
            data: json!({"interrupted":true,"recovery":true,"settingsOnly":true}),
            ..View::default()
        };
        assert_eq!(s.setup_action(), "checkRecovery");
        s.data["token"] = json!("sample");
        assert_eq!(s.setup_action(), "recoverPaused");
        assert_eq!(s.setup_hint(), tr(l, "recoverExpiredHint"));
        assert_eq!(s.primary(), tr(l, "recoverPaused"));
        s.data = json!({"recovered":true,"settingsOnly":true});
        assert_eq!(s.effective(), "restoredPaused");
        assert_eq!(s.setup_action(), "preflight");
        assert!(!s.warning());
    }
}

#[test]
fn check_state() {
    let mut s = View {
        data: json!({"enabled":true,"schedule":{"processAtUtc":"2030-01-01T00:55:00Z"}}),
        ..View::default()
    };
    let due = s.due();
    assert_eq!(s.effective(), "ready");
    s.busy = true;
    s.progress = Some(Instant::now());
    s.stage = "checking";
    assert_eq!(s.effective(), "checking");
    assert_eq!(s.due(), due);
    s.busy = false;
    s.data["blocked"] = json!("ACCOUNT");
    assert_eq!(s.effective(), "ACCOUNT");
}

fn blocked(code: &str, extra: Value) -> View {
    let mut data = json!({"enabled":true,"blocked":code});
    for (k, v) in extra.as_object().unwrap() {
        data[k] = v.clone();
    }
    View {
        data,
        ..View::default()
    }
}

#[test]
fn removal_and_hold_are_distinct_from_waiting_or_success() {
    for l in 0..5 {
        let mut s = View {
            l,
            as_of: Some(10_000),
            data: json!({"enabled":true,"lastSync":utc(9_999)}),
            ..View::default()
        };
        assert_eq!(s.message(), (tr(l, "waiting"), tr(l, "auto").into()));
        let waiting = s.clone();
        s.data["lastResult"] = json!("DISARMED");
        s.data["lastFailureCode"] = json!(controller::REMOVED);
        s.msg = "ok";
        assert_eq!(
            s.message(),
            (tr(l, "DISARMED"), tr(l, "removedHint").into())
        );
        assert!(s.spoken().contains(tr(l, "removedHint")));
        assert!(!s.spoken().contains(tr(l, "SUCCEEDED")));
        assert!(s.notice(&waiting).is_none());
        assert!(!s.warning() && s.detail_code().is_none());
        s.data["schedule"] = schedule(20_000);
        assert_eq!(s.effective(), "ok");
        s.msg = "";
        assert!(s.scheduled() && s.tooltip().contains(&s.due().0));
        assert!(!s.spoken().contains(tr(l, "removedHint")));
        s.data["schedule"] = Value::Null;
        s.data["blocked"] = json!("QUARANTINE");
        assert_eq!(
            s.message(),
            (tr(l, "QUARANTINE"), tr(l, "reappearedHint").into())
        );
        assert_eq!(s.detail_code(), Some("QUARANTINE"));
        assert!(s.spoken().contains(tr(l, "reappearedHint")));
        s.data["lastFailureCode"] = json!("PAUSED");
        assert_eq!(s.message().1, tr(l, "checkHistory"));
        assert!(!s.spoken().contains(tr(l, "reappearedHint")));
    }
}

#[test]
fn unchanged_snapshot_crosses_delay_and_resume_boundaries_without_alerting() {
    let last = 1_900_000_000;
    let threshold = last + 3600;
    let data = json!({"enabled":true,"lastSync":utc(last)});
    for l in 0..5 {
        let mut s = View {
            l,
            data: data.clone(),
            as_of: Some(threshold - 1),
            ..View::default()
        };
        let fresh = s.clone();
        assert_eq!(s.effective(), "waiting");
        assert_eq!(s.display_deadline(), Some(threshold));
        assert!(s.observe_at(data.clone(), threshold));
        assert_eq!(s.display_deadline(), None);
        assert!(!s.observe_at(data.clone(), threshold + 1));
        assert_eq!(s.message().0, tr(l, "delayed"));
        assert!(s.message().1.contains(&s.last_success()));
        assert!(s.message().1.contains(s.check_label()));
        assert!(s.spoken().contains(&s.message().1));
        assert!(s.notice(&fresh).is_none() && s.detail_code().is_none());
        assert!(!s.warning() && s.emphasized(1));
        let wake = last + 86400;
        s.sync_grace_until = wake + SYNC_INTERVAL;
        s.as_of = None;
        assert!(s.observe_at(data.clone(), wake));
        assert_eq!(s.display_deadline(), Some(wake + 1800));
        assert_eq!(s.effective(), "waiting");
        assert!(s.observe_at(data.clone(), wake + 1800));
        assert_eq!(s.effective(), "delayed");
        let mut synced = data.clone();
        synced["lastSync"] = json!(utc(wake + 1801));
        assert!(s.observe_at(synced, wake + 1801));
        assert_eq!(s.effective(), "waiting");
        assert_eq!(s.display_deadline(), Some(wake + 1801 + 3600));
    }
}

#[test]
fn delay_preserves_scheduled_times_and_yields_to_actionable_status() {
    let last = 1_900_000_000;
    let mut s = View {
        as_of: Some(last),
        data: json!({"enabled":true,"lastSync":utc(last),"schedule":schedule(last+7200)}),
        ..View::default()
    };
    let times = s.due();
    assert_eq!(s.display_deadline(), Some(last + 3600));
    assert!(s.observe_at(s.data.clone(), last + 3600));
    assert!(s.scheduled() && !s.held());
    assert_eq!(s.due(), times);
    assert!(s.status_line().contains(s.t("delayed")));
    assert!(s.tooltip().contains(&times.0) && s.tooltip().contains(s.t("delayed")));
    assert_eq!(s.display_deadline(), Some(last + 7200 - 15));
    s.data["schedule"] = schedule(last + 1800);
    s.as_of = Some(last);
    assert_eq!(s.display_deadline(), Some(last + 1800 - 15));
    s.as_of = Some(last + 86400);
    for (extra, key) in [
        (json!({"blocked":"TIME"}), "TIME"),
        (json!({"enabled":false}), "off"),
        (json!({"windowClosed":true}), "elapsed"),
        (
            json!({"lastResult":"INDETERMINATE","state":"INDETERMINATE"}),
            "pending",
        ),
        (json!({"lastResult":"MISSED"}), "MISSED"),
        (json!({"lastSync":null}), "waiting"),
        (json!({"lastSync":"invalid"}), "waiting"),
    ] {
        s.data = json!({"enabled":true,"lastSync":utc(last)});
        s.data
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_eq!(s.effective(), key);
        assert_eq!(s.delay_at(), None);
    }
    // A previous failure is history. Its presence cannot hide a stale sync.
    s.data = json!({"enabled":true,"lastSync":utc(last),"lastResult":"FAILED"});
    assert_eq!(s.delay_at(), Some(last + 3600));
    assert_eq!(s.message().0, s.t("waiting"));
    assert!(s.message().1.contains(s.t("FAILED")));
    assert!(s.status_line().contains(s.t("delayed")));
}

#[test]
fn manual_hint_is_quiet_and_never_offered_for_uncertain_use() {
    for l in 0..5 {
        let original = View {
            l,
            data: json!({"enabled":true}),
            ..View::default()
        };
        let mut s = original.clone();
        s.data["reservationReason"] = json!(controller::TOO_LATE);
        s.data["reservationReasonExpiresAtUtc"] = json!("2030-01-01T01:00:00Z");
        s.msg = "ok";
        assert_eq!(s.message().0, s.t(controller::TOO_LATE));
        assert!(s.message().1.contains(s.t("manualCheck")));
        assert!(s.tooltip().contains(&s.message().1));
        assert!(s.notice(&original).is_none() && !s.warning());
        s.data["lastResult"] = json!("INDETERMINATE");
        assert!(!s.tooltip().contains(s.t("manualCheck")));
        assert_eq!(s.message().0, s.t("checkHistory"));
        s.data["lastResultExpiresAtUtc"] = json!("2000-01-01T00:00:00Z");
        assert!(s.message().1.contains(s.t("manualCheck")));
        s.data["state"] = json!("INDETERMINATE");
        assert!(!s.message().1.contains(s.t("manualCheck")));
    }
}

#[test]
fn a_healthy_check_while_paused_invites_explicit_start() {
    for l in 0..5 {
        let mut s = View {
            l,
            data: json!({"enabled":false,"blocked":"TIME"}),
            ..View::default()
        };
        s.complete_command("check", None, json!({"enabled":false,"blocked":null}));
        assert_eq!(s.message().0, s.t("ok"));
        assert!(s.emphasized(2) && !s.on() && !s.warning());
        assert_eq!(s.status_line(), s.t("pausedTitle"));
    }
}

#[test]
fn waiting_for_a_previous_reservation_is_quiet_without_manual_advice() {
    for l in 0..5 {
        let initial = View {
            l,
            data: json!({"enabled":true}),
            ..View::default()
        };
        let mut s = initial.clone();
        s.data["reservationReason"] = json!(controller::WAITING_FOR_PREVIOUS);
        s.data["reservationReasonExpiresAtUtc"] = json!(utc(now() + 60));
        s.msg = "ok";
        assert_eq!(s.message().0, s.t(controller::WAITING_FOR_PREVIOUS));
        assert!(s.message().1.contains(s.t("auto")));
        assert!(!s.message().1.contains(s.t("manualCheck")));
        assert!(s.tooltip().contains(&s.message().1));
        assert!(s.notice(&initial).is_none() && !s.warning());
    }
}

#[test]
fn reservation_and_previous_outcome_stay_distinct() {
    for l in 0..5 {
        for code in ["ACCOUNT", "CLI_PATH", "TIME", "LOST", "RPC", "COMMAND"] {
            let mut s = blocked(
                code,
                json!({"schedule":schedule(2_000_000_000),"lastResult":"FAILED"}),
            );
            s.l = l;
            let held = matches!(code, "ACCOUNT" | "CLI_PATH");
            assert_eq!(s.held(), held);
            assert_eq!(
                s.schedule_label(),
                tr(l, if held { "onHold" } else { "kept" })
            );
            assert!(s.tooltip().contains(s.schedule_label()) || code == "TIME");
            assert!(!s.tooltip().contains(tr(l, "FAILED")));
        }
        for result in ["FAILED", "INDETERMINATE"] {
            let mut s = View {
                l,
                data: json!({"enabled":true,"lastResult":result,"lastFailureCode":"LOST"}),
                ..View::default()
            };
            for on in [true, false] {
                s.data["enabled"] = json!(on);
                assert!(s.message().1.contains(tr(l, result)));
                assert!(s.tooltip().contains(tr(l, result)));
                assert_eq!(s.detail_code(), Some("LOST"));
            }
            s.data["pausePending"] = json!(true);
            assert_eq!(s.effective(), "PAUSE_PENDING");
            assert_eq!(s.message().0, tr(l, "cleanupTitle"));
            assert_eq!(s.status_line(), tr(l, "pausedTitle"));
            assert_eq!(s.check_label(), tr(l, "finishPause"));
            assert_eq!(s.primary(), tr(l, "start"));
            s.data["state"] = json!("INDETERMINATE");
            s.data["lastResult"] = json!("INDETERMINATE");
            assert_eq!(s.detail_code(), Some("LOST"));
            s.data["lastFailureCode"] = json!("UNCONFIRMED");
            assert_eq!(s.detail_code(), None);
            s.stage = "pausing";
            s.busy = true;
            assert!(s.tooltip().contains(tr(l, "pausing")));
        }
    }
}

const CLI_ERRORS: [&str; 6] = [
    "NO_CLI",
    "CLI_VERSION",
    "CLI_PATH",
    "SIGNATURE",
    "LONG_PATH",
    "SCHEMA",
];

#[test]
fn cli_errors_name_the_next_step() {
    for l in 0..5 {
        let mut seen = Vec::new();
        for code in CLI_ERRORS {
            let mut s = blocked(code, json!({}));
            s.l = l;
            let (title, hint) = s.message();
            assert_eq!(title, tr(l, code));
            assert_eq!(hint, next_step(l, code).unwrap());
            assert_ne!(hint, tr(l, "trouble"));
            assert_eq!(s.detail_code(), Some(code));
            assert!(s.spoken().contains(&hint));
            s.data["schedule"] = schedule(2_000_000_000);
            assert!(s.held() && s.spoken().contains(&hint));
            assert!(s.tooltip().contains(title));
            let guide = guide::pages(&s);
            assert!(guide.text[guide.initial].contains(&hint));
            seen.push((title, hint));
            // Setup has no Details pane, so it shows the step directly.
            let setup = View {
                setup: true,
                msg: code,
                l,
                ..View::default()
            };
            assert_eq!(setup.setup_hint(), next_step(l, code).unwrap());
            assert_eq!(setup.spoken(), format!("{title}\n{}", setup.setup_hint()));
        }
        seen.dedup();
        assert_eq!(seen.len(), CLI_ERRORS.len(), "language {l}");
    }
    let other = blocked("ACCOUNT", json!({}));
    assert_eq!(other.message().1, tr(0, "accountRefresh"));
    let setup = View {
        setup: true,
        msg: "WRITE",
        ..View::default()
    };
    assert_eq!(setup.setup_hint(), "WRITE");
}

#[test]
fn time_failure_separates_reservation_and_last_sync() {
    let schedule =
        json!({"processAtUtc":"2030-01-01T00:55:00Z","expiresAtUtc":"2030-01-01T01:00:00Z"});
    let last = "2029-12-31T09:30:00Z";
    let (time, day) = date(last);
    for l in 0..5 {
        let mut kept = blocked(
            "TIME",
            json!({"time":"unknown","lastSync":last,"schedule":schedule}),
        );
        kept.l = l;
        assert!(kept.warning());
        assert_eq!(kept.status_line(), tr(l, "TIME_KEPT"));
        assert!(kept.tooltip().contains(tr(l, "TIME_KEPT")));
        assert!(kept.tooltip().contains(&kept.due().0));
        assert_eq!(kept.t(val(&kept.data, "time")), tr(l, "unknown"));
        assert_ne!(tr(l, "unknown"), tr(l, "attention"));

        let mut none = blocked("TIME", json!({"time":"unknown","lastSync":last}));
        none.l = l;
        assert_eq!(none.status_line(), tr(l, "attention"));
        let (title, hint) = none.message();
        assert_eq!(title, tr(l, "TIME"));
        assert_eq!(
            hint,
            format!("{} · {} {day} {time}", tr(l, "waiting"), tr(l, "last"))
        );
        assert!(!none.tooltip().contains(tr(l, "TIME_KEPT")));

        let mut first = blocked("TIME", json!({"time":"unknown"}));
        first.l = l;
        assert_eq!(
            first.message().1,
            format!("{} · {}", tr(l, "waiting"), tr(l, "never"))
        );
        assert_ne!(tr(l, "never"), tr(l, "last"));
    }
    // Other sync errors keep the existing wording.
    let rpc = blocked("RPC", json!({"schedule":schedule}));
    assert_eq!(rpc.status_line(), tr(0, "RPC"));
    assert_eq!(rpc.message().1, tr(0, "trouble"));
    // A clock failure stays quiet in the tray, as before.
    let ready = View {
        data: json!({"enabled":true,"schedule":schedule}),
        ..View::default()
    };
    let kept = blocked("TIME", json!({"schedule":schedule}));
    assert!(kept.notice(&ready).is_none());
    let cli = blocked("NO_CLI", json!({"schedule":schedule}));
    assert_eq!(cli.notice(&ready), Some("NO_CLI"));
}

#[test]
fn dpi_scaling_keeps_logical_layout() {
    assert_eq!((W, COMPACT, EXPANDED), (452, 254, 488));
    for (scale, width, compact, expanded) in [
        (96, 452, 254, 488),
        (120, 565, 318, 610),
        (144, 678, 381, 732),
        (168, 791, 445, 854),
        (192, 904, 508, 976),
        (240, 1130, 635, 1220),
    ] {
        let mut s = View {
            scale,
            data: sample(),
            ..View::default()
        };
        assert_eq!(s.px(W), width, "{scale}");
        assert_eq!(s.px(s.target()), compact, "{scale}");
        s.details = true;
        assert_eq!(s.px(s.target()), expanded, "{scale}");
        s.setup = true;
        assert_eq!(s.target(), 200);
        // Rounding never drifts more than one physical pixel from the exact
        // scaled size, for the boxes used by paint() and layout_controls().
        for (x, y, w, h) in [
            (12, 81, 428, 26),
            (26, 46, 402, 22),
            (21, 2, 280, 27),
            (26, 261, 142, 24),
            (172, 361, 254, 24),
            (18, 390, 203, 39),
            (231, 432, 203, 39),
        ] {
            let r = s.rect(x, y, w, h);
            let exact = |v: i32| v as f64 * scale as f64 / 96.0;
            assert!(
                ((r.right - r.left) as f64 - exact(w)).abs() <= 1.0,
                "{scale} {x} {y}"
            );
            assert!(
                ((r.bottom - r.top) as f64 - exact(h)).abs() <= 1.0,
                "{scale} {x} {y}"
            );
        }
    }
}

unsafe fn text_width(dc: HDC, s: &str, height: i32, bold: bool) -> i32 {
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
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    DrawTextW(
        dc,
        wide(s).as_ptr(),
        -1,
        &mut r,
        DT_CALCRECT | DT_NOPREFIX | DT_SINGLELINE,
    );
    SelectObject(dc, prev);
    DeleteObject(f);
    r.right - r.left
}

// Measures the new texts with the same font and boxes used by paint(), in a
// memory DC owned by this test. No window is created.
#[test]
fn error_texts_fit_at_common_dpi() {
    let schedule = json!({"processAtUtc":"2030-01-01T00:55:00Z"});
    let last = json!({"time":"unknown","lastSync":"2029-12-31T09:30:00Z"});
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        for scale in [96, 100, 103, 120, 144, 168, 192, 240] {
            for l in 0..5 {
                let mut checks: Vec<(String, i32, bool, i32)> = Vec::new();
                checks.extend([
                    (tr(l, "restoreRunner").into(), 14, true, 185),
                    (tr(l, "unlisted").into(), 22, true, 428),
                    (tr(l, "delayed").into(), 22, true, 428),
                    (tr(l, "QUARANTINE").into(), 18, true, 428),
                    (tr(l, "removedHint").into(), 14, false, 428),
                    (tr(l, "reappearedHint").into(), 14, false, 428),
                    (
                        format!("{} · {}", tr(l, "ready"), tr(l, "delayed")),
                        14,
                        true,
                        280,
                    ),
                    (
                        format!(
                            "{} 2030.12.31 23:59 · {} (F5)",
                            tr(l, "last"),
                            tr(l, "check")
                        ),
                        14,
                        false,
                        428,
                    ),
                    (tr(l, "onHold").into(), 14, true, 157),
                    (tr(l, "pausedHint").into(), 14, false, 428),
                    (
                        format!("{} · {}", tr(l, "onHold"), tr(l, "accountCheck")),
                        14,
                        true,
                        280,
                    ),
                    (
                        format!("{} · {}", tr(l, "delayed"), tr(l, "check")),
                        14,
                        true,
                        280,
                    ),
                    (tr(l, "kept").into(), 14, false, 157),
                    (tr(l, "finishPause").into(), 14, true, 185),
                    (tr(l, "PAUSE_PENDING").into(), 22, true, 428),
                    (tr(l, controller::TOO_LATE).into(), 22, true, 428),
                    (tr(l, "checkHistory").into(), 22, true, 428),
                    (
                        format!("{} 23:59 · {}", tr(l, "expires"), tr(l, "manualCheck")),
                        14,
                        false,
                        428,
                    ),
                    (tr(l, "cleanupTitle").into(), 22, true, 428),
                    (tr(l, "pausing").into(), 22, true, 428),
                    (tr(l, "cleanupHint").into(), 14, false, 428),
                ]);
                for key in ["FAILED", "INDETERMINATE"] {
                    checks.push((
                        format!("{} · 2030.01.01 · {}", tr(l, "result"), tr(l, key)),
                        14,
                        false,
                        428,
                    ));
                }
                let message = |s: &View| {
                    let (title, hint) = s.message();
                    [(title.to_string(), 18, true, 428), (hint, 14, false, 428)]
                };
                for code in CLI_ERRORS {
                    let mut s = blocked(code, json!({}));
                    s.l = l;
                    checks.extend(message(&s));
                    s.setup = true;
                    checks.push((s.t(code).into(), 17, true, 402));
                    checks.push((next_step(l, code).unwrap().into(), 14, false, 402));
                    let mut kept = blocked(code, json!({"schedule":schedule}));
                    kept.l = l;
                    checks.push((kept.status_line(), 14, true, 280));
                }
                for key in [
                    "syncMissing",
                    "syncDisabled",
                    "syncUnknown",
                    "ACCOUNT",
                    "CONSUME_MISSING",
                    "CONSUME_DISABLED",
                    "EARLIER_TOO_LATE",
                    "pauseFailed",
                    "BUSY",
                ] {
                    checks.push((tr(l, key).into(), 18, true, 428));
                }
                for key in ["accountReady", "historyFirst", "pending"] {
                    checks.push((tr(l, key).into(), 22, true, 428));
                }
                checks.push((tr(l, "checkBusy").into(), 14, true, 280));
                checks.push((format!("{} · F5", tr(l, "EARLIER_TOO_LATE")), 14, true, 280));
                checks.push((tr(l, "historyFirst").into(), 14, true, 280));
                checks.push((tr(l, "previousErrorCode").into(), 14, false, 142));
                for key in [
                    "syncRepair",
                    "syncRetry",
                    "accountStart",
                    "accountVerify",
                    "pendingHint",
                    "checkReservation",
                ] {
                    checks.push((tr(l, key).into(), 14, false, 428));
                }
                for key in [
                    "accountRefresh",
                    "accountSetup",
                    "pauseRetry",
                    "checkLater",
                    "earlierHint",
                ] {
                    checks.push((tr(l, key).into(), 14, false, 402));
                }
                for extra in [last.clone(), json!({"time":"unknown"})] {
                    let mut s = blocked("TIME", extra);
                    s.l = l;
                    checks.extend(message(&s));
                }
                let mut kept = blocked("TIME", json!({"schedule":schedule}));
                kept.l = l;
                checks.push((kept.status_line(), 14, true, 280));
                checks.push((tr(l, "last").into(), 14, false, 142));
                checks.push((tr(l, "unknown").into(), 14, true, 254));
                for key in ["pauseFailed", "pausePartial", "pauseUnknown", "clockCheck"] {
                    checks.push((tr(l, key).into(), 14, true, 280));
                }
                for key in [
                    "pending",
                    "INDETERMINATE",
                    "removed",
                    "cutoff",
                    "FAILED",
                    "NO_ACTION",
                    "DISARMED",
                    "SUCCEEDED",
                ] {
                    checks.push((format!("2030.01.01 · {}", tr(l, key)), 14, true, 292));
                }
                checks.push((tr(l, "result").into(), 14, false, 104));
                checks.push((tr(l, "recoverPaused").into(), 14, true, 185));
                for key in [
                    "repairRunnerTitle",
                    "RUNNER_MISMATCH",
                    "NOT_INSTALLED",
                    "MIGRATION",
                    "restoredPaused",
                    "recoverReady",
                    "recovered",
                    "NO_MIGRATION",
                    "RECOVERY_CHANGED",
                    "RECOVERY_TIME",
                    "BACKUP",
                ] {
                    checks.push((tr(l, key).into(), 17, true, 402));
                }
                for key in [
                    "repairRunner",
                    "runnerOnly",
                    "runnerNoSync",
                    "runnerSyncDisabled",
                    "runnerSyncMissing",
                    "repairMissing",
                    "repairDisabled",
                    "RUNNER_MISMATCH.next",
                    "checkTaskFolder",
                    "checkSetup",
                    "migrationHint",
                    "recoverJob",
                    "recoverSettings",
                    "recoverExpiredHint",
                    "recoveredHint",
                ] {
                    checks.push((tr(l, key).into(), 14, false, 402));
                }
                let s = View {
                    scale,
                    ..View::default()
                };
                for (text, size, bold, width) in checks {
                    let measured = text_width(dc, &text, s.px(size), bold);
                    assert!(
                        measured <= s.px(width),
                        "dpi {scale} language {l}: {text:?} {measured} > {}",
                        s.px(width)
                    );
                }
            }
        }
        DeleteDC(dc);
    }
}

#[test]
fn actions_follow_state() {
    let mut s = View {
        l: 1,
        data: json!({"enabled":true}),
        ..View::default()
    };
    assert_eq!(s.effective(), "waiting");
    assert_eq!(s.check_label(), "예약 새로고침");
    assert!(!s.emphasized(1) && !s.emphasized(2));
    s.data["enabled"] = json!(false);
    assert_eq!(s.check_label(), "상태 확인");
    assert!(s.emphasized(2));
    s.data["blocked"] = json!("ACCOUNT");
    assert!(s.emphasized(1) && !s.emphasized(2));
    assert!(!s.tooltip().contains("ACCOUNT"));
    s.setup = true;
    assert!(s.emphasized(2));
}

#[test]
fn provisional_result_does_not_announce_failure() {
    let previous = View {
        data: sample(),
        ..View::default()
    };
    let pending = View {
        data: json!({"enabled":true,"state":"INDETERMINATE","lastResult":"INDETERMINATE"}),
        ..View::default()
    };
    assert_eq!(pending.effective(), "pending");
    assert!(pending.notice(&previous).is_none());
    for result in [
        "SUCCEEDED",
        "INDETERMINATE",
        "FAILED",
        "NO_ACTION",
        "DISARMED",
    ] {
        let resolved = View {
            data: json!({"enabled":true,"lastResult":result}),
            ..View::default()
        };
        let urgent = matches!(result, "FAILED" | "INDETERMINATE");
        assert_eq!(resolved.notice(&pending), urgent.then_some(result));
        assert!(resolved.notice(&resolved).is_none());
    }
}

#[test]
fn sync_and_recovery_are_quiet() {
    let ready = View {
        data: json!({"enabled":true,"schedule":{"processAtUtc":"2030-01-01T00:55:00Z"}}),
        ..View::default()
    };
    let mut changed = ready.clone();
    changed.data["schedule"] = Value::Null;
    assert!(changed.notice(&ready).is_none());
    assert!(ready.notice(&changed).is_none());
    for code in ["TIME", "RPC", "LOST", "COMMAND"] {
        let mut failed = ready.clone();
        failed.data["blocked"] = json!(code);
        assert!(failed.notice(&ready).is_none());
        assert!(ready.notice(&failed).is_none());
    }
    let mut blocked = ready.clone();
    blocked.data["blocked"] = json!("ACCOUNT");
    assert_eq!(blocked.notice(&ready), Some("ACCOUNT"));
    assert!(blocked.notice(&blocked).is_none());
    assert!(ready.notice(&blocked).is_none());
    blocked
        .block_notices
        .insert("ACCOUNT".into(), Instant::now());
    assert!(blocked.notice(&ready).is_none());
    blocked.data["blocked"] = json!("CLI_CHANGED");
    assert_eq!(blocked.notice(&ready), Some("CLI_CHANGED"));
    blocked
        .block_notices
        .insert("CLI_CHANGED".into(), Instant::now());
    blocked.data["blocked"] = json!("ACCOUNT");
    assert!(blocked.notice(&ready).is_none());
    if let Some(yesterday) = Instant::now().checked_sub(std::time::Duration::from_secs(86400)) {
        blocked.block_notices.insert("ACCOUNT".into(), yesterday);
        assert_eq!(blocked.notice(&ready), Some("ACCOUNT"));
    }
    blocked.block_notices.clear();
    blocked.data["enabled"] = json!(false);
    assert!(blocked.notice(&ready).is_none());
}

#[test]
fn easing_endpoints_and_direction() {
    for (from, to) in [
        (COMPACT, EXPANDED),
        (EXPANDED, COMPACT),
        (315, COMPACT),
        (389, EXPANDED),
    ] {
        let slide = Slide {
            start: Instant::now(),
            from,
            current: from,
        };
        assert_eq!(slide.position(to, 0), from);
        assert_eq!(slide.position(to, SLIDE_MS + 10), to);
        for t in 1..=SLIDE_MS {
            assert!((to - slide.position(to, t)).abs() <= (to - slide.position(to, t - 1)).abs());
        }
    }
}
