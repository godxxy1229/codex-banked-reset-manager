use crate::{
    common::*,
    controller::{barrier, inspect, recover_removals},
    model::*,
    server::earliest,
    tasks::{SYNC, Task, Tasks, xml},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod recovery;
mod runner;
mod status;
pub use recovery::{check_recovery, recover, recover_settings};
use runner::Repair;
pub(crate) use status::with_task_status;

/// The scheduler and shell calls of an installation. Tests keep them in memory.
trait Scheduler {
    fn list(&self) -> R<Vec<Task>>;
    fn get(&self, name: &str) -> R<Task>;
    fn register(&self, name: &str, xml: &str) -> R<()>;
    fn disable(&self, name: &str) -> R<()>;
    fn delete(&self, name: &str) -> R<()>;
    fn shortcut(&self, bin: &Path, link: &Path) -> R<()>;
}
impl Scheduler for Tasks {
    fn list(&self) -> R<Vec<Task>> {
        Tasks::list(self)
    }
    fn get(&self, name: &str) -> R<Task> {
        Tasks::get(self, name)
    }
    fn register(&self, name: &str, xml: &str) -> R<()> {
        Tasks::register(self, name, xml)
    }
    fn disable(&self, name: &str) -> R<()> {
        Tasks::disable(self, name)
    }
    fn delete(&self, name: &str) -> R<()> {
        Tasks::delete(self, name)
    }
    fn shortcut(&self, bin: &Path, link: &Path) -> R<()> {
        Tasks::shortcut(self, bin, link)
    }
}

/// A task that passed validation, or whose absence was confirmed. Only
/// ManagerSync can be repaired by setup. File restoration changes neither task.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TaskState {
    Ready,
    Disabled,
    Missing,
}

impl TaskState {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Disabled => "disabled",
            Self::Missing => "missing",
        }
    }
}

fn find<'a>(list: &'a [Task], name: &str) -> Option<&'a Task> {
    list.iter().find(|t| t.name == name)
}

/// A stale or incomplete enumeration must not authorize replacing a task.
/// The named lookup must confirm both presence and absence.
fn checked_list(tasks: &impl Scheduler, job: Option<&Job>) -> R<Vec<Task>> {
    let list = tasks.list()?;
    for name in std::iter::once(SYNC).chain(job.map(|j| j.name.as_str())) {
        let mut matches = list.iter().filter(|t| t.name.eq_ignore_ascii_case(name));
        let listed = matches.next();
        check(matches.next().is_none(), "TASK")?;
        match (listed, tasks.get(name)) {
            (None, Err("MISSING_TASK")) => (),
            (Some(t), Ok(named)) => check(
                t.name == name
                    && named.name == name
                    && named.enabled == t.enabled
                    && named.running == t.running
                    && named.xml == t.xml,
                "TASK",
            )?,
            (_, Err("MISSING_TASK")) | (None, Ok(_)) => return Err("TASK"),
            (_, Err(code)) => return Err(code),
        }
    }
    Ok(list)
}

fn setup_tasks<S: Scheduler>(opened: R<S>, job: Option<&Job>) -> R<(Option<S>, Vec<Task>)> {
    let tasks = match opened {
        Err("NOT_INSTALLED") => return Ok((None, Vec::new())),
        other => other?,
    };
    let list = checked_list(&tasks, job)?;
    Ok((Some(tasks), list))
}

pub fn shortcut() -> R<PathBuf> {
    #[cfg(test)]
    if TEST_ROOT.with_borrow(|p| p.is_some()) {
        return Ok(root()?.join("Test.lnk"));
    }
    Ok(env("APPDATA")?
        .join(r"Microsoft\Windows\Start Menu\Programs\Codex Usage Limit Reset Manager.lnk"))
}
fn prepare() -> R<()> {
    for name in ["state", "manifests", "runners", "logs"] {
        fs::create_dir_all(root()?.join(name)).map_err(|_| "WRITE")?;
    }
    Ok(())
}
fn blank() -> Value {
    json!({"schemaVersion":2,"createdAtUtc":utc(now()),"enabled":false,"accountEmailSha256":null,"blocked":null,"quarantine":[],"currentJob":null,"lastResult":null})
}
fn copy(src: &Path, dst: &Path) -> R<()> {
    atomic(dst, &fs::read(src).map_err(|_| "READ")?)
}
/// Saves the listed tasks as they are. A missing task is recorded as null and a
/// disabled one keeps its switch, so restoring brings back the same state.
fn backup(list: &[Task], j: Option<&Job>) -> R<Value> {
    write_snapshot(list, j, None)
}

fn unbound_legacy(p: &Value) -> bool {
    p["schemaVersion"] == 1
        && p["enabled"] == false
        && p.get("currentJob") == Some(&Value::Null)
        && p.get("accountEmailSha256") == Some(&Value::Null)
        && p["jobBinding"].is_null()
        && p["uninstalled"] != true
}

// store() supplies the write time. Bind every other field of the first
// native policy, including the account and CLI verified by this installer.
fn first_binding_digest(p: &Value) -> String {
    let mut data = p.clone();
    data["updatedAtUtc"] = Value::Null;
    digest(data.to_string().as_bytes())
}

fn write_snapshot(list: &[Task], j: Option<&Job>, update: Option<(&Value, &Value)>) -> R<Value> {
    let dir = root()?.join("backups").join(Uuid::new_v4().to_string());
    fs::create_dir_all(&dir).map_err(|_| "BACKUP")?;
    let mut data = json!({"format":2,"dir":dir,"tasks":[],"files":[]});
    // Bind both ends before changing any task. A runner filename, live
    // manifest or checksum alongside a backup cannot authorize a new target.
    if let Some((p, next)) = update {
        data["format"] = json!(3);
        data["previousNativeSha256"] = json!(runner::previous_sha(p));
        data["targetNativeSha256"] = next["nativeSha256"].clone();
        if j.is_none() && unbound_legacy(p) {
            data["firstBindingSha256"] = json!(first_binding_digest(next));
        }
    }
    let mut paths = vec![policy()?, shortcut()?];
    let mut names = vec![SYNC];
    if let Some(job) = j {
        paths.push(job.path.clone());
        names.push(&job.name)
    }
    for (i, path) in paths.iter().enumerate() {
        let sha = if path.try_exists().map_err(|_| "BACKUP")? {
            let file = dir.join(i.to_string());
            copy(path, &file)?;
            Some(hash(&file)?)
        } else {
            None
        };
        data["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path":path,"existed":sha.is_some(),"sha256":sha}));
    }
    for name in names {
        let t = find(list, name);
        check(t.is_none_or(|x| !x.running), "BUSY")?;
        data["tasks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":name,"xml":t.map(|x|&x.xml)}));
    }
    save(&dir.join("snapshot.json"), &data)?;
    save(&marker()?, &data)?;
    Ok(data)
}
fn finish() -> R<()> {
    fs::remove_file(marker()?).map_err(|_| "MIGRATION")
}
fn saved_file(data: &Value, i: usize) -> R<Option<Vec<u8>>> {
    let e = &data["files"][i];
    if !e["existed"].as_bool().ok_or("BACKUP")? {
        return Ok(None);
    }
    let file = Path::new(text(data, "dir")?).join(i.to_string());
    let bytes = fs::read(file).map_err(|_| "BACKUP")?;
    check(
        data.get("format").is_none() || e["sha256"] == digest(&bytes),
        "BACKUP",
    )?;
    Ok(Some(bytes))
}
fn restore_file(path: &Path, content: Option<Vec<u8>>) -> R<()> {
    if let Some(bytes) = content {
        atomic(path, &bytes)?
    } else if path.try_exists().map_err(|_| "RESTORE")? {
        fs::remove_file(path).map_err(|_| "RESTORE")?
    }
    Ok(())
}
fn restore_snapshot(tasks: &impl Scheduler, data: &Value, legacy: Option<(&Value, &Job)>) -> R<()> {
    let dir = Path::new(text(data, "dir")?);
    check(
        dir.parent() == Some(&root()?.join("backups"))
            && read(&dir.join("snapshot.json"))? == *data,
        "BACKUP",
    )?;
    // Read all files before replacing any of them, including during automatic rollback.
    let mut files = Vec::new();
    for (i, e) in data["files"].as_array().ok_or("BACKUP")?.iter().enumerate() {
        let path = Path::new(text(e, "path")?);
        check(
            path == policy()?
                || path == shortcut()?
                || path.parent() == Some(&root()?.join("manifests")),
            "BACKUP",
        )?;
        files.push((path, saved_file(data, i)?));
    }
    for (path, content) in files {
        restore_file(path, content)?
    }
    let mut entries = data["tasks"].as_array().ok_or("BACKUP")?.iter();
    if let Some((p, job)) = legacy {
        // A second interruption must not leave Python sync with a disabled
        // or native reservation. Confirm the old action before restoring sync.
        let entry = entries.next_back().ok_or("BACKUP")?;
        check(entry["name"] == job.name, "BACKUP")?;
        tasks.register(&job.name, text(entry, "xml")?)?;
        let list = checked_list(tasks, Some(job))?;
        verify_job(&list, p, job, None)?;
    }
    for e in entries {
        let name = text(e, "name")?;
        check(name == SYNC || name.starts_with("Consume-"), "BACKUP")?;
        if let Some(xml) = e["xml"].as_str() {
            tasks.register(name, xml)?
        } else if find(&tasks.list()?, name).is_some() {
            tasks.delete(name)?
        }
    }
    Ok(())
}
fn previous() -> R<Value> {
    if policy()?.try_exists().map_err(|_| "READ")? {
        read(&policy()?)
    } else {
        Ok(blank())
    }
}
fn verify_sync(sync: &Task, native: Option<&Path>) -> R<TaskState> {
    check(!sync.running, "BUSY")?;
    let state = if sync.enabled {
        TaskState::Ready
    } else {
        TaskState::Disabled
    };
    let sync = sync.switched_on()?;
    if let Some(bin) = native {
        sync.verify(bin, None, None)?;
        return Ok(state);
    }
    let script = sync.script()?;
    check(
        Path::new(&script)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("codex_reset_manager-")),
        "LEGACY",
    )?;
    sync.verify(&exe()?, None, Some(&script))?;
    Ok(state)
}
fn sync_task(list: &[Task], p: &Value) -> R<TaskState> {
    installed_tasks(list, p).map(|(sync, _)| sync)
}

fn installed_tasks(list: &[Task], p: &Value) -> R<(TaskState, Option<PathBuf>)> {
    let sync = find(list, SYNC);
    if !policy()?.try_exists().map_err(|_| "READ")? {
        check(sync.is_none(), "EXTRA_TASK")?;
        return Ok((TaskState::Missing, None));
    }
    if sync.is_none() && p["uninstalled"] == true {
        check(
            p["enabled"] == false && p["currentJob"].is_null(),
            "MISSING_TASK",
        )?;
        return Ok((TaskState::Missing, None));
    }
    if p["schemaVersion"] == 1 {
        // A Python policy has no runner binding without the sync task.
        return Ok((verify_sync(sync.ok_or("MISSING_TASK")?, None)?, None));
    }
    let bin = binding(p)?;
    let state = match sync {
        Some(task) => verify_sync(task, Some(&bin))?,
        None => TaskState::Missing,
    };
    Ok((state, Some(bin)))
}
fn verify_existing(list: &[Task], p: &Value, j: Option<&Job>) -> R<TaskState> {
    inventory_of(list, j)?;
    let (sync, bin) = installed_tasks(list, p)?;
    if let Some(j) = j {
        verify_job(list, p, j, bin.as_deref())?;
    }
    Ok(sync)
}
fn verify_job(list: &[Task], p: &Value, j: &Job, bin: Option<&Path>) -> R<()> {
    let task = find(list, &j.name).ok_or("MISSING_TASK")?;
    check(!task.running, "BUSY")?;
    if p["schemaVersion"] == 1 {
        for k in ["codexExe", "codexVersion", "codexSha256", "signerSubject"] {
            check(p["approvedCli"][k] == j.data["runtime"][k], "LEGACY")?
        }
        task.verify(
            &exe()?,
            Some((&j.path, j.t)),
            Some(text(p, "runtimeGuard")?),
        )?;
    } else {
        // Validate the previous runner's task before replacing it. From this
        // point on, registration and live dispatch require the new trigger.
        task.verify_installed(bin.ok_or("POLICY")?, (&j.path, j.t))?;
    }
    Ok(())
}
/// Whether the recorded error no longer applies once the account, CLI, clock and
/// tasks have been checked again. Setup repairs a missing folder, a missing
/// sync task or a verified disabled sync task. Other task errors stay.
fn resolved(blocked: &Value, sync: TaskState) -> bool {
    match blocked["code"].as_str() {
        Some("MISSING_TASK" | "NOT_INSTALLED") => sync == TaskState::Missing,
        Some("TASK_ACTION") => sync == TaskState::Disabled,
        Some(code) => crate::guard::transient_sync_error(code),
        None => blocked.is_null(),
    }
}
/// Accepts an installation that can be moved to this runner, together with its
/// reservation. The caller has verified the account, CLI and clock. Automatic
/// use stays on or off as it was.
fn admit(list: &[Task], p: &mut Value, job: Option<&Job>, in_time: bool) -> R<TaskState> {
    check_active(list, job)?;
    recover_removals(p, job, None)?;
    let (sync, bin) = installed_tasks(list, p)?;
    let clear = resolved(&p["blocked"], sync);
    if let Some(j) = job {
        // Without a working sync task nothing would ever retire this reservation,
        // so waiting does not help. A pause in the installed app does.
        let code = if sync == TaskState::Ready {
            "NOT_MIGRATABLE"
        } else {
            "PAUSE_FIRST"
        };
        check(
            in_time
                && j.pristine()
                && p["enabled"] == true
                && clear
                && !j
                    .path
                    .with_extension("json.cancel")
                    .try_exists()
                    .map_err(|_| "READ")?,
            code,
        )?;
        // Setup must never synthesize a lost reservation. Only an explicit
        // pause can establish absence and retire the pre-dispatch job.
        if sync == TaskState::Missing && find(list, &j.name).is_none() {
            return Err("PAUSE_FIRST");
        }
        verify_job(list, p, j, bin.as_deref())?;
    }
    if clear {
        p["blocked"] = Value::Null;
    }
    Ok(sync)
}
/// What the read-only account, CLI and clock checks found.
struct Found<'a> {
    pin: Value,
    account: String,
    time: &'static str,
    at: &'a dyn Fn() -> R<i64>,
}

fn migrate_job(data: &mut Value, p: &Value) {
    data["schemaVersion"] = json!(4);
    data["nativeSha256"] = p["nativeSha256"].clone();
    data["runtime"] = p["approvedCli"].clone();
}

fn verify_native_sync(list: &[Task], bin: &Path) -> R<()> {
    let sync = find(list, SYNC).ok_or("MISSING_TASK")?;
    check(!sync.running, "BUSY")?;
    sync.verify(bin, None, None)
}

/// Move the admitted installation to bin. Roll back a failed change only
/// while the live files and tasks still belong to this transaction.
fn switch(
    tasks: &impl Scheduler,
    list: &[Task],
    previous: Value,
    mut job: Option<Job>,
    bin: &Path,
    found: Found,
) -> R<()> {
    let sha = hash(bin)?;
    check(runtime(&sha)? == bin, "BINARY")?;
    // Every published migration marker must have its recovery copies, even
    // if the target disappears before the first task change.
    runner::preserve_previous(&previous, &sha)?;
    runner::preserve_current(&sha)?;
    let mut p = previous.clone();
    p["nativeSha256"] = json!(sha);
    p["schemaVersion"] = json!(2);
    p["approvedCli"] = found.pin;
    p["accountEmailSha256"] = json!(found.account);
    p["time"] = json!(found.time);
    p["uninstalled"] = json!(false);
    let snap = write_snapshot(list, job.as_ref(), Some((&previous, &p)))?;
    let legacy_job = previous["schemaVersion"] == 1 && job.is_some();
    let change = (|| {
        if let Some(ref mut j) = job {
            if legacy_job {
                // Only native sync honors migration.json on the next logon.
                // Verify the handover before exposing a mixed reservation.
                tasks.register(SYNC, &xml(bin, None)?)?;
                let live = checked_list(tasks, Some(j))?;
                verify_native_sync(&live, bin)?;
                verify_job(&live, &previous, j, None)?;
            }
            tasks.disable(&j.name)?;
            migrate_job(&mut j.data, &p);
            j.bind(&mut p);
            j.save()?;
            tasks.register(&j.name, &xml(bin, Some((&j.path, j.t)))?)?;
            find(&tasks.list()?, &j.name)
                .ok_or("MISSING_TASK")?
                .verify(bin, Some((&j.path, j.t)), None)?;
            check(available(j.t, (found.at)()?, now()), "MARGIN")?;
        }
        store(&mut p)?;
        if !legacy_job {
            tasks.register(SYNC, &xml(bin, None)?)?;
        }
        tasks.shortcut(bin, &shortcut()?)?;
        let stored = read(&policy()?)?;
        check(
            stored == p && binding(&stored)? == bin && shortcut()?.is_file(),
            "INSTALL",
        )?;
        let live = Job::from(&stored)?;
        let list = checked_list(tasks, job.as_ref())?;
        inventory_of(&list, live.as_ref())?;
        verify_native_sync(&list, bin)?;
        if let Some(j) = &job {
            check(live.is_some_and(|v| v.data == j.data) && j.armed(), "JOB")?;
            let task = find(&list, &j.name).ok_or("MISSING_TASK")?;
            check(!task.running, "BUSY")?;
            // Only pre-update validation accepts a beta.7 single start.
            task.verify(bin, Some((&j.path, j.t)), None)?;
        }
        finish()
    })();
    if let Err(code) = change {
        recovery::rollback(tasks, &snap)?;
        return Err(code);
    }
    Ok(())
}
pub fn check_install(apply: bool) -> R<Value> {
    install(apply, None)
}

/// Only apply the operation the user reviewed. A concurrent repair must not
/// turn a file-only restore into a migration, or the reverse.
pub fn apply_preview(runner_only: bool) -> R<Value> {
    install(true, Some(runner_only))
}

fn install(apply: bool, preview: Option<bool>) -> R<Value> {
    if apply {
        prepare()?
    }
    let _c = if apply {
        Some(lock(&state("controller.lock")?)?)
    } else {
        None
    };
    let _d = if apply {
        Some(lock(&state("dispatch.lock")?)?)
    } else {
        None
    };
    check(!marker()?.try_exists().map_err(|_| "READ")?, "MIGRATION")?;
    let mut p = previous()?;
    check(p["blocked"].get("nextCli").is_none(), "CLI_CHANGED")?;
    check(
        p["enabled"].is_boolean()
            && p["quarantine"].is_array()
            && p.get("currentJob").is_some()
            && !state("enrollment.json")?.try_exists().map_err(|_| "READ")?,
        "POLICY",
    )?;
    let job = Job::from(&p)?;
    let _m = if apply {
        job.as_ref()
            .map(|j| lock(&j.path.with_extension("json.lock")))
            .transpose()?
    } else {
        None
    };
    let _ui = if apply {
        Some(lock(&state("manager-ui.lock")?).map_err(|_| "CLOSE_UI")?)
    } else {
        None
    };
    let existing = policy()?.try_exists().map_err(|_| "READ")?;
    if existing && p["enabled"] == true {
        check(valid_hash(text(&p, "accountEmailSha256")?), "ACCOUNT")?;
    }
    let src = exe()?;
    let repair = if existing {
        Repair::check_source(&p, &src)?
    } else {
        None
    };
    // Both controller and dispatch locks are still held here when applying.
    check(
        preview.is_none_or(|expected| expected == repair.is_some()),
        "RESTORE_CHANGED",
    )?;
    if let Some(repair) = repair {
        // No account inspection, migration, or creation of a missing task folder.
        let (_, list) = setup_tasks(Tasks::open(false), job.as_ref())?;
        return repair.restore(&list, job.as_ref(), apply);
    }
    let (pin, account, rows, c) = inspect(&p)?;
    let waiting = barrier(&mut p, &rows, c.current()?)?;
    let mut result = json!({"ready":true,"time":c.state,"cli":pin["codexVersion"],"migration":existing,"schedule":job.as_ref().map(|j|&j.data["schedule"]),"repair":null});
    if !apply && !existing {
        return Ok(result);
    }
    // Leave a missing folder missing until the installation is admitted.
    let (tasks, list) = setup_tasks(Tasks::open(false), job.as_ref())?;
    let in_time = match &job {
        Some(j) => !waiting && available(j.t, c.current()?, now()),
        None => true,
    };
    let sync = admit(&list, &mut p, job.as_ref(), in_time)?;
    // A detached removal recovered by admit can also veto a live migration.
    if job.is_some() {
        check(!barrier(&mut p, &rows, c.current()?)?, "QUARANTINE")?;
    }
    if existing && p["uninstalled"] != true {
        result["repair"] = match sync {
            TaskState::Ready => Value::Null,
            TaskState::Disabled => json!("disabled"),
            TaskState::Missing => json!("missing"),
        };
    }
    if let Some(ref j) = job {
        check(
            earliest(&rows)?.is_some_and(|v| v.target == j.data["target"]),
            "TARGET",
        )?;
        for key in ["codexExe", "codexVersion", "codexSha256", "codexHome"] {
            check(pin[key] == j.data["runtime"][key], "CLI_CHANGED")?
        }
    }
    if !apply {
        return Ok(result);
    }
    let tasks = match tasks {
        Some(tasks) => tasks,
        None => {
            let created = Tasks::open(true)?;
            check(checked_list(&created, None)?.is_empty(), "EXTRA_TASK")?;
            created
        }
    };
    let bin = runner::install(&src, None)?;
    let found = Found {
        pin,
        account,
        time: c.state,
        at: &|| c.current(),
    };
    switch(&tasks, &list, p, job, &bin, found)?;
    Ok(result)
}
pub fn uninstall() -> R<()> {
    crate::controller::pause()?;
    let _c = lock(&state("controller.lock")?)?;
    let _d = lock(&state("dispatch.lock")?)?;
    let p = load()?;
    check(p["currentJob"].is_null(), "BUSY")?;
    // Opening may create the folder again if it was deleted with the task.
    remove(&Tasks::open(true)?, p)
}

fn confirm_removed(tasks: &impl Scheduler) -> R<()> {
    let remaining = checked_list(tasks, None)?;
    check(find(&remaining, SYNC).is_none(), "TASK")?;
    inventory_of(&remaining, None)
}

fn remove(tasks: &impl Scheduler, mut p: Value) -> R<()> {
    check(p["enabled"] == false && p["currentJob"].is_null(), "BUSY")?;
    let list = checked_list(tasks, None)?;
    let sync = verify_existing(&list, &p, None)?;
    let snap = backup(&list, None)?;
    let change = (|| {
        if sync != TaskState::Missing {
            tasks.delete(SYNC)?;
            // Keep the shortcut and paused settings until deletion is proven.
            confirm_removed(tasks)?;
        }
        let link = shortcut()?;
        if link.try_exists().map_err(|_| "SHORTCUT")? {
            fs::remove_file(link).map_err(|_| "SHORTCUT")?
        }
        p["uninstalled"] = json!(true);
        store(&mut p)?;
        confirm_removed(tasks)?;
        finish()
    })();
    if let Err(code) = change {
        recovery::rollback(tasks, &snap)?;
        return Err(code);
    }
    Ok(())
}

#[test]
#[ignore = "Windows smoke test creates and removes an isolated scheduler folder"]
fn scheduler_rollback() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
    prepare().unwrap();
    Tasks::isolated(|tasks| {
        let file = root().unwrap().join("manifests").join("test.json");
        let bin = exe().unwrap();
        let t = now() + 3600;
        let j = Job {
            path: file.clone(),
            name: "Consume-Test".into(),
            t,
            data: json!({"armed":false}),
        };
        let s = xml(&bin, None)
            .unwrap()
            .replace(&utc(now() + 180), &utc(now() + 3600));
        let a = xml(&bin, Some((&file, t))).unwrap();
        // This test executable runs no test cases without a matching test name.
        tasks.register(SYNC, &s).unwrap();
        tasks.register(&j.name, &a).unwrap();
        tasks.get(SYNC).unwrap().verify(&bin, None, None).unwrap();
        j.verify(tasks, &bin).unwrap();
        j.save().unwrap();
        save(&policy().unwrap(), &blank()).unwrap();
        tasks.shortcut(&bin, &shortcut().unwrap()).unwrap();
        let snap = backup(&tasks.list().unwrap(), Some(&j)).unwrap();
        tasks.disable(&j.name).unwrap();
        tasks.delete(SYNC).unwrap();
        save(&file, &Value::Null).unwrap();
        save(&policy().unwrap(), &Value::Null).unwrap();
        assert_eq!(load(), Err("MIGRATION"));
        restore_snapshot(tasks, &snap, None).unwrap();
        finish().unwrap();
        assert!(!marker().unwrap().exists());
        assert_eq!(read(&file).unwrap(), j.data);
        assert_eq!(read(&policy().unwrap()).unwrap()["enabled"], false);
        tasks.get(SYNC).unwrap().verify(&bin, None, None).unwrap();
        j.verify(tasks, &bin).unwrap();
    });
    TEST_ROOT.with_borrow_mut(|r| *r = None)
}
#[test]
fn byte_lock() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("dispatch.lock");
    let old = lock(&p).unwrap();
    assert_eq!(lock(&p).err(), Some("BUSY"));
    drop(old);
    assert!(lock(&p).is_ok());
}
