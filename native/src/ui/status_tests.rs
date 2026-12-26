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
    assert_eq!(
        s.notification(&old, true, TrayEvent::Command).unwrap().1,
        s.t("pauseFailedNotice")
    );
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
