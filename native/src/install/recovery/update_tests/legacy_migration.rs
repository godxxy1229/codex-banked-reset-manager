//! Python ManagerSync does not understand the migration marker or v4 jobs.
use super::*;

fn legacy(expired: bool) -> Host {
    // update() supplies a passed preflight. All three cuts precede the second
    // margin check, so a past expiry models time passing while stopped.
    let mut host = Host::at(Ready, now() + if expired { -60 } else { 7200 });
    let script = |name: &str| {
        let file = root()
            .unwrap()
            .join("runners")
            .join(format!("{name}-{}.py", digest(name.as_bytes())));
        fs::write(&file, name).unwrap();
        file
    };
    let manager = script("codex_reset_manager");
    let guard = script("codex_reset_guard");
    let mut p = previous().unwrap();
    for key in ["nativeSha256", "jobBinding"] {
        p.as_object_mut().unwrap().remove(key);
    }
    p["schemaVersion"] = json!(1);
    p["runtimeGuard"] = json!(guard);
    p["runtimeInstaller"] = json!(root().unwrap().join("installers/mock.ps1"));
    p["lastSyncAtUtc"] = Value::Null;
    p["updatedAtUtc"] = p["createdAtUtc"].clone();
    p["approvedCli"]
        .as_object_mut()
        .unwrap()
        .remove("codexHome");
    p["approvedCli"]["signerSubject"] = json!("mock");
    p["approvedCli"]["approvedAtUtc"] = p["createdAtUtc"].clone();
    save(&policy().unwrap(), &p).unwrap();
    let j = &mut host.job;
    j.data["schemaVersion"] = json!(3);
    j.data["runtime"]["signerSubject"] = json!("mock");
    j.data.as_object_mut().unwrap().remove("nativeSha256");
    j.save().unwrap();

    let python = root().unwrap().join("pythonw.exe");
    let register = |name: &str, xml: String, file: &Path| {
        let arg = string(file).unwrap().replace('&', "&amp;");
        let xml = xml.replacen("<Arguments>", &format!("<Arguments>\"{arg}\" "), 1);
        host.fake.set(name, &xml, true, false);
    };
    register(SYNC, xml(&python, None).unwrap(), &manager);
    let action = crate::tasks::beta7_xml(&python, (&j.path, j.t)).unwrap();
    register(&j.name, action, &guard);
    host
}

fn interrupted(host: &Host, op: &'static str, after: bool) {
    host.fake.end_job.set(Some((op, after)));
    let result = catch_unwind(AssertUnwindSafe(|| host.update()));
    host.fake.end_job.set(None);
    assert!(result.is_err() && marker().unwrap().is_file());
    assert_eq!(
        host.fake.calls.borrow().last().unwrap(),
        &format!("{op} {}", host.job.name)
    );
    assert_eq!(previous().unwrap()["schemaVersion"], 1);
    let version = if op == "disable" { 3 } else { 4 };
    assert_eq!(read(&host.job.path).unwrap()["schemaVersion"], version);
    assert_eq!(
        (&host.fake).get(&host.job.name).unwrap().enabled,
        op == "register" && after
    );
    host.fake.calls.borrow_mut().clear();
}

fn scheduled_sync(host: &Host) {
    let sync = (&host.fake).get(SYNC).unwrap();
    sync.verify(&host.next, None, None).unwrap();
    assert_eq!(load(), Err("MIGRATION"));
    let before = host.world();
    assert_eq!(
        crate::controller::sync(false, &|_| panic!()),
        Err("MIGRATION")
    );
    assert_eq!(host.world(), before);
}

#[test]
fn logon_during_each_reservation_change_allows_recovery() {
    for (op, after) in [("disable", true), ("register", false), ("register", true)] {
        for expired in [false, true] {
            isolated(|| {
                let host = legacy(expired);
                let tasks = &host.fake;
                let original = host.world();
                let sync = tasks.get(SYNC).unwrap();
                interrupted(&host, op, after);
                scheduled_sync(&host);
                let plan = Plan::read().unwrap();
                let before = host.world();
                if expired {
                    let preview = plan.preview_settings(&tasks, |_| Ok(now())).unwrap();
                    assert_eq!(preview["settingsOnly"], true);
                    assert_eq!(host.world(), before);
                    // The settings have been paused but sync couldn't be restored.
                    tasks.broken.set("register");
                    assert_eq!(plan.apply_settings(&tasks, |_| Ok(now())), Err("SCHEDULER"));
                    tasks.broken.set("");
                    scheduled_sync(&host);
                    let plan = Plan::read().unwrap();
                    plan.apply_settings(&tasks, |_| Ok(now())).unwrap();
                    let p = previous().unwrap();
                    assert_eq!(p["schemaVersion"], 1);
                    assert_eq!(p["enabled"], false);
                    assert!(p["currentJob"].is_null() && p.get("jobBinding").is_none());
                    assert_eq!(p["lastResult"]["state"], "MISSED");
                    assert_eq!(read(&host.job.path).unwrap()["armed"], false);
                    assert!(!tasks.get(&host.job.name).unwrap().enabled);
                    assert_eq!(tasks.get(SYNC).unwrap().xml, sync.xml);
                    assert!(
                        tasks
                            .calls
                            .borrow()
                            .iter()
                            .all(|op| !op.starts_with("register Consume-"))
                    );
                } else {
                    plan.validate(&tasks).unwrap();
                    assert_eq!(host.world(), before);
                    plan.apply(&tasks, |_| Ok(now())).unwrap();
                    assert_eq!(host.world(), original);
                    assert_eq!(host.update(), Ok(Ready));
                    host.assert_updated(true);
                }
                assert!(!marker().unwrap().exists());
            });
        }
    }
}

#[test]
fn a_disabled_python_sync_returns_disabled_on_either_side_of_the_policy_write() {
    for (step, version) in [(1, 1), (4, 2)] {
        isolated(|| {
            let host = legacy(false);
            let tasks = &host.fake;
            let xml = switched_off(&tasks.get(SYNC).unwrap().xml);
            tasks.set(SYNC, &xml, false, false);
            host.edit("blocked", blocked("TASK_ACTION"));
            let original = host.world();
            tasks.ends.set(Some((step, true)));
            assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
            tasks.ends.set(None);
            assert_eq!(previous().unwrap()["schemaVersion"], version);
            scheduled_sync(&host);
            Plan::read().unwrap().apply(&tasks, |_| Ok(now())).unwrap();
            assert_eq!(host.world(), original);
            assert!(!marker().unwrap().exists());
        });
    }
}

#[test]
fn failed_migration_restores_every_legacy_file_and_task() {
    for fail in 1..=4 {
        isolated(|| {
            let host = legacy(false);
            let original = host.world();
            host.fake.fails.set(fail);
            assert_eq!(host.update(), Err("SCHEDULER"));
            assert_eq!(host.world(), original);
            assert!(!marker().unwrap().exists());
        });
    }
}

#[test]
fn interrupted_rollback_can_resume_before_python_sync_returns() {
    isolated(|| {
        let host = legacy(false);
        let original = host.world();
        let tasks = &host.fake;
        tasks.fails.set(4); // Shortcut failed after both tasks and policy changed.
        tasks.ends.set(Some((5, true))); // Crash after the first rollback write.
        assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
        tasks.ends.set(None);
        assert_eq!(tasks.calls.borrow().len(), 5);
        assert_eq!(read(&host.job.path).unwrap(), host.job.data);
        assert!(tasks.get(&host.job.name).unwrap().script().is_ok());
        scheduled_sync(&host);
        Plan::read().unwrap().apply(&tasks, |_| Ok(now())).unwrap();
        assert_eq!(host.world(), original);
        assert!(!marker().unwrap().exists());
    });
}

#[test]
fn a_silent_registration_failure_cannot_publish_mixed_tasks() {
    isolated(|| {
        let host = legacy(false);
        let tasks = &host.fake;
        let original = host.world();
        tasks.broken.set("noop");
        assert_eq!(host.update(), Err("TASK_COMMAND"));
        assert!(
            !tasks
                .calls
                .borrow()
                .iter()
                .any(|c| c.starts_with("disable"))
        );
        assert_eq!(host.world(), original);
        assert!(!marker().unwrap().exists());

        tasks.broken.set("");
        interrupted(&host, "register", true);
        tasks.broken.set("noop");
        assert!(Plan::read().unwrap().apply(&tasks, |_| Ok(now())).is_err());
        assert_eq!(
            *tasks.calls.borrow(),
            [format!("register {}", host.job.name)]
        );
        scheduled_sync(&host);
        tasks.broken.set("");
        Plan::read().unwrap().apply(&tasks, |_| Ok(now())).unwrap();
        assert_eq!(host.world(), original);
    });
}

#[test]
fn changed_legacy_state_still_stops_both_recovery_modes() {
    for fault in [
        "TASK_INVENTORY_MISMATCH",
        "MANIFEST_INVALID",
        "ACCOUNT",
        "identity",
        "command",
        "pause",
        "cancel",
        "sent",
    ] {
        for expired in [false, true] {
            isolated(|| {
                let host = legacy(expired);
                let tasks = &host.fake;
                let job = &host.job;
                let op = if fault == "TASK_INVENTORY_MISMATCH" {
                    "disable"
                } else {
                    "register"
                };
                interrupted(&host, op, true);
                match fault {
                    "pause" => host.edit("enabled", json!(false)),
                    "cancel" => job.cancel().unwrap(),
                    "identity" => host.edit("accountEmailSha256", json!(digest(b"other"))),
                    "command" => {
                        let xml = tasks
                            .get(&job.name)
                            .unwrap()
                            .xml
                            .replace("--live", "--other");
                        tasks.set(&job.name, &xml, true, false);
                    }
                    "sent" => {
                        let mut live = read(&job.path).unwrap();
                        live["execution"]["phase"] = json!("postDispatch");
                        save(&job.path, &live).unwrap();
                    }
                    code => host.edit("blocked", blocked(code)),
                }
                let plan = Plan::read().unwrap();
                let before = host.world();
                let unexpected = |_: &Plan| panic!("reject before inspection");
                let result = if expired {
                    plan.apply_settings(&tasks, unexpected)
                } else {
                    plan.apply(&tasks, unexpected)
                };
                assert_eq!(result, Err("RECOVERY_CHANGED"), "{fault}");
                assert!(tasks.calls.borrow().is_empty());
                assert_eq!(host.world(), before);
                assert_eq!(job.cancel_matches(), fault == "cancel");
                assert_eq!(read(&marker().unwrap()).unwrap(), plan.snapshot);
            });
        }
    }
}
