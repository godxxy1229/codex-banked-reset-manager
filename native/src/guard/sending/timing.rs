use super::*;

#[test]
fn clock_expiry_at_the_reply_preserves_the_last_slot_and_replay() {
    for lost in [false, true] {
        for fault in ["none", "current", "wait"] {
            let f = Fixture::new(3600);
            let mut locked = f.wait(Duration::ZERO).unwrap();
            let first = if lost {
                Err("LOST")
            } else {
                Ok(Outcome::Empty)
            };
            let reply = f.job.t - if lost { 19 } else { 32 };
            let expired = fault == "current";
            let mut io = Fake::new(&f, vec![first, Ok(Outcome::Success)])
                .on("open", move |io| io.pass(if expired { 0 } else { 1000 }))
                .on("list", |io| io.pass(28_000))
                .on("allowed", |_| {})
                .on("allowed", move |io| {
                    io.pass(if expired { 21_000 } else { 20_000 })
                })
                .on("consume", move |io| {
                    assert_eq!(io.ms, (reply - 11) * 1000);
                    io.pass(11_000);
                    if expired {
                        io.outage = Some(("current", "TIME", (reply + 60) * 1000));
                        io.hooks.push(("sample", Box::new(|io| io.outage = None)));
                    } else if fault == "wait" {
                        io.faults.push(("wait", "TIME"));
                    }
                });
            io.ms = (reply - 60) * 1000;
            conclude(&mut io, &mut locked.job).unwrap();
            assert_eq!(io.ms, (reply + 2) * 1000);
            assert_eq!(io.count("sleep"), if fault == "none" { 0 } else { 8 });
            assert_eq!(io.times, [reply - 11, reply + 2]);
            assert_eq!(io.keys[0], io.keys[1]);
            recorded(&f, "SUCCEEDED", None, "postDispatch");
            drop(locked);
            restart_never_sends(&f);
        }
    }
}

#[test]
fn replay_wait_preserves_milliseconds_and_requires_monotonic_elapsed_time() {
    for fraction in [0, 900, 999] {
        for fault in ["none", "current", "jump"] {
            let f = Fixture::new(3600);
            let mut io = Fake::new(&f, vec![Err("LOST"), Err("LOST"), Ok(Outcome::Success)]);
            io.ms = (f.job.t - 45) * 1000 + fraction;
            for delay in [2_000, 4_000] {
                io = io.on("consume", move |io| {
                    let replied = io.spent;
                    if fault == "current" {
                        io.faults.push(("current", "TIME"));
                    } else if fault == "jump" {
                        io.hooks.push(("wait", Box::new(|io| io.ms += 5_000)));
                    }
                    io.hooks.push((
                        "write",
                        Box::new(move |io| {
                            assert_eq!(io.spent - replied, delay);
                        }),
                    ));
                });
            }
            conclude(&mut io, &mut job()).unwrap();
            assert!(io.hooks.is_empty());
            assert_eq!(io.spent, 6_000);
            assert_eq!(io.keys.len(), 3);
            assert!(io.keys.iter().all(|key| *key == io.keys[0]));
        }
    }
}

#[test]
fn neither_clock_can_extend_the_first_fractional_budget() {
    for step in ["list", "before_write"] {
        for (elapsed, wall) in [(99, 99), (99, 100), (100, 99), (150, -50)] {
            let f = Fixture::new(3600);
            let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).on(step, move |io| {
                io.pass(elapsed);
                io.ms += wall - elapsed;
            });
            io.ms = (f.job.t - 15) * 1000 - 100;
            let result = conclude(&mut io, &mut job());
            let open = elapsed < 100 && wall < 100;
            assert_eq!(io.keys.len(), usize::from(open), "{step} {elapsed} {wall}");
            if open {
                assert_eq!(result, Ok(()));
                recorded(&f, "SUCCEEDED", None, "postDispatch");
            } else if wall >= 100 {
                recorded(&f, "NO_ACTION", Some("CUTOFF"), "preDispatch");
            } else {
                assert_eq!(result, Err("TIME"));
                recorded(&f, "FAILED", Some("TIME"), "preDispatch");
            }
            restart_never_sends(&f);
        }
    }
}

impl Fake {
    // Delay the same step on the second request.
    fn delay_second(self, step: &'static str, ms: i64) -> Self {
        if step == "check_pin" {
            // First client after listing, then the reused client's pre-list check.
            return self
                .on(step, |_| {})
                .on(step, |_| {})
                .on(step, move |io| io.pass(ms));
        }
        if step == "permit" {
            return self.on("policy", |_| {}).on("policy", move |io| {
                io.hooks.push(("current", Box::new(|_| {})));
                io.hooks.push((
                    "current",
                    Box::new(move |io| {
                        assert_eq!(lock(&state("controller.lock").unwrap()).err(), Some("BUSY"));
                        io.pass(ms);
                    }),
                ));
            });
        }
        self.on(step, |_| {}).on(step, move |io| io.pass(ms))
    }
}

#[test]
fn late_start_can_recover_after_a_failed_first_sample() {
    for skew in [-180, -120, 0, 120, 180] {
        for failed in [0, 1, 3] {
            let f = Fixture::new(3600);
            let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).fail("sample", "TIME", failed);
            // The PC shows 30 seconds to expiry. Each failed check takes 18s.
            io.local_skew = skew;
            io.ms = (f.job.t - 30 - skew) * 1000;
            for _ in 0..failed {
                io = io.on("sample", |io| io.pass(18_000));
            }
            conclude(&mut io, &mut job()).unwrap();
            let should_send = skew > 0 || (skew == 0 && failed == 0);
            assert_eq!(
                io.keys.len(),
                usize::from(should_send),
                "skew={skew} failures={failed}"
            );
            assert_eq!(io.count("open"), io.keys.len());
            assert_eq!(io.count("sample"), failed + 1 + io.keys.len());
            if should_send {
                assert!(window(f.job.t, io.times[0]));
                recorded(&f, "SUCCEEDED", None, "postDispatch");
            } else {
                recorded(&f, "NO_ACTION", Some("CUTOFF"), "preDispatch");
            }
            restart_never_sends(&f);
        }
    }
}

#[test]
fn a_long_first_outage_can_recover_after_the_nominal_cutoff() {
    for skew in [-180, -120, 0, 120, 180] {
        let f = Fixture::new(3600);
        let mut io =
            Fake::new(&f, vec![Ok(Outcome::Success)]).until("sample", "TIME", f.job.t - 70);
        io.local_skew = skew;
        io.ms -= skew * 1000;
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.keys.len(), 1);
        assert!((f.job.t - 70..f.job.t - 15).contains(&io.times[0]));
        assert!(io.elapsed() < MAX_RUN);
        assert_eq!(io.elapsed() > WAIT_LIMIT, skew > 0);
    }
}

#[test]
fn no_reading_never_opens_a_client_or_renews_the_wait() {
    for (local_left, frozen, expected) in [
        (525, false, 690),
        (30, false, 195),
        (30, true, 195),
        (15, true, 180),
        (-164, false, 1),
        (-165, false, 0),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![]).until("sample", "TIME", i64::MAX / 1000);
        io.ms = (f.job.t - local_left) * 1000;
        io.frozen = frozen;
        assert_eq!(conclude(&mut io, &mut job()), Err("TIME"));
        assert_eq!(io.elapsed(), Duration::from_secs(expected));
        assert_eq!((io.count("open"), io.count("INDETERMINATE")), (0, 0));
        recorded(&f, "FAILED", Some("TIME"), "preDispatch");
    }
}

#[test]
fn resume_before_the_first_reading_rechecks_the_corrected_cutoff() {
    for step in ["sample", "current"] {
        for left in [16, 15, 14] {
            let f = Fixture::new(3600);
            let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
                .fail(step, "TIME", 1)
                .on("sleep", move |io| io.pass((150 - left) * 1000 - 250));
            io.local_skew = 120;
            io.ms = (f.job.t - 150) * 1000;
            conclude(&mut io, &mut job()).unwrap();
            assert_eq!(io.count("sleep"), 1);
            assert_eq!(io.count("open"), usize::from(left > 15));
            assert_eq!(io.times.len(), io.count("open"));
            assert_eq!(io.ms / 1000, f.job.t - left);
        }
    }
}

#[test]
fn dispatch_lock_released_after_local_cutoff_still_requires_verified_time() {
    for skew in [0, 120, 180] {
        let f = Fixture::new(10);
        let mut locked = f.after(|| ()).unwrap();
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
            .fail("sample", "TIME", 1)
            .on("sample", |io| io.pass(18_000));
        io.local_skew = skew;
        io.ms = (f.job.t - 10 - skew) * 1000;
        conclude(&mut io, &mut locked.job).unwrap();
        assert_eq!(io.keys.len(), usize::from(skew > 0));
        assert!(io.times.iter().all(|&at| window(f.job.t, at)));
        drop(locked);
        restart_never_sends(&f);
    }
}

#[test]
fn admission_delay_and_clock_rollback_cannot_restart_the_run_limit() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![]).on("list", |io| {
        io.frozen = true;
        io.pass(190_000);
    });
    io.local_skew = 180;
    io.pass(500_000); // Spent obtaining the locks and verifying the task.
    io.ms -= 210_000; // Correct the fast PC after a 30s backward jump.
    assert_eq!(conclude(&mut io, &mut job()), Err("TIME"));
    assert_eq!(io.elapsed(), MAX_RUN);
    assert!(window(f.job.t, io.ms / 1000));
    assert_eq!(io.count("INDETERMINATE"), 0);
}

#[test]
fn later_readings_cannot_extend_the_first_verified_deadline() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![])
        .on("list", |io| io.ms -= 120_000)
        .until("list", "LOST", f.job.t);
    io.ms = (f.job.t - 30) * 1000;
    io.local_skew = 120;
    assert_eq!(conclude(&mut io, &mut job()), Err("LOST"));
    assert_eq!(io.elapsed(), Duration::from_secs(15));
    assert!(io.count("list") > 1);
    assert!(io.keys.is_empty());
    recorded(&f, "FAILED", Some("LOST"), "preDispatch");
}

#[test]
fn a_slow_list_uses_a_fresh_connection_at_twenty_seconds() {
    for (opening, ms) in [
        (0, 0),
        (0, 4_999),
        (0, 5_000),
        (3_000, 5_000),
        (0, 6_000),
        (0, 16_000),
        (0, 28_000),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty), Ok(Outcome::Success)])
            .on("open", move |io| io.pass(opening))
            .delay_second("list", ms);
        conclude(&mut io, &mut job()).unwrap();
        let extra = usize::from(ms >= 5_000);
        assert_eq!(io.sessions, [1, 1 + extra], "list delay={ms}ms");
        assert_eq!(io.count("list"), 2 + extra);
        assert_eq!(io.count("INDETERMINATE"), 2);
        assert_eq!(io.times[1], f.job.t - 285 + ms / 1000);
        assert_eq!(io.keys[0], io.keys[1]);
        restart_never_sends(&f);
    }
}

#[test]
fn a_corrected_jump_during_listing_skips_the_missed_slot() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, (0..18).map(|_| Ok(Outcome::Empty)).collect())
        .on("list", |_| {})
        .on("list", |io| io.ms += 15_000);
    conclude(&mut io, &mut job()).unwrap();
    assert_eq!(io.sessions[..2], [1, 2]);
    assert_eq!(io.times.len(), 18);
    assert_eq!(io.times[0], f.job.t - 300);
    for (i, at) in io.times[1..].iter().enumerate() {
        assert_eq!(*at, f.job.t - 270 + 15 * i as i64);
    }
    assert!(io.keys.iter().all(|key| *key == io.keys[0]));
    recorded(&f, "NO_ACTION", Some("NOTHING_TO_RESET"), "postDispatch");
}

#[test]
fn reuse_expires_during_validation_save_or_final_consent() {
    for step in [
        "check_pin",
        "INDETERMINATE",
        "policy",
        "before_write",
        "permit",
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty), Ok(Outcome::Success)])
            .delay_second(step, 5_000)
            .on("open", |_| {})
            .on("open", |_| {
                // Revalidation must not hold the abandoned send permit.
                assert!(lock(&state("controller.lock").unwrap()).is_ok());
            });
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.sessions, [1, 2], "{step}");
        assert_eq!(io.count("list"), 3);
        assert_eq!(
            io.count("INDETERMINATE"),
            if step == "check_pin" { 2 } else { 3 }
        );
        assert_eq!(io.times[1] - io.times[0], 20);
        assert_eq!(io.keys[0], io.keys[1]);
        restart_never_sends(&f);
    }
}

#[test]
fn a_replacement_must_validate_its_own_identity_and_list() {
    for code in ["CLI_CHANGED", "ACCOUNT", "TARGET", "CANCELLED"] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty)])
            .delay_second("list", 6_000)
            .on("open", |_| {})
            .on("open", move |io| match code {
                "CLI_CHANGED" => io.faults.push(("open", code)),
                "ACCOUNT" => io.faults.push(("list", code)),
                "TARGET" => io.rows = rows("other", job().t),
                "CANCELLED" => job().cancel().unwrap(),
                _ => unreachable!(),
            });
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("open"), io.count("refresh_cli")), (2, 0));
        assert_eq!(io.sessions, [1]);
        recorded(&f, "NO_ACTION", Some(code), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn no_replacement_work_or_send_past_the_cutoff() {
    for step in ["list", "open", "policy", "before_write", "permit"] {
        let f = Fixture::new(3600);
        let io = Fake::new(&f, vec![Ok(Outcome::Empty)]);
        let mut io = if step == "open" {
            io.delay_second("list", 6_000).delay_second("open", 9_000)
        } else {
            io.delay_second(step, 15_000)
        };
        io.ms = (f.job.t - 45) * 1000;
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.local(), f.job.t - 15);
        assert_eq!(io.count("open"), 1 + usize::from(step == "open"));
        assert_eq!(io.count("list"), 2);
        assert_eq!(io.sessions, [1]);
        recorded(&f, "NO_ACTION", Some("NOTHING_TO_RESET"), "postDispatch");
    }
}

#[test]
fn a_lost_response_on_the_replacement_keeps_the_same_two_replays() {
    for last in [Err("LOST"), Ok(Outcome::Empty)] {
        let f = Fixture::new(3600);
        let code = if last.is_err() { "LOST" } else { "UNCONFIRMED" };
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty), Err("LOST"), Err("LOST"), last])
            .delay_second("list", 6_000);
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!(io.sessions, [1, 2, 3, 4]);
        assert!(io.keys.iter().all(|key| *key == io.keys[0]));
        let first = f.job.t - 300;
        assert_eq!(io.times, [first, first + 21, first + 23, first + 27]);
        recorded(&f, "INDETERMINATE", Some(code), "postDispatch");
        restart_never_sends(&f);
    }
}
