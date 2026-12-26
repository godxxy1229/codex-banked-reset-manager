use super::*;

#[test]
fn only_the_immediate_post_admission_history_scan_is_reused() {
    for failure in ["none", "sample", "open", "list", "handover"] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]);
        // Mirror prepare's full check under both locks.
        io.allowed(&locked.job, true, History::Scan).unwrap();
        match failure {
            "none" => (),
            "sample" => io.faults.push(("sample", "TIME")),
            "handover" => {
                io.faults.push(("open", "CLI_CHANGED"));
                io.replacement = Some(json!({"codexVersion":"updated"}));
            }
            step => io.faults.push((step, "LOST")),
        }
        conclude(&mut io, &mut locked.job).unwrap();
        assert_eq!(io.count("history"), if failure == "none" { 2 } else { 3 });
        assert_eq!(io.count("allowed"), io.count("history") + 1);
        assert_eq!(io.keys.len(), 1);
    }
}

#[test]
fn admission_never_replaces_policy_cancellation_or_final_history_checks() {
    for code in ["CANCELLED", "BLOCKED", "EXTRA_JOB"] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = Fake::new(&f, vec![]);
        io.allowed(&locked.job, true, History::Scan).unwrap();
        match code {
            "CANCELLED" => f.job.cancel().unwrap(),
            "BLOCKED" => edit(&f, |p| p["blocked"] = json!({"code":"ACCOUNT"})),
            _ => {
                let path = f.job.path.with_file_name("another.json");
                io = io.on("list", move |_| {
                    save(&path, &json!({"armed":true,"state":"ARMED"})).unwrap();
                });
            }
        }
        assert_eq!(conclude(&mut io, &mut locked.job), Err(code));
        assert_eq!(io.count("list"), usize::from(code == "EXTRA_JOB"));
        assert!(io.keys.is_empty());
    }
}

#[test]
fn preparation_must_finish_strictly_before_the_cutoff() {
    for delay in [49, 50, 51] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let cutoff = (f.job.t - 15) * 1000;
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
            .on("list", |io| io.pass(29_950))
            .on("before_write", move |io| {
                assert_eq!(io.ms, cutoff - 50);
                io.pass(delay);
                io.hooks.push((
                    "current",
                    Box::new(|_| {
                        assert_eq!(lock(&state("controller.lock").unwrap()).err(), Some("BUSY"));
                    }),
                ));
            });
        io.ms = (f.job.t - 45) * 1000;
        conclude(&mut io, &mut locked.job).unwrap();
        assert!(io.hooks.is_empty());
        assert_eq!(io.keys.len(), usize::from(delay < 50));
        assert_eq!(io.ms, cutoff + delay - 50);
        if delay < 50 {
            recorded(&f, "SUCCEEDED", None, "postDispatch");
        } else {
            recorded(&f, "NO_ACTION", Some("CUTOFF"), "preDispatch");
        }
        drop(locked);
        restart_never_sends(&f);
    }
}

#[test]
fn refusal_before_write_preserves_only_the_actual_send_history() {
    for (prior, state, phase) in [
        ("none", "FAILED", "preDispatch"),
        ("empty", "NO_ACTION", "postDispatch"),
        ("lost", "INDETERMINATE", "postDispatch"),
    ] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = match prior {
            "none" => Fake::new(&f, vec![]).fail("before_write", "CLI_CHANGED", 1),
            _ => {
                let reply = if prior == "empty" {
                    Ok(Outcome::Empty)
                } else {
                    Err("LOST")
                };
                Fake::new(&f, vec![reply]).on("consume", |io| {
                    io.faults.push(("before_write", "CLI_CHANGED"));
                })
            }
        };
        assert_eq!(conclude(&mut io, &mut locked.job), Err("CLI_CHANGED"));
        assert_eq!(io.keys.len(), usize::from(prior != "none"));
        assert_eq!(io.count("before_write"), io.keys.len() + 1);
        assert_eq!(io.count("refresh_cli"), 0);
        recorded(&f, state, Some("CLI_CHANGED"), phase);
        drop(locked);
        restart_never_sends(&f);
    }
}

#[test]
fn pre_write_disconnect_repeats_full_validation_without_spending_a_replay() {
    for prior_loss in [false, true] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Err("LOST"), Err("LOST"), Ok(Outcome::Success)]);
        io = if prior_loss {
            io.on("consume", |io| io.faults.push(("before_write", "LOST")))
        } else {
            io.fail("before_write", "LOST", 1)
        };
        conclude(&mut io, &mut job()).unwrap();
        assert_eq!(io.count("before_write"), 4);
        assert_eq!(io.sessions, if prior_loss { [1, 3, 4] } else { [2, 3, 4] });
        assert!(io.keys.iter().all(|key| *key == io.keys[0]));
        assert_eq!(io.count("list"), 4);
        assert_eq!(io.count("allowed"), 6);
        assert_eq!(io.count("history"), 5);
        recorded(&f, "SUCCEEDED", None, "postDispatch");
        restart_never_sends(&f);
    }
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![])
        .fail("before_write", "LOST", 1)
        .on("sleep", |io| io.rows = rows("other", job().t));
    assert_eq!(conclude(&mut io, &mut job()), Err(REMOVED));
    assert_eq!((io.count("list"), io.keys.len()), (2, 0));
    recorded(&f, "FAILED", Some(REMOVED), "preDispatch");
    restart_never_sends(&f);
}

#[test]
fn a_pre_write_outage_stops_at_cutoff_without_claiming_a_dispatch() {
    let f = Fixture::new(3600);
    let mut locked = f.wait(Duration::ZERO).unwrap();
    let mut io = Fake::new(&f, vec![]).until("before_write", "LOST", f.job.t);
    io.ms = (f.job.t - 18) * 1000 + 900;
    assert_eq!(conclude(&mut io, &mut locked.job), Err("LOST"));
    assert_eq!(io.count("before_write"), 2);
    assert_eq!(io.ms, (f.job.t - 15) * 1000);
    assert!(io.keys.is_empty());
    recorded(&f, "FAILED", Some("LOST"), "preDispatch");
    drop(locked);
    restart_never_sends(&f);
}

#[test]
fn write_errors_are_possible_dispatches_even_without_a_reply() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![]).fail("write", "LOST", 3);
    assert_eq!(conclude(&mut io, &mut job()), Err("LOST"));
    assert_eq!(io.times, [f.job.t - 300, f.job.t - 298, f.job.t - 294]);
    assert_eq!(io.count("consume"), 0);
    assert!(io.keys.iter().all(|key| *key == io.keys[0]));
    recorded(&f, "INDETERMINATE", Some("LOST"), "postDispatch");
    restart_never_sends(&f);
}

#[test]
fn changes_while_preparing_are_seen_under_the_final_lock() {
    for code in ["CANCELLED", "JOB", "MIGRATION", "TIME"] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = Fake::new(&f, vec![]).on("before_write", move |io| match code {
            "CANCELLED" => crate::controller::pause_tests::pause_running_job(),
            "JOB" => {
                let mut p = stored().unwrap();
                p["blocked"] = json!({"code":"ACCOUNT"});
                save(&policy().unwrap(), &p).unwrap();
            }
            "MIGRATION" => save(&marker().unwrap(), &json!({})).unwrap(),
            "TIME" => io.faults.push(("current", "TIME")),
            _ => unreachable!(),
        });
        assert_eq!(conclude(&mut io, &mut locked.job), Err(code));
        assert_eq!((io.keys.len(), io.count("open")), (0, 1));
        if code == "CANCELLED" {
            recorded(&f, "DISARMED", Some("PAUSED"), "preDispatch");
        } else {
            recorded(&f, "FAILED", Some(code), "preDispatch");
        }
        drop(locked);
        restart_never_sends(&f);
    }
}
