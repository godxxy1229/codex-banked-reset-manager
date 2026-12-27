//! User-initiated recovery. A preview never changes tasks, files or locks.
//! A confirmed recovery re-reads the snapshot and live state under the same
//! locks as installation. The migration marker is removed only after verification.
use super::*;
use crate::tasks::Task;

mod settings;
pub use settings::recover_settings;
#[cfg(test)]
mod update_tests;

struct Plan {
    snapshot: Value,
    policy: Value,
    job: Option<Job>,
    /// The state of the sync task when the backup was made.
    sync: TaskState,
    repair: Option<Repair>,
    /// Only new update snapshots pin a second, independently verified runner.
    target: Option<PathBuf>,
    token: String,
}

fn backup_dir(snapshot: &Value) -> R<PathBuf> {
    let dir = PathBuf::from(text(snapshot, "dir")?);
    let id = dir.file_name().and_then(|s| s.to_str()).ok_or("BACKUP")?;
    let uuid = Uuid::parse_str(id).map_err(|_| "BACKUP")?;
    check(
        dir == root()?.join("backups").join(uuid.to_string())
            && !dir.is_symlink()
            && read(&dir.join("snapshot.json"))? == *snapshot,
        "BACKUP",
    )?;
    Ok(dir)
}

fn not_enrolling() -> R<()> {
    check(
        !state("enrollment.json")?.try_exists().map_err(|_| "READ")?,
        "BUSY",
    )
}

impl Plan {
    fn runner_path(&self, sha: &str) -> R<PathBuf> {
        let path = runtime(sha).map_err(|_| "RECOVERY_CHANGED")?;
        if let Some(target) = &self.target {
            // Plan::read validated both pins. Even another genuine version
            // of the app is not part of this update.
            check(
                target == &path || runner::previous_sha(&self.policy) == Some(sha),
                "RECOVERY_CHANGED",
            )?;
        } else {
            // Older snapshots did not pin the target. Never infer a missing
            // target from a live command or an adjacent checksum.
            check(
                self.repair.as_ref().is_some_and(|r| r.path() == path) || hash(&path)? == sha,
                "RECOVERY_CHANGED",
            )?;
        }
        Ok(path)
    }

    // Never disable, overwrite or delete another task just because its name matches.
    fn verify_runner(&self, task: &Task, job: Option<(&Path, i64)>) -> R<()> {
        let doc = roxmltree::Document::parse(&task.xml).map_err(|_| "RECOVERY_CHANGED")?;
        let path = doc
            .descendants()
            .find(|n| n.has_tag_name("Command"))
            .and_then(|n| n.text())
            .map(Path::new)
            .ok_or("RECOVERY_CHANGED")?;
        let sha = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("CodexResetManager-"))
            .and_then(|s| s.strip_suffix(".exe"))
            .ok_or("RECOVERY_CHANGED")?;
        let bin = self.runner_path(sha)?;
        match job {
            Some(args) if self.target.as_ref() == Some(&bin) => task.verify(&bin, Some(args), None),
            Some(args) => task.verify_installed(&bin, args),
            None => task.switched_on()?.verify(&bin, None, None),
        }
    }

    fn read() -> R<Self> {
        check(
            marker()?.try_exists().map_err(|_| "BACKUP")?,
            "NO_MIGRATION",
        )?;
        let snapshot = read(&marker()?).map_err(|_| "BACKUP")?;
        let dir = backup_dir(&snapshot).map_err(|_| "BACKUP")?;
        let files = snapshot["files"].as_array().ok_or("BACKUP")?;
        let entries = snapshot["tasks"].as_array().ok_or("BACKUP")?;
        let mut token = snapshot.to_string();
        // Earlier snapshots have no file hashes. Include the actual file hashes
        // in the approval token too, and always verify the job binding below.
        check(
            snapshot.get("format").is_none() || snapshot["format"] == 2 || snapshot["format"] == 3,
            "BACKUP",
        )?;
        let mut file = |i: usize, target: &Path| -> R<Option<PathBuf>> {
            let item = files.get(i).ok_or("BACKUP")?;
            check(item["path"] == json!(target), "BACKUP")?;
            if !item["existed"].as_bool().ok_or("BACKUP")? {
                return Ok(None);
            }
            let path = dir.join(i.to_string());
            check(path.is_file() && !path.is_symlink(), "BACKUP")?;
            let actual = hash(&path).map_err(|_| "BACKUP")?;
            check(
                snapshot.get("format").is_none() || item["sha256"] == actual,
                "BACKUP",
            )?;
            token.push_str(&actual);
            Ok(Some(path))
        };
        let saved = file(0, &policy()?)?;
        file(1, &shortcut()?)?;
        let p = match &saved {
            Some(path) => read(path).map_err(|_| "BACKUP")?,
            None => blank(),
        };
        let job = Job::from_source(&p, |target| read(&file(2, target)?.ok_or("BACKUP")?))
            .map_err(|_| "BACKUP")?;
        let n = usize::from(job.is_some());
        check(files.len() == 2 + n && entries.len() == 1 + n, "BACKUP")?;
        // Only exact, previously validated task contracts may be installed.
        let empty = saved.is_none() || p["uninstalled"] == true;
        let mut sync = TaskState::Missing;
        let mut repair = None;
        if empty {
            check(
                job.is_none()
                    && entries[0]["name"] == SYNC
                    && entries[0].get("xml").is_some_and(Value::is_null),
                "BACKUP",
            )?;
        } else {
            let legacy = p["schemaVersion"] == 1;
            let bin = if legacy {
                exe()?
            } else if snapshot.get("format").is_some() {
                repair = runner::saved_runner(&p)?;
                if repair.is_some() {
                    token.push_str("/restore-runner");
                }
                pinned_runner(&p)?
            } else {
                binding(&p)?
            };
            for (i, e) in entries.iter().enumerate() {
                let current = job.as_ref().filter(|_| i == 1);
                let name = current.map_or(SYNC, |j| j.name.as_str());
                check(e["name"] == name, "BACKUP")?;
                if i == 0 && e.get("xml").is_some_and(Value::is_null) {
                    // Setup accepts a missing sync task only for a native policy.
                    check(!legacy, "BACKUP")?;
                    continue;
                }
                let mut task = Task::stored(name, text(e, "xml").map_err(|_| "BACKUP")?);
                if i == 0 {
                    sync = if task.enabled {
                        TaskState::Ready
                    } else {
                        TaskState::Disabled
                    };
                    task = task.switched_on()?;
                }
                let script = if !legacy {
                    None
                } else if current.is_some() {
                    Some(text(&p, "runtimeGuard")?.to_owned())
                } else {
                    let script = task.script()?;
                    check(
                        Path::new(&script)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.starts_with("codex_reset_manager-")),
                        "LEGACY",
                    )?;
                    Some(script)
                };
                let job = current.map(|j| (j.path.as_path(), j.t));
                match (job, script.as_deref()) {
                    (Some(args), None) => task.verify_installed(&bin, args),
                    _ => task.verify(&bin, job, script.as_deref()),
                }
                .map_err(|_| "BACKUP")?;
            }
        }
        let target = if snapshot["format"] == 3 {
            Some(runner::update_target(&snapshot, &p, repair.as_ref())?)
        } else {
            None
        };
        Ok(Self {
            snapshot,
            policy: p,
            job,
            sync,
            repair,
            target,
            token: digest(token.as_bytes()),
        })
    }

    fn validate(&self, tasks: &impl Scheduler) -> R<()> {
        not_enrolling()?;
        let list = checked_list(tasks, self.job.as_ref())?;
        check(!list.iter().any(|t| t.running), "BUSY")?;
        inventory_of(&list, self.job.as_ref())?;
        self.live_sync(&list)?;
        let current = previous()?;
        let live = self
            .job
            .as_ref()
            .map(|j| read(&j.path).map_err(|_| "RECOVERY_CHANGED"))
            .transpose()?;
        self.same_policy(&current, live.as_ref())?;
        if let Some((job, data)) = self.job.as_ref().zip(live.as_ref()) {
            self.same_job(job, data)?;
            // An interrupted switch can leave either version of this task
            // disabled. Never overwrite another command under the same name.
            if let Some(task) = find(&list, &job.name) {
                self.live_job(job, task).map_err(|_| "RECOVERY_CHANGED")?;
            }
        }
        Ok(())
    }

    fn live_job(&self, job: &Job, task: &Task) -> R<()> {
        let task = task.switched_on()?;
        let args = Some((job.path.as_path(), job.t));
        if self.policy["schemaVersion"] == 1 && task.script().is_ok() {
            task.verify(&exe()?, args, Some(text(&self.policy, "runtimeGuard")?))
        } else {
            self.verify_runner(&task, args)
        }
    }

    /// Restoring replaces or deletes the live sync task. It must be the one in
    /// the backup or run a verified runner of this app, enabled or not.
    fn live_sync(&self, list: &[Task]) -> R<()> {
        let Some(sync) = find(list, SYNC) else {
            return Ok(());
        };
        if self.policy["schemaVersion"] == 1 && sync.xml == self.snapshot["tasks"][0]["xml"] {
            verify_sync(sync, None).map(|_| ())
        } else {
            self.verify_runner(sync, None)
                .map_err(|_| "RECOVERY_CHANGED")
        }
    }

    fn same_policy(&self, current: &Value, live: Option<&Value>) -> R<()> {
        let old = &self.policy;
        if let Some(target) = &self.target {
            let original = [
                "schemaVersion",
                "nativeSha256",
                "approvedCli",
                "jobBinding",
                "uninstalled",
            ]
            .iter()
            .all(|key| current.get(*key) == old.get(*key));
            if !original {
                check(
                    pinned_runner(current).as_ref() == Ok(target)
                        && current["uninstalled"] == false,
                    "RECOVERY_CHANGED",
                )?;
                // Only an exact, already retired job in settings recovery can
                // be absent here while the new policy still has a binding.
                Job::from_source(current, |_| {
                    if let Some(data) = live {
                        return Ok(data.clone());
                    }
                    let mut data = self.job.as_ref().ok_or("JOB")?.data.clone();
                    migrate_job(&mut data, current);
                    Ok(data)
                })
                .map_err(|_| "RECOVERY_CHANGED")?;
            }
        }
        if self.snapshot["files"][0]["existed"] == true {
            check(policy()?.is_file(), "RECOVERY_CHANGED")?;
            for key in ["currentJob", "enabled", "lastResult"] {
                check(current.get(key) == old.get(key), "RECOVERY_CHANGED")?;
            }
            if current.get("accountEmailSha256") != old.get("accountEmailSha256") {
                // A first binding is possible only on the pinned native side
                // of this exact, paused migration. Never infer it from a live hash.
                check(
                    self.target.is_some()
                        && self.job.is_none()
                        && unbound_legacy(old)
                        && current["schemaVersion"] == 2
                        && self.snapshot["firstBindingSha256"] == first_binding_digest(current),
                    "RECOVERY_CHANGED",
                )?;
            }
            // Setup clears an error that its own checks have resolved.
            let cleared = current.get("blocked").is_some_and(Value::is_null)
                && resolved(&old["blocked"], self.sync);
            check(
                cleared || current.get("blocked") == old.get("blocked"),
                "RECOVERY_CHANGED",
            )?;
        } else {
            check(
                current["currentJob"].is_null() && current["enabled"] == false,
                "RECOVERY_CHANGED",
            )?;
        }
        if self.job.is_some() && current["quarantine"] != old["quarantine"] {
            // Only accept the exact historical additions the installer could
            // reproduce from this backup. Unrelated edits still stop recovery.
            let target = self.target.as_ref().ok_or("RECOVERY_CHANGED")?;
            check(
                pinned_runner(current).as_ref() == Ok(target),
                "RECOVERY_CHANGED",
            )?;
            let mut expected = old.clone();
            recover_removals(&mut expected, self.job.as_ref(), None)
                .map_err(|_| "RECOVERY_CHANGED")?;
            check(
                current["quarantine"] == expected["quarantine"],
                "RECOVERY_CHANGED",
            )?;
        }
        Ok(())
    }

    /// The backup holds an armed, unsent reservation that nobody cancelled.
    fn unsent(&self, job: &Job) -> R<()> {
        check(
            self.policy["enabled"] == true
                && resolved(&self.policy["blocked"], self.sync)
                && job.armed()
                && !job
                    .path
                    .with_extension("json.cancel")
                    .try_exists()
                    .map_err(|_| "RECOVERY_CHANGED")?,
            "RECOVERY_CHANGED",
        )
    }

    fn same_job(&self, job: &Job, live: &Value) -> R<()> {
        self.unsent(job)?;
        check(live.is_object(), "RECOVERY_CHANGED")?;
        // A migration can change the runner and CLI metadata, never the
        // dispatch history, account, selected target, ID or schedule.
        if *live == job.data {
            return Ok(());
        }
        // Reject changed dispatch evidence before touching any runner. The
        // original executable may be precisely what recovery needs to restore.
        let mut normalized = live.clone();
        for key in ["schemaVersion", "runtime", "nativeSha256"] {
            match job.data.get(key) {
                Some(v) => normalized[key] = v.clone(),
                None => {
                    normalized
                        .as_object_mut()
                        .ok_or("RECOVERY_CHANGED")?
                        .remove(key);
                }
            }
        }
        check(
            normalized == job.data && live["schemaVersion"] == 4,
            "RECOVERY_CHANGED",
        )?;
        for key in ["codexExe", "codexVersion", "codexSha256", "codexHome"] {
            check(
                live["runtime"][key] == job.data["runtime"][key],
                "RECOVERY_CHANGED",
            )?;
        }
        let sha = text(live, "nativeSha256").map_err(|_| "RECOVERY_CHANGED")?;
        let path = self.runner_path(sha)?;
        check(
            self.target.as_ref().is_none_or(|target| *target == path),
            "RECOVERY_CHANGED",
        )
    }

    fn verify_target(&self) -> R<i64> {
        let Some(job) = &self.job else {
            return Ok(now());
        };
        let local = now();
        check(available(job.t, local, local), "RECOVERY_TIME")?;
        let mut p = self.policy.clone();
        let (pin, _, rows, clock) = inspect(&p)?;
        let at = clock.current()?;
        check(available(job.t, at, now()), "RECOVERY_TIME")?;
        check(
            !barrier(&mut p, &rows, at)?
                && earliest(&rows)?.is_some_and(|r| r.target == job.data["target"]),
            "RECOVERY_CHANGED",
        )?;
        for key in ["codexExe", "codexVersion", "codexSha256", "codexHome"] {
            check(pin[key] == job.data["runtime"][key], "CLI_CHANGED")?;
        }
        clock.current()
    }

    fn apply(&self, tasks: &impl Scheduler, inspect_target: impl FnOnce(&Self) -> R<i64>) -> R<()> {
        self.validate(tasks)?;
        let verified_at = inspect_target(self)?;
        // The read-only account inspection may have taken several seconds.
        self.validate(tasks)?;
        check(Self::read()?.token == self.token, "RECOVERY_CHANGED")?;
        if let Some(job) = &self.job {
            check(available(job.t, verified_at, now()), "RECOVERY_TIME")?;
        }
        if let Some(repair) = &self.repair {
            repair.publish()?;
        }
        self.restore(tasks)
    }

    fn restore(&self, tasks: &impl Scheduler) -> R<()> {
        let legacy = self
            .job
            .as_ref()
            .filter(|_| self.policy["schemaVersion"] == 1);
        restore_snapshot(tasks, &self.snapshot, legacy.map(|j| (&self.policy, j)))?;
        let restored = previous()?;
        let existed = self.snapshot["files"][0]["existed"] == true;
        check(
            policy()?.try_exists().map_err(|_| "RESTORE")? == existed
                && (!existed || restored == self.policy),
            "RESTORE",
        )?;
        let restored_job = Job::from(&restored)?;
        let list = checked_list(tasks, self.job.as_ref())?;
        let sync = verify_existing(&list, &restored, restored_job.as_ref())?;
        check(sync == self.sync, "RESTORE")?;
        if let Some(job) = &self.job {
            check(
                restored_job.is_some_and(|j| j.data == job.data && j.armed()),
                "RECOVERY_CHANGED",
            )?;
        }
        finish()
    }
}

// Automatic rollback has no approval to replace an unexpected live task,
// repair a missing runner or discard changed dispatch evidence.
pub(super) fn rollback(tasks: &impl Scheduler, snapshot: &Value) -> R<()> {
    let plan = Plan::read()?;
    check(
        plan.snapshot == *snapshot && plan.repair.is_none(),
        "RESTORE",
    )?;
    plan.validate(tasks)?;
    plan.restore(tasks)
}

pub fn check_recovery() -> R<Value> {
    let plan = Plan::read()?;
    let tasks = Tasks::open(false)?;
    if plan.past_expiry() {
        return plan.preview_settings(&tasks, Plan::verify_expired);
    }
    plan.validate(&tasks)?;
    plan.verify_target()?;
    Ok(json!({"recovery":true, "token":plan.token,
        "schedule":plan.job.as_ref().map(|j| &j.data["schedule"])}))
}

pub fn recover(expected: Option<&str>) -> R<()> {
    check(
        marker()?.try_exists().map_err(|_| "BACKUP")?,
        "NO_MIGRATION",
    )?;
    let _c = lock(&state("controller.lock")?)?;
    let _d = lock(&state("dispatch.lock")?)?;
    let plan = Plan::read()?;
    check(expected.is_none_or(|s| s == plan.token), "RECOVERY_CHANGED")?;
    let _m = plan
        .job
        .as_ref()
        .map(|j| lock(&j.path.with_extension("json.lock")))
        .transpose()?;
    let _ui = lock(&state("manager-ui.lock")?).map_err(|_| "CLOSE_UI")?;
    let tasks = Tasks::open(false)?;
    plan.apply(&tasks, Plan::verify_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn isolated(test: impl FnOnce()) {
        let temp = tempfile::tempdir().unwrap();
        TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
        prepare().unwrap();
        test();
        TEST_ROOT.with_borrow_mut(|r| *r = None);
    }

    #[test]
    fn no_marker_is_a_noop() {
        isolated(|| {
            assert_eq!(check_recovery(), Err("NO_MIGRATION"));
            assert_eq!(recover(None), Err("NO_MIGRATION"));
            assert_eq!(fs::read_dir(state("").unwrap()).unwrap().count(), 0);
        });
    }

    fn fixture() -> (Value, Job, PathBuf) {
        fixture_at(now() + 7200)
    }

    pub(super) fn fixture_at(expiry: i64) -> (Value, Job, PathBuf) {
        // The runner contains no executable code.
        let bytes = b"original placeholder";
        let bin = runtime(&digest(bytes)).unwrap();
        fs::write(&bin, bytes).unwrap();
        let mut p = blank();
        p["schemaVersion"] = json!(2);
        p["enabled"] = json!(true);
        p["nativeSha256"] = json!(digest(bytes));
        p["accountEmailSha256"] = json!(digest(b"fake account"));
        p["blocked"] = Value::Null;
        p["approvedCli"] = json!({"codexExe":"mock","codexVersion":"mock","codexSha256":digest(b"fake CLI"),"codexHome":"mock"});
        let target = json!({"creditIdSha256":digest(b"fake entry"),"expiresAt":expiry,"grantedAt":expiry-7210,"resetType":"codexRateLimits"});
        let mut j = Job::new(&p, &target).unwrap();
        j.data["state"] = json!("ARMED");
        j.data["armed"] = json!(true);
        j.bind(&mut p);
        j.save().unwrap();
        save(&policy().unwrap(), &p).unwrap();
        (p, j, bin)
    }

    /// Publishes the marker and backup without a scheduler.
    pub(super) fn snapshot(j: &Job, bin: &Path) -> (PathBuf, Value) {
        let dir = root()
            .unwrap()
            .join("backups")
            .join(Uuid::new_v4().to_string());
        let mut s = json!({"dir":dir,"format":2,"files":[],"tasks":[
            {"name":SYNC,"xml":xml(bin,None).unwrap()},
            {"name":j.name,"xml":xml(bin,Some((&j.path,j.t))).unwrap()}]});
        for (i, path) in [policy().unwrap(), shortcut().unwrap(), j.path.clone()]
            .iter()
            .enumerate()
        {
            let exists = path.exists();
            if exists {
                copy(path, &dir.join(i.to_string())).unwrap();
            }
            s["files"]
                .as_array_mut()
                .unwrap()
                .push(json!({"path":path,"existed":exists,"sha256":hash(path).ok()}));
        }
        publish(&dir, &s);
        (dir, s)
    }

    pub(super) fn publish(dir: &Path, snap: &Value) {
        save(&marker().unwrap(), snap).unwrap();
        save(&dir.join("snapshot.json"), snap).unwrap();
    }

    #[test]
    fn invalid_snapshot_never_writes_files() {
        isolated(|| {
            let (p, j, bin) = fixture();
            let (dir, s) = snapshot(&j, &bin);
            let publish = |snap: &Value| publish(&dir, snap);
            assert!(Plan::read().unwrap().job.unwrap().armed());
            let mut beta5 = s.clone();
            beta5.as_object_mut().unwrap().remove("format");
            for file in beta5["files"].as_array_mut().unwrap() {
                file.as_object_mut().unwrap().remove("sha256");
            }
            publish(&beta5);
            let before = Plan::read().unwrap();
            let mut changed = p.clone();
            changed["lastSync"] = json!("2030-01-01T00:00:00Z");
            save(&dir.join("0"), &changed).unwrap();
            assert_ne!(before.token, Plan::read().unwrap().token);
            copy(&policy().unwrap(), &dir.join("0")).unwrap();
            let mut wrong = s.clone();
            wrong["tasks"][1]["name"] = json!("Consume-Other");
            publish(&wrong);
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            wrong = s.clone();
            wrong["tasks"][1]["xml"] = wrong["tasks"][0]["xml"].clone();
            publish(&wrong);
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            publish(&s);
            fs::write(dir.join("2"), b"{}").unwrap();
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            fs::remove_file(dir.join("2")).unwrap();
            assert_eq!(Plan::read().err(), Some("BACKUP"));
            assert_eq!(previous().unwrap(), p);
            assert_eq!(read(&j.path).unwrap(), j.data);
        });
    }

    #[test]
    #[ignore = "uses a throwaway Windows Task Scheduler folder"]
    fn interrupted_updates() {
        isolated(|| {
            Tasks::isolated(|tasks| {
                // First install stopped after saving settings but before setup completed.
                backup(&tasks.list().unwrap(), None).unwrap();
                save(&policy().unwrap(), &blank()).unwrap();
                let first = Plan::read().unwrap();
                assert!(first.job.is_none());
                first.apply(tasks, Plan::verify_target).unwrap();
                assert!(!policy().unwrap().exists());
                assert!(tasks.list().unwrap().is_empty());
                let (p, j, bin) = fixture();
                let next = digest(b"updated placeholder");
                let newbin = runtime(&next).unwrap();
                fs::write(&newbin, b"updated placeholder").unwrap();
                let set_job = |exe: &Path| {
                    tasks
                        .register(&j.name, &xml(exe, Some((&j.path, j.t))).unwrap())
                        .unwrap()
                };
                tasks.register(SYNC, &xml(&bin, None).unwrap()).unwrap();
                tasks.shortcut(&bin, &shortcut().unwrap()).unwrap();
                for stage in 0..=3 {
                    // Exercise rollback on either side of replacing a beta.7 task.
                    let old_trigger = matches!(stage, 1 | 2);
                    if old_trigger {
                        let old = crate::tasks::beta7_xml(&bin, (&j.path, j.t)).unwrap();
                        tasks.register(&j.name, &old).unwrap();
                        assert_eq!(j.verify(tasks, &bin), Err("TASK_TIME"));
                    } else {
                        set_job(&bin);
                    }
                    let list = tasks.list().unwrap();
                    verify_existing(&list, &p, Some(&j)).unwrap();
                    let snap = backup(&list, Some(&j)).unwrap();
                    tasks.disable(&j.name).unwrap();
                    let mut switched = Job::from(&p).unwrap().unwrap();
                    if stage >= 1 {
                        switched.data["nativeSha256"] = json!(next);
                        switched.save().unwrap();
                    }
                    if stage >= 2 {
                        set_job(&newbin);
                    }
                    if stage >= 3 {
                        let mut updated = p.clone();
                        updated["nativeSha256"] = json!(next);
                        switched.bind(&mut updated);
                        store(&mut updated).unwrap();
                        tasks.register(SYNC, &xml(&newbin, None).unwrap()).unwrap();
                    }
                    let plan = Plan::read().unwrap();
                    plan.validate(tasks).unwrap();
                    assert_eq!(tasks.get(&j.name).unwrap().enabled, stage >= 2);
                    assert_eq!(read(&j.path).unwrap(), switched.data);
                    if stage == 0 {
                        assert_eq!(plan.apply(tasks, |_| Err("TIME")), Err("TIME"));
                        assert_eq!(plan.apply(tasks, |_| Ok(j.t - 1124)), Err("RECOVERY_TIME"));
                        assert_eq!(plan.apply(tasks, |_| Ok(j.t + 1)), Err("RECOVERY_TIME"));
                        let mut changed = snap.clone();
                        changed["other"] = json!(true);
                        let dir = PathBuf::from(text(&snap, "dir").unwrap());
                        for file in [marker().unwrap(), dir.join("snapshot.json")] {
                            save(&file, &changed).unwrap();
                        }
                        assert_eq!(plan.apply(tasks, |_| Ok(now())), Err("RECOVERY_CHANGED"));
                        for file in [marker().unwrap(), dir.join("snapshot.json")] {
                            save(&file, &snap).unwrap();
                        }
                        j.cancel().unwrap();
                        assert_eq!(plan.validate(tasks), Err("RECOVERY_CHANGED"));
                        fs::remove_file(j.path.with_extension("json.cancel")).unwrap();
                        assert_eq!(
                            plan.apply(tasks, |_| {
                                switched.finish("INDETERMINATE", "LOST", true)?;
                                Ok(now())
                            }),
                            Err("RECOVERY_CHANGED")
                        );
                        assert_eq!(read(&j.path).unwrap()["execution"]["phase"], "postDispatch");
                        assert!(!tasks.get(&j.name).unwrap().enabled);
                        j.save().unwrap();
                    }
                    plan.apply(tasks, |_| Ok(now())).unwrap();
                    assert_eq!(previous().unwrap(), p);
                    assert_eq!(read(&j.path).unwrap(), j.data);
                    assert!(j.armed());
                    if old_trigger {
                        tasks
                            .get(&j.name)
                            .unwrap()
                            .verify_beta7(&bin, (&j.path, j.t))
                            .unwrap();
                    } else {
                        j.verify(tasks, &bin).unwrap();
                    }
                    assert!(tasks.get(&j.name).unwrap().enabled);
                    assert_eq!(
                        tasks
                            .list()
                            .unwrap()
                            .iter()
                            .filter(|t| t.enabled && t.name != SYNC)
                            .count(),
                        1
                    );
                    assert_eq!(recover(None), Err("NO_MIGRATION"));
                    assert_eq!(plan.apply(tasks, |_| Ok(now())), Err("NO_MIGRATION"));
                }
            })
        });
        // Real COM registration and readback, using only a temporary folder
        // and a non-executable placeholder. No live clock or account access.
        isolated(|| {
            Tasks::isolated(|tasks| {
                let (_, j, bin) = fixture_at(now() - 3600);
                tasks.register(SYNC, &xml(&bin, None).unwrap()).unwrap();
                tasks
                    .register(&j.name, &xml(&bin, Some((&j.path, j.t))).unwrap())
                    .unwrap();
                tasks.shortcut(&bin, &shortcut().unwrap()).unwrap();
                backup(&tasks.list().unwrap(), Some(&j)).unwrap();
                let plan = Plan::read().unwrap();
                let preview = plan.preview_settings(tasks, |_| Ok(now())).unwrap();
                assert_eq!(preview["settingsOnly"], true);
                assert!(tasks.get(&j.name).unwrap().enabled);
                plan.apply_settings(tasks, |_| Ok(now())).unwrap();
                let p = previous().unwrap();
                assert_eq!(p["enabled"], false);
                assert_eq!(p["lastResult"]["state"], "MISSED");
                assert!(p["currentJob"].is_null());
                assert!(!tasks.get(&j.name).unwrap().enabled);
                assert!(tasks.get(SYNC).unwrap().enabled);
                assert!(!marker().unwrap().exists());
            });
        });
        // A sync task that Windows itself reports as disabled or missing.
        for state in [TaskState::Disabled, TaskState::Missing] {
            isolated(|| Tasks::isolated(|tasks| update_tests::windows_repair(tasks, state)));
        }
    }
}
