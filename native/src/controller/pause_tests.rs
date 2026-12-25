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
}
impl JobTasks for &Fake {
    fn list(&self) -> R<Vec<Task>> {
        check(!self.broken.get(), "SCHEDULER")?;
        Ok(Vec::new())
    }
    fn get(&self, name: &str) -> R<Task> {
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
    fn disable(&self, name: &str) -> R<()> {
        self.get(name)?;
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
        let mut p = stored().unwrap();
        p["enabled"] = json!(false);
        assert_eq!(disable_job_task(tasks, &f.job), Ok(false));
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
        let mut sync = SyncLock::acquire().unwrap();
        let dispatch = lock(&f.state("dispatch.lock")).unwrap();
        let observed = sync.query_with(enabled.then_some(&f.job), stored, || {
            // A user action runs while a probe is outstanding. No sleeps:
            // even a zero timeout must suffice to revoke consent.
            f.pause().unwrap();
            result
        });
        assert_eq!(observed, Err("BUSY"));
        assert!(sync.0.is_none());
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
    let mut sync = SyncLock::acquire().unwrap();
    assert_eq!(
        sync.query_with(Some(&f.job), stored, || Err::<(), _>("TIME")),
        Err("TIME")
    );
    assert!(sync.0.is_some());
    assert_eq!(
        sync.query_with(Some(&f.job), stored, || {
            f.finish("FAILED", "ACCOUNT", false);
            Ok(())
        }),
        Err("BUSY")
    );
    assert!(sync.0.is_none());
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
