//! Setup, removal and recovery around a missing or disabled sync task. Files are
//! temporary and the scheduler is in memory. Only windows_repair, which the
//! ignored interrupted_updates test calls, uses an isolated Windows folder.
use super::tests::{fixture_at, isolated};
use super::*;
use TaskState::{Disabled, Missing, Ready};
use std::{
    cell::{Cell, RefCell},
    panic::{AssertUnwindSafe, catch_unwind},
};

mod legacy_migration;

#[derive(Default)]
pub(super) struct Fake {
    pub(super) tasks: RefCell<Vec<Task>>,
    pub(super) calls: RefCell<Vec<String>>,
    /// Every call of this kind fails.
    pub(super) broken: Cell<&'static str>,
    /// Only the call with this number fails.
    fails: Cell<usize>,
    /// The process ends before or after the call with this number.
    ends: Cell<Option<(usize, bool)>>,
    /// Stop at the reservation write regardless of when sync is registered.
    end_job: Cell<Option<(&'static str, bool)>>,
    /// A task can disappear from just one of the two scheduler views.
    omit_sync: Cell<bool>,
    omit_lookup: Cell<bool>,
}
impl Fake {
    pub(super) fn set(&self, name: &str, xml: &str, enabled: bool, running: bool) {
        let mut tasks = self.tasks.borrow_mut();
        tasks.retain(|t| t.name != name);
        tasks.push(Task {
            name: name.into(),
            xml: xml.into(),
            enabled,
            running,
        });
    }
    fn call(&self, op: &str, name: &str, act: impl FnOnce()) -> R<()> {
        check(self.broken.get() != op, "SCHEDULER")?;
        self.calls.borrow_mut().push(format!("{op} {name}"));
        let n = self.calls.borrow().len();
        check(self.fails.get() != n, "SCHEDULER")?;
        let ends = |after| {
            self.ends.get() == Some((n, after))
                || (name.starts_with("Consume-") && self.end_job.get() == Some((op, after)))
        };
        assert!(!ends(false), "ended before {op}");
        act();
        assert!(!ends(true), "ended after {op}");
        Ok(())
    }
}
impl Scheduler for &Fake {
    fn list(&self) -> R<Vec<Task>> {
        check(self.broken.get() != "list", "SCHEDULER")?;
        let tasks = self.tasks.borrow();
        Ok(tasks
            .iter()
            .filter(|t| !(self.omit_sync.get() && t.name == SYNC))
            .map(|t| Task {
                name: t.name.clone(),
                xml: t.xml.clone(),
                enabled: t.enabled,
                running: t.running,
            })
            .collect())
    }
    fn get(&self, name: &str) -> R<Task> {
        check(self.broken.get() != "get", "TASK")?;
        check(!self.omit_lookup.get(), "MISSING_TASK")?;
        self.tasks
            .borrow()
            .iter()
            .find(|t| t.name == name)
            .map(|t| Task {
                name: t.name.clone(),
                xml: t.xml.clone(),
                enabled: t.enabled,
                running: t.running,
            })
            .ok_or("MISSING_TASK")
    }
    fn register(&self, name: &str, xml: &str) -> R<()> {
        let enabled = Task::stored(name, xml).enabled;
        self.call("register", name, || {
            if self.broken.get() != "noop" {
                self.set(name, xml, enabled, false);
            }
        })
    }
    fn disable(&self, name: &str) -> R<()> {
        self.call("disable", name, || {
            let mut tasks = self.tasks.borrow_mut();
            let task = tasks.iter_mut().find(|t| t.name == name).unwrap();
            if task.enabled {
                task.enabled = false;
                task.xml = switched_off(&task.xml);
            }
        })
    }
    fn delete(&self, name: &str) -> R<()> {
        self.call("delete", name, || match self.broken.get() {
            "noop" => (),
            "hidden" => self.omit_sync.set(true),
            "unreadable" => {
                self.tasks.borrow_mut().retain(|t| t.name != name);
                self.broken.set("get");
            }
            _ => self.tasks.borrow_mut().retain(|t| t.name != name),
        })
    }
    fn shortcut(&self, bin: &Path, link: &Path) -> R<()> {
        self.call("shortcut", "", || {
            fs::write(link, string(bin).unwrap()).unwrap()
        })
    }
}
/// The definition that Windows returns for a disabled task.
pub(super) fn switched_off(xml: &str) -> String {
    xml.replacen("</Settings>", "<Enabled>false</Enabled></Settings>", 1)
}
fn blocked(code: &str) -> Value {
    json!({"code":code,"atUtc":utc(now())})
}

/// An installation bound to an old runner, and the runner that replaces it.
struct Host {
    job: Job,
    old: PathBuf,
    next: PathBuf,
    fake: Fake,
}
/// Every file and task that an installation can change.
type World = (Vec<Option<Vec<u8>>>, Vec<(String, String, bool)>);
impl Host {
    fn new(state: TaskState) -> Self {
        Self::at(state, now() + 7200)
    }
    fn at(state: TaskState, expiry: i64) -> Self {
        let (_, job, old) = fixture_at(expiry);
        fs::write(shortcut().unwrap(), "original link").unwrap();
        let bytes = b"updated placeholder";
        let next = runtime(&digest(bytes)).unwrap();
        fs::write(&next, bytes).unwrap();
        let host = Self {
            job,
            old,
            next,
            fake: Fake::default(),
        };
        let action = xml(&host.old, Some((&host.job.path, host.job.t))).unwrap();
        host.fake.set(&host.job.name, &action, true, false);
        let sync = host.sync();
        match state {
            Ready => host.fake.set(SYNC, &sync, true, false),
            Disabled => host.fake.set(SYNC, &switched_off(&sync), false, false),
            Missing => {}
        }
        host
    }
    fn sync(&self) -> String {
        xml(&self.old, None).unwrap()
    }
    fn edit(&self, key: &str, value: Value) {
        let mut p = previous().unwrap();
        p[key] = value;
        save(&policy().unwrap(), &p).unwrap();
    }
    /// What a finished pause leaves behind.
    fn pause(&self) {
        let mut p = previous().unwrap();
        let mut job = Job::from(&p).unwrap().unwrap();
        job.cancel().unwrap();
        job.finish("DISARMED", "PAUSED", false).unwrap();
        p["enabled"] = json!(false);
        p["currentJob"] = Value::Null;
        p["jobBinding"] = Value::Null;
        save(&policy().unwrap(), &p).unwrap();
        if find(&self.fake.tasks.borrow(), &job.name).is_some() {
            (&self.fake).disable(&job.name).unwrap();
        }
        self.fake.calls.borrow_mut().clear();
    }
    fn missing_runner(&self) -> PathBuf {
        let src = root().unwrap().join("download.exe");
        fs::rename(&self.old, &src).unwrap();
        src
    }
    // Crash after the new shortcut and both runner copies, before finish().
    fn interrupt_after_backup(&self) {
        self.fake.ends.set(Some((4, true)));
        assert!(catch_unwind(AssertUnwindSafe(|| self.update())).is_err());
        self.fake.ends.set(None);
        self.fake.calls.borrow_mut().clear();
        let sha = hash(&self.next).unwrap();
        assert_eq!(previous().unwrap()["nativeSha256"], sha);
        assert_eq!(
            hash(&root().unwrap().join("backups/runner-current.exe")).unwrap(),
            sha
        );
    }
    /// check_install after its account, CLI and clock checks have passed.
    fn update(&self) -> R<TaskState> {
        self.update_in_time(true)
    }
    fn update_in_time(&self, in_time: bool) -> R<TaskState> {
        self.install_from(&self.next, in_time, true)
    }
    fn install_from(&self, src: &Path, in_time: bool, apply: bool) -> R<TaskState> {
        let tasks = &self.fake;
        let mut p = previous()?;
        let job = Job::from(&p)?;
        let repair = Repair::check_source(&p, src)?;
        let (_, list) = setup_tasks(Ok(tasks), job.as_ref())?;
        if let Some(repair) = repair {
            let result = repair.restore(&list, job.as_ref(), apply)?;
            assert_eq!(result["runnerOnly"], true);
            assert_eq!(result["migration"], false);
            assert!(result["repair"].is_null() && result["schedule"].is_null());
            return Ok(match text(&result, "syncState")? {
                "ready" => Ready,
                "disabled" => Disabled,
                "missing" => Missing,
                _ => panic!("unknown sync state"),
            });
        }
        let sync = admit(&list, &mut p, job.as_ref(), in_time)?;
        if !apply {
            return Ok(sync);
        }
        let found = Found {
            // The Python policy records approval time instead of codexHome.
            pin: if p["schemaVersion"] == 1 {
                self.job.data["runtime"].clone()
            } else {
                p["approvedCli"].clone()
            },
            account: text(&p, "accountEmailSha256")?.into(),
            time: "synchronized",
            at: &|| Ok(now()),
        };
        let bin = runner::install(src, None)?;
        switch(&tasks, &list, p, job, &bin, found)?;
        Ok(sync)
    }
    fn world(&self) -> World {
        let files = [policy(), shortcut(), Ok(self.job.path.clone())]
            .map(|p| fs::read(p.unwrap()).ok())
            .into();
        // Inspect the fake directly even when list() is the injected failure.
        let mut tasks: Vec<_> = self
            .fake
            .tasks
            .borrow()
            .iter()
            .map(|t| (t.name.clone(), t.xml.clone(), t.enabled))
            .collect();
        tasks.sort();
        (files, tasks)
    }
    /// The task list and policy are complete and belong to the new runner.
    fn assert_updated(&self, enabled: bool) {
        assert!(!marker().unwrap().exists());
        let p = previous().unwrap();
        assert_eq!(p["enabled"], enabled);
        assert_eq!(binding(&p).unwrap(), self.next);
        let job = Job::from(&p).unwrap();
        assert_eq!(job.is_some(), enabled);
        let list = (&self.fake).list().unwrap();
        assert_eq!(verify_existing(&list, &p, job.as_ref()), Ok(Ready));
        let active: Vec<_> = list
            .iter()
            .filter(|t| t.enabled && t.name != SYNC)
            .collect();
        assert_eq!(active.len(), usize::from(enabled));
        if let Some(job) = job {
            assert!(job.armed());
            for key in ["jobId", "target", "schedule"] {
                assert_eq!(job.data[key], self.job.data[key]);
            }
        }
    }
    fn assert_refused(&self, code: &'static str) {
        let before = self.world();
        assert_eq!(self.update(), Err(code));
        assert_eq!(self.world(), before);
        assert!(self.fake.calls.borrow().is_empty());
        assert!(!marker().unwrap().exists());
    }
}

#[test]
fn setup_repairs_only_a_missing_or_disabled_sync_task() {
    for state in [Ready, Disabled, Missing] {
        for paused in [false, true] {
            isolated(|| {
                let host = Host::new(state);
                if paused {
                    host.pause();
                }
                assert_eq!(host.update(), Ok(state));
                host.assert_updated(!paused);
                // Running setup again neither adds a reservation nor a task.
                let count = host.fake.tasks.borrow().len();
                assert_eq!(host.update(), Ok(Ready));
                host.assert_updated(!paused);
                assert_eq!(host.fake.tasks.borrow().len(), count);
            });
        }
    }
}

#[test]
fn missing_sync_and_consume_require_a_completed_pause() {
    for code in ["MISSING_TASK", "NOT_INSTALLED"] {
        isolated(|| {
            let host = Host::new(Missing);
            host.fake.tasks.borrow_mut().clear();
            host.edit("blocked", blocked(code));
            host.assert_refused("PAUSE_FIRST");
            // A cancellation request alone is not a completed pause.
            host.edit("enabled", json!(false));
            host.job.cancel().unwrap();
            host.assert_refused("PAUSE_FIRST");
            // Simulate the controller's explicit, verified pre-dispatch cleanup.
            host.pause();
            let retired = read(&host.job.path).unwrap();
            assert_eq!(retired["execution"]["phase"], "preDispatch");
            let (folder, list) = setup_tasks::<&Fake>(Err("NOT_INSTALLED"), None).unwrap();
            assert!(folder.is_none() && list.is_empty());
            assert_eq!(
                admit(&list, &mut previous().unwrap(), None, true),
                Ok(Missing)
            );
            assert_eq!(host.update(), Ok(Missing));
            host.assert_updated(false);
            let p = previous().unwrap();
            assert!(p["jobBinding"].is_null() && p["blocked"].is_null());
            assert_eq!(read(&host.job.path).unwrap(), retired);
            assert!(host.job.cancel_matches());
            assert!(
                host.fake
                    .calls
                    .borrow()
                    .iter()
                    .all(|op| !op.contains("Consume-"))
            );
        });
    }
}

#[test]
fn unconfirmed_absence_never_authorizes_setup() {
    isolated(|| {
        let host = Host::new(Missing);
        assert_eq!(
            setup_tasks::<&Fake>(Err("SCHEDULER"), Some(&host.job)).err(),
            Some("SCHEDULER")
        );
        for (op, code) in [("list", "SCHEDULER"), ("get", "TASK")] {
            host.fake.broken.set(op);
            host.assert_refused(code);
        }
        host.fake.tasks.borrow_mut().clear();
        host.assert_refused("TASK");
        host.pause();
        host.assert_refused("TASK");
    });
}

#[test]
fn only_matching_explicit_setup_restores_an_absent_runner() {
    for state in [Ready, Disabled, Missing] {
        for paused in [false, true] {
            isolated(|| {
                let host = Host::new(state);
                if paused {
                    host.pause();
                }
                let src = host.missing_runner();
                let before = host.world();
                host.assert_refused("RUNNER_MISMATCH");
                assert_eq!(host.install_from(&src, true, false), Ok(state));
                assert_eq!(host.world(), before);
                assert!(!host.old.exists() && !marker().unwrap().exists());
                assert!(host.fake.calls.borrow().is_empty());
                assert_eq!(host.install_from(&src, true, true), Ok(state));
                let p = previous().unwrap();
                assert_eq!(binding(&p).unwrap(), host.old);
                assert_eq!(fs::read(&host.old).unwrap(), fs::read(&src).unwrap());
                assert_eq!(p["enabled"], !paused);
                let job = Job::from(&p).unwrap();
                assert_eq!(job.is_some(), !paused);
                if let Some(job) = &job {
                    assert_eq!(job.data, host.job.data);
                    assert!(job.armed());
                }
                let tasks = &host.fake.tasks.borrow();
                assert_eq!(verify_existing(tasks, &p, job.as_ref()), Ok(state));
                assert_eq!(host.world(), before);
                assert!(host.fake.calls.borrow().is_empty());
                assert_eq!(
                    tasks.iter().filter(|t| t.enabled && t.name != SYNC).count(),
                    usize::from(!paused)
                );
            });
        }
    }
}

#[test]
fn file_only_repair_ignores_migration_margin_and_preserves_dispatch_evidence() {
    for left in [1125, 1124, 300, 0, -120] {
        isolated(|| {
            let at = now();
            let host = Host::at(Ready, at + left);
            let src = host.missing_runner();
            let in_time = available(host.job.t, at, at);
            host.edit("blocked", blocked("TIME"));
            host.edit("quarantine", json!([{"reason":"INDETERMINATE"}]));
            let before = host.world();
            assert_eq!(host.install_from(&src, in_time, false), Ok(Ready));
            assert!(!host.old.exists());
            assert_eq!(host.install_from(&src, in_time, true), Ok(Ready));
            assert_eq!(binding(&previous().unwrap()).unwrap(), host.old);
            assert_eq!(host.world(), before);
            assert!(!marker().unwrap().exists() && host.fake.calls.borrow().is_empty());
            if !in_time {
                assert_eq!(host.update_in_time(false), Err("NOT_MIGRATABLE"));
                assert_eq!(host.world(), before);
            }
        });
    }
}

#[test]
fn file_only_repair_never_resumes_a_pause_or_an_uncertain_job() {
    for sent in [false, true] {
        for missing in [false, true] {
            isolated(|| {
                let mut host = Host::at(Disabled, now() - 120);
                let src = host.missing_runner();
                if sent {
                    host.job.finish("INDETERMINATE", "LOST", true).unwrap();
                } else {
                    host.edit("enabled", json!(false));
                    host.job.cancel().unwrap();
                }
                if missing {
                    host.fake.tasks.borrow_mut().retain(|t| t.name == SYNC);
                } else {
                    (&host.fake).disable(&host.job.name).unwrap();
                    host.fake.calls.borrow_mut().clear();
                }
                let cancel = host.job.path.with_extension("json.cancel");
                let cancelled = fs::read(&cancel).ok();
                let before = host.world();
                assert_eq!(host.install_from(&src, false, true), Ok(Disabled));
                assert_eq!(fs::read(cancel).ok(), cancelled);
                assert_eq!(host.world(), before);
                assert!(!Job::from(&previous().unwrap()).unwrap().unwrap().armed());
                assert!(host.fake.calls.borrow().is_empty());
            });
        }
    }
}

#[test]
fn file_only_repair_checks_disabled_tasks_inventory_and_lookup_failures() {
    isolated(|| {
        let host = Host::new(Disabled);
        let src = host.missing_runner();
        host.edit("enabled", json!(false));
        let refuse = |code| {
            let before = host.world();
            assert_eq!(host.install_from(&src, false, true), Err(code));
            assert_eq!(host.world(), before);
            assert!(!host.old.exists() && host.fake.calls.borrow().is_empty());
        };
        let action = xml(&host.old, Some((&host.job.path, host.job.t))).unwrap();
        let off = switched_off(&action);
        host.fake.set(
            &host.job.name,
            &off.replace("--live", "--wrong"),
            false,
            false,
        );
        refuse("TASK_ACTION");
        host.fake.set(&host.job.name, &off, false, true);
        refuse("BUSY");
        host.fake.set(&host.job.name, &off, false, false);
        host.fake.set("Consume-Other", "", true, false);
        refuse("EXTRA_TASK");
        host.fake.tasks.borrow_mut().retain(|t| t.name == SYNC);
        host.fake.broken.set("get");
        refuse("TASK");
        host.fake.broken.set("");
        host.edit("jobBinding", json!(digest(b"wrong binding")));
        refuse("JOB_BINDING");
    });
}

#[test]
fn matching_bytes_do_not_excuse_an_unreadable_or_changed_runner() {
    use std::os::windows::fs::OpenOptionsExt;
    isolated(|| {
        let host = Host::new(Ready);
        let src = root().unwrap().join("download.exe");
        fs::copy(&host.old, &src).unwrap();
        let before = host.world();
        let deny = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&host.old)
            .unwrap();
        assert_eq!(host.install_from(&src, true, true), Err("BINARY"));
        drop(deny);
        fs::write(&host.old, b"tampered").unwrap();
        assert_eq!(host.install_from(&src, true, true), Err("POLICY"));
        assert_eq!(fs::read(&host.old).unwrap(), b"tampered");
        fs::remove_file(&host.old).unwrap();
        let repair = Repair::check_source(&previous().unwrap(), &src)
            .unwrap()
            .unwrap();
        assert_eq!(
            runner::install(&host.next, Some(&repair)),
            Err("RUNNER_MISMATCH")
        );
        assert!(!host.old.exists());
        fs::write(&host.old, b"racing writer").unwrap();
        assert_eq!(runner::install(&src, Some(&repair)), Err("BINARY"));
        assert_eq!(fs::read(&host.old).unwrap(), b"racing writer");
        fs::remove_file(&host.old).unwrap();
        fs::create_dir(&host.old).unwrap();
        assert_eq!(host.install_from(&src, true, true), Err("BINARY"));
        assert_eq!(host.world(), before);
        assert!(host.fake.calls.borrow().is_empty());
    });
}

#[test]
fn a_rejected_reservation_does_not_publish_the_runner() {
    isolated(|| {
        let host = Host::new(Ready);
        let src = host.missing_runner();
        let before = host.world();
        let wrong = xml(&host.next, None).unwrap();
        host.fake.set(SYNC, &wrong, true, false);
        assert_eq!(host.install_from(&src, true, true), Err("TASK_COMMAND"));
        host.fake.set(SYNC, &host.sync(), true, false);
        let wrong = xml(&host.next, Some((&host.job.path, host.job.t))).unwrap();
        host.fake.set(&host.job.name, &wrong, true, false);
        assert_eq!(host.install_from(&src, true, true), Err("TASK_COMMAND"));
        assert!(!host.old.exists() && !marker().unwrap().exists());
        assert_eq!(host.world().0, before.0);
        assert!(host.fake.calls.borrow().is_empty());
    });
}

#[test]
fn interrupted_repair_keeps_the_snapshot_bound_and_paused() {
    isolated(|| {
        let host = Host::new(Missing);
        host.fake.tasks.borrow_mut().clear();
        host.pause();
        let src = host.missing_runner();
        let before = host.world();
        assert_eq!(host.install_from(&src, false, true), Ok(Missing));
        assert_eq!(host.world(), before);
        assert!(host.fake.calls.borrow().is_empty());
        // Only a separate, ordinary update can register ManagerSync.
        host.fake.ends.set(Some((1, true)));
        assert!(catch_unwind(AssertUnwindSafe(|| host.install_from(&src, true, true))).is_err());
        host.fake.ends.set(None);
        assert_eq!(load(), Err("MIGRATION"));
        let plan = Plan::read().unwrap();
        assert!(plan.job.is_none());
        assert_eq!(plan.sync, Missing);
        assert_eq!(binding(&plan.policy).unwrap(), host.old);
        plan.apply(&&host.fake, Plan::verify_target).unwrap();
        assert_eq!(host.world(), before);
        assert_eq!(previous().unwrap()["enabled"], false);
        assert!(!marker().unwrap().exists());
        host.update().unwrap();
        host.assert_updated(false);
    });
}

#[test]
fn recovery_will_not_overwrite_an_unverified_live_task() {
    isolated(|| {
        let host = Host::new(Ready);
        let tasks = &host.fake;
        backup(&tasks.list().unwrap(), Some(&host.job)).unwrap();
        let plan = Plan::read().unwrap();
        let original = xml(&host.old, Some((&host.job.path, host.job.t))).unwrap();
        let altered = original.replace("--live", "--other");
        for enabled in [true, false] {
            let action = if enabled {
                altered.clone()
            } else {
                switched_off(&altered)
            };
            tasks.set(&host.job.name, &action, enabled, false);
            let before = host.world();
            assert_eq!(plan.apply(&tasks, |_| Ok(now())), Err("RECOVERY_CHANGED"));
            assert_eq!(host.world(), before);
        }
        tasks.tasks.borrow_mut().retain(|t| t.name == SYNC);
        tasks.broken.set("get");
        assert_eq!(plan.apply(&tasks, |_| Ok(now())), Err("TASK"));
        assert!(tasks.calls.borrow().is_empty() && marker().unwrap().exists());
        tasks.broken.set("");
        tasks.set(&host.job.name, &switched_off(&original), false, false);
        plan.apply(&tasks, |_| Ok(now())).unwrap();
        assert!(!marker().unwrap().exists());
    });
}

#[test]
fn interrupted_cli_change_blocks_preview_and_install_before_inspection() {
    isolated(|| {
        let host = Host::new(Ready);
        // A second local check prevents any real inspection even on regression.
        save(&state("enrollment.json").unwrap(), &json!({})).unwrap();
        for next in [json!({"codexVersion":"mock"}), Value::Null] {
            host.edit("blocked", json!({"code":"CLI_CHANGED","nextCli":next}));
            let before = host.world();
            assert_eq!(check_install(false), Err("CLI_CHANGED"));
            assert_eq!(check_install(true), Err("CLI_CHANGED"));
            assert_eq!(host.world(), before);
            assert!(!marker().unwrap().exists());
        }
        host.edit("blocked", blocked("CLI_CHANGED"));
        assert_eq!(check_install(false), Err("POLICY"));
    });
}

#[test]
fn a_changed_task_or_runner_is_never_replaced() {
    let root = |host: &Host| string(&host.old).unwrap().to_owned();
    for off in [false, true] {
        for (from, to, code) in [
            ("", r"C:\other.exe", "TASK_COMMAND"),
            ("sync --scheduled", "sync --other", "TASK_ACTION"),
            ("LeastPrivilege", "HighestAvailable", "TASK_SETTINGS"),
            ("PT30M", "PT5M", "TASK_SYNC"),
            (
                "</LogonTrigger>",
                "<Enabled>false</Enabled></LogonTrigger>",
                "TASK_SETTINGS",
            ),
        ] {
            isolated(|| {
                let host = Host::new(Ready);
                let from = if from.is_empty() {
                    root(&host)
                } else {
                    from.into()
                };
                let mut xml = host.sync().replacen(&from, to, 1);
                assert_ne!(xml, host.sync());
                if off {
                    xml = switched_off(&xml);
                }
                host.fake.set(SYNC, &xml, !off, false);
                host.assert_refused(code);
                host.pause();
                let p = previous().unwrap();
                assert_eq!(remove(&&host.fake, p), Err(code));
                assert!(host.fake.calls.borrow().is_empty());
            });
        }
    }
    isolated(|| {
        // Disabled without the switch that Windows writes.
        let host = Host::new(Ready);
        host.fake.set(SYNC, &host.sync(), false, false);
        host.assert_refused("TASK_SETTINGS");
        host.fake.set(SYNC, &host.sync(), true, true);
        host.assert_refused("BUSY");
    });
    for state in [Disabled, Missing] {
        isolated(|| {
            let host = Host::new(state);
            fs::write(&host.old, b"replaced").unwrap();
            host.assert_refused("POLICY");
        });
        // The reservation itself must still be registered as it was.
        isolated(|| {
            let host = Host::new(state);
            host.fake.set("Consume-Other", "", true, false);
            host.assert_refused("EXTRA_TASK");
            host.fake.tasks.borrow_mut().retain(|t| t.name == SYNC);
            host.assert_refused(if state == Missing {
                "PAUSE_FIRST"
            } else {
                "MISSING_TASK"
            });
            let other = xml(&host.old, Some((&host.job.path, host.job.t + 60))).unwrap();
            host.fake.set(&host.job.name, &other, true, false);
            host.assert_refused("TASK_TIME");
        });
    }
    // Nothing binds a Python policy to its runner once the task is gone.
    isolated(|| {
        Host::new(Missing).edit("schemaVersion", json!(1));
        let p = previous().unwrap();
        assert_eq!(sync_task(&[], &p), Err("MISSING_TASK"));
    });
}

#[test]
fn only_errors_that_setup_has_resolved_are_cleared() {
    for (code, states) in [
        ("TIME", &[Ready, Disabled, Missing][..]),
        ("RPC", &[Ready, Disabled, Missing]),
        ("LOST", &[Ready, Disabled, Missing]),
        ("COMMAND", &[Ready, Disabled, Missing]),
        ("MISSING_TASK", &[Missing]),
        ("NOT_INSTALLED", &[Missing]),
        ("TASK_ACTION", &[Disabled]),
        ("ACCOUNT", &[]),
        ("NO_CLI", &[]),
        ("QUARANTINE", &[]),
    ] {
        for state in [Ready, Disabled, Missing] {
            isolated(|| {
                let host = Host::new(state);
                host.edit("blocked", blocked(code));
                if states.contains(&state) {
                    assert_eq!(host.update(), Ok(state), "{code}");
                    host.assert_updated(true);
                    assert!(previous().unwrap()["blocked"].is_null());
                } else {
                    host.assert_refused(if state == Ready {
                        "NOT_MIGRATABLE"
                    } else {
                        "PAUSE_FIRST"
                    });
                }
            });
        }
        // Without a reservation setup continues, but keeps an open problem.
        isolated(|| {
            let host = Host::new(Missing);
            host.pause();
            host.edit("blocked", blocked(code));
            host.update().unwrap();
            host.assert_updated(false);
            let p = previous().unwrap();
            assert_eq!(p["blocked"].is_null(), states.contains(&Missing), "{code}");
        });
    }
}

#[test]
fn a_reservation_that_cannot_move_is_kept() {
    for (state, code) in [
        (Ready, "NOT_MIGRATABLE"),
        (Disabled, "PAUSE_FIRST"),
        (Missing, "PAUSE_FIRST"),
    ] {
        isolated(|| {
            let host = Host::new(state);
            let before = host.world();
            assert_eq!(host.update_in_time(false), Err(code));
            assert_eq!(host.world(), before);
            // The guard stopped because the sync task was gone.
            let mut job = Job::from(&previous().unwrap()).unwrap().unwrap();
            job.finish("FAILED", "MISSING_TASK", false).unwrap();
            (&host.fake).disable(&job.name).unwrap();
            host.fake.calls.borrow_mut().clear();
            host.assert_refused(code);
            // A pause retires it, and setup then works.
            host.pause();
            assert_eq!(host.update(), Ok(state));
            host.assert_updated(false);
        });
    }
}

#[test]
fn a_failed_update_restores_the_previous_state() {
    for state in [Ready, Disabled, Missing] {
        // disable, register, register, shortcut
        for fails in 1..=4 {
            isolated(|| {
                let host = Host::new(state);
                host.edit("blocked", blocked("RPC"));
                let before = host.world();
                host.fake.fails.set(fails);
                assert_eq!(host.update(), Err("SCHEDULER"));
                assert_eq!(host.world(), before, "{state:?} {fails}");
                assert!(!marker().unwrap().exists());
                host.fake.fails.set(0);
                assert_eq!(host.update(), Ok(state));
                host.assert_updated(true);
            });
        }
    }
}

#[test]
fn an_interrupted_update_is_recovered_exactly() {
    for (state, code) in [
        (Ready, "TIME"),
        (Disabled, "TASK_ACTION"),
        (Missing, "MISSING_TASK"),
    ] {
        for step in 1..=4 {
            for after in [false, true] {
                isolated(|| {
                    let host = Host::new(state);
                    host.edit("blocked", blocked(code));
                    let before = host.world();
                    host.fake.ends.set(Some((step, after)));
                    assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
                    host.fake.ends.set(None);
                    assert_eq!(load(), Err("MIGRATION"));
                    let plan = Plan::read().unwrap();
                    assert_eq!(plan.sync, state);
                    // Another program in the sync task stops the recovery.
                    let tasks = (&host.fake).list().unwrap();
                    let live = find(&tasks, SYNC).map(|t| (t.xml.clone(), t.enabled));
                    host.fake.set(SYNC, "<Task/>", true, false);
                    assert_eq!(plan.validate(&&host.fake), Err("RECOVERY_CHANGED"));
                    host.fake.tasks.borrow_mut().retain(|t| t.name != SYNC);
                    if let Some((xml, enabled)) = live {
                        host.fake.set(SYNC, &xml, enabled, false);
                    }
                    plan.apply(&&host.fake, |_| Ok(now())).unwrap();
                    assert_eq!(host.world(), before, "{state:?} {step} {after}");
                    assert!(!marker().unwrap().exists());
                    assert_eq!(host.update(), Ok(state));
                    host.assert_updated(true);
                });
            }
        }
    }
}

#[test]
fn both_copies_are_ready_before_the_first_scheduler_change() {
    for step in 1..=4 {
        isolated(|| {
            let host = Host::new(Ready);
            let before = host.world();
            host.fake.ends.set(Some((step, false)));
            assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
            host.fake.ends.set(None);
            fs::remove_file(&host.next).unwrap();
            fs::remove_file(&host.old).unwrap();
            Plan::read()
                .unwrap()
                .apply(&&host.fake, |_| Ok(now()))
                .unwrap();
            assert_eq!(host.world(), before);
            assert_eq!(binding(&previous().unwrap()).unwrap(), host.old);
            assert!(!host.next.exists() && !marker().unwrap().exists());
        });
    }
}

#[test]
fn recovery_accepts_verified_missing_update_runners() {
    for absent in [0, 1, 2, 3] {
        isolated(|| {
            let host = Host::new(Ready);
            let before = host.world();
            host.interrupt_after_backup();
            let snap = read(&marker().unwrap()).unwrap();
            assert_eq!(snap["format"], 3);
            assert_eq!(snap["previousNativeSha256"], hash(&host.old).unwrap());
            assert_eq!(snap["targetNativeSha256"], hash(&host.next).unwrap());
            if absent & 1 != 0 {
                fs::remove_file(&host.old).unwrap();
            }
            if absent & 2 != 0 {
                fs::remove_file(&host.next).unwrap();
            }
            let interrupted = host.world();
            let plan = Plan::read().unwrap();
            plan.validate(&&host.fake).unwrap();
            assert_eq!(host.world(), interrupted);
            assert_eq!(host.old.exists(), absent & 1 == 0);
            assert_eq!(host.next.exists(), absent & 2 == 0);
            plan.apply(&&host.fake, |_| Ok(now())).unwrap();
            assert_eq!(host.world(), before);
            assert_eq!(binding(&previous().unwrap()).unwrap(), host.old);
            assert_eq!(host.next.exists(), absent & 2 == 0);
            assert!(!marker().unwrap().exists());
        });
    }
}

#[test]
fn missing_target_requires_both_exact_copies_through_confirmation() {
    for slot in ["runner-current.exe", "runner-previous.exe"] {
        isolated(|| {
            let host = Host::new(Ready);
            host.interrupt_after_backup();
            fs::remove_file(&host.next).unwrap();
            let before = host.world();
            let plan = Plan::read().unwrap();
            let copy = root().unwrap().join("backups").join(slot);
            let record = copy.with_extension("exe.sha256");
            let sha = hash(&copy).unwrap();
            // Even a matching replacement digest cannot supply a new pin.
            assert_eq!(
                plan.apply(&&host.fake, |_| {
                    fs::write(&record, digest(b"other")).unwrap();
                    fs::write(&copy, b"other").unwrap();
                    Ok(now())
                }),
                Err("BACKUP")
            );
            fs::write(&record, sha).unwrap();
            assert_eq!(Plan::read().err(), Some("RUNNER_MISMATCH"));
            fs::remove_file(&record).unwrap();
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            assert_eq!(host.world(), before);
            assert!(!host.next.exists() && marker().unwrap().exists());
            assert!(host.fake.calls.borrow().is_empty());
        });
    }
}

#[test]
fn update_pins_never_authorize_a_third_runner_or_changed_dispatch() {
    isolated(|| {
        let host = Host::new(Ready);
        host.interrupt_after_backup();
        fs::remove_file(&host.old).unwrap();
        fs::remove_file(&host.next).unwrap();
        let plan = Plan::read().unwrap();
        let other = runtime(&digest(b"unrelated version")).unwrap();
        fs::write(&other, b"unrelated version").unwrap();
        let wrong_dir = root().unwrap().join(host.next.file_name().unwrap());
        let refuse = || {
            let before = host.world();
            assert_eq!(
                plan.apply(&&host.fake, |_| Ok(now())),
                Err("RECOVERY_CHANGED")
            );
            assert_eq!(host.world(), before);
            assert!(!host.next.exists() && !host.old.exists());
            assert!(host.fake.calls.borrow().is_empty() && marker().unwrap().exists());
        };
        for name in [SYNC, &host.job.name] {
            let original = (&host.fake).get(name).unwrap().xml;
            for altered in [
                original.replace(string(&host.next).unwrap(), string(&other).unwrap()),
                original.replace(string(&host.next).unwrap(), string(&wrong_dir).unwrap()),
                original.replace("<Arguments>", "<Arguments>extra "),
            ] {
                assert_ne!(altered, original);
                host.fake.set(name, &altered, true, false);
                refuse();
                host.fake.set(name, &switched_off(&altered), false, false);
                refuse();
            }
            host.fake.set(name, &original, true, false);
        }
        let action = (&host.fake).get(&host.job.name).unwrap().xml;
        let single = crate::tasks::beta7_xml(&host.next, (&host.job.path, host.job.t)).unwrap();
        host.fake.set(&host.job.name, &single, true, false);
        refuse();
        host.fake.set(&host.job.name, &action, true, false);
        let live = previous().unwrap();
        for key in ["nativeSha256", "jobBinding"] {
            host.edit(key, json!(hash(&other).unwrap()));
            refuse();
            save(&policy().unwrap(), &live).unwrap();
        }
        let mut job = Job::from(&live).unwrap().unwrap();
        let original = job.data.clone();
        assert_eq!(
            plan.apply(&&host.fake, |_| {
                job.finish("INDETERMINATE", "LOST", true)?;
                Ok(now())
            }),
            Err("RECOVERY_CHANGED")
        );
        refuse();
        save(&job.path, &original).unwrap();
        job.cancel().unwrap();
        refuse();
    });
}

#[test]
fn update_rejects_changed_pins_or_present_but_replaced_target() {
    isolated(|| {
        let host = Host::new(Ready);
        host.interrupt_after_backup();
        let before = host.world();
        let snap = read(&marker().unwrap()).unwrap();
        let dir = PathBuf::from(text(&snap, "dir").unwrap());
        for key in ["previousNativeSha256", "targetNativeSha256"] {
            let mut broken = snap.clone();
            broken.as_object_mut().unwrap().remove(key);
            super::tests::publish(&dir, &broken);
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            broken[key] = json!(digest(b"wrong version"));
            super::tests::publish(&dir, &broken);
            assert_eq!(Plan::read().err(), Some("BACKUP"));
        }
        super::tests::publish(&dir, &snap);
        let plan = Plan::read().unwrap();
        assert_eq!(
            plan.apply(&&host.fake, |_| {
                fs::write(&host.next, b"replaced").unwrap();
                Ok(now())
            }),
            Err("RECOVERY_CHANGED")
        );
        assert_eq!(fs::read(&host.next).unwrap(), b"replaced");
        assert_eq!(host.world(), before);
        assert!(host.fake.calls.borrow().is_empty() && marker().unwrap().exists());
    });
}

#[test]
fn older_snapshot_and_single_start_trigger_keep_their_original_contract() {
    isolated(|| {
        let host = Host::new(Ready);
        let single = crate::tasks::beta7_xml(&host.old, (&host.job.path, host.job.t)).unwrap();
        host.fake.set(&host.job.name, &single, true, false);
        let before = host.world();
        host.interrupt_after_backup();
        let mut snap = read(&marker().unwrap()).unwrap();
        let dir = PathBuf::from(text(&snap, "dir").unwrap());
        snap["format"] = json!(2);
        for k in ["previousNativeSha256", "targetNativeSha256"] {
            snap.as_object_mut().unwrap().remove(k);
        }
        super::tests::publish(&dir, &snap);
        let bytes = fs::read(&host.next).unwrap();
        fs::remove_file(&host.next).unwrap();
        // No target pin in a pre-beta.12 backup. The task alone cannot vouch for it.
        assert_eq!(
            Plan::read().unwrap().validate(&&host.fake),
            Err("RECOVERY_CHANGED")
        );
        fs::write(&host.next, bytes).unwrap();
        fs::remove_file(&host.old).unwrap();
        Plan::read()
            .unwrap()
            .apply(&&host.fake, |_| Ok(now()))
            .unwrap();
        assert_eq!(host.world(), before);
        assert_eq!(binding(&previous().unwrap()).unwrap(), host.old);
        assert!(!marker().unwrap().exists());
    });
}

#[test]
fn file_only_repair_reports_consume_separately() {
    for state in ["ready", "missing", "disabled"] {
        isolated(|| {
            let host = Host::new(Ready);
            let src = host.missing_runner();
            if state == "missing" {
                host.fake.tasks.borrow_mut().retain(|t| t.name == SYNC);
            } else if state == "disabled" {
                (&host.fake).disable(&host.job.name).unwrap();
                host.fake.calls.borrow_mut().clear();
            }
            let before = host.world();
            let p = previous().unwrap();
            let repair = Repair::check_source(&p, &src).unwrap().unwrap();
            for apply in [false, true] {
                let list = checked_list(&&host.fake, Some(&host.job)).unwrap();
                let r = repair.restore(&list, Some(&host.job), apply).unwrap();
                assert_eq!(r["syncState"], "ready");
                assert_eq!(r["consumeState"], state);
                assert_eq!(host.old.exists(), apply);
                assert_eq!(host.world(), before);
                assert!(host.fake.calls.borrow().is_empty());
            }
            let s = json!({"enabled":true,"state":"ARMED","schedule":host.job.data["schedule"],
                "reservationStatus":"SCHEDULED","blocked":null});
            let check = || status::observe(s.clone(), Some(&host.job), || Ok(&host.fake));
            let observed = check();
            assert_eq!(observed["syncState"], "ready");
            assert_eq!(observed["consumeState"], state);
            let (expected, reason) = match state {
                "missing" => ("BLOCKED", json!("CONSUME_MISSING")),
                "disabled" => ("BLOCKED", json!("CONSUME_DISABLED")),
                _ => ("SCHEDULED", Value::Null),
            };
            assert_eq!(observed["reservationStatus"], expected);
            assert_eq!(observed["blocked"], reason);
            assert_eq!(host.world(), before);
            assert!(host.fake.calls.borrow().is_empty());
            // A later, external repair is visible without changing the policy.
            let action = xml(&host.old, Some((&host.job.path, host.job.t))).unwrap();
            host.fake.set(&host.job.name, &action, true, false);
            assert_eq!(check()["reservationStatus"], "SCHEDULED");
        });
    }
}

#[test]
fn status_checks_only_an_active_reservation_and_distinguishes_read_failures() {
    isolated(|| {
        let host = Host::new(Ready);
        let s = json!({"enabled":true,"state":"ARMED","schedule":host.job.data["schedule"],
            "reservationStatus":"SCHEDULED","blocked":"TIME"});
        let observe = |open| status::observe(s.clone(), Some(&host.job), || open);
        for (error, state, reason) in [
            ("NOT_INSTALLED", "missing", "CONSUME_MISSING"),
            ("SCHEDULER", "unknown", "SCHEDULER"),
        ] {
            let observed = observe(Err(error));
            assert_eq!(observed["consumeState"], state);
            assert_eq!(observed["blocked"], reason);
            assert_eq!(observed["reservationStatus"], "BLOCKED");
        }
        host.fake.broken.set("get");
        let failed = observe(Ok(&host.fake));
        assert_eq!(failed["consumeState"], "unknown");
        assert_eq!(failed["blocked"], "TASK");
        host.fake.broken.set("");
        let action = xml(&host.next, Some((&host.job.path, host.job.t))).unwrap();
        host.fake.set(&host.job.name, &action, true, false);
        let changed = observe(Ok(&host.fake));
        assert_eq!(changed["blocked"], "TASK_COMMAND");
        assert_eq!(changed["reservationStatus"], "BLOCKED");
        host.fake.tasks.borrow_mut().retain(|t| t.name == SYNC);
        host.fake.set(SYNC, "<Task/>", true, false);
        let mixed = observe(Ok(&host.fake));
        assert_eq!(mixed["consumeState"], "missing");
        assert_eq!(mixed["syncState"], "unknown");
        assert_eq!(mixed["blocked"], "CONSUME_MISSING");
        for data in [
            changed,
            json!({"enabled":true,"state":"INDETERMINATE","reservationStatus":"PENDING"}),
            json!({"enabled":false,"schedule":s["schedule"]}),
            json!({"enabled":true,"windowClosed":true,"schedule":s["schedule"]}),
            json!({"enabled":true,"schedule":null}),
        ] {
            assert_eq!(
                status::observe::<&Fake>(data.clone(), None, || panic!("unexpected lookup")),
                data
            );
        }
        assert!(host.fake.calls.borrow().is_empty());
    });
}

#[test]
fn file_only_repair_of_missing_folder_and_no_job_does_not_create_tasks() {
    for paused in [false, true] {
        isolated(|| {
            let host = Host::new(Missing);
            if paused {
                host.pause();
            }
            host.fake.tasks.borrow_mut().clear();
            let src = host.missing_runner();
            let before = host.world();
            let p = previous().unwrap();
            let job = Job::from(&p).unwrap();
            let (_, list) = setup_tasks::<&Fake>(Err("NOT_INSTALLED"), job.as_ref()).unwrap();
            let repair = Repair::check_source(&p, &src).unwrap().unwrap();
            let r = repair.restore(&list, job.as_ref(), true).unwrap();
            assert_eq!(r["syncState"], "missing");
            assert_eq!(
                r["consumeState"],
                if paused {
                    Value::Null
                } else {
                    json!("missing")
                }
            );
            assert_eq!(binding(&p).unwrap(), host.old);
            assert_eq!(host.world(), before);
            assert!(host.fake.calls.borrow().is_empty());
        });
    }
}

#[test]
fn installer_copies_match_only_their_pinned_version() {
    isolated(|| {
        let host = Host::new(Ready);
        let dir = root().unwrap().join("backups");
        let current = dir.join("runner-current.exe");
        let prior = dir.join("runner-previous.exe");
        host.update().unwrap();
        host.update().unwrap();
        for (slot, bin) in [(&current, &host.next), (&prior, &host.old)] {
            let sha = hash(bin).unwrap();
            assert_eq!(hash(slot).unwrap(), sha);
            assert_eq!(
                fs::read_to_string(slot.with_extension("exe.sha256")).unwrap(),
                sha
            );
        }
        fs::remove_file(&host.next).unwrap();
        let before = host.world();
        assert_eq!(
            host.install_from(&prior, false, true),
            Err("RUNNER_MISMATCH")
        );
        assert!(!host.next.exists());
        assert_eq!(host.install_from(&current, false, true), Ok(Ready));
        assert_eq!(host.world(), before);
        host.assert_updated(true);
    });
}

#[test]
fn interrupted_update_can_restore_only_verified_bytes_and_an_unsent_job() {
    isolated(|| {
        let mut host = Host::new(Ready);
        let before = host.world();
        host.fake.ends.set(Some((1, true)));
        assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
        host.fake.ends.set(None);
        host.fake.calls.borrow_mut().clear();
        let prior = root().unwrap().join("backups").join("runner-previous.exe");
        let bytes = fs::read(&prior).unwrap();
        let old_token = Plan::read().unwrap().token;
        fs::remove_file(&host.old).unwrap();
        let plan = Plan::read().unwrap();
        assert_ne!(plan.token, old_token);
        plan.validate(&&host.fake).unwrap();
        assert!(!host.old.exists());
        let record = prior.with_extension("exe.sha256");
        fs::write(&record, digest(b"wrong")).unwrap();
        assert_eq!(plan.apply(&&host.fake, |_| Ok(now())), Err("BACKUP"));
        fs::write(&record, digest(&bytes)).unwrap();
        fs::write(&prior, b"wrong").unwrap();
        assert_eq!(
            plan.apply(&&host.fake, |_| Ok(now())),
            Err("RUNNER_MISMATCH")
        );
        fs::write(&prior, &bytes).unwrap();
        fs::write(&host.old, b"other file").unwrap();
        assert_eq!(plan.apply(&&host.fake, |_| Ok(now())), Err("POLICY"));
        assert_eq!(fs::read(&host.old).unwrap(), b"other file");
        fs::remove_file(&host.old).unwrap();
        assert_eq!(
            plan.apply(&&host.fake, |_| Ok(host.job.t - 1124)),
            Err("RECOVERY_TIME")
        );
        assert!(!host.old.exists() && host.fake.calls.borrow().is_empty());
        plan.apply(&&host.fake, |_| Ok(now())).unwrap();
        assert_eq!(fs::read(&host.old).unwrap(), bytes);
        assert_eq!(host.world(), before);

        backup(&(&host.fake).list().unwrap(), Some(&host.job)).unwrap();
        fs::remove_file(&host.old).unwrap();
        host.fake.calls.borrow_mut().clear();
        host.job.finish("INDETERMINATE", "LOST", true).unwrap();
        let sent = host.world();
        assert_eq!(
            Plan::read().unwrap().apply(&&host.fake, |_| Ok(now())),
            Err("RECOVERY_CHANGED")
        );
        assert!(!host.old.exists() && host.fake.calls.borrow().is_empty());
        assert_eq!(host.world(), sent);
    });
}

#[test]
fn a_backup_only_excuses_the_sync_task() {
    isolated(|| {
        let host = Host::new(Disabled);
        host.fake.ends.set(Some((1, false)));
        assert!(catch_unwind(AssertUnwindSafe(|| host.update())).is_err());
        let snap = read(&marker().unwrap()).unwrap();
        let dir = PathBuf::from(text(&snap, "dir").unwrap());
        let xml = |i: usize| snap["tasks"][i]["xml"].as_str().unwrap().to_owned();
        for (i, value) in [
            (0, json!(xml(0).replace("--scheduled", "--other"))),
            (0, json!(true)),
            (1, Value::Null),
            (1, json!(switched_off(&xml(1)))),
        ] {
            let mut changed = snap.clone();
            changed["tasks"][i]["xml"] = value;
            super::tests::publish(&dir, &changed);
            assert_eq!(Plan::read().err(), Some("BACKUP"));
        }
        super::tests::publish(&dir, &snap);
        // An error that this state does not explain still stops the recovery.
        let plan = Plan::read().unwrap();
        host.edit("blocked", blocked("ACCOUNT"));
        assert_eq!(plan.validate(&&host.fake), Err("RECOVERY_CHANGED"));
    });
}

#[test]
fn legacy_first_binding_can_only_restore_the_verified_paused_policy() {
    for (bound, step, after) in [
        (true, 1, false),
        (false, 1, false),
        (false, 1, true),
        (false, 2, true),
    ] {
        isolated(|| {
            let fake = Fake::default();
            let account = digest(b"mock account");
            let directory = root().unwrap();
            let script = directory
                .join("runners")
                .join(format!("codex_reset_manager-{}.py", digest(b"mock script")));
            fs::write(&script, b"mock script").unwrap();
            let arg = string(&script).unwrap().replace('&', "&amp;");
            let sync = xml(&directory.join("pythonw.exe"), None).unwrap().replacen(
                "<Arguments>sync --scheduled",
                &format!("<Arguments>\"{arg}\" sync --scheduled"),
                1,
            );
            fake.set(SYNC, &sync, true, false);
            fs::write(shortcut().unwrap(), b"old shortcut").unwrap();
            let mut old = blank();
            old["schemaVersion"] = json!(1);
            old["updatedAtUtc"] = old["createdAtUtc"].clone();
            old["lastSyncAtUtc"] = Value::Null;
            old["runtimeGuard"] = json!(directory.join("runners/mock-guard.py"));
            old["runtimeInstaller"] = json!(directory.join("installers/mock.ps1"));
            old["approvedCli"] = Value::Null;
            if bound {
                old["accountEmailSha256"] = json!(account);
            }
            save(&policy().unwrap(), &old).unwrap();
            let bin = runtime(&digest(b"new placeholder")).unwrap();
            fs::write(&bin, b"new placeholder").unwrap();
            let mut p = previous().unwrap();
            let list = checked_list(&&fake, None).unwrap();
            assert_eq!(admit(&list, &mut p, None, true), Ok(Ready));
            let found = Found {
                account: account.clone(),
                pin: json!({"codexExe":"mock", "codexVersion":"mock", "codexHome":"mock",
                            "codexSha256":digest(b"mock CLI")}),
                time: "synchronized",
                at: &|| Ok(now()),
            };
            fake.ends.set(Some((step, after)));
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    switch(&&fake, &list, p, None, &bin, found)
                }))
                .is_err()
            );
            fake.ends.set(None);
            assert_eq!(fake.calls.borrow().len(), step);
            let live = previous().unwrap();
            assert_eq!(live["accountEmailSha256"], account);
            assert_eq!(live["enabled"], false);
            assert_eq!(binding(&live).unwrap(), bin);
            let plan = Plan::read().unwrap();
            assert_eq!(plan.policy, old);
            for (key, value) in [
                ("accountEmailSha256", json!(digest(b"another"))),
                ("enabled", json!(true)),
                ("currentJob", json!({"jobId":"other"})),
                ("lastResult", json!({"state":"INDETERMINATE"})),
            ] {
                let mut changed = live.clone();
                changed[key] = value;
                save(&policy().unwrap(), &changed).unwrap();
                assert_eq!(plan.validate(&&fake), Err("RECOVERY_CHANGED"), "{key}");
                assert_eq!(previous().unwrap(), changed);
            }
            save(&policy().unwrap(), &live).unwrap();
            if !bound {
                let mut unproven = plan.snapshot.clone();
                unproven
                    .as_object_mut()
                    .unwrap()
                    .remove("firstBindingSha256");
                let dir = backup_dir(&plan.snapshot).unwrap();
                super::tests::publish(&dir, &unproven);
                assert_eq!(
                    Plan::read().unwrap().validate(&&fake),
                    Err("RECOVERY_CHANGED")
                );
                super::tests::publish(&dir, &plan.snapshot);
            }
            plan.apply(&&fake, |_| Ok(now())).unwrap();
            assert_eq!(previous().unwrap(), old);
            assert_eq!((&fake).get(SYNC).unwrap().xml, sync);
            assert_eq!(fs::read(shortcut().unwrap()).unwrap(), b"old shortcut");
            assert!(!marker().unwrap().exists());
        });
    }
}

#[test]
fn a_single_start_upgrades_to_repeating_and_reinstallation_keeps_the_reservation() {
    isolated(|| {
        let host = Host::new(Ready);
        let args = (host.job.path.as_path(), host.job.t);
        let old = crate::tasks::beta7_xml(&host.old, args).unwrap();
        host.fake.set(&host.job.name, &old, true, false);
        for _ in 0..2 {
            assert_eq!(host.update(), Ok(Ready));
            host.assert_updated(true);
            let task = (&host.fake).get(&host.job.name).unwrap();
            task.verify(&host.next, Some(args), None).unwrap();
            assert!(task.verify_beta7(&host.next, args).is_err());
        }
    });
}

#[test]
fn update_rechecks_the_new_reservation_before_finishing() {
    for change in [
        "missing", "disabled", "single", "command", "running", "lookup", "sent",
    ] {
        isolated(|| {
            let host = Host::new(Ready);
            let before = host.world();
            let mut p = previous().unwrap();
            let job = Job::from(&p).unwrap().unwrap();
            let list = checked_list(&&host.fake, Some(&job)).unwrap();
            assert_eq!(admit(&list, &mut p, Some(&job), true), Ok(Ready));
            let fired = Cell::new(false);
            let at = || -> R<i64> {
                if !fired.replace(true) {
                    let name = &host.job.name;
                    let task = (&host.fake).get(name)?;
                    let args = (host.job.path.as_path(), host.job.t);
                    task.verify(&host.next, Some(args), None)?;
                    match change {
                        "missing" => host.fake.tasks.borrow_mut().retain(|t| t.name != *name),
                        "disabled" => host.fake.set(name, &switched_off(&task.xml), false, false),
                        "single" => host.fake.set(
                            name,
                            &crate::tasks::beta7_xml(&host.next, args)?,
                            true,
                            false,
                        ),
                        "command" => host.fake.set(
                            name,
                            &task.xml.replace("--live", "--changed"),
                            true,
                            false,
                        ),
                        "running" => host.fake.set(name, &task.xml, true, true),
                        "lookup" => host.fake.omit_lookup.set(true),
                        "sent" => {
                            let mut changed = read(&host.job.path)?;
                            changed["execution"]["phase"] = json!("postDispatch");
                            save(&host.job.path, &changed)?;
                        }
                        _ => unreachable!(),
                    }
                }
                Ok(now())
            };
            let found = Found {
                account: text(&p, "accountEmailSha256").unwrap().to_owned(),
                pin: p["approvedCli"].clone(),
                time: "synchronized",
                at: &at,
            };
            let result = switch(&&host.fake, &list, p, Some(job), &host.next, found);
            assert!(fired.get() && result.is_err(), "{change}");
            if !marker().unwrap().exists() {
                assert_eq!(host.world(), before);
            }
            if matches!(change, "command" | "single" | "running" | "sent") {
                assert!(marker().unwrap().exists(), "{change}");
                assert_eq!(host.fake.calls.borrow().len(), 4);
            }
        });
    }
}

#[test]
fn removal_needs_consistent_enumeration_and_direct_lookup() {
    for case in ["missing", "hidden", "lookup"] {
        isolated(|| {
            let host = Host::new(if case == "missing" { Missing } else { Ready });
            host.pause();
            match case {
                "missing" => host.fake.broken.set("get"),
                "hidden" => host.fake.omit_sync.set(true),
                _ => host.fake.omit_lookup.set(true),
            }
            let before = host.world();
            assert_eq!(remove(&&host.fake, previous().unwrap()), Err("TASK"));
            assert_eq!(host.world(), before);
            assert!(host.fake.calls.borrow().is_empty());
            assert!(!marker().unwrap().exists());
        });
    }
}

#[test]
fn successful_delete_is_not_enough_to_finish_removal() {
    for failure in ["noop", "hidden", "unreadable"] {
        isolated(|| {
            let host = Host::new(Ready);
            host.pause();
            host.fake.broken.set(failure);
            let before = host.world();
            assert!(
                remove(&&host.fake, previous().unwrap()).is_err(),
                "{failure}"
            );
            assert!(marker().unwrap().exists() || host.world() == before);
            assert_eq!(previous().unwrap()["enabled"], false);
            assert_eq!(host.world().0, before.0);
        });
    }
}

#[test]
fn removal_works_without_a_sync_task() {
    for state in [Ready, Disabled, Missing] {
        isolated(|| {
            let host = Host::new(state);
            host.pause();
            let before = host.world();
            // Ended just before the marker was removed.
            let p = previous().unwrap();
            let list = (&host.fake).list().unwrap();
            let snap = backup(&list, None).unwrap();
            host.fake.tasks.borrow_mut().retain(|t| t.name != SYNC);
            fs::remove_file(shortcut().unwrap()).unwrap();
            host.edit("uninstalled", json!(true));
            assert_eq!(read(&marker().unwrap()).unwrap(), snap);
            let plan = Plan::read().unwrap();
            plan.apply(&&host.fake, |_| Ok(now())).unwrap();
            assert_eq!(host.world(), before);

            host.fake.broken.set("delete");
            let failed = remove(&&host.fake, p.clone());
            assert_eq!(failed.is_ok(), state == Missing);
            if failed.is_err() {
                assert_eq!(host.world(), before);
                host.fake.broken.set("");
                remove(&&host.fake, p).unwrap();
            }
            host.fake.broken.set("");
            assert!(!marker().unwrap().exists() && !shortcut().unwrap().exists());
            assert!(find(&(&host.fake).list().unwrap(), SYNC).is_none());
            let p = previous().unwrap();
            assert!(p["uninstalled"] == true && p["enabled"] == false);
            // It can be installed again and stays paused.
            assert_eq!(host.update(), Ok(Missing));
            host.assert_updated(false);
        });
    }
}

#[test]
#[ignore = "uses a throwaway Windows Task Scheduler folder and non-executable files"]
fn windows_file_only_repair() {
    for (left, paused) in [(1124, false), (-120, false), (1124, true)] {
        isolated(|| {
            Tasks::isolated(|tasks| {
                let host = Host::at(Disabled, now() + left);
                let job = &host.job;
                tasks.register(SYNC, &host.sync()).unwrap();
                tasks.disable(SYNC).unwrap();
                tasks
                    .register(
                        &job.name,
                        &xml(&host.old, Some((&job.path, job.t))).unwrap(),
                    )
                    .unwrap();
                if paused {
                    host.edit("enabled", json!(false));
                    job.cancel().unwrap();
                    tasks.disable(&job.name).unwrap();
                }
                let src = host.missing_runner();
                let p = previous().unwrap();
                let repair = Repair::check_source(&p, &src).unwrap().unwrap();
                let list = checked_list(tasks, Some(job)).unwrap();
                repair.restore(&list, Some(job), false).unwrap();
                assert!(!host.old.exists());
                repair.restore(&list, Some(job), true).unwrap();
                assert_eq!(binding(&p).unwrap(), host.old);
                assert_eq!(previous().unwrap(), p);
                assert_eq!(read(&job.path).unwrap(), job.data);
                assert_eq!(job.cancel_matches(), paused);
                for original in list {
                    let actual = tasks.get(&original.name).unwrap();
                    assert_eq!(actual.xml, original.xml);
                    assert_eq!(actual.enabled, original.enabled);
                }
                if !paused && left > 0 {
                    // File recovery must not mask scheduler changes in the next status.
                    let observe = || {
                        let data = json!({"enabled":true,"schedule":job.data["schedule"],
                            "state":"ARMED","reservationStatus":"SCHEDULED","blocked":null});
                        status::observe(data, Some(job), || Ok(tasks.clone()))
                    };
                    let current = observe();
                    assert_eq!(current["consumeState"], "ready");
                    assert_eq!(current["syncState"], "disabled");
                    tasks.disable(&job.name).unwrap();
                    let disabled = observe();
                    assert_eq!(disabled["consumeState"], "disabled");
                    assert_eq!(disabled["blocked"], "CONSUME_DISABLED");
                    assert_eq!(disabled["reservationStatus"], "BLOCKED");
                    tasks.delete(&job.name).unwrap();
                    let missing = observe();
                    assert_eq!(missing["consumeState"], "missing");
                    assert_eq!(missing["blocked"], "CONSUME_MISSING");
                    assert_eq!(missing["reservationStatus"], "BLOCKED");
                    assert_eq!(tasks.list().unwrap().len(), 1);
                    assert_eq!(previous().unwrap(), p);
                    assert_eq!(read(&job.path).unwrap(), job.data);
                }
            })
        });
    }
}

/// The same states as Windows stores and returns them. Called with a temporary
/// scheduler folder. The runners are placeholders without executable code.
pub(super) fn windows_repair(tasks: &Tasks, state: TaskState) {
    let host = Host::new(state);
    let action = xml(&host.old, Some((&host.job.path, host.job.t))).unwrap();
    tasks.register(&host.job.name, &action).unwrap();
    tasks.register(SYNC, &host.sync()).unwrap();
    if state == Disabled {
        tasks.disable(SYNC).unwrap();
    } else {
        tasks.delete(SYNC).unwrap();
    }
    host.edit("blocked", blocked("RPC"));
    let found = |p: &Value| Found {
        pin: p["approvedCli"].clone(),
        account: text(p, "accountEmailSha256").unwrap().into(),
        time: "synchronized",
        at: &|| Ok(now()),
    };
    let current = || sync_task(&tasks.list().unwrap(), &previous().unwrap());
    let before = previous().unwrap();
    assert_eq!(current(), Ok(state));
    // Stopped after the sync task was registered for the new runner.
    let list = tasks.list().unwrap();
    backup(&list, Some(&host.job)).unwrap();
    tasks
        .register(SYNC, &xml(&host.next, None).unwrap())
        .unwrap();
    assert!(tasks.get(SYNC).unwrap().enabled);
    let plan = Plan::read().unwrap();
    assert_eq!(plan.sync, state);
    plan.apply(tasks, |_| Ok(now())).unwrap();
    assert_eq!(current(), Ok(state));
    assert_eq!(previous().unwrap(), before);

    let mut p = previous().unwrap();
    let job = Job::from(&p).unwrap();
    let list = tasks.list().unwrap();
    assert_eq!(admit(&list, &mut p, job.as_ref(), true), Ok(state));
    let checked = found(&p);
    switch(tasks, &list, p, job, &host.next, checked).unwrap();
    assert_eq!(current(), Ok(Ready));
    let job = Job::from(&previous().unwrap()).unwrap().unwrap();
    job.verify(tasks, &host.next).unwrap();
    assert!(job.armed() && previous().unwrap()["blocked"].is_null());
    assert_eq!(tasks.list().unwrap().len(), 2);
}

#[test]
fn beta12_detached_pre_dispatch_removal_survives_upgrade_and_reappearance() {
    isolated(|| {
        let mut host = Host::new(Ready);
        host.pause();
        host.job
            .finish("FAILED", crate::controller::REMOVED, false)
            .unwrap();
        assert!(host.job.cancel_matches());
        let original = host.world();
        assert_eq!(host.install_from(&host.next, true, false), Ok(Ready));
        assert_eq!(original, host.world());
        assert_eq!(host.update(), Ok(Ready));
        host.assert_updated(false);
        let mut p = previous().unwrap();
        assert!(p["currentJob"].is_null());
        assert_eq!(p["quarantine"][0]["reason"], crate::controller::REMOVED);
        assert_eq!(
            p["quarantine"][0]["absentObservedAtUtc"],
            host.job.data["execution"]["terminalAt"]
        );
        for expiry in [json!(host.job.t), json!(host.job.t + 3600), Value::Null] {
            let rows=crate::server::parse(&json!({"availableCount":1,"credits":[{"id":"fake entry","status":"available","resetType":"codexRateLimits","grantedAt":host.job.t-7210,"expiresAt":expiry}]})).unwrap();
            assert_eq!(barrier(&mut p, &rows, now()), Err("QUARANTINE"));
        }
        assert_eq!(barrier(&mut p, &[], now()), Ok(false));
        assert_eq!(host.update(), Ok(Ready));
        assert_eq!(previous().unwrap()["quarantine"], p["quarantine"]);
    });
}
#[test]
fn interrupted_upgrade_reproduces_only_verified_old_removals() {
    isolated(|| {
        let host = Host::new(Ready);
        let mut target = host.job.data["target"].clone();
        target["creditIdSha256"] = json!(digest(b"retired"));
        let mut old = Job::new(&previous().unwrap(), &target).unwrap();
        old.finish("FAILED", crate::controller::REMOVED, false)
            .unwrap();
        host.interrupt_after_backup();
        let plan = Plan::read().unwrap();
        plan.validate(&&host.fake).unwrap();
        let mut q = previous().unwrap()["quarantine"].clone();
        assert_eq!(q[0]["creditIdSha256"], target["creditIdSha256"]);
        q[0]["reason"] = json!("SUCCEEDED");
        host.edit("quarantine", q);
        assert_eq!(plan.validate(&&host.fake), Err("RECOVERY_CHANGED"));
    });
}
