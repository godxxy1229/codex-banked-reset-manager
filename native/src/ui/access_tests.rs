//! Pure layout, focus and text rules. No window, account or scheduler access.
use super::*;

const SCALES: [i32; 8] = [96, 120, 144, 168, 192, 216, 240, 288];

fn open(scale: i32, room: i32) -> View {
    View {
        scale,
        room,
        details: true,
        data: sample(),
        ..View::default()
    }
}
/// Client pixels left on a monitor with a standard 48 unit taskbar.
fn free(height: i32, scale: i32) -> i32 {
    let mut frame: RECT = unsafe { std::mem::zeroed() };
    unsafe { AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, scale as _) };
    height - 48 * scale / 96 - (frame.bottom - frame.top)
}

#[test]
fn only_an_unreachable_caption_moves_to_the_nearest_work_area() {
    let area = |left, top, right, bottom| RECT {
        left,
        top,
        right,
        bottom,
    };
    let main = area(0, 40, 1920, 1080);
    let left = area(-1280, -300, 0, 680);
    for scale in SCALES {
        let s = open(scale, 0);
        let w = s.px(468);
        let h = s.px(293);
        let recover = |x, y, areas: &[RECT], nearest| {
            recovery_position(
                area(x, y, x + w, y + h),
                area(x + s.px(32), y + s.px(8), x + w - s.px(144), y + s.px(31)),
                areas,
                nearest,
            )
        };
        // Outside to the right, above the taskbar, below both displays.
        assert_eq!(recover(2420, 80, &[main], main), Some((1920 - w, 80)));
        assert_eq!(recover(100, 40 - s.px(31), &[main], main), Some((100, 40)));
        assert_eq!(
            recover(-3000, 1500, &[left, main], left),
            Some((-1280, 680 - h))
        );
        // The body overlaps the main display, but the caption is in a gap.
        assert_eq!(recover(200, -120, &[main, left], main), Some((200, 40)));
        // The caption is reachable only on the second display.
        assert_eq!(recover(-w / 2, -120, &[main, left], main), None);
        assert_eq!(recover(-w / 2, -120, &[main], main), Some((0, 40)));
        // Preserve intentional partial placement, even at the screen edge.
        assert_eq!(
            recover(1920 - s.px(64), 1060 - s.px(8), &[main], main),
            None
        );
        assert_eq!(recover(2420, 80, &[], main), None);
        let tiny = area(80, 50, 320, 210);
        assert_eq!(recover(2420, 80, &[tiny], tiny), Some((80, 50)));
    }
}

#[test]
fn room_is_the_largest_height_that_fits() {
    for scale in SCALES {
        let s = open(scale, 0);
        for pixels in s.px(MIN_ROOM)..s.px(EXPANDED + 40) {
            let room = logical_room(pixels, scale);
            assert!(s.px(room) <= pixels, "{scale} {pixels}");
            assert!(s.px(room + 1) > pixels, "{scale} {pixels}");
        }
        assert_eq!(logical_room(-50, scale), MIN_ROOM);
    }
}
#[test]
fn details_fit_the_reviewed_screens_without_smaller_text() {
    for (height, scale) in [(768, 120), (768, 144), (900, 168), (1080, 192), (1080, 216)] {
        let pixels = free(height, scale);
        let s = open(scale, logical_room(pixels, scale));
        assert!(s.px(s.target()) <= pixels, "{height} {scale}");
        // The error code row ends at 385 and needs no scrolling here.
        assert!(s.target() >= 385, "{height} {scale}: {}", s.target());
        assert_eq!(s.px(96), scale);
    }
    let roomy = open(96, logical_room(free(1080, 96), 96));
    assert_eq!((roomy.target(), roomy.overflow()), (EXPANDED, 0));
    let unknown = open(96, 0);
    assert_eq!((unknown.target(), unknown.overflow()), (EXPANDED, 0));
}
#[test]
fn compact_and_setup_ignore_the_work_area() {
    let mut s = open(192, MIN_ROOM);
    s.details = false;
    assert_eq!((s.target(), s.overflow()), (COMPACT, 0));
    s.setup = true;
    assert_eq!((s.target(), s.overflow()), (200, 0));
}
#[test]
fn focus_brings_every_details_button_into_view() {
    for scale in SCALES {
        for room in MIN_ROOM..=EXPANDED {
            let mut s = open(scale, room);
            for y in [390, 432, 390] {
                let top = s.px(y - s.scroll);
                let step = nudge(top, top + s.px(39), s.px(TOP), s.px(s.target()), scale);
                s.scroll = (s.scroll + step).clamp(0, s.overflow());
                let top = s.px(y - s.scroll);
                assert!(top >= s.px(TOP), "{scale} {room} {y}");
                assert!(top + s.px(39) <= s.px(s.target()), "{scale} {room} {y}");
            }
        }
    }
}
#[test]
fn scroll_stays_in_range_and_resets_when_closed() {
    let mut s = open(144, 400);
    s.scroll = 500;
    s.clamp_scroll();
    assert_eq!(s.scroll, EXPANDED - 400);
    // Closing keeps the offset until the animation has finished.
    s.details = false;
    s.slide = Some(Slide {
        start: Instant::now(),
        from: 400,
        current: 380,
    });
    s.clamp_scroll();
    assert_eq!(s.scroll, EXPANDED - 400);
    s.slide = None;
    s.clamp_scroll();
    assert_eq!(s.scroll, 0);
}
#[test]
fn wheel_moves_three_rows_and_keeps_small_deltas() {
    assert_eq!(wheel_step(120), 3 * ROW);
    assert_eq!(wheel_step(-120), -3 * ROW);
    assert_eq!((wheel_step(1), wheel_step(-1), wheel_step(0)), (1, -1, 0));
}
#[test]
fn focus_returns_without_landing_on_start_or_pause() {
    assert_eq!(landing(2, false, |_| true), Some(2));
    assert_eq!(landing(4, false, |id| id < 4), Some(3));
    assert_eq!(landing(4, false, |id| id < 3), Some(1));
    assert_eq!(landing(4, false, |id| id == 2), None);
    // While a command runs, wait for the same button.
    assert_eq!(landing(1, true, |id| id == 3), None);
    assert_eq!(landing(3, true, |id| id == 3), Some(3));
}
#[test]
fn scrolling_removes_clipped_buttons_from_keyboard_activation_but_tab_reveals_them() {
    for scale in SCALES {
        let mut s = open(scale, 320);
        let client = s.rect(0, 0, W, s.target());
        let bounds = |s: &View, y| {
            let top = s.px(y - s.scroll);
            RECT {
                left: s.px(18),
                right: s.px(221),
                top,
                bottom: top + s.px(39),
            }
        };
        for (id, y) in [
            (4, 390),
            (5, 390),
            (8, 432),
            (6, 432),
            (7, 432),
            (6, 432),
            (8, 432),
            (5, 390),
            (4, 390),
        ] {
            let r = bounds(&s, y);
            s.scroll += nudge(r.top, r.bottom, s.px(TOP), client.bottom, scale);
            s.clamp_scroll();
            assert!(in_view(&s, id, bounds(&s, y), client));
        }
        for step in [page_step(&s), wheel_step(120)] {
            s.scroll = s.overflow();
            assert!(in_view(&s, 7, bounds(&s, 432), client));
            while s.scroll > 0 {
                s.scroll = (s.scroll - step).max(0);
            }
            let usable = |id| {
                in_view(
                    &s,
                    id,
                    if id == 3 {
                        s.rect(321, 142, 112, 34)
                    } else {
                        bounds(&s, 432)
                    },
                    client,
                )
            };
            assert!(!usable(7));
            assert_eq!(landing(7, false, usable), Some(3));
        }
        let mut r = bounds(&s, 390);
        r.top = client.bottom;
        assert!(!in_view(&s, 4, r, client));
        r.top = s.px(TOP - 39);
        r.bottom = s.px(TOP);
        assert!(!in_view(&s, 4, r, client));
        r.bottom += 1;
        assert!(in_view(&s, 4, r, client));
        s.details = false;
        assert!(!in_view(&s, 4, r, client));
        s.setup = true;
        assert!(in_view(&s, 8, s.rect(163, 83, 126, 31), client));
    }
}

#[test]
fn high_contrast_disabled_controls_use_system_gray_and_a_distinct_outline() {
    for (bg, fg) in [(0, 0xffffff), (0xffffff, 0)] {
        for gray in [bg, fg, 0x808080] {
            let colors = Colors {
                bg,
                fg,
                sub: fg,
                line: fg,
                edge: fg,
                good: fg,
                warn: fg,
                dark: false,
                accent: 0xff00,
                white: 0,
                contrast_disabled: Some(gray),
            };
            for id in [1, 2, 4, 7] {
                let ink = if gray == bg { fg } else { gray };
                assert_eq!(colors.button(id, true, true, true), (bg, ink, ink, PS_DASH));
                assert_eq!(
                    colors.button(id, false, true, false),
                    (bg, ink, ink, PS_DASH)
                );
                assert_eq!(colors.button(id, false, false, false).3, PS_SOLID);
                assert_eq!(
                    colors.button(id, true, false, false),
                    (colors.accent, colors.accent, colors.white, PS_SOLID)
                );
            }
        }
    }
}

#[test]
fn paused_timing_is_read_once_in_each_language_with_or_without_details() {
    for l in 0..5 {
        for details in [false, true] {
            let mut s = View {
                l,
                details,
                data: json!({"enabled":false}),
                ..View::default()
            };
            assert_eq!(s.status_line(), tr(l, "resumeHint"));
            assert_eq!(s.spoken().matches(tr(l, "resumeHint")).count(), 1);
            assert!(s.spoken().contains(tr(l, "pausedHint")));
            s.data["pausePending"] = json!(true);
            assert!(!s.spoken().contains(tr(l, "resumeHint")));
            s.data = sample();
            assert!(!s.spoken().contains(tr(l, "resumeHint")));
        }
    }
}

#[test]
fn setup_text_reaches_screen_readers() {
    for l in 0..5 {
        for code in ["NO_CLI", "CLI_VERSION", "CLI_PATH", "MIGRATION"] {
            let s = View {
                l,
                setup: true,
                msg: code,
                ..View::default()
            };
            let hint = next_step(l, code).unwrap();
            assert_eq!(s.spoken(), format!("{}\n{hint}", tr(l, code)));
        }
        let s = View {
            l,
            setup: true,
            data: json!({"recovery":true,"token":"x","settingsOnly":true}),
            ..View::default()
        };
        assert!(s.spoken().starts_with(tr(l, "recoverReady")));
        assert!(s.spoken().contains(tr(l, "recoverExpiredHint")));
    }
}
#[test]
fn main_text_includes_hints_and_open_details() {
    for l in 0..5 {
        let mut s = View {
            l,
            data: json!({"enabled":true,"blocked":"NO_CLI","cli":"codex-cli 0.163.0"}),
            ..View::default()
        };
        let closed = s.spoken();
        assert!(closed.starts_with(&s.tooltip()));
        assert!(closed.contains(next_step(l, "NO_CLI").unwrap()));
        assert_eq!(closed.matches(tr(l, "NO_CLI")).count(), 1);
        assert!(!closed.contains(tr(l, "errorCode")));
        s.details = true;
        let opened = s.spoken();
        assert!(opened.contains(&format!("{} NO_CLI", tr(l, "errorCode"))));
        assert!(opened.contains("Codex CLI 0.163.0"));

        s.data = sample();
        s.data["blocked"] = json!("CLI_PATH");
        let kept = s.spoken();
        assert!(kept.starts_with(&s.tooltip()));
        assert!(kept.contains(tr(l, "expires")));
        assert!(kept.contains(next_step(l, "CLI_PATH").unwrap()));
        assert!(kept.lines().all(|line| !line.trim().is_empty()));
    }
}
