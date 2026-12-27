use super::*;

fn rewind(io: &mut Fake) {
    io.pass(240);
    io.ms -= 500;
}

#[test]
fn rollback_across_start_discards_the_client_and_waits_only_until_due() {
    for step in ["INDETERMINATE", "before_write"] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let start = (f.job.t - 300) * 1000;
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
            .on(step, rewind)
            .on("wait", |_| {})
            .on("wait", move |io| {
                assert_eq!((io.ms, io.spent), (start - 260, 240));
                assert!(lock(&state("controller.lock").unwrap()).is_ok());
                assert_eq!(job().data["execution"]["provisional"], true);
            });
        io.ms = start;
        conclude(&mut io, &mut locked.job).unwrap();
        assert_eq!(io.sessions, [2], "{step}");
        assert!(io.hooks.is_empty());
        assert_eq!((io.ms, io.spent), (start, 500));
        assert_eq!((io.count("sample"), io.count("list")), (3, 2));
        for check in ["history", "check_pin", "INDETERMINATE", "policy"] {
            assert_eq!(io.count(check), 2, "{check}");
        }
        assert_eq!(
            io.count("before_write"),
            1 + usize::from(step == "before_write")
        );
        recorded(&f, "SUCCEEDED", None, "postDispatch");
        drop(locked);
        restart_never_sends(&f);
    }
}

#[test]
fn rollback_does_not_preserve_consent_or_extend_the_deadline() {
    for code in [
        "CANCELLED",
        "BLOCKED",
        "ACCOUNT",
        "CLI_CHANGED",
        REMOVED,
        "TIME",
    ] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = Fake::new(&f, vec![])
            .on("before_write", rewind)
            .on("wait", |_| {})
            .on("wait", move |io| match code {
                "CANCELLED" => job().cancel().unwrap(),
                "BLOCKED" => {
                    let mut p = stored().unwrap();
                    p["blocked"] = json!({"code":"ACCOUNT"});
                    store(&mut p).unwrap();
                }
                "ACCOUNT" => io.faults.push(("list", code)),
                "CLI_CHANGED" => io.faults.push(("check_pin", code)),
                REMOVED => io.rows = rows("other", job().t),
                // The original 285s expire while corrected time is still 500ms short.
                "TIME" => io.hooks.push(("list", Box::new(|io| io.pass(284_500)))),
                _ => unreachable!(),
            });
        io.ms = (f.job.t - 300) * 1000;
        assert_eq!(conclude(&mut io, &mut locked.job), Err(code));
        assert!(io.keys.is_empty());
        assert_eq!(io.count("refresh_cli"), 0);
        if code == "CANCELLED" {
            assert_eq!(io.count("open"), 1);
            recorded(&f, "DISARMED", Some("PAUSED"), "preDispatch");
        } else {
            recorded(&f, "FAILED", Some(code), "preDispatch");
        }
    }
}

#[test]
fn rollback_preserves_the_next_slot_and_both_same_key_replays() {
    for step in ["INDETERMINATE", "before_write"] {
        for lost in [false, true] {
            let f = Fixture::new(3600);
            let replies = if lost {
                vec![Err("LOST"), Err("LOST"), Ok(Outcome::Success)]
            } else {
                vec![Ok(Outcome::Empty), Ok(Outcome::Success)]
            };
            let mut io = Fake::new(&f, replies)
                .on(step, |_| {})
                .on(step, rewind)
                .on("write", |_| {})
                .on("write", move |io| {
                    assert_eq!(io.spent, if lost { 2_500 } else { 15_500 });
                });
            let start = f.job.t - 300;
            io.ms = start * 1000;
            conclude(&mut io, &mut job()).unwrap();
            if lost {
                assert_eq!(io.times, [start, start + 2, start + 6]);
                assert_eq!(io.spent, 6_500);
            } else {
                assert_eq!(io.times, [start, start + 15]);
            }
            assert!(io.keys.iter().all(|key| *key == io.keys[0]));
            recorded(&f, "SUCCEEDED", None, "postDispatch");
            restart_never_sends(&f);
        }
    }
}

#[test]
fn rollback_never_resets_the_replay_limit_or_erases_an_earlier_loss() {
    for pause in [false, true] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Err("LOST"), Err("LOST"), Err("LOST")])
            .on("before_write", |_| {})
            .on("before_write", rewind)
            .on("before_write", move |_| {
                if pause {
                    job().cancel().unwrap();
                }
            });
        let code = if pause { "CANCELLED" } else { "LOST" };
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!(io.keys.len(), if pause { 1 } else { 3 });
        assert!(io.hooks.is_empty());
        recorded(&f, "INDETERMINATE", Some(code), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn a_slow_probe_must_not_displace_the_last_regular_check() {
    // The PC is 38s fast. From the last trigger, five failed probes end at
    // T-48s. The regular 30s wait lands just after recovery at T-18.5s.
    for slow_ms in [26_000, 27_000] {
        for late_start in [false, true] {
            let f = Fixture::new(3600);
            let end = f.job.t * 1000;
            let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
                .on("open", |io| io.pass(1000))
                .on("list", |io| io.pass(800));
            io.local_skew = 38;
            io.ms = end - 83_000;
            assert_eq!(io.local(), f.job.t - 45);
            if late_start {
                // Control: start at T-46s, where an extra probe would run.
                // A 27s failure plus 2s backoff leaves only 2s for preparation.
                io.pass(37_000);
            }
            for _ in 0..8 {
                io = io.on("sample", move |io| {
                    let at = io.ms - end;
                    if at < -18_500 {
                        io.pass(if at < -48_000 { 5000 } else { slow_ms });
                        io.faults.push(("sample", "TIME"));
                    } else {
                        io.pass(100);
                    }
                });
            }
            conclude(&mut io, &mut job()).unwrap();
            assert_eq!(io.count("sample"), if late_start { 3 } else { 7 });
            if late_start && slow_ms == 27_000 {
                assert!(io.keys.is_empty());
                assert_eq!(io.ms, end - 15_000);
                recorded(&f, "NO_ACTION", Some("CUTOFF"), "preDispatch");
            } else {
                assert_eq!(io.times, [f.job.t - 16]);
                assert_eq!(io.spent, 67_000);
                recorded(&f, "SUCCEEDED", None, "postDispatch");
            }
        }
    }
}
