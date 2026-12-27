//! Synthetic observations only. No desktop, registered icon or installed policy.
use super::*;

const AT: i64 = 1_900_000_000;

fn snapshot(l: usize, data: Value) -> View {
    View {
        l,
        as_of: Some(AT),
        data,
        ..View::default()
    }
}

#[test]
fn empty_sync_status_does_not_promise_checks_or_send_a_balloon() {
    for l in 0..5 {
        for last in [json!(utc(AT - 300)), Value::Null, json!(utc(AT - 7200))] {
            let mut ready = snapshot(
                l,
                json!({"enabled":true,"schedule":null,
                "lastSync":last,"syncState":"ready","reservationStatus":"NONE"}),
            );
            ready.sync_grace_until = AT + SYNC_INTERVAL;
            assert_eq!(ready.message(), (tr(l, "waiting"), tr(l, "auto").into()));
            let guide = guide::pages(&ready);
            assert_eq!(guide.tabs[guide.initial], tr(l, "checksTab"));
            assert!(guide.text[guide.initial].contains(ready.check_label()));
            for (state, title, code) in [
                ("missing", "syncMissing", "MISSING_TASK"),
                ("disabled", "syncDisabled", "TASK_ACTION"),
                ("unknown", "syncUnknown", "TASK"),
            ] {
                let mut s = ready.clone();
                let mut data = ready.data.clone();
                data["syncState"] = json!(state);
                if state == "unknown" {
                    data["syncError"] = json!(code);
                }
                assert!(s.observe_at(data.clone(), AT));
                assert!(s.warning() && !s.delayed() && !s.scheduled());
                assert_eq!(s.detail_code(), Some(code));
                assert_eq!(s.notification(&ready, true, TrayEvent::Update), None);
                assert_eq!(s.emphasized(1), state == "unknown");
                assert!(!s.emphasized(2));
                assert!(!s.spoken().contains(tr(l, "auto")));
                let hint = tr(
                    l,
                    if state == "unknown" {
                        "syncRetry"
                    } else {
                        "syncRepair"
                    },
                );
                assert_eq!(s.message(), (tr(l, title), hint.into()));
                assert!(s.spoken().contains(hint) && s.tooltip().contains(tr(l, title)));
                let guide = guide::pages(&s);
                assert!(guide.text[guide.initial].contains(hint));
                let mut uncertain = s.clone();
                uncertain.data["lastResult"] = json!("INDETERMINATE");
                uncertain.data["reservationReason"] = json!(controller::TOO_LATE);
                assert_eq!(uncertain.status_line(), tr(l, "historyFirst"));
                assert!(uncertain.spoken().contains(tr(l, "historyFirst")));
                assert!(!uncertain.spoken().contains(tr(l, "manualCheck")));
                let guide = guide::pages(&uncertain);
                assert!(guide.text[guide.initial].contains(tr(l, "historyFirst")));
                data["blocked"] = json!(code);
                s.complete_command("check", Some(code), data);
                assert_eq!(s.effective(), title);
                assert_eq!(s.detail_code(), Some(code));
                assert!(s.observe_at(ready.data.clone(), AT + 1));
                assert_eq!(s.message(), ready.message());
            }
        }
    }
}

#[test]
fn original_account_check_preserves_diagnosis_and_requires_explicit_start() {
    for l in 0..5 {
        let saved = json!({"enabled":false,"blocked":"ACCOUNT","schedule":null,
            "pausePending":false,"reservationStatus":"PAUSED","lastResult":null});
        let mut s = snapshot(l, json!({"enabled":false}));
        s.complete_command("enable", Some("ACCOUNT"), saved.clone());
        assert_eq!(s.detail_code(), Some("ACCOUNT"));
        assert!(s.emphasized(1) && !s.emphasized(2));
        assert_eq!(s.retry_id(), Some(TRAY_CHECK));
        assert_eq!(s.tray_command(TRAY_CHECK), Some("check"));
        assert!(s.message().1.contains(s.check_label()));
        assert!(s.spoken().contains(tr(l, "accountVerify")));
        let policy = json!({"enabled":false,"blocked":{"code":"ACCOUNT"}});
        for op in ["check", "doctor"] {
            s.complete_command(op, Some(tray::paused_block(&policy, false)), saved.clone());
            assert_eq!(s.data, saved);
            assert!(!s.on() && !s.scheduled() && !s.held());
            assert_eq!(s.detail_code(), Some("ACCOUNT"));
            assert_eq!(s.code_label(), tr(l, "previousErrorCode"));
            s.details = true;
            assert!(
                s.spoken()
                    .contains(&format!("{} ACCOUNT", tr(l, "previousErrorCode")))
            );
            assert_eq!(s.status_line(), tr(l, "pausedTitle"));
            assert!(s.emphasized(2) && !s.emphasized(1));
            assert!(s.message().1.contains(s.primary()));
            assert_eq!(s.command_notice(true), None);
            let guide = guide::pages(&s);
            for text in [s.spoken(), guide.text[guide.initial].clone()] {
                assert!(text.contains(tr(l, "accountStart")));
                assert!(!text.contains(tr(l, "BLOCKED")));
            }
        }
        for code in ["ACCOUNT", "TIME", "LOGIN"] {
            s.complete_command("check", Some(code), saved.clone());
            assert_eq!(s.detail_code(), Some(code));
            assert_eq!(s.code_label(), tr(l, "errorCode"));
            assert!(s.emphasized(1) && !s.emphasized(2));
        }
        for (field, value) in [
            ("pausePending", json!(true)),
            ("state", json!("PREPARED")),
            ("schedule", schedule(AT + 600)),
            ("enabled", json!(true)),
            ("lastResultProvisional", json!(true)),
            ("lastResult", json!("INDETERMINATE")),
            ("blocked", json!("LOGIN")),
            ("blocked", json!("CLI_CHANGED")),
        ] {
            s.data = saved.clone();
            let mut other = saved.clone();
            other[field] = value;
            s.complete_command("check", Some(tray::paused_block(&policy, false)), other);
            assert_ne!(s.effective(), "accountReady");
            assert_eq!(s.detail_code(), Some("BLOCKED"));
            assert!(!s.emphasized(2));
        }
    }
}

#[test]
fn account_recheck_requires_a_fresh_clear_verdict_even_with_history() {
    for l in 0..5 {
        for block in ["ACCOUNT", "LOGIN"] {
            for (last, code, safe) in [
                (None, None, true),
                (Some("SUCCEEDED"), None, true),
                (Some("DISARMED"), Some("PAUSED"), true),
                (Some("DISARMED"), Some(controller::REMOVED), false),
                (Some("FAILED"), Some("ACCOUNT"), false),
                (Some("INDETERMINATE"), Some("LOST"), false),
            ] {
                let p = json!({"enabled":false,"blocked":{"code":block},
                    "lastResult":{"state":last,"failureCode":code}});
                let saved = json!({"enabled":false,"blocked":block,
                    "lastResult":last,"lastFailureCode":code});
                let mut s = snapshot(l, saved.clone());
                for error in [block, "BLOCKED", tray::paused_block(&p, true)] {
                    s.complete_command("check", Some(error), saved.clone());
                    assert!(!s.emphasized(2) && !s.spoken().contains(tr(l, "accountStart")));
                    assert_ne!(s.retry_id(), Some(TRAY_ENABLE));
                }
                s.complete_command("check", Some(tray::paused_block(&p, false)), saved.clone());
                assert_eq!(s.data, saved);
                assert_eq!(s.emphasized(2), safe);
                assert_eq!(s.spoken().contains(tr(l, "accountStart")), safe);
                let g = guide::pages(&s);
                assert_eq!(g.text[g.initial].contains(tr(l, "accountStart")), safe);
                if safe {
                    assert_eq!(s.status_line(), tr(l, "pausedTitle"));
                    assert_eq!(s.detail_code(), Some(block));
                    assert_eq!(s.code_label(), tr(l, "previousErrorCode"));
                    assert_eq!(s.command_notice(true), None);
                } else if last == Some("INDETERMINATE") {
                    assert_eq!(s.message().0, tr(l, "historyFirst"));
                    assert!(s.message().1.contains(tr(l, "INDETERMINATE")));
                }
            }
        }
    }
}

#[test]
fn guide_follows_the_hold_wait_and_confirmation_without_manual_advice() {
    for l in 0..5 {
        let mut s = snapshot(
            l,
            json!({"enabled":true,"blocked":"ACCOUNT",
            "schedule":schedule(AT + 3600)}),
        );
        let manual = guide::pages(&snapshot(l, json!({"enabled":false}))).text[2].clone();
        let guide = guide::pages(&s);
        assert_eq!(guide.tabs[guide.initial], tr(l, "onHold"));
        assert!(guide.text[guide.initial].contains(s.check_label()));
        assert!(s.spoken().contains(s.check_label()) && s.emphasized(1));
        assert!(!guide.text.contains(&manual));
        s.observe(
            json!({"enabled":true,"reservationReason":controller::WAITING_FOR_PREVIOUS,
            "reservationReasonExpiresAtUtc":utc(AT + 300)}),
        );
        let guide = guide::pages(&s);
        assert_eq!(guide.tabs[guide.initial], tr(l, "waitTab"));
        assert!(guide.text[guide.initial].contains(&s.late_hint()));
        assert!(guide.text[guide.initial].contains(tr(l, "previousHelp")));
        assert!(!guide.text.contains(&manual));
        s.data["reservationReason"] = json!(controller::TOO_LATE);
        let guide = guide::pages(&s);
        assert_eq!(guide.text[guide.initial], manual);
        s.data["lastResult"] = json!("INDETERMINATE");
        let guide = guide::pages(&s);
        assert_eq!(guide.initial, 3);
        assert!(!guide.text.contains(&manual));
        assert!(!s.spoken().contains(s.t("manualCheck")));
    }
}

#[test]
fn reservation_holds_use_the_existing_actions_and_restore_the_normal_guide() {
    for l in 0..5 {
        let data = json!({"enabled":true,"consumeState":"ready","schedule":schedule(AT + 600)});
        let ready = snapshot(l, data.clone());
        let normal = guide::pages(&ready);
        let manual = &normal.text[2];
        for code in [
            "CONSUME_MISSING",
            "CONSUME_DISABLED",
            "EARLIER_TOO_LATE",
            "QUARANTINE",
        ] {
            let mut s = ready.clone();
            let mut held = data.clone();
            held["blocked"] = json!(code);
            if code == "QUARANTINE" {
                held["lastResult"] = json!("DISARMED");
                held["lastFailureCode"] = json!(controller::REMOVED);
            }
            s.observe(held.clone());
            if code == "EARLIER_TOO_LATE" {
                assert_eq!(s.notification(&ready, true, TrayEvent::Update), None);
            }
            s.complete_command("check", Some(code), held);
            assert_eq!(s.detail_code(), Some(code));
            let g = guide::pages(&s);
            assert!(!g.text.contains(manual));
            if code.starts_with("CONSUME_") {
                assert!(!s.scheduled());
                assert!(s.emphasized(2) && !s.emphasized(1));
                assert_eq!(s.retry_id(), Some(TRAY_PAUSE));
                assert!(g.text[g.initial].contains(tr(l, "checkReservation")));
                assert!(s.spoken().contains(tr(l, code)));
            } else {
                assert!(s.held() && s.scheduled());
                assert_eq!(s.due(), ready.due());
                assert!(s.emphasized(1) && !s.emphasized(2));
                assert_eq!(g.tabs[g.initial], tr(l, "onHold"));
                assert!(g.text[g.initial].contains(s.check_label()));
                assert!(g.text[g.initial].contains("F5"));
                if code == "QUARANTINE" {
                    assert!(g.text[g.initial].contains(tr(l, "heldHistory")));
                } else {
                    assert!(s.status_line().contains("F5"));
                    assert!(s.spoken().contains(tr(l, "earlierHint")));
                    assert_eq!(s.command_notice(true), None);
                }
            }
            s.observe(data.clone());
            assert_eq!(s.effective(), "ready");
            assert_eq!(s.status_line(), ready.status_line());
            assert_eq!(s.spoken(), ready.spoken());
            assert_eq!(guide::pages(&s).text, normal.text);
        }
    }
}

#[test]
fn retry_pause_only_while_automatic_use_is_still_on() {
    for l in 0..5 {
        for schedule in [Value::Null, schedule(AT + 600)] {
            let data = json!({"enabled":true,"schedule":schedule});
            let mut s = snapshot(l, data.clone());
            s.complete_command("pause", Some("BUSY"), data);
            assert!(s.emphasized(2) && !s.emphasized(1));
            assert_eq!(s.retry_id(), Some(TRAY_PAUSE));
            assert!(s.spoken().contains(tr(l, "pauseRetry")));
            assert!(tr(l, "pauseRetry").contains(s.primary()));
            let g = guide::pages(&s);
            assert!(g.text[g.initial].contains(tr(l, "pauseRetry")));
            if s.scheduled() {
                assert_eq!(s.status_line(), tr(l, "pauseFailed"));
            } else {
                assert_eq!(
                    s.message(),
                    (tr(l, "pauseFailed"), tr(l, "pauseRetry").into())
                );
            }
            s.observe(json!({"enabled":true,"lastResult":"SUCCEEDED","lastResultJobId":"new"}));
            assert_eq!(s.effective(), "pauseFailed");
            assert_eq!(s.detail_code(), Some("BUSY"));
            assert_eq!(s.retry_id(), Some(TRAY_PAUSE));
            for read in [
                json!({"blocked":"READ"}),
                json!({"enabled":false}),
                json!({"enabled":false,"pausePending":true}),
            ] {
                s.complete_command("pause", Some("TASK"), read);
                assert!(!s.emphasized(2));
                assert!(!s.spoken().contains(tr(l, "pauseRetry")));
            }
        }
    }
}

#[test]
fn refresh_contention_yields_to_the_result_in_either_event_order() {
    for l in 0..5 {
        let ready = json!({"enabled":true,"schedule":schedule(AT + 420),
            "lastResult":"SUCCEEDED","lastResultJobId":"old","lastSync":utc(AT - 60)});
        let old = snapshot(l, ready.clone());
        let mut busy = old.clone();
        busy.complete_command("check", Some("BUSY"), ready.clone());
        assert_eq!(busy.status_line(), tr(l, "checkBusy"));
        assert_eq!(busy.detail_code(), Some("BUSY"));
        assert_eq!(busy.command_notice(true), None);
        assert!(busy.spoken().contains(tr(l, "checkLater")));
        let g = guide::pages(&busy);
        assert!(g.text[g.initial].contains(tr(l, "checkLater")));
        assert!(!busy.observe_at(ready.clone(), AT + 1));
        let mut changed = ready.clone();
        changed["time"] = json!("unknown");
        busy.observe(changed);
        assert_eq!(busy.effective(), "BUSY");

        let mut pending = busy.clone();
        pending.observe(json!({"enabled":true,"lastSync":utc(AT - 60),
            "state":"INDETERMINATE","lastResult":"INDETERMINATE",
            "lastResultJobId":"new","lastResultProvisional":true}));
        assert_eq!(
            pending.message(),
            (tr(l, "pending"), tr(l, "pendingHint").into())
        );
        assert_eq!(pending.detail_code(), Some("BUSY"));
        assert!(!pending.emphasized(1) && !pending.emphasized(2));
        assert_eq!(pending.retry_id(), None);
        assert!(!pending.spoken().contains(tr(l, "auto")));
        let g = guide::pages(&pending);
        assert_eq!(g.tabs[g.initial], tr(l, "pendingTab"));
        assert!(g.text[g.initial].contains(tr(l, "pendingHint")));
        for (result, code) in [
            ("SUCCEEDED", None),
            ("FAILED", Some("ACCOUNT")),
            ("DISARMED", Some("PAUSED")),
            ("NO_ACTION", Some("NOTHING_TO_RESET")),
        ] {
            let done = json!({"enabled":true,"state":result,"lastResult":result,
                "lastResultJobId":"new","lastFailureCode":code,"lastSync":utc(AT - 60)});
            for (before, event) in [
                (&old, TrayEvent::Command),
                (&busy, TrayEvent::Update),
                (&pending, TrayEvent::Update),
            ] {
                let mut s = before.clone();
                match event {
                    TrayEvent::Command => s.complete_command("check", Some("BUSY"), done.clone()),
                    TrayEvent::Update => s.observe(done.clone()),
                }
                assert_eq!(s.effective(), "waiting");
                assert_eq!(s.detail_code(), (result == "FAILED").then_some("ACCOUNT"));
                assert_eq!(s.tray_status(), None);
                assert_eq!(s.retry_id(), None);
                assert_eq!(s.notification(before, false, event), None);
                assert_eq!(
                    s.notification(before, true, event).map(|n| n.0),
                    (result == "FAILED").then_some("FAILED")
                );
                assert_eq!(s.notification(&s, true, TrayEvent::Update), None);
            }
        }
    }
}

#[test]
fn busy_without_a_reservation_does_not_claim_a_dispatch() {
    for enabled in [true, false] {
        let data = json!({"enabled":enabled,"lastResult":"SUCCEEDED",
            "lastResultExpiresAtUtc":utc(AT - 86400)});
        let mut s = snapshot(1, data.clone());
        s.complete_command("check", Some("BUSY"), data.clone());
        assert_eq!(s.message(), (s.t("BUSY"), s.t("checkLater").into()));
        assert_eq!(s.retry_id(), Some(TRAY_CHECK));
        let mut updated = data.clone();
        updated["lastResultJobId"] = json!("old");
        s.observe(updated);
        assert_eq!(s.detail_code(), Some("BUSY"));
        let mut next = data.clone();
        next["lastResultExpiresAtUtc"] = json!(utc(AT));
        s.observe(next);
        assert_eq!(s.detail_code(), (!enabled).then_some("BUSY"));
    }
}

#[test]
fn pause_and_watcher_share_one_terminal_notice_in_either_order() {
    for l in 0..5 {
        let pending = json!({"enabled":true,"state":"INDETERMINATE",
            "lastResult":"INDETERMINATE","lastResultJobId":"a",
            "lastResultProvisional":true,"lastFailureCode":"UNCONFIRMED"});
        let mut paused = pending.clone();
        paused["enabled"] = json!(false);
        paused["pausePending"] = json!(true);
        let mut terminal = paused.clone();
        terminal["lastFailureCode"] = json!("CANCELLED");
        terminal["lastResultProvisional"] = json!(false);
        let mut retired = terminal.clone();
        retired["pausePending"] = json!(false);
        retired["state"] = Value::Null;
        for hidden in [false, true] {
            for done in [&paused, &terminal, &retired] {
                let mut s = snapshot(l, pending.clone());
                let old = s.clone();
                s.complete_command("pause", None, done.clone());
                let notice = s.notification(&old, hidden, TrayEvent::Command);
                let expected = ("INDETERMINATE", tr(l, "historyFirst").to_owned());
                assert_eq!(
                    notice,
                    (hidden && done != &paused).then_some(expected.clone())
                );
                if done != &retired {
                    let old = s.clone();
                    s.observe_at(terminal.clone(), AT + 1);
                    assert_eq!(
                        s.notification(&old, hidden, TrayEvent::Update),
                        (hidden && done == &paused).then_some(expected.clone())
                    );
                    assert!(s.spoken().contains(tr(l, "historyFirst")));
                }
                let old = s.clone();
                s.observe_at(retired.clone(), AT + 2);
                assert_eq!(s.notification(&old, true, TrayEvent::Update), None);
                assert!(s.spoken().contains(tr(l, "historyFirst")));
                assert!(!s.emphasized(2));
            }
        }
        for (result, code) in [
            ("DISARMED", "PAUSED"),
            ("FAILED", "CANCELLED"),
            ("SUCCEEDED", ""),
            ("NO_ACTION", "CUTOFF"),
        ] {
            let old = snapshot(l, sample());
            let mut s = old.clone();
            s.complete_command(
                "pause",
                None,
                json!({"enabled":false,
                "lastResult":result,"lastResultJobId":"b","lastFailureCode":code}),
            );
            assert_eq!(s.notification(&old, true, TrayEvent::Command), None);
            assert_eq!(s.notification(&old, true, TrayEvent::Update), None);
        }
    }
}

#[test]
fn enrollment_rollback_cannot_replay_a_previous_failure() {
    let a = json!({"enabled":true,"state":"FAILED","lastResult":"FAILED",
        "lastFailureCode":"CLI_CHANGED","lastResultJobId":"a","lastResultExpiresAtUtc":utc(AT)});
    let mut history = a.clone();
    history["state"] = Value::Null;
    let mut prepared = history.clone();
    prepared["state"] = json!("PREPARED");
    let interim = json!({"enabled":true,"state":"DISARMED","lastResult":"DISARMED",
        "lastFailureCode":"ENROLLMENT","lastResultJobId":"b"});
    let mut rollback = history.clone();
    rollback["blocked"] = json!("LOST");
    let mut c = a.clone();
    c["lastResultJobId"] = json!("c");
    for split in [false, true] {
        for hidden_at_a in [false, true] {
            let mut s = snapshot(1, sample());
            let mut jobs = Vec::new();
            for (i, data) in [&a, &history, &prepared, &interim, &rollback, &c]
                .into_iter()
                .enumerate()
            {
                if i == 3 && !split {
                    continue;
                }
                let old = s.clone();
                if s.observe_at(data.clone(), AT + i as i64)
                    && let Some((code, _)) =
                        s.notification(&old, i != 0 || hidden_at_a, TrayEvent::Update)
                {
                    assert_eq!(code, "FAILED");
                    jobs.push(val(&s.data, "lastResultJobId").to_owned());
                }
            }
            assert_eq!(
                jobs,
                if hidden_at_a {
                    vec!["a", "c"]
                } else {
                    vec!["c"]
                }
            );
        }
    }
    // Opening on historical A and seeing B only at command completion is quiet too.
    let mut s = snapshot(1, history);
    s.complete_command("check", None, interim);
    let old = s.clone();
    s.observe(rollback);
    assert_eq!(s.notification(&old, true, TrayEvent::Update), None);
}

#[test]
fn lost_response_is_final_before_reconciliation_in_every_language() {
    for l in 0..5 {
        let ready = snapshot(l, json!({"enabled":true,"schedule":schedule(AT + 300)}));
        let pending = snapshot(
            l,
            json!({"enabled":true,"state":"INDETERMINATE",
            "lastResult":"INDETERMINATE","lastResultExpiresAtUtc":utc(AT + 300),
            "lastFailureCode":"UNCONFIRMED"}),
        );
        assert_eq!(pending.notice(&ready), None);
        assert_eq!(pending.message().0, tr(l, "pending"));
        assert_eq!(pending.detail_code(), None);
        let mut lost = pending.clone();
        lost.data["lastFailureCode"] = json!("LOST");
        assert_eq!(lost.notice(&pending), Some("INDETERMINATE"));
        assert_eq!(lost.notice(&ready), Some("INDETERMINATE"));
        assert_eq!(lost.message().0, tr(l, "checkHistory"));
        assert!(lost.message().1.contains(tr(l, "INDETERMINATE")));
        assert!(lost.tooltip().contains(tr(l, "INDETERMINATE")));
        assert!(lost.spoken().contains(tr(l, "checkHistory")));
        assert!(!lost.spoken().contains(tr(l, "auto")));
        assert_eq!(lost.detail_code(), Some("LOST"));
        let mut synced = lost.clone();
        synced.data["state"] = Value::Null;
        synced.data["lastSync"] = json!(utc(AT + 60));
        assert_eq!(synced.notice(&lost), None);
        assert_eq!(synced.message(), lost.message());
    }
}

#[test]
fn simultaneous_refresh_errors_leave_the_history_check_visible() {
    let old = snapshot(1, json!({"enabled":true,"schedule":schedule(AT + 300)}));
    let finished = json!({"enabled":true,"state":"INDETERMINATE","lastResult":"INDETERMINATE",
        "lastResultJobId":"job","lastFailureCode":"LOST","lastResultProvisional":false});
    for error in ["TIME", "RPC", "COMMAND", "LOST", "BUSY"] {
        let mut s = old.clone();
        let mut data = finished.clone();
        if error != "BUSY" {
            data["blocked"] = json!(error);
        }
        s.complete_command("check", Some(error), data);
        assert_eq!(s.detail_code(), Some(error));
        assert!(s.tooltip().contains(s.t("checkHistory")));
        assert_eq!(s.message().0, s.t("checkHistory"));
        assert_eq!(
            s.notification(&old, true, TrayEvent::Command).unwrap().0,
            "INDETERMINATE"
        );
        assert_eq!(s.notification(&s, true, TrayEvent::Update), None);
    }
    let mut s = old.clone();
    s.complete_command("pause", Some("BUSY"), finished);
    let (code, notice) = s.notification(&old, true, TrayEvent::Command).unwrap();
    assert_eq!(code, "INDETERMINATE");
    assert!(notice.contains(s.t("pauseFailedNotice")));
    assert!(notice.contains(s.t("historyFirst")));
}

#[test]
fn new_reservations_can_fail_with_the_same_result() {
    for result in ["FAILED", "INDETERMINATE"] {
        let previous = snapshot(
            0,
            json!({"enabled":true,"lastResult":result,
            "lastFailureCode":"ACCOUNT","lastResultExpiresAtUtc":utc(AT - 7200),
            "schedule":schedule(AT + 300)}),
        );
        let mut failed = snapshot(
            0,
            json!({"enabled":true,"state":result,"lastResult":result,
            "lastFailureCode":"ACCOUNT","lastResultExpiresAtUtc":utc(AT + 300)}),
        );
        assert_eq!(failed.notice(&previous), Some(result));
        let terminal = failed.clone();
        failed.data["state"] = Value::Null;
        failed.data["lastSync"] = json!(utc(AT + 1800));
        assert_eq!(failed.notice(&terminal), None);
        assert_eq!(failed.notice(&failed), None);
    }
}

#[test]
fn a_terminal_unconfirmed_write_alerts_once_and_only_while_hidden() {
    let mut pending = snapshot(
        1,
        json!({"enabled":true, "state":"INDETERMINATE",
        "lastResult":"INDETERMINATE", "lastFailureCode":"UNCONFIRMED",
        "lastResultJobId":"one","lastResultExpiresAtUtc":utc(AT + 300),
        "lastResultProvisional":true}),
    );
    let ready = snapshot(1, json!({"enabled":true,"schedule":schedule(AT + 300)}));
    assert!(pending.provisional());
    let mut terminal = pending.data.clone();
    terminal["lastResultProvisional"] = json!(false);
    for event in [TrayEvent::Update, TrayEvent::Command] {
        for hidden in [false, true] {
            let mut s = pending.clone();
            match event {
                TrayEvent::Update => s.observe(terminal.clone()),
                TrayEvent::Command => s.complete_command("check", None, terminal.clone()),
            }
            assert_eq!(s.message().0, s.t("checkHistory"));
            assert_eq!(s.detail_code(), Some("UNCONFIRMED"));
            let mut synced = s.clone();
            synced.data["state"] = Value::Null;
            synced.data["lastSync"] = json!(utc(AT));
            let mut requests = 0;
            for notice in [
                pending.notification(&ready, hidden, TrayEvent::Update),
                s.notification(&pending, hidden, event),
                s.notification(&s, true, TrayEvent::Update),
                synced.notification(&s, true, TrayEvent::Update),
            ] {
                let mut icon: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
                let text = notice.as_ref().map(|(_, msg)| msg.as_str());
                assert!(send_icon(&mut icon, true, false, text, |mode, n| {
                    assert_eq!(mode, NIM_MODIFY);
                    if n.uFlags & NIF_INFO != 0 {
                        requests += 1;
                        assert_ne!(n.dwInfoFlags & NIIF_NOSOUND, 0);
                        assert_eq!(text, Some(s.t("INDETERMINATE")));
                    }
                    true
                }));
            }
            assert_eq!(requests, usize::from(hidden));
        }
    }
    // The same durable record, abandoned before the final save, only becomes
    // history when the reference is cleared.
    pending.data["state"] = Value::Null;
    assert!(!pending.provisional());
}

#[test]
fn equal_expiries_still_identify_two_jobs_and_a_sync_cannot_replay_them() {
    for result in ["FAILED", "INDETERMINATE"] {
        let first = snapshot(
            0,
            json!({"enabled":true,"lastResult":result,
            "lastFailureCode":"LOST","lastResultJobId":"one","lastResultExpiresAtUtc":utc(AT)}),
        );
        let mut next = first.clone();
        next.data["lastResultJobId"] = json!("two");
        let mut reconciled = next.clone();
        reconciled.data["lastResult"] = json!("INDETERMINATE");
        assert_eq!(reconciled.notice(&next), None);
        for event in [TrayEvent::Update, TrayEvent::Command] {
            assert_eq!(next.notification(&first, false, event), None);
            assert_eq!(
                next.notification(&first, true, event),
                Some((result, next.t(result).into()))
            );
            assert_eq!(next.notification(&next, true, event), None);
            for quiet in ["SUCCEEDED", "NO_ACTION", "DISARMED"] {
                let mut done = next.clone();
                done.data["lastResult"] = json!(quiet);
                assert_eq!(done.notification(&first, true, event), None);
            }
        }
    }
}

#[test]
fn account_hold_survives_a_clock_error_on_refresh() {
    for l in 0..5 {
        let mut s = snapshot(
            l,
            json!({"enabled":true,"blocked":"ACCOUNT",
            "schedule":schedule(AT + 3600),"time":"unknown"}),
        );
        s.complete_command("check", Some("TIME"), s.data.clone());
        assert!(s.held() && s.warning());
        assert_eq!(s.schedule_label(), tr(l, "onHold"));
        assert_eq!(s.effective(), "ACCOUNT");
        let summary = s.status_line();
        assert!(summary.starts_with(tr(l, "onHold")));
        if l == 1 {
            assert_eq!(summary, "실행 보류 · 계정 확인 필요");
        }
        assert_eq!(s.tray_status(), Some(summary.clone()));
        let ready = snapshot(l, json!({"enabled":true,"schedule":schedule(AT + 3600)}));
        assert_eq!(
            s.notification(&ready, true, TrayEvent::Update),
            Some(("ACCOUNT", summary.clone()))
        );
        for text in [s.tooltip(), s.spoken()] {
            assert!(text.contains(&summary) && text.contains(&s.due().0));
            assert!(!text.contains(tr(l, "TIME_KEPT")));
            assert!(!text.contains(tr(l, "TIME")));
        }
        assert_eq!(s.command_notice(true), None);
        assert_eq!(s.retry_id(), Some(TRAY_CHECK));
        assert_eq!(s.detail_code(), Some("TIME"));
        s.details = true;
        assert!(s.spoken().contains(&format!("{} TIME", tr(l, "errorCode"))));
    }
}

#[test]
fn a_removed_reservation_expires_without_losing_its_history() {
    for l in 0..5 {
        let mut s = snapshot(
            l,
            json!({"enabled":true,"lastResult":"DISARMED",
            "lastFailureCode":controller::REMOVED,"lastResultExpiresAtUtc":utc(AT + 1),
            "lastSync":utc(AT - 10)}),
        );
        assert_eq!(s.message().0, tr(l, "unlisted"));
        assert_eq!(s.display_deadline(), Some(AT + 1));
        let old = s.clone();
        assert!(s.observe_at(s.data.clone(), AT + 1));
        assert_eq!(s.message(), (tr(l, "waiting"), tr(l, "auto").into()));
        assert_eq!(s.display_deadline(), Some(AT - 10 + 3600));
        assert_eq!(s.notice(&old), None);
        assert!(!s.observe_at(s.data.clone(), AT + 2));
        let mut synced = s.data.clone();
        synced["lastSync"] = json!(utc(AT + 86400));
        assert!(s.observe_at(synced, AT + 86401));
        assert_eq!(s.effective(), "waiting");
        assert!(!s.spoken().contains(tr(l, "removedHint")));
        s.details = true;
        assert!(s.spoken().contains(tr(l, "removed")));
    }
}

#[test]
fn identical_reads_redraw_only_at_delay_and_removal_boundaries() {
    let data = json!({"enabled":true,"lastResult":"DISARMED","lastSync":utc(AT),
        "lastFailureCode":controller::REMOVED,"lastResultExpiresAtUtc":utc(AT+5400)});
    let mut s = snapshot(1, data.clone());
    let initial = s.clone();
    assert_eq!(s.display_deadline(), Some(AT + 3600));
    let mut changes = Vec::new();
    for seconds in 0..=7200 {
        if s.observe_at(data.clone(), AT + seconds) {
            changes.push(seconds);
            assert_eq!(s.notice(&initial), None);
            assert_eq!(s.status_line(), "동기화 지연 · 예약 새로고침");
            assert!(s.tooltip().contains(&s.status_line()));
            assert!(s.spoken().contains(&s.status_line()));
            if seconds < 5400 {
                assert_eq!(s.message().0, s.t("unlisted"));
            } else {
                assert_eq!(s.message(), (s.t("waiting"), s.last_success()));
            }
            assert_eq!(s.display_deadline(), (seconds < 5400).then_some(AT + 5400));
        }
    }
    assert_eq!(changes, [3600, 5400]);
    assert!(s.observe_at(data, AT + 3599));
    assert_eq!(s.message(), initial.message());
    assert_eq!(s.display_deadline(), Some(AT + 3600));
}

#[test]
fn past_failure_and_sync_delay_are_visible_together() {
    for l in 0..5 {
        for result in ["FAILED", "INDETERMINATE"] {
            let mut s = snapshot(
                l,
                json!({"enabled":true,"lastResult":result,
                "lastFailureCode":"TIME","lastResultExpiresAtUtc":utc(AT - 86400),
                "lastSync":utc(AT - 3599)}),
            );
            let before = s.clone();
            assert_eq!(s.display_deadline(), Some(AT + 1));
            assert!(s.observe_at(s.data.clone(), AT + 1));
            assert!(s.delayed() && s.emphasized(1));
            assert_eq!(s.message(), before.message());
            let line = format!("{} · {}", tr(l, "delayed"), tr(l, "check"));
            assert_eq!(s.status_line(), line);
            assert_eq!(s.detail_code(), Some("TIME"));
            assert_eq!(s.notice(&before), None);
            for text in [s.spoken(), s.tooltip()] {
                assert!(text.contains(&line) && text.contains(tr(l, result)));
            }
            let mut synced = s.data.clone();
            synced["lastSync"] = json!(utc(AT + 2));
            assert!(s.observe_at(synced, AT + 2));
            assert!(!s.delayed());
            assert_eq!(s.status_line(), before.status_line());
        }
    }
}

#[test]
fn pause_after_success_only_promises_to_stop_new_requests() {
    for (l, hint) in [
        "No new reset requests will be sent.",
        "새 사용 요청을 보내지 않습니다.",
        "新たなリセット使用リクエストは送信しません。",
        "不会发送新的重置请求。",
        "不會傳送新的重設請求。",
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = snapshot(
            l,
            json!({"enabled":false,"lastResult":"SUCCEEDED",
            "lastResultExpiresAtUtc":utc(AT)}),
        );
        assert_eq!(s.message(), (tr(l, "pausedTitle"), hint.into()));
        assert!(s.spoken().contains(hint));
        assert_eq!(s.status_line(), tr(l, "resumeHint"));
        s.details = true;
        assert!(s.spoken().contains(tr(l, "SUCCEEDED")));
        assert!(s.detail_rows()[1].1.contains(tr(l, "SUCCEEDED")));
    }
}
