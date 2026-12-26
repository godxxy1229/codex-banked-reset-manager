use crate::{
    common::*,
    tasks::{PREFIX, SYNC, Tasks},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub fn state(name: &str) -> R<PathBuf> {
    Ok(root()?.join("state").join(name))
}
pub fn policy() -> R<PathBuf> {
    state("policy.json")
}
pub fn marker() -> R<PathBuf> {
    state("migration.json")
}
pub fn runtime(sha: &str) -> R<PathBuf> {
    check(valid_hash(sha), "BINARY")?;
    Ok(root()?
        .join("runners")
        .join(format!("CodexResetManager-{sha}.exe")))
}
/// Derive the pinned path without assuming the executable is still present.
/// Only repair may use this in place of binding, after checking its source.
pub(crate) fn pinned_runner(p: &Value) -> R<PathBuf> {
    let sha = text(p, "nativeSha256")?;
    let bin = runtime(sha)?;
    check(
        p["schemaVersion"] == 2
            && p["enabled"].is_boolean()
            && valid_hash(text(p, "accountEmailSha256")?)
            && p["quarantine"].is_array()
            && p.get("currentJob").is_some()
            && p.get("blocked").is_some(),
        "POLICY",
    )?;
    Ok(bin)
}
pub fn binding(p: &Value) -> R<PathBuf> {
    let bin = pinned_runner(p)?;
    check(p["nativeSha256"] == hash(&bin)?, "POLICY")?;
    Ok(bin)
}
pub fn load() -> R<Value> {
    check(!marker()?.exists(), "MIGRATION")?;
    let p = read(&policy()?)?;
    check(
        p["uninstalled"] != true && binding(&p)? == exe()?,
        "OLD_RUNTIME",
    )?;
    resolve_cli_change(p)
}
// A crash during a CLI handover leaves a blocked policy. Resolve only
// the exact old/new binding that matches the atomic manifest on disk.
// Neither path permits dispatch until another successful sync.
pub(crate) fn resolve_cli_change(mut p: Value) -> R<Value> {
    if p["blocked"].get("nextCli").is_none() {
        return Ok(p);
    }
    check(
        p["blocked"]["code"] == "CLI_CHANGED" && p["currentJob"].is_object(),
        "JOB_BINDING",
    )?;
    match Job::from(&p) {
        Ok(Some(_)) => (),
        Err("JOB_BINDING") => {
            p["approvedCli"] = p["blocked"]["nextCli"].clone();
            p["jobBinding"] = p["blocked"]["nextBinding"].clone();
            Job::from(&p)?.ok_or("JOB_BINDING")?;
        }
        Err(e) => return Err(e),
        Ok(None) => return Err("JOB_BINDING"),
    }
    p["blocked"] = json!({"code":"CLI_CHANGED","atUtc":p["blocked"]["atUtc"]});
    Ok(p)
}
pub fn store(p: &mut Value) -> R<()> {
    p["updatedAtUtc"] = json!(utc(now()));
    save(&policy()?, p)
}
pub fn schedule(t: i64) -> Value {
    json!({"triggerAtUtc":utc(t-525),"processAtUtc":utc(t-300),"cutoffAtUtc":utc(t-15),"expiresAtUtc":utc(t)})
}
fn manifest(id: Uuid) -> R<PathBuf> {
    Ok(root()?
        .join("manifests")
        .join(format!("managed-{}.json", id.simple())))
}
fn name(target: &Value, id: Uuid) -> R<String> {
    let h = text(target, "creditIdSha256")?;
    check(valid_hash(h), "TARGET")?;
    Ok(format!(
        "Consume-{}-{}",
        &h[..12],
        &id.simple().to_string()[..8]
    ))
}
// Internal reason for the write immediately before a request. Keep the durable
// failure code compatible with older readers, even if the process stops here.
pub(crate) const DISPATCH_PENDING: &str = "DISPATCH_PENDING";

pub struct Job {
    pub path: PathBuf,
    pub name: String,
    pub data: Value,
    pub t: i64,
}
impl Job {
    pub fn from(p: &Value) -> R<Option<Job>> {
        Self::from_source(p, read_manifest)
    }
    pub fn from_source(p: &Value, load: impl FnOnce(&Path) -> R<Value>) -> R<Option<Job>> {
        let r = &p["currentJob"];
        if r.is_null() {
            return Ok(None);
        }
        let id = Uuid::parse_str(text(r, "jobId")?).map_err(|_| "JOB")?;
        let path = manifest(id)?;
        check(Path::new(text(r, "manifestPath")?) == path, "JOB")?;
        let j = load(&path)?;
        check(j["jobId"] == r["jobId"], "JOB")?;
        let (name, t) = Self::identity(p, &j, id)?;
        if p["schemaVersion"] == 1 {
            check(j["schemaVersion"] == 3, "LEGACY")?
        } else {
            check(
                j["schemaVersion"] == 4
                    && j["nativeSha256"] == p["nativeSha256"]
                    && j["runtime"] == p["approvedCli"]
                    && p["jobBinding"] == pin(&j),
                "JOB_BINDING",
            )?
        }
        Ok(Some(Job {
            path,
            name,
            data: j,
            t,
        }))
    }
    fn identity(p: &Value, j: &Value, id: Uuid) -> R<(String, i64)> {
        let target = &j["target"];
        let t = target["expiresAt"]
            .as_i64()
            .filter(|&x| x > 525 && x < 253402300800)
            .ok_or("TARGET")?;
        let name = name(target, id)?;
        check(
            j["task"]["name"] == format!("{PREFIX}{name}")
                && j["account"]["emailSha256"] == p["accountEmailSha256"]
                && valid_hash(text(p, "accountEmailSha256")?)
                && j["schedule"] == schedule(t)
                && target["resetType"] == "codexRateLimits"
                && target["grantedAt"].as_i64().is_some_and(|v| v > 0 && v < t),
            "JOB",
        )?;
        Ok((name, t))
    }
    // Never follow a stored path or use an old runner for an archived job.
    // Its version and pin can legitimately differ from those of a live job.
    pub(crate) fn check_archived(p: &Value, path: &Path, j: &Value) -> R<()> {
        let id = Uuid::parse_str(text(j, "jobId")?).map_err(|_| "JOB")?;
        check(
            path.file_name().and_then(|name| name.to_str())
                == Some(&format!("managed-{}.json", id.simple()))
                && (j["schemaVersion"] == 3
                    || (j["schemaVersion"] == 4 && valid_hash(text(j, "nativeSha256")?))),
            "JOB",
        )?;
        Self::identity(p, j, id).map(|_| ())
    }
    pub fn new(p: &Value, target: &Value) -> R<Self> {
        let id = Uuid::new_v4();
        let path = manifest(id)?;
        let name = name(target, id)?;
        let t = target["expiresAt"].as_i64().ok_or("TARGET")?;
        let data = json!({"schemaVersion":4,"jobId":id.to_string(),"createdAtUtc":utc(now()),"state":"PREPARED","armed":false,"target":target,"account":{"emailSha256":p["accountEmailSha256"]},"runtime":p["approvedCli"],"nativeSha256":p["nativeSha256"],"task":{"name":format!("{PREFIX}{name}")},"schedule":schedule(t),"execution":{"phase":"preDispatch","failureCode":null,"terminalAt":null,"result":null}});
        Ok(Self {
            path,
            name,
            data,
            t,
        })
    }
    pub fn bind(&self, p: &mut Value) {
        p["currentJob"] = json!({"jobId":self.data["jobId"],"manifestPath":self.path});
        p["jobBinding"] = json!(pin(&self.data))
    }
    pub fn save(&self) -> R<()> {
        save(&self.path, &self.data)
    }
    pub fn cancelled(&self) -> bool {
        self.path
            .with_extension("json.cancel")
            .try_exists()
            .unwrap_or(true)
    }
    // Any marker stops the guard. Only a matching record explains a pause.
    pub fn cancel_matches(&self) -> bool {
        read(&self.path.with_extension("json.cancel")).is_ok_and(|record| {
            self.data["jobId"].is_string() && record["jobId"] == self.data["jobId"]
        })
    }
    pub fn cancel(&self) -> R<()> {
        save(
            &self.path.with_extension("json.cancel"),
            &json!({"schemaVersion":1,"jobId":self.data["jobId"],"requestedAtUtc":utc(now())}),
        )
    }
    pub fn pristine(&self) -> bool {
        self.data["armed"] == true
            && self.data["state"] == "ARMED"
            && self.data["execution"]
                == json!({"phase":"preDispatch","result":null,"terminalAt":null,"failureCode":null})
    }
    pub fn armed(&self) -> bool {
        self.pristine() && !self.cancelled()
    }
    pub fn finish(&mut self, state: &str, reason: &str, posted: bool) -> R<()> {
        // Memory follows the disk. After a failed write it still describes the
        // last durable state, so callers never act on an unrecorded result.
        let mut data = self.data.clone();
        data["state"] = json!(state);
        data["armed"] = json!(false);
        let provisional = reason == DISPATCH_PENDING;
        let reason = if provisional { "UNCONFIRMED" } else { reason };
        data["execution"] = json!({"phase":if posted{"postDispatch"}else{"preDispatch"},"result":state,"failureCode":if reason.is_empty(){None}else{Some(reason)},"terminalAt":utc(now())});
        if state == "INDETERMINATE" {
            data["execution"]["provisional"] = json!(provisional);
        }
        save(&self.path, &data)?;
        self.data = data;
        Ok(())
    }
    pub fn verify(&self, tasks: &Tasks, bin: &Path) -> R<()> {
        tasks
            .get(&self.name)?
            .verify(bin, Some((&self.path, self.t)), None)
    }
}
fn pin(j: &Value) -> String {
    let mut v = j.clone();
    for k in ["armed", "execution", "state"] {
        v[k] = Value::Null
    }
    digest(v.to_string().as_bytes())
}
pub fn inventory(tasks: &Tasks, current: Option<&Job>) -> R<()> {
    let dir = root()?.join("manifests");
    tasks.check_inventory(current.map(|j| j.name.as_str()), || {
        inspect_history(&dir, current, |_, _| Ok(()))
    })
}
pub fn check_active(tasks: &[crate::tasks::Task], current: Option<&Job>) -> R<()> {
    for t in tasks {
        if (t.enabled || t.running) && t.name != SYNC {
            check(current.is_some_and(|j| j.name == t.name), "EXTRA_TASK")?
        }
    }
    Ok(())
}
pub fn inventory_of(tasks: &[crate::tasks::Task], current: Option<&Job>) -> R<()> {
    check_active(tasks, current)?;
    inspect_other_jobs(current, |_| {})
}
pub(crate) fn inspect_other_jobs(current: Option<&Job>, mut visit: impl FnMut(&Value)) -> R<()> {
    let dir = root()?.join("manifests");
    inspect_history(&dir, current, |_, data| {
        visit(data);
        Ok(())
    })
}
pub(crate) fn inspect_history(
    dir: &Path,
    current: Option<&Job>,
    mut visit: impl FnMut(&Path, &Value) -> R<()>,
) -> R<()> {
    if dir.try_exists().map_err(|_| "READ")? {
        for f in fs::read_dir(dir).map_err(|_| "READ")? {
            let path = f.map_err(|_| "READ")?.path();
            if path.extension().is_some_and(|x| x == "json")
                && !current.is_some_and(|j| j.path == path)
            {
                let data = read_manifest(&path)?;
                check(
                    data["armed"] == false && data["state"] != "ARMED",
                    "EXTRA_JOB",
                )?;
                visit(&path, &data)?;
            }
        }
    }
    Ok(())
}
pub fn available(t: i64, corrected: i64, local: i64) -> bool {
    t - 525 - corrected.max(local) >= 600
}
#[test]
fn margin() {
    assert!(available(2000, 875, 875));
    assert!(!available(2000, 875, 876));
    assert!(!available(2000, 876, 875));
}
#[test]
fn binding_changes() {
    let mut j = json!({"target":{"expiresAt":5},"runtime":"first","state":"ARMED"});
    let h = pin(&j);
    j["state"] = json!("SUCCEEDED");
    assert_eq!(pin(&j), h);
    j["target"]["expiresAt"] = json!(4);
    assert_ne!(pin(&j), h)
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    #[test]
    fn current_and_legacy_jobs_accept_the_exact_limit_only() {
        let base = tempfile::tempdir().unwrap();
        let old = TEST_ROOT.with_borrow_mut(|root| root.replace(base.path().to_owned()));
        fs::create_dir(base.path().join("manifests")).unwrap();
        let target = json!({"expiresAt":1_800_000_000, "grantedAt":1_700_000_000,
            "resetType":"codexRateLimits", "creditIdSha256":"a".repeat(64)});
        for schema in [3, 4] {
            let mut policy = json!({"schemaVersion":schema - 2, "accountEmailSha256":"b".repeat(64),
                "nativeSha256":"c".repeat(64), "approvedCli":{"codexExe":"mock.exe"}});
            let mut job = Job::new(&policy, &target).unwrap();
            job.data["schemaVersion"] = json!(schema);
            job.bind(&mut policy);
            let mut bytes = serde_json::to_vec_pretty(&job.data).unwrap();
            assert!(bytes.len() < MAX_MANIFEST_BYTES);
            bytes.resize(MAX_MANIFEST_BYTES, b' ');
            fs::write(&job.path, &bytes).unwrap();
            assert_eq!(Job::from(&policy).unwrap().unwrap().data, job.data);
            bytes.push(b' ');
            fs::write(&job.path, &bytes).unwrap();
            assert_eq!(Job::from(&policy).err(), Some("MANIFEST_TOO_LARGE"));
        }
        TEST_ROOT.with_borrow_mut(|root| *root = old);
    }

    #[test]
    fn history_rejects_oversize_and_corrupt_jobs_before_visiting() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("old.json");
        let mut bytes = br#"{"armed":false,"state":"DISARMED"}"#.to_vec();
        bytes.resize(MAX_MANIFEST_BYTES, b' ');
        fs::write(&file, &bytes).unwrap();
        let mut visited = 0;
        inspect_history(dir.path(), None, |_, _| {
            visited += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, 1);
        bytes.push(b' ');
        for (data, code) in [
            (bytes.as_slice(), "MANIFEST_TOO_LARGE"),
            (b"{".as_slice(), "JSON"),
            (br#"{"armed":true}"#.as_slice(), "EXTRA_JOB"),
        ] {
            fs::write(&file, data).unwrap();
            assert_eq!(
                inspect_history(dir.path(), None, |_, _| {
                    visited += 1;
                    Ok(())
                }),
                Err(code)
            );
            assert_eq!(visited, 1);
        }
    }
}

#[cfg(test)]
mod finish_tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    fn armed(dir: &tempfile::TempDir) -> Job {
        let data = json!({"state":"ARMED","armed":true,"execution":{"phase":"preDispatch","result":null,"terminalAt":null,"failureCode":null}});
        let job = Job {
            path: dir.path().join("managed-test.json"),
            name: "test".into(),
            data,
            t: 0,
        };
        job.save().unwrap();
        job
    }

    #[test]
    fn finish_outlasts_a_brief_reader() {
        const HELD: Duration = Duration::from_millis(150);
        let dir = tempfile::tempdir().unwrap();
        let mut job = armed(&dir);
        let start = Instant::now();
        let reader = hold(&job.path, false);
        thread::scope(|s| {
            s.spawn(move || {
                thread::sleep(HELD);
                drop(reader);
            });
            job.finish("SUCCEEDED", "", true).unwrap();
        });
        assert!(start.elapsed() >= HELD);
        assert_eq!(job.data["state"], "SUCCEEDED");
        assert_eq!(job.data["execution"]["phase"], "postDispatch");
        assert!(!job.armed());
        assert_eq!(read(&job.path).unwrap(), job.data);
    }

    #[test]
    fn failed_finish_changes_neither_disk_nor_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = armed(&dir);
        // Before a send the job stays unsent. After one it stays indeterminate.
        for (state, reason, phase) in [
            ("INDETERMINATE", "UNCONFIRMED", "preDispatch"),
            ("SUCCEEDED", "", "postDispatch"),
        ] {
            let memory = job.data.clone();
            let disk = fs::read(&job.path).unwrap();
            let reader = hold(&job.path, false);
            assert_eq!(job.finish(state, reason, true), Err("WRITE"));
            assert_eq!(job.data, memory);
            assert_eq!(job.data["execution"]["phase"], phase);
            assert_eq!(fs::read(&job.path).unwrap(), disk);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            drop(reader);
            job.finish(state, reason, true).unwrap();
            assert_eq!(job.data["state"], state);
            assert_eq!(read(&job.path).unwrap(), job.data);
        }
    }
}
