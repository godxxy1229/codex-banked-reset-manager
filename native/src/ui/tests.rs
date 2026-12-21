//! Opt-in tests render only a window owned by this test process, with fixed
//! demo data. No access to installed settings, other windows or the scheduler.
use super::*;
use windows_sys::{
    Win32::{Graphics::GdiPlus as gdip, Storage::Xps::PrintWindow},
    core::GUID,
};

unsafe fn snapshot(h: HWND, name: &str) {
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
    if matches!(name, "starting" | "refreshing") {
        let x = origin.x - r.left + 18;
        let y = origin.y - r.top + 179;
        assert_ne!(GetPixel(dc, x, y), GetPixel(dc, x, y - 3));
    }
    // PrintWindow includes invisible resize margins. Only export the visible frame.
    let mut visible: RECT = std::mem::zeroed();
    let mut bounds: RECT = std::mem::zeroed();
    GetClientRect(h, &mut bounds);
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
    let process = GetCurrentProcess();
    let resources = || {
        (
            GetGuiResources(process, GR_GDIOBJECTS),
            GetGuiResources(process, GR_USEROBJECTS),
        )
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
    for pass in 0..104 {
        if pass == 4 {
            before = resources();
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
        if pass >= 4 {
            frames.push(count);
        }
        RedrawWindow(h, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
        times.push(t.elapsed().as_micros());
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
    let after = resources();
    times[4..].sort_unstable();
    eprintln!(
        "100 detail toggles incl. redraw: median {} us, p95 {} us; GDI/USER {before:?} -> {after:?}",
        times[53], times[98]
    );
    assert!(after.0 <= before.0 + 2 && after.1 <= before.1 + 2);
}
unsafe fn check_fits(h: HWND) {
    let s = view();
    let dc = GetDC(h);
    for i in 1..=7 {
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
pub(super) unsafe fn exercise(h: HWND) {
    assert!(view().preview);
    let style = GetWindowLongW(h, GWL_STYLE) as u32;
    assert_eq!(style & STYLE, STYLE);
    assert_eq!(style & (WS_POPUP | WS_MAXIMIZEBOX | WS_THICKFRAME), 0);
    assert!(!GetSystemMenu(h, 0).is_null());
    assert!(GetDlgItem(h, 8).is_null());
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
    measure(h);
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
    for scale in [96, 120, 144, 192] {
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
    edit(|v| v.data = json!({"enabled":true}));
    layout(h);
    snapshot(h, "waiting");
    edit(|v| {
        v.data["blocked"] = json!("ACCOUNT");
        v.details = true;
    });
    layout(h);
    snapshot(h, "error");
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
    edit(|v| v.setup = false);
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
    SendMessageW(h, WM_SYSCOMMAND, SC_CLOSE as _, 0);
    assert_eq!(IsWindowVisible(h), 0);
    assert!(view().icon);
    SendMessageW(h, ICON, 1, WM_LBUTTONDBLCLK as isize);
    assert_ne!(IsWindowVisible(h), 0);
    assert!(tray(h, true, None));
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
