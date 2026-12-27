//! Temporary files, real byte-range locks and an in-memory task list.
//! Only the ignored test opens the Windows scheduler, in an isolated folder.
use super::*;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    thread,
};

const LONG: Duration = Duration::from_secs(20);
const HELD: Duration = Duration::from_millis(600);

#[derive(Default)]
struct Fake {
    task: RefCell<Option<(String, String)>>,
    enabled: Cell<bool>,
    running: Cell<bool>,
    broken: Cell<bool>,
    opened: Cell<usize>,
    disabled: Cell<usize>,
    listed_only: Cell<bool>,
}
impl JobTasks for &Fake {
    fn list_for(&self, current: &str) -> R<Vec<Task>> {
        check(!self.broken.get(), "SCHEDULER")?;
        if self.listed_only.get() {
            let task = self.task.borrow();
            let (name, xml) = task.as_ref().unwrap();
            return Ok(vec![Task::stored(name, xml)]);
        }
        match self.get(current) {
            Ok(task) => Ok(vec![task]),
            Err("MISSING_TASK") => Ok(Vec::new()),
            Err(code) => Err(code),
        }
    }
    fn get(&self, name: &str) -> R<Task> {
        check(!self.listed_only.get(), "MISSING_TASK")?;
        let task = self.task.borrow();
        let (_, xml) = task
            .as_ref()
            .filter(|t| t.0 == name)
            .ok_or("MISSING_TASK")?;
        let enabled = self.enabled.get();
        Ok(Task {
            name: name.into(),
            // Windows records the switch in the settings of the task.
            xml: if enabled {
                xml.clone()
            } else {
                xml.replace("</Settings>", "<Enabled>false</Enabled></Settings>")
            },
            enabled,
            running: self.running.get(),
        })
    }
    fn disable_checked(&self, name: &str, verify: impl FnOnce(&Task) -> R<()>) -> R<()> {
        verify(&self.get(name)?)?;
        check(!self.broken.get(), "SCHEDULER")?;
        self.disabled.set(self.disabled.get() + 1);
        self.enabled.set(false);
        Ok(())
    }
}

pub(super) struct Fixture {
    temp: tempfile::TempDir,
    job: Job,
    fake: Fake,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        TEST_ROOT.with_borrow_mut(|r| *r = None);
    }
}
// load() also requires the installed runner, which a test binary cannot be.
pub(super) fn stored() -> R<Value> {
    read(&policy()?)
}
impl Fixture {
    /// An armed job with its registered task.
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
        for name in ["state", "manifests"] {
            std::fs::create_dir(temp.path().join(name)).unwrap();
        }
        let mut p = json!({"schemaVersion":2,"enabled":true,"blocked":null,"quarantine":[],"accountEmailSha256":"a".repeat(64),"nativeSha256":"b".repeat(64),"approvedCli":{"codexVersion":"test"}});
        let target = json!({"creditIdSha256":digest(b"fake"),"expiresAt":now()+3600,"grantedAt":1,"resetType":"codexRateLimits"});
        let mut job = Job::new(&p, &target).unwrap();
        job.data["state"] = json!("ARMED");
        job.data["armed"] = json!(true);
        job.save().unwrap();
        job.bind(&mut p);
        save(&policy().unwrap(), &p).unwrap();
        let action = xml(&exe().unwrap(), Some((&job.path, job.t))).unwrap();
        let fake = Fake {
            task: RefCell::new(Some((job.name.clone(), action))),
            enabled: Cell::new(true),
            ..Fake::default()
        };
        Self { temp, job, fake }
    }
    fn state(&self, name: &str) -> PathBuf {
        self.temp.path().join("state").join(name)
    }
    fn open(&self) -> R<&Fake> {
        self.fake.opened.set(self.fake.opened.get() + 1);
        Ok(&self.fake)
    }
    fn pause(&self) -> R<()> {
        self.pause_within(Duration::ZERO)
    }
    fn pause_within(&self, limit: Duration) -> R<()> {
        pause_with(limit, stored, || self.open())
    }
    /// The paused branch of a scheduled sync.
    fn resume(&self) -> R<()> {
        resume_pause(&mut stored()?, || self.open())
    }
    fn status(&self) -> Value {
        let p = stored().unwrap();
        status_at(&p, Job::from(&p).unwrap().as_ref(), now())
    }
    fn manifest(&self) -> Value {
        read(&self.job.path).unwrap()
    }
    fn finish(&self, state: &str, reason: &str, posted: bool) -> Value {
        let mut j = Job::from(&stored().unwrap()).unwrap().unwrap();
        j.finish(state, reason, posted).unwrap();
        j.data
    }
    fn assert_pending(&self) {
        let status = self.status();
        assert_eq!(status["enabled"], false);
        assert_eq!(status["pausePending"], true);
        assert!(status["schedule"].is_null());
        assert!(self.job.cancelled());
    }
    fn assert_clean(&self) {
        let p = stored().unwrap();
        assert!(p["currentJob"].is_null() && p["jobBinding"].is_null());
        let status = self.status();
        assert_eq!(status["enabled"], false);
        assert_eq!(status["pausePending"], false);
        assert!(!self.fake.enabled.get());
        assert_eq!(self.manifest()["armed"], false);
    }
}

#[test]
fn pause_waits_for_a_short_sync() {
    let f = Fixture::new();
    let held = lock(&f.state("controller.lock")).unwrap();
    let start = Instant::now();
    thread::scope(|s| {
        s.spawn(move || {
            thread::sleep(HELD);
            drop(held);
        });
        f.pause_within(LONG).unwrap();
    });
    assert!(start.elapsed() >= HELD && start.elapsed() < LONG);
    f.assert_clean();
    assert_eq!(f.manifest()["execution"]["failureCode"], "PAUSED");
    assert_eq!(f.status()["lastFailureCode"], "PAUSED");
    assert_eq!(stored().unwrap()["quarantine"], json!([]));
    for name in ["controller.lock", "dispatch.lock"] {
        assert!(lock(&f.state(name)).is_ok());
    }
}

#[test]
fn pause_reports_busy_after_the_limit_without_changes() {
    let f = Fixture::new();
    let before = stored().unwrap();
    let _held = lock(&f.state("controller.lock")).unwrap();
    let start = Instant::now();
    thread::scope(|s| {
        let dispatch = f.state("dispatch.lock");
        // The wait for the controller must leave the guard free to work.
        s.spawn(move || {
            thread::sleep(HELD / 2);
            assert!(lock(&dispatch).is_ok());
        });
        assert_eq!(f.pause_within(HELD), Err("BUSY"));
    });
    assert!(start.elapsed() >= HELD && start.elapsed() < LONG);
    assert_eq!(stored().unwrap(), before);
    assert_eq!(f.status()["pausePending"], false);
    assert!(!f.job.cancelled());
    assert_eq!(f.fake.opened.get(), 0);
}

#[test]
fn cancelled_guard_is_cleaned_up_by_the_next_sync() {
    let f = Fixture::new();
    let guard = lock(&f.state("dispatch.lock")).unwrap();
    f.fake.running.set(true);
    let start = Instant::now();
    f.pause_within(LONG).unwrap();
    assert!(start.elapsed() < LONG / 2);
    f.assert_pending();
    assert!(!f.fake.enabled.get());
    assert_eq!(f.manifest(), f.job.data);

    let evidence = f.finish("FAILED", "CANCELLED", false);
    let status = f.status();
    assert_eq!(status["lastResult"], "DISARMED");
    assert_eq!(status["lastFailureCode"], "PAUSED");
    drop(guard);
    // The process has released its locks but has not exited yet.
    assert_eq!(f.resume(), Err("BUSY"));
    f.assert_pending();

    f.fake.running.set(false);
    f.resume().unwrap();
    f.assert_clean();
    assert_eq!(f.manifest(), evidence);
    let p = stored().unwrap();
    assert_eq!(p["lastResult"]["state"], "DISARMED");
    assert_eq!(p["lastResult"]["failureCode"], "PAUSED");
    assert_eq!(p["quarantine"], json!([]));
    assert_eq!(f.fake.disabled.get(), 1);
}

#[test]
fn a_second_pause_also_completes_the_cleanup() {
    let f = Fixture::new();
    let manifest = lock(&f.job.path.with_extension("json.lock")).unwrap();
    f.pause().unwrap();
    f.assert_pending();
    drop(manifest);
    f.pause().unwrap();
    f.assert_clean();
}

#[test]
fn sent_or_uncertain_results_stay_quarantined() {
    for (state, reason, posted, expected) in [
        ("INDETERMINATE", "UNCONFIRMED", true, "INDETERMINATE"),
        ("INDETERMINATE", "CANCELLED", true, "INDETERMINATE"),
        ("FAILED", "CANCELLED", true, "INDETERMINATE"),
        ("SUCCEEDED", "", true, "SUCCEEDED"),
        ("NO_ACTION", "NOTHING_TO_RESET", true, "NO_ACTION"),
        ("NO_ACTION", "CUTOFF", false, "NO_ACTION"),
    ] {
        let f = Fixture::new();
        let guard = lock(&f.state("dispatch.lock")).unwrap();
        f.pause().unwrap();
        let evidence = f.finish(state, reason, posted);
        drop(guard);
        f.resume().unwrap();
        f.assert_clean();
        assert_eq!(f.manifest(), evidence);
        let p = stored().unwrap();
        assert_eq!(p["lastResult"]["state"], expected);
        assert_eq!(p["quarantine"].as_array().unwrap().len(), 1);
        assert_eq!(p["quarantine"][0]["reason"], expected);
        assert_eq!(p["quarantine"][0]["creditIdSha256"], digest(b"fake"));
    }
}

#[test]
fn pause_keeps_a_proven_removal_even_if_cleanup_is_delayed() {
    for (state, delayed) in [("FAILED", false), ("FAILED", true), ("DISARMED", false)] {
        let f = Fixture::new();
        let evidence = f.finish(state, REMOVED, false);
        let at = f.job.t - 300;
        f.fake.running.set(delayed);
        f.pause().unwrap();
        if delayed {
            f.assert_pending();
            f.fake.running.set(false);
            f.resume().unwrap();
        }
        f.assert_clean();
        f.pause().unwrap();
        assert_eq!(f.manifest(), evidence);
        let mut p = stored().unwrap();
        assert_eq!(p["lastResult"]["state"], "DISARMED");
        assert_eq!(p["lastResult"]["failureCode"], REMOVED);
        assert_eq!(p["quarantine"].as_array().unwrap().len(), 1);
        assert_eq!(p["quarantine"][0]["reason"], REMOVED);
        assert!(p["quarantine"][0]["absentObservedAtUtc"].is_string());
        let row = |id: &str, t: i64| {
            json!({"id":id,"expiresAt":t,"grantedAt":1,
                   "status":"available","resetType":"codexRateLimits"})
        };
        p["enabled"] = json!(true);
        let next =
            server::parse(&json!({"availableCount":1,"credits":[row("next", at + 1300)]})).unwrap();
        for expiry in [f.job.t, at + 2400] {
            let rows = server::parse(&json!({"availableCount":2,
                "credits":[row("fake", expiry),row("next", at + 1300)]}))
            .unwrap();
            release_unenrolled(&mut p, &rows, at).unwrap();
            assert_eq!(barrier(&mut p, &rows, at), Err("QUARANTINE"));
            assert_eq!(barrier(&mut p, &next, at), Ok(false));
            assert!(available(at + 1300, at, at));
            assert!(!available(at + 1300, f.job.t, f.job.t));
        }
    }
}

#[test]
fn a_removal_code_alone_does_not_prove_an_unsent_result() {
    let f = Fixture::new();
    let mut invalid = f.finish("FAILED", REMOVED, false);
    invalid["execution"]["terminalAt"] = Value::Null;
    save(&f.job.path, &invalid).unwrap();
    assert_eq!(f.pause(), Err("JOB"));
    f.assert_pending();
    assert_eq!(f.manifest(), invalid);
    assert_eq!(stored().unwrap()["quarantine"], json!([]));

    let evidence = f.finish("FAILED", REMOVED, true);
    f.resume().unwrap();
    f.assert_clean();
    assert_eq!(f.manifest(), evidence);
    let mut p = stored().unwrap();
    assert_eq!(p["lastResult"]["state"], "INDETERMINATE");
    assert_eq!(p["quarantine"][0]["reason"], "INDETERMINATE");
    assert_eq!(barrier(&mut p, &[], f.job.t - 1), Ok(true));
}

#[test]
fn returning_earlier_credit_does_not_cancel_an_existing_successor_inside_the_margin() {
    for reason in [REMOVED, "SUCCEEDED"] {
        let mut f = Fixture::new();
        let mut p = stored().unwrap();
        let at = f.job.t - 850;
        let row = |id: &str, t: i64| {
            json!({"id":id,"expiresAt":t,"grantedAt":1,
                   "status":"available","resetType":"codexRateLimits"})
        };
        let rows = server::parse(&json!({"availableCount":2,
            "credits":[row("prior", at + 300),row("fake", f.job.t)]}))
        .unwrap();
        quarantine(&mut p, &rows[0].target, reason).unwrap();
        assert_eq!(barrier(&mut p, &rows[1..], at - 1), Ok(false));
        assert!(!available(f.job.t, at, at));
        let before = p.clone();
        assert_eq!(
            reconcile(&mut p, &&f.fake, &mut f.job, &rows, at),
            Err("QUARANTINE")
        );
        assert_eq!(
            reconcile(&mut p, &&f.fake, &mut f.job, &rows[1..], at + 1),
            Ok(true)
        );
        assert_eq!(p, before);
        assert_eq!(f.fake.disabled.get(), 0);
        assert!(f.job.armed());
        assert_eq!(f.manifest(), f.job.data);
    }
}

#[test]
fn direct_pause_can_retire_a_missing_task_after_failed_registration() {
    let mut f = Fixture::new();
    f.fake.task.take();
    f.fake.enabled.set(false);
    f.job.data["armed"] = json!(false);
    f.job.data["state"] = json!("PREPARED");
    f.job.save().unwrap();
    let mut p = stored().unwrap();
    f.job.bind(&mut p);
    store(&mut p).unwrap();
    // Enrollment stopped after writing the failure but before clearing the binding.
    let evidence = f.finish("DISARMED", "ENROLLMENT", false);
    f.fake.broken.set(true);
    assert_eq!(f.pause(), Err("SCHEDULER"));
    f.assert_pending();
    f.fake.broken.set(false);
    assert_eq!(f.resume(), Err("MISSING_TASK"));
    f.assert_pending();
    f.pause().unwrap();
    f.assert_clean();
    f.resume().unwrap();
    f.pause().unwrap();
    assert_eq!(f.manifest(), evidence);
    assert_eq!(stored().unwrap()["lastResult"]["failureCode"], "ENROLLMENT");
    assert_eq!(f.fake.disabled.get(), 0);
}

#[test]
fn missing_task_requires_exact_unsent_enrollment_evidence() {
    for case in [
        "listed",
        "phase",
        "result",
        "terminalAt",
        "date",
        "extra",
        "armed",
        "state",
    ] {
        let f = Fixture::new();
        let mut data = f.finish("DISARMED", "ENROLLMENT", false);
        if case == "listed" {
            f.fake.listed_only.set(true);
        } else {
            f.fake.task.take();
            match case {
                "phase" => data["execution"]["phase"] = json!("postDispatch"),
                "result" => data["execution"]["result"] = json!("INDETERMINATE"),
                "terminalAt" => data["execution"]["terminalAt"] = Value::Null,
                "date" => data["execution"]["terminalAt"] = json!("invalid"),
                "extra" => data["execution"]["provisional"] = json!(true),
                "armed" => data["armed"] = json!(true),
                "state" => data["state"] = json!("FAILED"),
                _ => unreachable!(),
            }
            save(&f.job.path, &data).unwrap();
        }
        assert!(f.pause().is_err(), "{case}");
        f.assert_pending();
        assert_eq!(f.manifest(), data);
        assert_eq!(f.fake.disabled.get(), 0);
    }
}

#[test]
fn direct_pause_clears_only_verified_missing_unsent_jobs() {
    for folder_missing in [true, false] {
        let f = Fixture::new();
        f.fake.task.take();
        f.fake.enabled.set(false);
        if folder_missing {
            pause_with::<&Fake>(Duration::ZERO, stored, || Err("NOT_INSTALLED")).unwrap();
        } else {
            f.fake.broken.set(true);
            assert_eq!(f.pause(), Err("SCHEDULER"));
            f.assert_pending();
            f.fake.broken.set(false);
            assert_eq!(f.resume(), Err("MISSING_TASK"));
            f.assert_pending();
            f.pause().unwrap();
        }
        f.assert_clean();
        assert_eq!(f.manifest()["execution"]["failureCode"], "PAUSED");
        assert_eq!(f.fake.disabled.get(), 0);
    }
}
#[test]
fn missing_task_never_discards_sending_evidence_or_other_jobs() {
    for case in ["sent", "other", "cancel"] {
        let f = Fixture::new();
        f.fake.task.take();
        match case {
            "sent" => {
                f.finish("INDETERMINATE", "UNCONFIRMED", true);
            }
            "other" => save(&f.job.path.with_file_name("extra.json"), &f.job.data).unwrap(),
            _ => save(
                &f.job.path.with_extension("json.cancel"),
                &json!({"jobId":"other"}),
            )
            .unwrap(),
        }
        let before = f.manifest();
        assert!(f.pause().is_err());
        f.assert_pending();
        assert_eq!(f.manifest(), before);
    }
}
#[test]
fn altered_tasks_fail_closed() {
    for enabled in [true, false] {
        for (from, to) in [
            ("LeastPrivilege", "HighestAvailable"),
            ("--live", "--live --other"),
            ("<TimeTrigger>", "<TimeTrigger><Enabled>false</Enabled>"),
        ] {
            let f = Fixture::new();
            f.fake.enabled.set(enabled);
            let original = f.fake.task.take().unwrap();
            let changed = original.1.replace(from, to);
            assert_ne!(changed, original.1);
            f.fake.task.replace(Some((original.0.clone(), changed)));
            let failed = f.pause();
            assert!(failed.is_err());
            assert_ne!(failed, Err("MISSING_TASK"));
            assert_eq!(f.resume(), failed);
            f.assert_pending();
            assert_eq!(f.manifest(), f.job.data);
            assert_eq!(stored().unwrap()["quarantine"], json!([]));
            assert_eq!(f.fake.disabled.get(), 0);
            // The same job is cleaned up once its own task is back.
            f.fake.task.replace(Some(original));
            f.resume().unwrap();
            f.assert_clean();
        }
    }
}

#[test]
fn scheduler_failure_can_be_retried() {
    let f = Fixture::new();
    f.fake.broken.set(true);
    assert_eq!(f.pause(), Err("SCHEDULER"));
    f.assert_pending();
    assert!(f.fake.enabled.get());
    f.fake.broken.set(false);
    f.resume().unwrap();
    f.assert_clean();
}

#[test]
fn interrupted_cleanup_keeps_the_first_result() {
    let f = Fixture::new();
    let guard = lock(&f.state("dispatch.lock")).unwrap();
    f.pause().unwrap();
    drop(guard);
    // The manifest was retired, but the policy write never happened.
    let evidence = f.finish("DISARMED", "PAUSED", false);
    f.assert_pending();
    f.resume().unwrap();
    f.assert_clean();
    assert_eq!(f.manifest(), evidence);
}

#[test]
fn clean_pause_uses_no_scheduler_and_writes_nothing() {
    let f = Fixture::new();
    f.pause().unwrap();
    f.assert_clean();
    let before = std::fs::read(policy().unwrap()).unwrap();
    f.fake.opened.set(0);
    f.pause().unwrap();
    f.resume().unwrap();
    assert_eq!(f.fake.opened.get(), 0);
    assert_eq!(std::fs::read(policy().unwrap()).unwrap(), before);
}

#[test]
fn unverified_job_is_left_alone() {
    let f = Fixture::new();
    let mut p = stored().unwrap();
    p["jobBinding"] = json!("c".repeat(64));
    save(&policy().unwrap(), &p).unwrap();
    assert_eq!(f.pause(), Err("JOB_BINDING"));
    assert_eq!(f.resume(), Err("JOB_BINDING"));
    let after = stored().unwrap();
    assert_eq!(after["enabled"], false);
    assert_eq!(after["currentJob"], p["currentJob"]);
    assert_eq!(f.manifest(), f.job.data);
    assert!(!f.job.cancelled());
    assert_eq!(f.fake.opened.get(), 0);
}

#[test]
fn cleanup_refuses_an_enabled_policy() {
    let f = Fixture::new();
    let mut p = stored().unwrap();
    assert_eq!(finish_pause(&mut p, Ok(&&f.fake), true), Err("POLICY"));
    assert_eq!(stored().unwrap(), p);
    assert!(!f.job.cancelled() && f.fake.enabled.get());
    assert_eq!(f.status()["pausePending"], false);
}

#[test]
fn only_a_requested_cancel_is_shown_as_a_pause() {
    let f = Fixture::new();
    f.finish("FAILED", "CANCELLED", false);
    // An installation can also stop the guard.
    assert_eq!(f.status()["lastResult"], "FAILED");
    assert_eq!(f.status()["lastFailureCode"], "CANCELLED");
    let marker = f.job.path.with_extension("json.cancel");
    save(&marker, &json!({"jobId":"different"})).unwrap();
    assert!(f.job.cancelled());
    assert_eq!(f.status()["lastResult"], "FAILED");
    f.job.cancel().unwrap();
    assert_eq!(f.status()["lastResult"], "DISARMED");
    assert_eq!(f.status()["lastFailureCode"], "PAUSED");
    f.finish("FAILED", "CLI_CHANGED", false);
    assert_eq!(f.status()["lastResult"], "FAILED");
    assert_eq!(f.status()["lastFailureCode"], "CLI_CHANGED");
}

#[test]
#[ignore = "Creates and removes an isolated Windows scheduler folder"]
fn windows_task_stays_verifiable_after_disabling() {
    let f = Fixture::new();
    Tasks::isolated(|tasks| {
        let action = xml(&exe().unwrap(), Some((&f.job.path, f.job.t))).unwrap();
        tasks.register(&f.job.name, &action).unwrap();
        assert_eq!(check_reservation(tasks, &f.job), Ok(()));
        let mut p = stored().unwrap();
        p["enabled"] = json!(false);
        assert_eq!(disable_job_task(tasks, &f.job), Ok(false));
        assert_eq!(check_reservation(tasks, &f.job), Err(CONSUME_DISABLED));
        assert_eq!(finish_pause(&mut p, Ok(tasks), true), Ok(true));
        assert!(!tasks.get(&f.job.name).unwrap().enabled);
        assert!(stored().unwrap()["currentJob"].is_null());
    });
}

#[test]
#[ignore = "Uses an empty, isolated Windows scheduler folder"]
fn confirmed_missing_tasks_can_be_retired_by_direct_pause() {
    let f = Fixture::new();
    Tasks::isolated(|tasks| {
        assert_eq!(check_reservation(tasks, &f.job), Err(CONSUME_MISSING));
        let mut p = stored().unwrap();
        p["enabled"] = json!(false);
        store(&mut p).unwrap();
        assert_eq!(finish_pause(&mut p, Ok(tasks), false), Err("MISSING_TASK"));
        f.assert_pending();
        assert_eq!(finish_pause(&mut p, Ok(tasks), true), Ok(true));
        assert!(stored().unwrap()["currentJob"].is_null());
        assert_eq!(f.manifest()["execution"]["failureCode"], "PAUSED");
        assert!(tasks.list().unwrap().is_empty());
    });
}

#[test]
fn stop_wins_over_an_in_flight_sync_even_on_network_error() {
    for (enabled, result) in [(true, Ok(())), (true, Err("TIME")), (false, Ok(()))] {
        let f = Fixture::new();
        if !enabled {
            f.pause().unwrap();
            f.assert_clean();
        }
        let mut sync = SyncLock::acquire(stored).unwrap();
        let dispatch = lock(&f.state("dispatch.lock")).unwrap();
        let observed = sync.query(enabled.then_some(&f.job), || {
            // A user action runs while a probe is outstanding. No sleeps:
            // even a zero timeout must suffice to revoke consent.
            f.pause().unwrap();
            result
        });
        assert_eq!(observed, Err("BUSY"));
        assert!(sync.controller.is_none());
        assert_eq!(stored().unwrap()["enabled"], false);
        drop(dispatch);
        if enabled {
            f.assert_pending();
            f.resume().unwrap();
        }
        f.assert_clean();
    }
}

#[test]
fn inspection_checks_both_snapshot_and_manifest_before_relocking() {
    let f = Fixture::new();
    let _dispatch = lock(&f.state("dispatch.lock")).unwrap();
    let mut sync = SyncLock::acquire(stored).unwrap();
    assert_eq!(
        sync.query(Some(&f.job), || Err::<(), _>("TIME")),
        Err("TIME")
    );
    assert!(sync.controller.is_some());
    assert_eq!(
        sync.query(Some(&f.job), || {
            f.finish("FAILED", "ACCOUNT", false);
            Ok(())
        }),
        Err("BUSY")
    );
    assert!(sync.controller.is_none());
    assert_eq!(f.manifest()["execution"]["failureCode"], "ACCOUNT");
}

#[test]
fn only_an_intact_prepared_record_can_be_cancelled_when_registration_was_interrupted() {
    for kind in ["clean", "posted", "outcome", "armed", "invalid"] {
        let mut f = Fixture::new();
        f.fake.task.take();
        f.fake.enabled.set(false);
        let j = &mut f.job;
        j.data["state"] = json!("PREPARED");
        j.data["armed"] = json!(kind == "armed");
        match kind {
            "posted" => j.data["execution"]["phase"] = json!("postDispatch"),
            "outcome" => j.data["execution"]["result"] = json!("FAILED"),
            "invalid" => j.data["execution"]["failureCode"] = json!("OTHER"),
            _ => {}
        }
        j.save().unwrap();
        if kind == "clean" {
            f.pause().unwrap();
            f.assert_clean();
            assert_eq!(f.manifest()["execution"]["failureCode"], "PAUSED");
            assert_eq!(stored().unwrap()["quarantine"], json!([]));
        } else {
            assert_eq!(f.pause(), Err("MISSING_TASK"), "{kind}");
            f.assert_pending();
            assert_eq!(f.manifest(), f.job.data);
        }
    }
}

// The send-path fixture already has a bound, running job and both file locks.
pub(crate) fn pause_running_job() {
    let fake = Fake::default();
    let j = Job::from(&stored().unwrap()).unwrap().unwrap();
    let action = xml(&exe().unwrap(), Some((&j.path, j.t))).unwrap();
    fake.task.replace(Some((j.name.clone(), action)));
    fake.enabled.set(true);
    fake.running.set(true);
    pause_with(Duration::ZERO, stored, || Ok(&fake)).unwrap();
    assert_eq!(stored().unwrap()["enabled"], false);
    assert!(!fake.enabled.get());
    assert!(j.cancelled());
}

#[test]
fn archived_removal_requires_a_matching_record_and_keeps_existing_barriers() {
    let mut f = Fixture::new();
    let mut p = stored().unwrap();
    f.job.finish("FAILED", REMOVED, false).unwrap();
    f.job.cancel().unwrap();
    recover_removals(&mut p, Some(&f.job), None).unwrap();
    assert_eq!(p["quarantine"], json!([]));
    clear(&mut p);
    let mut other = p.clone();
    other["accountEmailSha256"] = json!(digest(b"other"));
    recover_removals(&mut other, None, None).unwrap();
    assert_eq!(other["quarantine"], json!([]));
    p["nativeSha256"] = json!(digest(b"beta13"));
    recover_removals(&mut p, None, None).unwrap();
    let mut stronger = p.clone();
    stronger["quarantine"][0]["reason"] = json!("INDETERMINATE");
    let original = stronger.clone();
    recover_removals(&mut stronger, None, None).unwrap();
    assert_eq!(stronger, original);
    assert_eq!(barrier(&mut stronger, &[], now()), Ok(true));
    for (path, value) in [
        ("/execution/phase", json!("postDispatch")),
        ("/execution/terminalAt", json!("invalid")),
        ("/jobId", json!(uuid::Uuid::new_v4().to_string())),
        ("/task/name", json!("foreign")),
        ("/schedule/expiresAtUtc", json!(utc(now()))),
        ("/target/grantedAt", json!(-1)),
        ("/nativeSha256", json!("bad")),
    ] {
        let mut broken = f.job.data.clone();
        *broken.pointer_mut(path).unwrap() = value;
        save(&f.job.path, &broken).unwrap();
        p["quarantine"] = json!([]);
        assert!(recover_removals(&mut p, None, None).is_err(), "{path}");
        assert_eq!(p["quarantine"], json!([]));
    }
}
