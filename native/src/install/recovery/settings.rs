//! Recovery for an interrupted upgrade whose reservation has expired. It brings
//! back the settings with automatic use paused and never enables a consume task.
//! The marker is removed last, and validate_expired accepts every state an
//! unfinished attempt can leave, so the same recovery can be repeated.
use super::*;
use crate::server::Credit;

fn exclusive(tasks: &impl Scheduler, job: Option<&Job>) -> R<Vec<Task>> {
    let list = checked_list(tasks, job)?;
    check(!list.iter().any(|t| t.running), "BUSY")?;
    inventory_of(&list, job)?;
    Ok(list)
}

/// Both the verified time and the local clock must have reached the expiry.
fn expired(t: i64, corrected: i64, local: i64) -> bool {
    corrected.min(local) >= t
}

impl Plan {
    // A token obtained for ordinary recovery cannot approve a change of mode.
    fn settings_token(&self) -> String {
        digest(format!("settings-only/{}", self.token).as_bytes())
    }

    fn settings_tasks(&self, tasks: &impl Scheduler) -> R<bool> {
        let job = self.reservation()?;
        let list = exclusive(tasks, Some(job))?;
        self.live_sync(&list)?;
        if let Some(task) = find(&list, &job.name) {
            self.live_job(job, task).map_err(|_| "RECOVERY_CHANGED")?;
            return Ok(task.enabled);
        }
        Ok(false)
    }

    fn reservation(&self) -> R<&Job> {
        self.job.as_ref().ok_or("RECOVERY_CHANGED")
    }

    /// The local clock only selects the kind of preview. verify_expired decides.
    pub(super) fn past_expiry(&self) -> bool {
        self.job.as_ref().is_some_and(|j| now() >= j.t)
    }

    /// The backed up reservation, recorded as never sent.
    fn retired(&self, at: &Value) -> R<Value> {
        let mut data = self.reservation()?.data.clone();
        data["state"] = json!("DISARMED");
        data["armed"] = json!(false);
        data["execution"] = json!({"phase":"preDispatch","result":"DISARMED","failureCode":"MISSED","terminalAt":at});
        Ok(data)
    }

    /// The backed up settings, paused and without a reservation.
    fn paused(&self, at: &Value) -> R<Value> {
        let job = self.reservation()?;
        let target = &job.data["target"];
        let mut p = self.policy.clone();
        p["enabled"] = json!(false);
        p["currentJob"] = Value::Null;
        // The older Python manager rejects a policy with unknown keys.
        if p.get("jobBinding").is_some() {
            p["jobBinding"] = Value::Null;
        }
        p["lastResult"] =
            json!({"state":"MISSED","atUtc":at,"expiresAtUtc":utc(job.t),"failureCode":"MISSED"});
        p["updatedAtUtc"] = at.clone();
        let list = p["quarantine"].as_array_mut().ok_or("BACKUP")?;
        if !list
            .iter()
            .any(|e| e["creditIdSha256"] == target["creditIdSha256"])
        {
            let mut entry = target.clone();
            entry["reason"] = json!("MISSED");
            entry["firstSeenAtUtc"] = at.clone();
            entry["absentObservedAtUtc"] = Value::Null;
            list.push(entry);
        }
        Ok(p)
    }

    fn validate_expired(&self, tasks: &impl Scheduler) -> R<()> {
        not_enrolling()?;
        let job = self.reservation()?;
        self.settings_tasks(tasks)?;
        let current = previous()?;
        let live = read(&job.path).map_err(|_| "RECOVERY_CHANGED")?;
        if live != self.retired(&live["execution"]["terminalAt"])? {
            self.same_policy(&current, Some(&live))?;
            return self.same_job(job, &live);
        }
        // An earlier attempt retired the job. It may have paused the policy too.
        self.unsent(job)?;
        if current == self.paused(&current["updatedAtUtc"])? {
            return Ok(());
        }
        self.same_policy(&current, None)
    }

    /// Read-only account, CLI and clock checks, made after the local expiry.
    /// The CLI may have been updated since the backup, because no reservation is
    /// kept. Its signature and contract are still verified by inspect.
    pub(super) fn verify_expired(&self) -> R<i64> {
        check(self.past_expiry(), "RECOVERY_TIME")?;
        let (_, _, rows, clock) = inspect(&self.policy)?;
        self.confirm_expired(&rows, clock.current()?, now())?;
        clock.current()
    }

    /// A reset that is still listed after its expiry is unexplained, so stop.
    fn confirm_expired(&self, rows: &[Credit], at: i64, local: i64) -> R<()> {
        let job = self.reservation()?;
        check(expired(job.t, at, local), "RECOVERY_TIME")?;
        let id = &job.data["target"]["creditIdSha256"];
        check(
            !barrier(&mut self.policy.clone(), rows, at)?
                && !rows.iter().any(|r| r.target["creditIdSha256"] == *id),
            "RECOVERY_CHANGED",
        )
    }

    pub(super) fn preview_settings(
        &self,
        tasks: &impl Scheduler,
        verify: impl FnOnce(&Self) -> R<i64>,
    ) -> R<Value> {
        self.validate_expired(tasks)?;
        let job = self.reservation()?;
        check(expired(job.t, verify(self)?, now()), "RECOVERY_TIME")?;
        Ok(
            json!({"recovery":true, "settingsOnly":true, "token":self.settings_token(),
            "schedule":null, "expiredAtUtc":utc(job.t)}),
        )
    }

    pub(super) fn apply_settings(
        &self,
        tasks: &impl Scheduler,
        verify: impl FnOnce(&Self) -> R<i64>,
    ) -> R<()> {
        self.validate_expired(tasks)?;
        let verified_at = verify(self)?;
        // The read-only account inspection may have taken several seconds.
        self.validate_expired(tasks)?;
        check(Self::read()?.token == self.token, "RECOVERY_CHANGED")?;
        let job = self.reservation()?;
        check(expired(job.t, verified_at, now()), "RECOVERY_TIME")?;
        let link = saved_file(&self.snapshot, 1)?;
        let at = json!(utc(now()));
        let (retired, paused) = (self.retired(&at)?, self.paused(&at)?);

        if let Some(repair) = &self.repair {
            repair.publish()?;
        }
        if self.settings_tasks(tasks)? {
            tasks.disable(&job.name)?;
            check(!self.settings_tasks(tasks)?, "TASK")?;
        }
        save(&job.path, &retired)?;
        save(&policy()?, &paused)?;
        restore_file(&shortcut()?, link.clone())?;
        // The sync task returns to its state in the backup, even if that was
        // disabled or missing. The next setup repairs it.
        if let Some(xml) = self.snapshot["tasks"][0]["xml"].as_str() {
            tasks.register(SYNC, xml)?;
        } else if find(&tasks.list()?, SYNC).is_some() {
            tasks.delete(SYNC)?;
        }

        let list = exclusive(tasks, None)?;
        check(
            sync_task(&list, &paused)? == self.sync
                && previous()? == paused
                && read(&job.path)? == retired
                && fs::read(shortcut()?).ok() == link,
            "RESTORE",
        )?;
        finish()
    }
}

fn run<S: Scheduler>(
    expected: &str,
    open: impl FnOnce() -> R<S>,
    verify: impl FnOnce(&Plan) -> R<i64>,
) -> R<()> {
    check(
        marker()?.try_exists().map_err(|_| "BACKUP")?,
        "NO_MIGRATION",
    )?;
    let _c = lock(&state("controller.lock")?)?;
    let _d = lock(&state("dispatch.lock")?)?;
    let plan = Plan::read()?;
    check(expected == plan.settings_token(), "RECOVERY_CHANGED")?;
    let _m = lock(&plan.reservation()?.path.with_extension("json.lock"))?;
    let _ui = lock(&state("manager-ui.lock")?).map_err(|_| "CLOSE_UI")?;
    plan.apply_settings(&open()?, verify)
}

/// Restores the settings with automatic use paused. Requires the token of a
/// check_recovery preview that reported settingsOnly.
pub fn recover_settings(expected: &str) -> R<()> {
    run(expected, || Tasks::open(false), Plan::verify_expired)
}

/// Temporary files and an in-memory task list. No scheduler, CLI or network.
#[cfg(test)]
mod tests {
    use super::super::tests::{fixture_at, isolated, publish, snapshot};
    use super::super::update_tests::{Fake, switched_off};
    use super::*;

    struct Case {
        policy: Value,
        job: Job,
        dir: PathBuf,
        snap: Value,
        fake: Fake,
    }
    impl Case {
        /// An upgrade that stopped after the given number of steps.
        fn new(expiry: i64, steps: u8) -> Self {
            let (policy, job, bin) = fixture_at(expiry);
            fs::write(shortcut().unwrap(), b"original link").unwrap();
            let (dir, snap) = snapshot(&job, &bin);
            let fake = Fake::default();
            let action = |bin: &Path| xml(bin, Some((&job.path, job.t))).unwrap();
            fake.set(SYNC, &xml(&bin, None).unwrap(), true, false);
            let original = action(&bin);
            if steps == 0 {
                fake.set(&job.name, &original, true, false);
            } else {
                fake.set(&job.name, &switched_off(&original), false, false);
            }
            let next = digest(b"updated placeholder");
            let newbin = runtime(&next).unwrap();
            fs::write(&newbin, b"updated placeholder").unwrap();
            let mut switched = Job::from(&policy).unwrap().unwrap();
            if steps >= 2 {
                switched.data["nativeSha256"] = json!(next);
                switched.save().unwrap();
            }
            if steps >= 3 {
                fake.set(&job.name, &action(&newbin), true, false);
            }
            if steps >= 4 {
                let mut updated = policy.clone();
                updated["nativeSha256"] = json!(next);
                updated["uninstalled"] = json!(false);
                switched.bind(&mut updated);
                store(&mut updated).unwrap();
                fake.set(SYNC, &xml(&newbin, None).unwrap(), true, false);
                fs::write(shortcut().unwrap(), b"updated link").unwrap();
            }
            Self {
                policy,
                job,
                dir,
                snap,
                fake,
            }
        }
        fn expired() -> Self {
            Self::new(now() - 60, 1)
        }
        fn token(&self) -> String {
            Plan::read().unwrap().settings_token()
        }
        fn run(&self) -> R<()> {
            self.run_with(|_| Ok(now()))
        }
        fn run_with(&self, verify: impl FnOnce(&Plan) -> R<i64>) -> R<()> {
            run(&self.token(), || Ok(&self.fake), verify)
        }
        fn preview(&self) -> R<Value> {
            Plan::read()?.preview_settings(&&self.fake, |_| Ok(now()))
        }
        fn files(&self) -> Vec<Option<Vec<u8>>> {
            [
                policy().unwrap(),
                self.job.path.clone(),
                shortcut().unwrap(),
                marker().unwrap(),
            ]
            .iter()
            .map(|p| fs::read(p).ok())
            .collect()
        }
        fn consume_enabled(&self) -> bool {
            let tasks = self.fake.tasks.borrow();
            tasks.iter().any(|t| t.name != SYNC && t.enabled)
        }
        fn assert_restored(&self) {
            assert!(!marker().unwrap().exists());
            let p = previous().unwrap();
            assert_eq!(p["enabled"], false);
            assert!(p["currentJob"].is_null() && p["jobBinding"].is_null());
            assert!(Job::from(&p).unwrap().is_none());
            assert!(binding(&p).is_ok());
            for key in ["nativeSha256", "accountEmailSha256", "approvedCli"] {
                assert_eq!(p[key], self.policy[key]);
            }
            let q = p["quarantine"].as_array().unwrap();
            assert_eq!(q.len(), 1);
            assert_eq!(q[0]["reason"], "MISSED");
            assert_eq!(
                q[0]["creditIdSha256"],
                self.job.data["target"]["creditIdSha256"]
            );
            let j = read(&self.job.path).unwrap();
            assert_eq!(
                (&j["state"], &j["armed"]),
                (&json!("DISARMED"), &json!(false))
            );
            assert_eq!(j["execution"]["phase"], "preDispatch");
            assert_eq!(fs::read(shortcut().unwrap()).unwrap(), b"original link");
            assert!(!self.consume_enabled());
            let tasks = self.fake.tasks.borrow();
            let sync = tasks.iter().find(|t| t.name == SYNC).unwrap();
            assert_eq!(self.snap["tasks"][0]["xml"], sync.xml);
            // The only registration ever made is the sync task.
            let calls = self.fake.calls.borrow();
            assert!(
                calls
                    .iter()
                    .all(|c| !c.starts_with("register") || c == "register ManagerSync")
            );
        }
    }

    #[test]
    fn expired_recovery_restores_the_runner_without_rearming() {
        isolated(|| {
            let c = Case::new(now() - 60, 0);
            let bin = binding(&c.policy).unwrap();
            runner::preserve_previous(&c.policy, &digest(b"next")).unwrap();
            fs::remove_file(&bin).unwrap();
            assert_eq!(c.preview().unwrap()["settingsOnly"], true);
            assert!(!bin.exists());
            c.run().unwrap();
            c.assert_restored();
        });
    }

    #[test]
    fn missing_runners_allow_expired_recovery_to_resume_after_retirement() {
        for retired in [false, true] {
            isolated(|| {
                let mut c = Case::new(now() - 60, 4);
                let live = previous().unwrap();
                let old = binding(&c.policy).unwrap();
                let next = binding(&live).unwrap();
                let sha = text(&live, "nativeSha256").unwrap();
                runner::preserve_previous(&c.policy, sha).unwrap();
                runner::preserve_current(sha).unwrap();
                c.snap["format"] = json!(3);
                c.snap["previousNativeSha256"] = c.policy["nativeSha256"].clone();
                c.snap["targetNativeSha256"] = json!(sha);
                publish(&c.dir, &c.snap);
                fs::remove_file(&old).unwrap();
                fs::remove_file(&next).unwrap();
                let plan = Plan::read().unwrap();
                if retired {
                    (&c.fake).disable(&c.job.name).unwrap();
                    save(&c.job.path, &plan.retired(&json!(utc(now()))).unwrap()).unwrap();
                }
                assert_eq!(c.preview().unwrap()["settingsOnly"], true);
                assert!(!old.exists() && !next.exists());
                c.run().unwrap();
                c.assert_restored();
                assert!(!next.exists());
            });
        }
    }

    #[test]
    fn every_interrupted_step_restores_paused_settings() {
        for steps in 0..=4 {
            isolated(|| {
                let c = Case::new(now() - 60, steps);
                let before = c.files();
                let preview = c.preview().unwrap();
                assert_eq!(preview["recovery"], true);
                assert_eq!(preview["settingsOnly"], true);
                assert!(preview["schedule"].is_null());
                assert_eq!(preview["expiredAtUtc"], utc(c.job.t));
                assert_eq!(c.files(), before);
                assert!(c.fake.calls.borrow().is_empty());
                let token = text(&preview, "token").unwrap();
                run(token, || Ok(&c.fake), |_| Ok(now())).unwrap();
                c.assert_restored();
                assert_eq!(
                    run(token, || Ok(&c.fake), |_| Ok(now())),
                    Err("NO_MIGRATION")
                );
                assert_eq!(recover_settings(token), Err("NO_MIGRATION"));
            });
        }
    }

    #[test]
    fn unfinished_recovery_can_be_repeated() {
        // A sync task that was missing or disabled before the upgrade stays so.
        for missing in [true, false] {
            for steps in 0..=4 {
                isolated(|| {
                    let mut c = Case::new(now() - 60, steps);
                    let saved = c.snap["tasks"][0]["xml"].as_str().unwrap().to_owned();
                    c.snap["tasks"][0]["xml"] = if missing {
                        Value::Null
                    } else {
                        json!(switched_off(&saved))
                    };
                    publish(&c.dir, &c.snap);
                    c.fake
                        .broken
                        .set(if missing { "delete" } else { "register" });
                    assert_eq!(c.run(), Err("SCHEDULER"));
                    assert!(marker().unwrap().exists() && !c.consume_enabled());
                    c.fake.broken.set("");
                    c.run().unwrap();
                    assert!(!marker().unwrap().exists() && !c.consume_enabled());
                    assert_eq!(previous().unwrap()["enabled"], false);
                    let tasks = c.fake.tasks.borrow();
                    let sync = find(&tasks, SYNC);
                    assert_eq!(sync.is_none(), missing);
                    assert!(sync.is_none_or(|t| !t.enabled && t.xml == switched_off(&saved)));
                });
            }
        }
        // Nothing is written when the consume task cannot be disabled.
        isolated(|| {
            let c = Case::new(now() - 60, 4);
            let before = c.files();
            c.fake.broken.set("disable");
            assert_eq!(c.run(), Err("SCHEDULER"));
            assert_eq!(c.files(), before);
            c.fake.broken.set("");
            c.run().unwrap();
            c.assert_restored();
        });
        // Stopped after the files, before the sync task.
        isolated(|| {
            let c = Case::new(now() - 60, 4);
            let token = c.token();
            c.fake.broken.set("register");
            assert_eq!(c.run(), Err("SCHEDULER"));
            assert!(marker().unwrap().exists() && !c.consume_enabled());
            assert_eq!(previous().unwrap()["enabled"], false);
            assert_eq!(load(), Err("MIGRATION"));
            // The other recovery cannot re-arm what this one has retired.
            let plan = Plan::read().unwrap();
            assert_eq!(
                plan.same_job(&c.job, &read(&c.job.path).unwrap()),
                Err("RECOVERY_CHANGED")
            );
            c.fake.broken.set("");
            assert_eq!(c.preview().unwrap()["token"], token);
            c.run().unwrap();
            c.assert_restored();
        });
        // Stopped between the manifest and the policy.
        isolated(|| {
            let c = Case::expired();
            let plan = Plan::read().unwrap();
            let at = json!(utc(now() - 5));
            save(&c.job.path, &plan.retired(&at).unwrap()).unwrap();
            c.run().unwrap();
            c.assert_restored();
        });
        // Stopped just before the marker was removed.
        isolated(|| {
            let c = Case::expired();
            c.run().unwrap();
            publish(&c.dir, &c.snap);
            c.run().unwrap();
            c.assert_restored();
        });
        // A partial state that this recovery did not write is refused.
        isolated(|| {
            let c = Case::expired();
            c.run().unwrap();
            publish(&c.dir, &c.snap);
            let mut p = previous().unwrap();
            p["accountEmailSha256"] = json!(digest(b"another account"));
            save(&policy().unwrap(), &p).unwrap();
            assert_eq!(c.run(), Err("RECOVERY_CHANGED"));
            assert!(marker().unwrap().exists());
        });
    }

    #[test]
    fn uncertain_state_changes_nothing() {
        type Change = fn(&Case);
        let finish = |c: &Case, state: &str, posted: bool| {
            let mut j = Job::from(&c.policy).unwrap().unwrap();
            j.finish(state, "TEST", posted).unwrap();
        };
        let edit = |key: &str, value: Value| {
            let mut p = previous().unwrap();
            p[key] = value;
            save(&policy().unwrap(), &p).unwrap();
        };
        let cases: &[(&str, &str, Change)] = &[
            ("consume running", "BUSY", |c| {
                c.fake.set(&c.job.name, "", true, true)
            }),
            ("sync running", "BUSY", |c| c.fake.set(SYNC, "", true, true)),
            ("replaced consume", "RECOVERY_CHANGED", |c| {
                c.fake.set(&c.job.name, "<Task/>", true, false)
            }),
            ("replaced sync", "RECOVERY_CHANGED", |c| {
                c.fake.set(SYNC, "<Task/>", true, false)
            }),
            ("another consume task", "EXTRA_TASK", |c| {
                c.fake.set("Consume-Other", "", true, false)
            }),
            ("another armed job", "EXTRA_JOB", |c| {
                save(&c.job.path.with_file_name("other.json"), &c.job.data).unwrap()
            }),
            ("enrollment pending", "BUSY", |_| {
                save(&state("enrollment.json").unwrap(), &json!({})).unwrap()
            }),
            ("cancel requested", "RECOVERY_CHANGED", |c| {
                c.job.cancel().unwrap()
            }),
            ("manifest missing", "RECOVERY_CHANGED", |c| {
                fs::remove_file(&c.job.path).unwrap()
            }),
            ("policy missing", "RECOVERY_CHANGED", |_| {
                fs::remove_file(policy().unwrap()).unwrap()
            }),
        ];
        for (name, code, change) in cases {
            isolated(|| {
                let c = Case::expired();
                change(&c);
                let before = c.files();
                assert_eq!(c.preview().err(), Some(*code), "{name}");
                assert_eq!(c.run(), Err(*code), "{name}");
                assert_eq!(c.files(), before, "{name}");
                assert!(c.fake.calls.borrow().is_empty(), "{name}");
            });
        }
        for (state, posted) in [
            ("INDETERMINATE", true),
            ("SUCCEEDED", true),
            ("DISARMED", true),
            ("FAILED", false),
            ("DISARMED", false),
        ] {
            isolated(|| {
                let c = Case::expired();
                finish(&c, state, posted);
                assert_eq!(c.run(), Err("RECOVERY_CHANGED"));
                // The same result written while the account was being checked.
                c.job.save().unwrap();
                assert_eq!(
                    c.run_with(|_| {
                        finish(&c, state, posted);
                        Ok(now())
                    }),
                    Err("RECOVERY_CHANGED")
                );
                assert_eq!(read(&c.job.path).unwrap()["state"], state);
                assert!(marker().unwrap().exists());
                assert!(c.fake.calls.borrow().is_empty());
            });
        }
        for (key, value) in [
            ("accountEmailSha256", json!(digest(b"another account"))),
            ("enabled", json!(false)),
            ("currentJob", Value::Null),
            ("blocked", json!({"code":"ACCOUNT"})),
            ("quarantine", json!([{}])),
            ("lastResult", json!({"state":"SUCCEEDED"})),
        ] {
            isolated(|| {
                let c = Case::expired();
                edit(key, value);
                let before = c.files();
                assert_eq!(c.run(), Err("RECOVERY_CHANGED"), "{key}");
                assert_eq!(c.files(), before);
            });
        }
    }

    #[test]
    fn approval_backup_and_locks_are_required() {
        isolated(|| {
            let c = Case::expired();
            let before = c.files();
            let normal = Plan::read().unwrap().token;
            for token in ["", "other", normal.as_str()] {
                assert_eq!(
                    run(token, || Ok(&c.fake), |_| Ok(now())),
                    Err("RECOVERY_CHANGED")
                );
            }
            for (path, code) in [
                (state("controller.lock").unwrap(), "BUSY"),
                (state("dispatch.lock").unwrap(), "BUSY"),
                (c.job.path.with_extension("json.lock"), "BUSY"),
                (state("manager-ui.lock").unwrap(), "CLOSE_UI"),
            ] {
                let _held = lock(&path).unwrap();
                assert_eq!(c.run(), Err(code));
            }
            // A valid but different backup published during the account check.
            let mut other = c.snap.clone();
            other["other"] = json!(true);
            assert_eq!(
                c.run_with(|_| {
                    publish(&c.dir, &other);
                    Ok(now())
                }),
                Err("RECOVERY_CHANGED")
            );
            publish(&c.dir, &c.snap);
            assert_eq!(c.files(), before);
            let token = c.token();
            fs::write(c.dir.join("1"), b"tampered").unwrap();
            assert_eq!(run(&token, || Ok(&c.fake), |_| Ok(now())), Err("BACKUP"));
            assert_eq!(c.files(), before);
            assert!(c.fake.calls.borrow().is_empty());
        });
    }

    #[test]
    fn only_a_verified_expiry_is_accepted() {
        // Still viable, too late to re-arm, and about to expire.
        for left in [7200, 600, 30] {
            isolated(|| {
                let c = Case::new(now() + left, 1);
                let before = c.files();
                let plan = Plan::read().unwrap();
                assert!(!plan.past_expiry());
                assert_eq!(plan.verify_expired(), Err("RECOVERY_TIME"));
                assert_eq!(c.preview().err(), Some("RECOVERY_TIME"));
                // Not even a corrected clock that is past the expiry is enough.
                assert_eq!(c.run_with(|_| Ok(c.job.t + 1)), Err("RECOVERY_TIME"));
                assert_eq!(c.files(), before);
                assert!(c.fake.calls.borrow().is_empty());
            });
        }
        isolated(|| {
            let c = Case::expired();
            let before = c.files();
            assert_eq!(c.run_with(|_| Err("TIME")), Err("TIME"));
            assert_eq!(
                c.run_with(|p| Ok(p.job.as_ref().unwrap().t - 1)),
                Err("RECOVERY_TIME")
            );
            assert_eq!(c.files(), before);
            let plan = Plan::read().unwrap();
            assert!(plan.past_expiry());
            // The other recovery still refuses an expired reservation.
            assert_eq!(plan.verify_target(), Err("RECOVERY_TIME"));

            let t = c.job.t;
            let row = |id: &str| json!({"id":id,"expiresAt":t+9000,"grantedAt":1,"status":"available","resetType":"codexRateLimits"});
            let rows = |ids: &[&str]| {
                let list: Vec<_> = ids.iter().map(|id| row(id)).collect();
                crate::server::parse(&json!({"availableCount":list.len(),"credits":list})).unwrap()
            };
            assert_eq!(plan.confirm_expired(&[], t, t), Ok(()));
            assert_eq!(plan.confirm_expired(&rows(&["next"]), t, t), Ok(()));
            assert_eq!(plan.confirm_expired(&[], t - 1, t), Err("RECOVERY_TIME"));
            assert_eq!(plan.confirm_expired(&[], t, t - 1), Err("RECOVERY_TIME"));
            assert_eq!(
                plan.confirm_expired(&rows(&["fake entry"]), t, t),
                Err("RECOVERY_CHANGED")
            );
        });
    }

    #[test]
    fn legacy_policy_gains_no_keys() {
        isolated(|| {
            let c = Case::expired();
            let mut plan = Plan::read().unwrap();
            plan.policy["schemaVersion"] = json!(1);
            plan.policy.as_object_mut().unwrap().remove("jobBinding");
            plan.policy["updatedAtUtc"] = json!(utc(now()));
            let paused = plan.paused(&json!(utc(now()))).unwrap();
            let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
            assert_eq!(keys(&paused), keys(&plan.policy));
            assert_eq!(paused["quarantine"].as_array().unwrap().len(), 1);
            // An existing entry for the same reset is kept as it is.
            plan.policy["quarantine"] = json!([c.job.data["target"]]);
            let again = plan.paused(&json!(utc(now()))).unwrap();
            assert_eq!(again["quarantine"], plan.policy["quarantine"]);
        });
    }
}
