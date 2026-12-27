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

fn area(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn only_an_unreachable_caption_moves_to_the_nearest_work_area() {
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
        for pixels in s.px(1)..s.px(EXPANDED + 40) {
            let room = logical_room(pixels, scale);
            assert!(s.px(room) <= pixels, "{scale} {pixels}");
            assert!(s.px(room + 1) > pixels, "{scale} {pixels}");
        }
        assert_eq!(logical_room(-50, scale), 1);
    }
}
#[test]
fn opening_details_fits_the_outer_frame_above_the_current_taskbar() {
    for scale in SCALES {
        for (top, bottom) in [(0, 1032), (-1080, -48), (72, 1080), (1080, 1800)] {
            let work = RECT {
                left: -1920,
                top,
                right: 0,
                bottom,
            };
            let s = open(scale, unsafe { available(Some(work), scale).0 });
            let frame = |height| {
                let mut r = s.rect(0, 0, W, height);
                assert_ne!(
                    unsafe { AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, scale as _) },
                    0
                );
                r.bottom - r.top
            };
            let compact = COMPACT.min(s.room);
            let y = bottom - frame(compact) - 3;
            let height = frame(s.target());
            assert!(height <= bottom - top);
            if scale == 96 && bottom == 1032 {
                assert_eq!(y + height, 1263);
            }
            let fitted = fit_top(y, height, work);
            if compact < s.target() {
                assert_eq!(fitted + height, bottom);
            }
            assert!(fitted >= top);
            assert_eq!(fit_top(fitted, height, work), fitted);
            assert_eq!(fit_top(top, height, work), top);
            assert_eq!(fit_top(top - 1, height, work), top);
            // Each animation frame and an immediate open reach the same position.
            let mut animated = y;
            for current in compact..=s.target() {
                let outer = frame(current);
                animated = fit_top(animated, outer, work);
                assert!(animated >= top && animated + outer <= bottom);
            }
            assert_eq!(animated, fitted);
        }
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
    // Fixed 200% geometry, including a 96 px taskbar and a 71 px frame.
    for height in [768, 720] {
        let pixels = height - 96 - 71;
        let s = open(192, logical_room(pixels, 192));
        assert!(
            s.px(s.target()) <= pixels,
            "{height} px at 200% leaves {pixels} client pixels"
        );
    }
}
#[test]
fn compact_and_setup_keep_their_size_when_they_fit() {
    let mut s = open(192, MIN_ROOM);
    s.details = false;
    assert_eq!((s.target(), s.overflow()), (COMPACT, 0));
    s.setup = true;
    assert_eq!((s.target(), s.overflow()), (200, 0));
}
// Match MoveWindow, which scales the origin and the size independently.
fn button(s: &View, id: i32) -> RECT {
    let (x, y, w, h) = match id {
        1 => (18, s.main_y(), 203, 43),
        2 => (231, s.main_y(), 203, 43),
        3 if s.setup => (18, 83, 145, 31),
        8 if s.setup => (163, 83, 126, 31),
        6 if s.setup => (289, 83, 145, 31),
        3 => (321, 142, 112, 34),
        4 => (18, 390, 203, 39),
        5 => (231, 390, 203, 39),
        8 => (12, 432, 128, 39),
        6 => (140, 432, 148, 39),
        7 => (288, 432, 146, 39),
        _ => unreachable!(),
    };
    let offset = if s.setup || id < 4 {
        s.header_offset()
    } else {
        s.detail_offset()
    };
    let top = s.px(y - offset);
    RECT {
        left: s.px(x),
        top,
        right: s.px(x) + s.px(w),
        bottom: top + s.px(h),
    }
}

// Existing single-monitor checks expect a destination only if focus must move.
fn reveal_target(s: &View, id: i32, r: RECT, client: RECT) -> Option<i32> {
    focus_target(s, id, r, client, &[client]).filter(|&y| y != s.scroll)
}

fn split(client: RECT, seam: i32) -> [RECT; 2] {
    [
        area(0, 0, seam, client.bottom),
        area(seam, 0, client.right, client.bottom),
    ]
}

#[test]
fn adjacent_displays_share_buttons_but_never_bridge_a_gap() {
    let s = open(96, EXPANDED);
    let client = s.rect(0, 0, W, s.target());
    let [left, right] = split(client, 260);
    let pause = button(&s, 2);
    let details = button(&s, 3);
    for r in [pause, details] {
        assert!(!covered(r, &[left]));
        assert!(covered(r, &[left, right]));
    }
    let gap = RECT { left: 261, ..right };
    assert!(!covered(pause, &[left, gap]));
    assert!(covered(details, &[left, gap]));
    let top = area(260, 0, W, 210);
    let bottom = RECT { top: 210, ..right };
    assert!(covered(pause, &[bottom, left, top]));
    assert!(!covered(
        pause,
        &[top, left, left, RECT { top: 211, ..bottom }]
    ));
    assert_eq!(focus_target(&s, 2, pause, client, &[left, gap]), None);
    assert_eq!(focus_target(&s, 3, details, client, &[left, gap]), Some(0));
}

#[test]
fn distant_and_empty_work_areas_cannot_reveal_a_button() {
    let s = open(192, 276);
    let client = s.rect(0, 0, W, s.target());
    let r = button(&s, 4);
    for top in [i32::MIN, -30_000_000, 30_000_000, i32::MAX - 600] {
        let far = area(0, top, client.right, top + 600);
        assert!(!covered(r, &[far]));
        assert_eq!(focus_target(&s, 4, r, client, &[far]), None);
        assert_eq!(relative_target(&s, 150, client, &[far]), 150);
    }
    let huge = area(i32::MIN, i32::MIN, i32::MAX, i32::MAX);
    let parts = [RECT { right: 0, ..huge }, RECT { left: 0, ..huge }];
    assert!(covered(huge, &parts));
    assert!(!covered(area(-1, 0, 1, 0), &parts));
    assert!(!covered(r, &[]));
    assert_eq!(logical_room(i32::MAX, 96), i32::MAX);
    let shifted = to_client(
        huge,
        POINT {
            x: i32::MAX,
            y: i32::MIN,
        },
    );
    assert_eq!(
        (shifted.left, shifted.right, shifted.top, shifted.bottom),
        (i32::MIN, 0, 0, i32::MAX)
    );
}

#[test]
fn wheel_and_page_reach_each_button_row_in_both_directions() {
    for scale in [120, 144, 168, 192, 209] {
        for pixels in [470, 549, 550, 553] {
            let mut s = open(scale, logical_room(pixels, scale));
            let client = s.rect(0, 0, W, s.target());
            let areas = split(client, s.px(260));
            if (scale, pixels) == (192, 553) {
                assert_eq!(
                    focus_target(&s, 5, button(&s, 5), client, &areas),
                    Some(138)
                );
                assert_eq!(relative_target(&s, 75, client, &areas), 75);
                assert_eq!(relative_target(&s, 1, client, &areas), 1);
            }
            for step in [ROW, wheel_step(120), wheel_step(240), page_target(&s, true)] {
                for direction in [1, -1] {
                    let end = if direction > 0 { s.overflow() } else { 0 };
                    let mut seen = [false; 8];
                    loop {
                        for (i, id) in BUTTON_ORDER.into_iter().enumerate() {
                            let r = button(&s, id);
                            seen[i] |= in_view(&s, id, r, client) && covered(r, &areas);
                        }
                        if s.scroll == end {
                            break;
                        }
                        let next = relative_target(&s, s.scroll + direction * step, client, &areas);
                        assert!(
                            (next - s.scroll) * direction > 0 && next <= s.overflow() && next >= 0
                        );
                        s.scroll = next;
                    }
                    assert_eq!(seen, [true; 8], "{scale} {pixels} {direction} {step}");
                }
            }
        }
    }
}

#[test]
fn taskbar_on_one_display_shortens_only_the_affected_button_range() {
    let mut s = open(168, logical_room(553, 168));
    let client = s.rect(0, 0, W, s.target());
    let [left, mut right] = split(client, s.px(260));
    right.bottom -= s.px(20);
    for (from, down, stop) in [(120, true, 133), (172, false, 139)] {
        s.scroll = from;
        let to = page_target(&s, down);
        assert_eq!(relative_target(&s, to, client, &[client]), to);
        s.scroll = relative_target(&s, to, client, &[left, right]);
        assert_eq!(s.scroll, stop);
        let r = button(&s, 5);
        assert!(in_view(&s, 5, r, client) && covered(r, &[left, right]));
        assert_eq!(focus_target(&s, 5, r, client, &[left, right]), Some(stop));
    }
}

#[test]
fn focus_uses_the_nearer_visible_band_and_preserves_an_existing_stop() {
    let mut s = open(96, 400);
    let client = s.rect(0, 0, W, s.target());
    // Leave one missing pixel inside the right button at (260, 350).
    let areas = [
        area(0, 0, 260, 400),
        area(261, 0, W, 400),
        area(260, 0, 261, 350),
        area(260, 351, 261, 400),
    ];
    for (start, stop) in [(50, 35), (70, 83), (29, 29), (88, 88)] {
        s.scroll = start;
        let r = button(&s, 5);
        assert_eq!(covered(r, &areas), start == stop);
        assert_eq!(focus_target(&s, 5, r, client, &areas), Some(stop));
    }
}

#[test]
fn narrow_work_area_limits_only_the_client_and_keeps_tab_positions_exact() {
    for scale in SCALES {
        let mut s = open(scale, 0);
        let normal = s.px(W);
        for width in [W - 1, W, 618, 769, normal - 1, normal, normal + 1] {
            (s.room, s.width_scale) = client_size(width, 553, scale);
            s.scroll = 0;
            assert_eq!(s.scale, scale);
            assert_eq!(s.width_scale.is_none(), width >= normal || scale == 96);
            assert!((96..=scale).contains(&s.client_scale()));
            let client = s.rect(0, 0, W, s.target());
            assert!(client.right <= width.max(W) && client.bottom <= 553);
            for id in BUTTON_ORDER {
                s.scroll = focus_target(&s, id, button(&s, id), client, &[client]).unwrap();
                assert!(in_view(&s, id, s.button_rect(id).unwrap(), client));
            }
        }
        assert_eq!(s.px(W), normal);
    }
}

#[test]
fn short_work_area_keeps_the_last_row_visible_by_tab_and_at_scroll_end() {
    for scale in [120, 144, 168, 192] {
        for pixels in [470, 549, 550, 553] {
            let mut s = open(scale, logical_room(pixels, scale));
            let mut client = s.rect(0, 0, W, s.target());
            client.bottom = client.bottom.min(pixels);
            let tab = reveal_target(&s, 7, button(&s, 7), client).unwrap_or(0);
            for y in [tab, s.overflow()] {
                s.scroll = y;
                s.clamp_scroll();
                for id in [8, 6, 7] {
                    let r = button(&s, id);
                    assert!(
                        in_view(&s, id, r, client),
                        "{scale} dpi, {pixels} px, id {id}: {}..{}",
                        r.top,
                        r.bottom
                    );
                }
            }
            assert!(s.px(s.target()) <= pixels);
        }
    }
}

#[test]
fn whole_page_reveals_buttons_in_both_directions_even_one_row_at_a_time() {
    for scale in (96..=192).chain([209, 216, 240, 288]) {
        let mut s = open(scale, 0);
        for room in DETAIL_H..MIN_ROOM {
            s.room = room;
            s.scroll = 0;
            let client = s.rect(0, 0, W, s.target());
            assert_eq!((s.target(), s.scroll_top()), (room, 0));
            let order = BUTTON_ORDER.into_iter();
            for id in order.clone().chain(order.rev()) {
                let r = button(&s, id);
                if r.bottom - r.top > client.bottom {
                    assert!(!in_view(&s, id, r, client));
                    assert_eq!(reveal_target(&s, id, r, client), None);
                    continue;
                }
                if let Some(y) = reveal_target(&s, id, r, client) {
                    s.scroll = y;
                    s.clamp_scroll();
                }
                let r = button(&s, id);
                assert!(in_view(&s, id, r, client), "{scale} {room} {id}");
                assert_eq!(reveal_target(&s, id, r, client), None);
            }
            s.scroll = s.overflow();
            assert_eq!(s.header_offset(), s.detail_offset());
            assert!(in_view(&s, 7, button(&s, 7), client), "{scale} {room}");
        }
    }
}

#[test]
fn switching_modes_clamps_the_page_and_keeps_the_header_in_sync() {
    for scale in SCALES {
        let mut s = open(scale, 110);
        s.scroll = s.overflow();
        assert_eq!(strip(&s).top, s.px(178 - s.scroll));
        s.details = false;
        for setup in [false, true] {
            s.setup = setup;
            s.clamp_scroll();
            let client = s.rect(0, 0, W, s.target());
            assert_eq!(s.scroll, s.overflow());
            assert!(in_view(&s, 1, button(&s, 1), client));
            assert!(in_view(&s, 2, button(&s, 2), client));
            assert_eq!(page_target(&s, false), s.scroll - (s.room - ROW));
            s.scroll = reveal_target(&s, 3, button(&s, 3), client).unwrap();
            s.clamp_scroll();
            assert!(in_view(&s, 3, button(&s, 3), client));
            s.scroll = s.overflow();
        }
        s.setup = false;
        s.room = MIN_ROOM;
        s.clamp_scroll();
        assert_eq!((s.scroll, s.header_offset()), (0, 0));
        s.details = true;
        s.scroll = s.overflow();
        assert_eq!(s.scroll_top(), MIN_TOP);
        assert_eq!(s.header_offset(), 0);
        assert_eq!(strip(&s).top, s.px(178));
    }
}

#[test]
fn work_area_edges_limit_both_focus_and_activation() {
    for scale in SCALES {
        let mut s = open(scale, 235);
        let client = s.rect(0, 0, W, s.target());
        let work = RECT {
            left: -s.px(80),
            top: -s.px(32),
            right: client.right + 300,
            bottom: client.bottom + 100,
        };
        for id in [1, 3, 7] {
            s.scroll = if id == 7 { s.overflow() } else { 0 };
            let r = button(&s, id);
            assert!(in_view(&s, id, r, visible_client(client, work)));
            for partial in [
                RECT {
                    left: r.left + 1,
                    ..work
                },
                RECT {
                    right: r.right - 1,
                    ..work
                },
                RECT {
                    top: r.top + 1,
                    ..work
                },
                RECT {
                    bottom: r.bottom - 1,
                    ..work
                },
            ] {
                assert!(!in_view(&s, id, r, visible_client(client, partial)));
            }
        }
        // The desktop can clip an extra physical pixel between logical units.
        let visible = visible_client(
            client,
            RECT {
                top: 1,
                bottom: client.bottom - 1,
                ..work
            },
        );
        for id in [3, 7, 1] {
            s.scroll = reveal_target(&s, id, button(&s, id), visible).unwrap();
            s.clamp_scroll();
            assert!(in_view(&s, id, button(&s, id), visible));
        }
    }
}

#[test]
fn remote_resize_reveals_the_focused_row_across_the_pinning_threshold() {
    let mut s = open(96, EXPANDED);
    for (scale, pixels) in [
        (192, 553),
        (192, 549),
        (120, 470),
        (168, 470),
        (192, 78),
        (96, 488),
    ] {
        s.scale = scale;
        s.room = logical_room(pixels, scale);
        s.clamp_scroll();
        let client = s.rect(0, 0, W, s.target());
        if let Some(y) = reveal_target(&s, 7, button(&s, 7), client) {
            s.scroll = y;
        }
        assert!((0..=s.overflow()).contains(&s.scroll));
        assert!(in_view(&s, 7, button(&s, 7), client));
    }
    assert_eq!(s.scroll, 0);
}

#[test]
fn tab_skips_a_row_that_cannot_be_fully_revealed() {
    let s = open(192, DETAIL_H);
    let client = s.rect(0, 0, W, s.target());
    let reachable = |id| reveal_target(&s, id, button(&s, id), client).is_some();
    assert_eq!(BUTTON_ORDER.into_iter().find(|id| reachable(*id)), Some(3));
    assert!(reachable(7));
    let r = button(&s, 7);
    for clipped in [
        RECT { top: 1, ..client },
        RECT {
            right: r.right - 1,
            ..client
        },
    ] {
        assert_eq!(reveal_target(&s, 7, r, clipped), None);
    }
}

#[test]
fn focus_brings_every_details_button_into_view() {
    for scale in (96..=192).chain([209, 216, 240, 288]) {
        let mut s = open(scale, 0);
        for room in MIN_ROOM..=EXPANDED {
            s.room = room;
            let client = s.rect(0, 0, W, room);
            let top = s.px(s.detail_top());
            assert!(top > s.px(191) + s.px(43));
            if room >= TOP + 40 {
                assert_eq!(s.detail_top(), TOP);
            }
            s.scroll = s.overflow();
            assert!(in_view(&s, 7, button(&s, 7), client), "{scale} {room}");
            s.scroll = 0;
            // Tab into Details, then Shift+Tab back through the upper row.
            for id in [4, 5, 8, 6, 7, 6, 8, 5, 4] {
                if let Some(y) = reveal_target(&s, id, button(&s, id), client) {
                    s.scroll = y;
                    s.clamp_scroll();
                }
                let r = button(&s, id);
                assert!(
                    r.top >= top && r.bottom <= client.bottom,
                    "{scale} {room} {id}"
                );
                assert!(in_view(&s, id, r, client));
                assert_eq!(reveal_target(&s, id, r, client), None);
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
fn page_up_cannot_leave_focus_on_a_sliver_of_uninstall() {
    for scale in SCALES.into_iter().chain([209]) {
        let mut s = open(scale, 433);
        let client = s.rect(0, 0, W, s.target());
        s.scroll = reveal_target(&s, 7, button(&s, 7), client).unwrap();
        s.clamp_scroll();
        assert!(in_view(&s, 7, button(&s, 7), client));

        s.scroll = page_target(&s, false);
        s.clamp_scroll();
        let r = button(&s, 7);
        assert!(r.top < client.bottom && r.bottom > client.bottom);
        assert!(
            !in_view(&s, 7, r, client),
            "{scale} dpi, {} px visible",
            client.bottom - r.top
        );
        if scale == 209 {
            // A real client edge can also cut through a nominally visible row.
            s.room = EXPANDED;
            assert_eq!(r.bottom - r.top, 85);
            assert!(!in_view(
                &s,
                7,
                r,
                RECT {
                    bottom: r.top + 51,
                    ..client
                }
            ));
        }
    }
}

#[test]
fn paging_or_wheeling_past_either_edge_moves_focus_without_undoing_the_scroll() {
    for scale in SCALES {
        for (id, room, down) in [(4, 320, true), (7, 433, false)] {
            let mut s = open(scale, room);
            let client = s.rect(0, 0, W, room);
            let start = reveal_target(&s, id, button(&s, id), client).unwrap();
            for wheel in [false, true] {
                s.scroll = start;
                s.clamp_scroll();
                assert!(in_view(&s, id, button(&s, id), client));
                s.scroll = if wheel {
                    s.scroll - wheel_step(if down { -120 } else { 120 })
                } else {
                    page_target(&s, down)
                };
                s.clamp_scroll();
                let r = button(&s, id);
                let top = s.px(s.detail_top());
                if down {
                    assert!(r.top < top && r.bottom > top);
                } else {
                    assert!(r.top < client.bottom && r.bottom > client.bottom);
                }
                let usable = |id| in_view(&s, id, button(&s, id), client);
                assert!(!usable(id));
                assert_eq!(fallback(usable), Some(3));
                assert_eq!(landing(id, false, usable), Some(3));
                assert!(reveal_target(&s, id, r, client).is_some());
            }
        }
    }
}

#[test]
fn full_buttons_are_usable_but_even_one_pixel_of_clipping_blocks_activation() {
    for scale in SCALES {
        let mut s = open(scale, 320);
        let client = s.rect(0, 0, W, s.target());
        let top = s.px(TOP);
        let r = RECT {
            left: 0,
            top,
            right: client.right,
            bottom: client.bottom,
        };
        assert!(in_view(&s, 4, r, client));
        for clipped in [
            RECT { top: top - 1, ..r },
            RECT {
                bottom: r.bottom + 1,
                ..r
            },
            RECT { left: -1, ..r },
            RECT {
                right: r.right + 1,
                ..r
            },
            RECT {
                top: top - s.px(39),
                bottom: top + 1,
                ..r
            },
            RECT { bottom: top, ..r },
        ] {
            assert!(!in_view(&s, 4, clipped, client));
        }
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
