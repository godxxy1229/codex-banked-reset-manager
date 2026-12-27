//! Exercise sync, enrollment, pause and final consent with file-backed jobs.
//! Only scheduler operations, the CLI responses and verified time are simulated.
use super::{pause_tests::stored, *};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

#[derive(Default)]
struct Faults {
    lookup: Cell<Option<&'static str>>,
    inspect: Cell<Option<&'static str>>,
    change_account: Cell<bool>,
    confirm: Cell<Option<&'static str>>,
    refuse_create: Cell<bool>,
    refuse_disable: Cell<bool>,
    no_effect: Cell<bool>,
    replace_before_disable: Cell<bool>,
    running: Cell<bool>,
}
struct Lab {
    _dir: tempfile::TempDir,
    tasks: RefCell<BTreeMap<String, String>>,
    faults: Faults,
    registered: Cell<usize>,
    disabled: Cell<usize>,
    inspections: Cell<usize>,
    clock: Cell<i64>,
    expiry: i64,
    summary: RefCell<Value>,
}
impl Drop for Lab {
    fn drop(&mut self) {
        TEST_ROOT.with_borrow_mut(|r| *r = None);
    }
}
fn row(id: &str, expiry: i64) -> Value {
    json!({"id":id, "grantedAt":1, "expiresAt":expiry,
        "status":"available", "resetType":"codexRateLimits"})
}
fn bound() -> Job {
    Job::from(&stored().unwrap()).unwrap().unwrap()
}
impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        TEST_ROOT.with_borrow_mut(|r| *r = Some(dir.path().into()));
        for name in ["state", "manifests"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut p = json!({"schemaVersion":2,"enabled":true,"blocked":null,"quarantine":[],
            "currentJob":null,"jobBinding":null,"accountEmailSha256":digest(b"test"),
            "nativeSha256":digest(b"runner"),"approvedCli":{"codexVersion":"mock"}});
        store(&mut p).unwrap();
        let at = now() + 3600;
        let sync = xml(&exe().unwrap(), None).unwrap();
        Self {
            _dir: dir,
            tasks: RefCell::new(BTreeMap::from([(SYNC.to_owned(), sync)])),
            faults: Faults::default(),
            registered: Cell::new(0),
            disabled: Cell::new(0),
            inspections: Cell::new(0),
            clock: Cell::new(at),
            expiry: at + 3600,
            summary: RefCell::new(json!({"availableCount":1,"credits":[row("b",at+3600)]})),
        }
    }
    fn ready() -> Self {
        let lab = Self::new();
        lab.sync().unwrap();
        assert!(bound().armed());
        assert_eq!(lab.registered.get(), 1);
        lab
    }
    fn earlier(&self, left: i64, earlier_left: i64) {
        let at = self.expiry - left;
        self.clock.set(at);
        self.summary.replace(json!({"availableCount":2,
            "credits":[row("b",self.expiry),row("a",at+earlier_left)]}));
    }
    fn only_b(&self) {
        self.summary
            .replace(json!({"availableCount":1,"credits":[row("b",self.expiry)]}));
    }
    fn sync(&self) -> R<()> {
        sync_with(false, &|_| {}, stored, || Ok(self))
    }
    fn enable(&self) -> R<()> {
        sync_with(true, &|_| {}, stored, || Ok(self))
    }
    fn pause(&self) -> R<()> {
        pause_with(Duration::ZERO, stored, || Ok(self))
    }
    fn cleanup(&self) -> R<()> {
        finish_pending_with(stored, || Ok(self))
    }
    fn active(&self) -> usize {
        self.tasks
            .borrow()
            .iter()
            .filter(|(name, xml)| *name != SYNC && Task::stored(name, xml).enabled)
            .count()
    }
    fn assert_held(&self, job: &Job, code: &str) {
        let p = stored().unwrap();
        assert_eq!(bound().data, job.data);
        assert_eq!(p["blocked"]["code"], code);
        assert_eq!(
            status_at(&p, Some(job), self.clock.get())["reservationStatus"],
            "BLOCKED"
        );
        assert_eq!(begin_send(job, &p).err(), Some("BLOCKED"));
        assert_eq!(self.registered.get(), 1);
        assert_eq!(self.disabled.get(), 0);
    }
}
fn switched_off(xml: &str) -> String {
    xml.replace("</Settings>", "<Enabled>false</Enabled></Settings>")
}
impl JobTasks for &Lab {
    fn list_for(&self, _: &str) -> R<Vec<Task>> {
        Ok(self
            .tasks
            .borrow()
            .iter()
            .map(|(name, xml)| {
                let mut task = Task::stored(name, xml);
                task.running = self.faults.running.get() && name != SYNC;
                task
            })
            .collect())
    }
    fn get(&self, name: &str) -> R<Task> {
        if name != SYNC
            && let Some(code) = self.faults.lookup.take()
        {
            return Err(code);
        }
        self.list_for(name)?
            .into_iter()
            .find(|t| t.name == name)
            .ok_or("MISSING_TASK")
    }
    fn disable_checked(&self, name: &str, verify: impl FnOnce(&Task) -> R<()>) -> R<()> {
        if self.faults.replace_before_disable.take() {
            let changed = self.get(name)?.xml.replace("--live", "--other");
            self.tasks.borrow_mut().insert(name.into(), changed);
        }
        let live = self.get(name)?;
        verify(&live)?;
        assert!(live.enabled);
        self.disabled.set(self.disabled.get() + 1);
        check(!self.faults.refuse_disable.get(), "SCHEDULER")?;
        if !self.faults.no_effect.get() {
            self.tasks
                .borrow_mut()
                .insert(name.into(), switched_off(&live.xml));
        }
        Ok(())
    }
}
impl SyncBackend for &Lab {
    type Session = Self;
    fn recover(&self, p: &mut Value, current: Option<&Job>) -> R<()> {
        check_active(&self.list_for("")?, current)?;
        recover_removals(p, current, None)
    }
    fn create(&self, name: &str, xml: &str) -> R<()> {
        check(!self.faults.refuse_create.get(), "SCHEDULER")?;
        assert!(
            self.tasks
                .borrow_mut()
                .insert(name.into(), xml.into())
                .is_none()
        );
        self.registered.set(self.registered.get() + 1);
        Ok(())
    }
    fn inspect(&self, p: &Value) -> R<Verified<Self::Session>> {
        self.inspections.set(self.inspections.get() + 1);
        if let Some(code) = self.faults.inspect.take() {
            return Err(code);
        }
        let rows = server::parse(&self.summary.borrow())?;
        earliest(&rows)?;
        Ok((
            p["approvedCli"].clone(),
            if self.faults.change_account.take() {
                digest(b"other")
            } else {
                digest(b"test")
            },
            rows,
            "mock",
            *self,
        ))
    }
    fn current(session: &Self::Session) -> R<i64> {
        Ok(session.clock.get())
    }
    fn check_pin(_: &Self::Session, pin: &Value) -> R<()> {
        check(pin == &stored()?["approvedCli"], "CLI_CHANGED")
    }
    fn confirm(session: &mut Self::Session, _: &Value, target: &Value) -> R<Vec<Credit>> {
        if let Some(code) = session.faults.confirm.take() {
            return Err(code);
        }
        let rows = server::parse(&session.summary.borrow())?;
        check(
            earliest(&rows)?.is_some_and(|r| r.target == *target),
            "TARGET",
        )?;
        Ok(rows)
    }
    fn repin(
        &self,
        _: &mut SyncLock,
        _: &mut Self::Session,
        _: &mut Value,
        _: &mut Job,
        _: &Value,
    ) -> R<()> {
        unreachable!("the fake CLI pin is constant")
    }
}

#[test]
fn missing_or_disabled_requires_pause_even_after_external_restoration() {
    for code in [CONSUME_MISSING, CONSUME_DISABLED] {
        let lab = Lab::ready();
        let job = bound();
        let original = lab.tasks.borrow_mut().remove(&job.name).unwrap();
        if code == CONSUME_DISABLED {
            lab.tasks
                .borrow_mut()
                .insert(job.name.clone(), switched_off(&original));
        }
        lab.earlier(2400, 1800);
        for _ in 0..2 {
            assert_eq!(lab.sync(), Err(code));
            lab.assert_held(&job, code);
            assert_eq!(lab.active(), 0);
        }
        lab.tasks.borrow_mut().insert(job.name.clone(), original);
        assert_eq!(lab.sync(), Err(code));
        assert_eq!(lab.enable(), Err(code));
        lab.assert_held(&job, code);
        assert_eq!(lab.inspections.get(), 1);
        lab.pause().unwrap();
        lab.sync().unwrap();
        let p = stored().unwrap();
        assert_eq!(p["enabled"], false);
        assert!(p["currentJob"].is_null() && p["blocked"].is_null());
        assert_eq!((lab.active(), lab.registered.get()), (0, 1));
        lab.enable().unwrap();
        assert_ne!(bound().path, job.path);
        assert_eq!((lab.active(), lab.registered.get()), (1, 2));
    }
}

#[test]
fn lookup_failure_or_conflicting_inventory_is_not_confirmed_absence() {
    let lab = Lab::ready();
    let job = bound();
    for (error, reason) in [("SCHEDULER", "SCHEDULER"), ("MISSING_TASK", "TASK")] {
        lab.faults.lookup.set(Some(error));
        assert_eq!(lab.sync(), Err(reason));
        lab.assert_held(&job, reason);
        lab.sync().unwrap();
        assert_eq!(bound().data, job.data);
        assert!(stored().unwrap()["blocked"].is_null());
    }
    assert_eq!((lab.registered.get(), lab.disabled.get()), (1, 0));
}

#[test]
fn missing_folder_holds_only_a_live_reservation() {
    let lab = Lab::new();
    let missing = || sync_with::<&Lab>(false, &|_| {}, stored, || Err("NOT_INSTALLED"));
    assert_eq!(missing(), Err("NOT_INSTALLED"));
    lab.sync().unwrap();
    let job = bound();
    assert_eq!(missing(), Err(CONSUME_MISSING));
    assert_eq!(lab.sync(), Err(CONSUME_MISSING));
    lab.assert_held(&job, CONSUME_MISSING);
}

#[test]
fn repeated_sync_preserves_the_job_and_never_reprobes_a_manual_hold() {
    let lab = Lab::ready();
    let job = bound();
    let started = Instant::now();
    for _ in 0..20 {
        lab.sync().unwrap();
    }
    let active = started.elapsed();
    assert_eq!(bound().data, job.data);
    lab.tasks.borrow_mut().remove(&job.name);
    assert_eq!(lab.sync(), Err(CONSUME_MISSING));
    let held = stored().unwrap();
    let started = Instant::now();
    for _ in 0..20 {
        assert_eq!(lab.sync(), Err(CONSUME_MISSING));
    }
    eprintln!(
        "20 normal syncs {active:?}, 20 held syncs {:?}",
        started.elapsed()
    );
    assert_eq!(stored().unwrap(), held);
    assert_eq!(lab.inspections.get(), 21);
    lab.assert_held(&job, CONSUME_MISSING);
}

#[test]
fn failed_enrollment_stays_bound_until_pause_or_sync_proves_cleanup() {
    for (error, noop) in [("SCHEDULER", false), ("RPC", false), ("SCHEDULER", true)] {
        for pause in [true, false] {
            let lab = Lab::new();
            if error == "RPC" {
                lab.faults.confirm.set(Some(error));
            } else {
                lab.faults.lookup.set(Some(error));
            }
            lab.faults.refuse_disable.set(!noop);
            lab.faults.no_effect.set(noop);
            assert_eq!(lab.sync(), Err(error));
            let job = bound();
            assert!(unsent_terminal(&job, "DISARMED", "ENROLLMENT"));
            assert!(!job.armed());
            assert_eq!((lab.active(), lab.disabled.get()), (1, 1));
            if pause {
                assert!(lab.pause().is_err());
                assert_eq!(lab.enable(), Err("PAUSE_PENDING"));
                assert_eq!(stored().unwrap()["enabled"], false);
                assert!(job.cancel_matches());
                assert!(lab.cleanup().is_err());
                assert_eq!(bound().data, job.data);
            }
            lab.faults.refuse_disable.set(false);
            lab.faults.no_effect.set(false);
            if pause {
                lab.cleanup().unwrap();
                lab.sync().unwrap();
                assert!(stored().unwrap()["currentJob"].is_null());
                assert_eq!((lab.active(), lab.registered.get()), (0, 1));
            } else {
                lab.sync().unwrap();
                assert!(bound().armed());
                assert_ne!(bound().path, job.path);
                assert_eq!((lab.active(), lab.registered.get()), (1, 2));
            }
            assert_eq!(read(&job.path).unwrap(), job.data);
        }
    }
}

#[test]
fn registration_cleanup_requires_proof_of_absence_or_inactivity() {
    for case in ["refused", "idle", "running", "listed", "unreadable"] {
        let lab = Lab::new();
        lab.faults.refuse_create.set(case == "refused");
        lab.faults.running.set(case == "running");
        lab.faults.confirm.set(Some("RPC"));
        let inject = |stage| {
            if matches!(stage, Stage::Confirming) {
                lab.faults.lookup.set(match case {
                    "listed" => Some("MISSING_TASK"),
                    "unreadable" => Some("SCHEDULER"),
                    _ => None,
                });
            }
        };
        let result = sync_with(false, &inject, stored, || Ok(&lab));
        assert_eq!(
            result,
            Err(if case == "refused" {
                "SCHEDULER"
            } else {
                "RPC"
            })
        );
        assert_eq!(
            lab.disabled.get(),
            usize::from(matches!(case, "idle" | "running"))
        );
        let p = stored().unwrap();
        let clear = matches!(case, "refused" | "idle");
        assert_eq!(p["currentJob"].is_null(), clear, "{case}");
        assert_eq!(p["jobBinding"].is_null(), clear);
        if !clear {
            let job = bound();
            lab.tasks.borrow_mut().remove(&job.name);
            assert_eq!(lab.sync(), Err("MISSING_TASK"));
            assert_eq!(bound().data, job.data);
            lab.pause().unwrap();
            assert!(stored().unwrap()["currentJob"].is_null());
        }
    }
}

#[test]
fn orphaned_active_task_is_reported_without_claiming_ownership() {
    let lab = Lab::ready();
    let mut job = bound();
    job.finish("DISARMED", "ENROLLMENT", false).unwrap();
    let mut p = stored().unwrap();
    clear(&mut p);
    store(&mut p).unwrap();
    assert_eq!(lab.sync(), Err("EXTRA_TASK"));
    lab.pause().unwrap();
    assert!(stored().unwrap()["currentJob"].is_null());
    assert_eq!((lab.active(), lab.disabled.get()), (1, 0));
    assert!(!job.cancelled());
}

#[test]
fn replacement_at_disable_is_never_modified_or_detached() {
    for during_pause in [false, true] {
        let lab = Lab::new();
        lab.faults.replace_before_disable.set(true);
        if during_pause {
            lab.sync().unwrap();
        } else {
            lab.faults.confirm.set(Some("RPC"));
            assert_eq!(lab.sync(), Err("RPC"));
            assert_eq!(lab.sync(), Err("TASK_ACTION"));
        }
        let job = bound();
        assert_eq!(lab.pause(), Err("TASK_ACTION"));
        assert_eq!(lab.cleanup(), Err("TASK_ACTION"));
        assert_eq!((lab.active(), lab.disabled.get()), (1, 0));
        let changed = lab.tasks.borrow()[&job.name].clone();
        lab.tasks
            .borrow_mut()
            .insert(job.name.clone(), switched_off(&changed));
        assert_eq!(lab.cleanup(), Err("TASK_ACTION"));
        assert_eq!(bound().data, job.data);
        assert_eq!(lab.disabled.get(), 0);
        let original = xml(&exe().unwrap(), Some((&job.path, job.t))).unwrap();
        lab.tasks.borrow_mut().insert(job.name.clone(), original);
        lab.cleanup().unwrap();
        assert_eq!((lab.active(), lab.disabled.get()), (0, 1));
    }
}

#[test]
fn late_successor_requires_a_complete_refresh_and_absence_of_the_earlier_id() {
    let lab = Lab::ready();
    let job = bound();
    lab.earlier(840, 300);
    for _ in 0..2 {
        assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
        lab.assert_held(&job, EARLIER_TOO_LATE);
    }
    lab.only_b();
    lab.clock.set(job.t - 780);
    lab.faults.change_account.set(true);
    assert_eq!(lab.sync(), Err("ACCOUNT"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    for code in [
        "TIME",
        "RPC",
        "COMMAND",
        "LOST",
        "CLI_CHANGED",
        "ACCOUNT",
        "SCHEDULER",
    ] {
        lab.faults.inspect.set(Some(code));
        assert_eq!(lab.sync(), Err(code));
        lab.assert_held(&job, EARLIER_TOO_LATE);
    }
    lab.summary.borrow_mut()["availableCount"] = json!(2);
    assert_eq!(lab.sync(), Err("LIST"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    lab.earlier(780, 780);
    assert_eq!(lab.sync(), Err("TIE"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    // Moving A behind B is not the required proof of A's absence.
    lab.earlier(780, 900);
    assert_eq!(lab.sync(), Err("QUARANTINE"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    lab.only_b();
    lab.sync().unwrap();
    let p = stored().unwrap();
    assert!(p["blocked"].is_null());
    assert_eq!(p["quarantine"][0]["reason"], NEVER_ENROLLED);
    assert_eq!(bound().data, job.data);
    assert!(begin_send(&job, &p).is_ok());
    lab.earlier(740, 200);
    assert_eq!(lab.sync(), Err("QUARANTINE"));
    lab.assert_held(&job, "QUARANTINE");
    assert_eq!(begin_send(&job, &p).err(), Some("JOB"));
}

#[test]
fn a_waiting_guard_cannot_bypass_a_new_hold_or_resume_itself() {
    let lab = Lab::ready();
    let job = bound();
    lab.faults.running.set(true);
    lab.earlier(840, 300);
    assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
    lab.only_b();
    assert_eq!(lab.sync(), Err("BUSY"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    lab.faults.running.set(false);
    lab.sync().unwrap();
    assert_eq!(bound().data, job.data);
    assert!(stored().unwrap()["blocked"].is_null());
}

#[test]
fn an_unknown_prior_dispatch_prevents_releasing_a_skipped_credit() {
    let lab = Lab::ready();
    let job = bound();
    lab.earlier(840, 300);
    assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
    let first = server::parse(&lab.summary.borrow()).unwrap().remove(0);
    let mut old = Job::new(&stored().unwrap(), &first.target).unwrap();
    old.finish("INDETERMINATE", "LOST", true).unwrap();
    lab.only_b();
    assert_eq!(lab.sync(), Err("QUARANTINE"));
    lab.assert_held(&job, EARLIER_TOO_LATE);
    assert_eq!(stored().unwrap()["quarantine"][0]["reason"], TOO_LATE);
    assert_eq!(read(&old.path).unwrap(), old.data);
}

#[test]
fn altered_definition_during_a_hold_takes_priority_over_the_earlier_credit() {
    let lab = Lab::ready();
    let job = bound();
    lab.earlier(840, 300);
    assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
    lab.only_b();
    let original = lab.tasks.borrow()[&job.name].clone();
    lab.tasks
        .borrow_mut()
        .insert(job.name.clone(), original.replace("--live", "--other"));
    assert_eq!(lab.sync(), Err("TASK_ACTION"));
    lab.assert_held(&job, "TASK_ACTION");
    assert_eq!(lab.inspections.get(), 2);
    assert_eq!(lab.pause(), Err("TASK_ACTION"));
    assert_eq!((lab.disabled.get(), lab.active()), (0, 1));
}

#[test]
fn retiring_a_held_job_does_not_hide_a_new_enrollment_error() {
    let lab = Lab::ready();
    lab.earlier(840, 300);
    assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
    *lab.summary.borrow_mut() = json!({"availableCount":1,"credits":[row("c",lab.expiry+3600)]});
    lab.faults.confirm.set(Some("RPC"));
    assert_eq!(lab.sync(), Err("RPC"));
    let p = stored().unwrap();
    assert_eq!(p["blocked"]["code"], "RPC");
    assert_eq!(p["lastResult"]["failureCode"], REMOVED);
    assert_eq!((lab.active(), lab.registered.get()), (0, 2));
}

#[test]
fn only_two_late_credits_keep_the_existing_trigger() {
    for (b, a) in [(1124, 1123), (1125, 1124), (1440, 1125)] {
        let lab = Lab::ready();
        let job = bound();
        lab.earlier(b, a);
        if b < 1125 {
            assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
            lab.assert_held(&job, EARLIER_TOO_LATE);
        } else {
            lab.sync().unwrap();
            assert_eq!(lab.disabled.get(), 1);
            if a < 1125 {
                assert_eq!(lab.active(), 0);
                assert!(stored().unwrap()["currentJob"].is_null());
                lab.only_b();
                lab.sync().unwrap();
                assert_eq!(bound().data["target"], job.data["target"]);
            } else {
                assert_eq!(bound().data["target"]["creditIdSha256"], digest(b"a"));
            }
            assert_ne!(bound().path, job.path);
            assert_eq!((lab.active(), lab.registered.get()), (1, 2));
        }
    }
}

#[test]
fn cancellation_removed_target_and_cutoff_never_restore_a_held_job() {
    for case in ["pause", "cancel", "removed", "cutoff", "disabled"] {
        let lab = Lab::ready();
        let job = bound();
        lab.earlier(840, 660);
        assert_eq!(lab.sync(), Err(EARLIER_TOO_LATE));
        lab.only_b();
        match case {
            "pause" => lab.pause().unwrap(),
            "cancel" => job.cancel().unwrap(),
            "removed" => *lab.summary.borrow_mut() = json!({"availableCount":0,"credits":[]}),
            "cutoff" => lab.clock.set(job.t - 15),
            "disabled" => {
                let original = lab.tasks.borrow()[&job.name].clone();
                lab.tasks
                    .borrow_mut()
                    .insert(job.name.clone(), switched_off(&original));
            }
            _ => unreachable!(),
        }
        match case {
            "cancel" => assert_eq!(lab.sync(), Err("CANCELLED")),
            "disabled" => {
                assert_eq!(lab.sync(), Err(CONSUME_DISABLED));
                lab.assert_held(&job, CONSUME_DISABLED);
            }
            _ => {
                lab.sync().unwrap();
                assert_eq!(lab.active(), 0);
                assert!(stored().unwrap()["currentJob"].is_null());
            }
        }
        assert!(begin_send(&job, &stored().unwrap()).is_err());
        assert_eq!(lab.registered.get(), 1);
    }
}

#[test]
fn consent_is_rechecked_after_preparing_a_request() {
    for code in [CONSUME_MISSING, CONSUME_DISABLED, EARLIER_TOO_LATE] {
        let _lab = Lab::ready();
        let mut job = bound();
        let expected = stored().unwrap();
        let _dispatch = lock(&state("dispatch.lock").unwrap()).unwrap();
        job.finish("INDETERMINATE", DISPATCH_PENDING, true).unwrap();
        let mut changed = expected.clone();
        changed["blocked"] = json!({"code":code, "atUtc":utc(now())});
        store(&mut changed).unwrap();
        assert_eq!(begin_send(&job, &expected).err(), Some("JOB"));
        assert_eq!(begin_send(&job, &changed).err(), Some("BLOCKED"));
        assert!(!bound().armed());
    }
}
