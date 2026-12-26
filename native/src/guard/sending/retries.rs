use super::*;

#[test]
fn only_transient_reads_can_repeat_a_handover() {
    for code in ["TIME", "LOST", "RPC", "COMMAND", "BUSY"] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
            .fail("open", "CLI_CHANGED", 2)
            .fail("refresh_cli", code, 1);
        io.replacement = Some(json!({"codexVersion":"updated"}));
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!((io.count("refresh_cli"), io.count("commit")), (2, 2));
        assert_eq!(io.times, [f.job.t - 298]);
        assert_eq!(stored().unwrap()["approvedCli"]["codexVersion"], "updated");
        restart_never_sends(&f);

        // The same error in the second write must not restart inspection.
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![])
            .fail("open", "CLI_CHANGED", 2)
            .on("commit", |_| {})
            .on("commit", move |io| io.faults.push(("commit", code)));
        io.replacement = Some(json!({"codexVersion":"updated"}));
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("refresh_cli"), io.count("commit")), (1, 2));
        assert_eq!((io.count("consume"), io.count("sleep")), (0, 0));
        let blocked = resolve_cli_change(stored().unwrap()).unwrap();
        assert_eq!(blocked["blocked"]["code"], "CLI_CHANGED");
        assert!(!Job::from(&blocked).unwrap().unwrap().armed());
    }
    for code in [
        "SIGNATURE",
        "LOGIN",
        "ACCOUNT",
        "TARGET",
        "RPC_REJECTED",
        "SCHEMA",
        "JOB",
        "READ",
        "WRITE",
    ] {
        let f = Fixture::new(3600);
        let mut io =
            Fake::new(&f, vec![])
                .fail("open", "CLI_CHANGED", 2)
                .fail("refresh_cli", code, 1);
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("refresh_cli"), io.count("sleep")), (1, 0));
        assert!(io.keys.is_empty());
        restart_never_sends(&f);
    }
}

#[test]
fn corrected_start_allows_recovery_even_after_the_local_cutoff() {
    for skew in [-180, -120, 0, 120, 180] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).until("list", "LOST", f.job.t - 90);
        io.local_skew = skew;
        io.ms -= skew * 1000;
        assert_eq!(io.local(), f.job.t - 525);
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.times.len(), 1);
        assert!((f.job.t - 90..f.job.t - 15).contains(&io.times[0]));
        assert!(io.elapsed() < MAX_RUN);
        restart_never_sends(&f);
    }
}

#[test]
fn expired_sample_after_verified_correction_uses_monotonic_time() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).on("list", |io| {
        io.pass(180_000);
        io.faults.push(("list", "LOST"));
        io.faults.extend([("current", "TIME"); 9]);
    });
    io.ms -= 180_000;
    io.local_skew = 180;
    conclude(&mut io, &mut job()).unwrap();
    assert_eq!(io.times, [f.job.t - 118]);
    assert!(io.local() > f.job.t);
}

#[test]
fn frozen_verified_clock_bounds_wait_and_backoff_without_sending() {
    for freeze_at_start in [true, false] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![])
            .until("list", "LOST", f.job.t)
            .on("list", |io| io.frozen = true);
        io.ms -= 180_000;
        io.frozen = freeze_at_start;
        let code = if freeze_at_start { "TIME" } else { "LOST" };
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!(io.elapsed(), MAX_RUN);
        assert!(io.keys.is_empty());
        restart_never_sends(&f);
    }
}

#[test]
fn adjacent_empty_slots_share_only_one_verified_connection() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, (0..19).map(|_| Ok(Outcome::Empty)).collect());
    conclude(&mut io, &mut job()).unwrap();
    assert_eq!(
        (io.count("open"), io.count("list"), io.count("consume")),
        (10, 19, 19)
    );
    // Recheck all 19 after listing, and the nine retained clients before it.
    assert_eq!((io.count("sample"), io.count("check_pin")), (20, 28));
    for (n, &at) in io.times.iter().enumerate() {
        assert_eq!(at, f.job.t - 300 + 15 * n as i64);
        assert_eq!(io.sessions[n], 1 + n / 2);
        assert_eq!(io.keys[n], io.keys[0]);
    }
    restart_never_sends(&f);
}

#[test]
fn cached_client_is_discarded_on_disconnect_slow_response_or_replay() {
    for step in ["list", "slow", "resume", "jump", "replay"] {
        let f = Fixture::new(3600);
        let first = if step == "replay" {
            Err("LOST")
        } else {
            Ok(Outcome::Empty)
        };
        let mut io =
            Fake::new(&f, vec![first, Ok(Outcome::Success)]).on("consume", move |io| match step {
                "list" => io.faults.push(("list", "LOST")),
                "slow" => io.pass(16_000),
                "resume" => io.hooks.push(("sample", Box::new(|io| io.pass(6_000)))),
                "jump" => io.ms += 26_000,
                _ => (),
            });
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.sessions, [1, 2]);
        assert_eq!(io.keys[0], io.keys[1]);
        assert_eq!(io.count("list"), if step == "list" { 3 } else { 2 });
        restart_never_sends(&f);
    }
}

#[test]
fn reused_session_revalidates_identity_account_target_and_cutoff() {
    for code in ["CLI_CHANGED", "ACCOUNT", "TARGET", "CUTOFF"] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty)]).on("consume", move |io| match code {
            "CLI_CHANGED" => io.faults.push(("check_pin", code)),
            "ACCOUNT" => io.faults.push(("list", code)),
            "TARGET" => io.rows = rows("other", job().t),
            "CUTOFF" => io.hooks.push(("list", Box::new(|io| io.pass(270_000)))),
            _ => unreachable!(),
        });
        let result = conclude(&mut io, &mut job());
        assert_eq!(result, if code == "CUTOFF" { Ok(()) } else { Err(code) });
        assert_eq!((io.count("open"), io.count("consume")), (1, 1));
        assert_eq!(io.count("refresh_cli"), 0);
        restart_never_sends(&f);
    }
}

#[test]
fn clock_rollback_cannot_repeat_an_empty_slot_or_advance_a_replay() {
    for (first, delay) in [(Ok(Outcome::Empty), 15), (Err("LOST"), 2)] {
        let f = Fixture::new(3600);
        let mut io =
            Fake::new(&f, vec![first, Ok(Outcome::Success)]).on("consume", |io| io.ms -= 15_000);
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.times, [f.job.t - 300, f.job.t - 300 + delay]);
        assert_eq!(io.sessions, [1, 2]);
        assert_eq!(io.keys[0], io.keys[1]);
    }
}
