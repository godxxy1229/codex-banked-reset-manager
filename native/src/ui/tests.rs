//! Opt-in tests render only a window owned by this test process, with fixed
//! demo data. No access to installed settings, other windows or the scheduler.
use super::*;
use windows_sys::{
    Win32::{Graphics::GdiPlus as gdip, Storage::Xps::PrintWindow},
    core::GUID,
};

unsafe fn snapshot(h: HWND, name: &str) {
    let dir = std::env::current_dir().unwrap().join("../target/ui-review");
    std::fs::create_dir_all(&dir).unwrap();
    let mut r = std::mem::zeroed();
    assert_ne!(GetClientRect(h, &mut r), 0);
    let screen = GetDC(h);
    let dc = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, r.right, r.bottom);
    let prev = SelectObject(dc, bmp);
    assert_ne!(PrintWindow(h, dc, 2), 0);
    let edge = GetPixel(dc, 0, r.bottom / 2);
    assert_ne!(edge, GetPixel(dc, 6, r.bottom / 2));
    assert_eq!(edge, GetPixel(dc, r.right - 1, r.bottom / 2));
    assert_eq!(edge, GetPixel(dc, r.right / 2, r.bottom - 1));
    SelectObject(dc, prev);
    let mut input: gdip::GdiplusStartupInput = std::mem::zeroed();
    input.GdiplusVersion = 1;
    let mut token = 0;
    assert_eq!(gdip::GdiplusStartup(&mut token, &input, null_mut()), 0);
    let mut img = null_mut();
    assert_eq!(
        gdip::GdipCreateBitmapFromHBITMAP(bmp, null_mut(), &mut img),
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
    DeleteObject(bmp);
    DeleteDC(dc);
    ReleaseDC(h, screen);
}
unsafe fn measure(h: HWND) {
    let mut intervals = Vec::new();
    RedrawWindow(
        h,
        null(),
        null_mut(),
        RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_INVALIDATE,
    );
    let sample = || {
        let dc = GetDC(h);
        let samples = [(2, 2), (22, 24), (25, 214), (182, 137), (1, 180), (0, 170)]
            .map(|(x, y)| GetPixel(dc, view().px(x), view().px(y)));
        ReleaseDC(h, dc);
        samples
    };
    let still = sample();
    assert_ne!(still[0], still[1]);
    for pass in 0..8 {
        let t = Instant::now();
        let mut last = 0;
        toggle(h);
        let mut frames = Vec::new();
        while !view().timer.is_null() {
            let timer = view().timer;
            assert_eq!(WaitForSingleObject(timer, 500), WAIT_OBJECT_0);
            tick(h);
            assert_eq!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, 0);
            assert_eq!(sample(), still);
            let now = t.elapsed().as_millis();
            intervals.push(now - last);
            last = now;
            frames.push(now);
            assert!(now < 1000);
        }
        if pass < 2 {
            eprintln!("Transition ms: {frames:?}");
        }
        assert_eq!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, 0);
    }
    if !intervals.is_empty() {
        intervals.sort_unstable();
        eprintln!(
            "{} ticks: median {} ms, p95 {} ms",
            intervals.len(),
            intervals[intervals.len() / 2],
            intervals[(intervals.len() * 95 - 1) / 100]
        );
    }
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
            1 => 36,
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
    assert!(view().preview && view().custom);
    assert_eq!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, 0);
    let mut r: RECT = std::mem::zeroed();
    GetWindowRect(h, &mut r);
    let hit = |x: i32| {
        SendMessageW(
            h,
            WM_NCHITTEST,
            0,
            (((r.top + 18) << 16) | ((r.left + x) & 0xffff)) as isize,
        )
    };
    assert_eq!(hit(75), HTCAPTION as isize);
    assert_eq!(hit(view().px(380)), HTCLIENT as isize);
    measure(h);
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
    action(h, MINIMIZE as usize);
    assert_ne!(IsIconic(h), 0);
    show(h);
    assert_eq!(IsIconic(h), 0);
    assert_eq!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, 0);
    toggle(h);
    toggle(h);
    stop_timer();
    edit(|v| {
        v.slide = None;
        v.details = false;
        v.l = 0;
        v.scale = 96;
    });
    layout(h);
    snapshot(h, "english");
    for scale in [96, 120, 144, 192] {
        for lang in 0..5 {
            edit(|v| {
                v.l = lang;
                v.details = true;
                v.scale = scale
            });
            layout(h);
            check_fits(h);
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
    layout(h);
    snapshot(h, "korean");
    assert!(set_style(h, false));
    layout(h);
    assert_ne!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION, 0);
    assert_eq!(IsWindowVisible(GetDlgItem(h, CLOSE)), 0);
    assert!(set_style(h, true));
    layout(h);
    assert_ne!(IsWindowVisible(GetDlgItem(h, CLOSE)), 0);

    // Exercise X and tray restore on our own HWND. Busy suppresses disk
    // refresh so this still never opens an installed policy or account.
    edit(|v| {
        v.busy = true;
        v.preview = false;
    });
    layout(h);
    assert_eq!(IsWindowEnabled(GetDlgItem(h, 1)), 0);
    assert_eq!(IsWindowEnabled(GetDlgItem(h, 2)), 0);
    assert_ne!(IsWindowEnabled(GetDlgItem(h, CLOSE)), 0);
    SendMessageW(GetDlgItem(h, CLOSE), BM_CLICK, 0, 0);
    let mut close = std::mem::zeroed();
    assert_ne!(
        PeekMessageW(&mut close, h, WM_CLOSE, WM_CLOSE, PM_REMOVE),
        0
    );
    DispatchMessageW(&close);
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
fn check_state() {
    let mut s = View {
        data: json!({"enabled":true,"schedule":{"processAtUtc":"2030-01-01T00:55:00Z"}}),
        ..View::default()
    };
    let due = s.due();
    assert_eq!(s.effective(), "ready");
    s.busy = true;
    s.refreshing = true;
    assert_eq!(s.effective(), "checking");
    assert_eq!(s.due(), due);
    s.busy = false;
    s.data["blocked"] = json!("ACCOUNT");
    assert_eq!(s.effective(), "ACCOUNT");
}
