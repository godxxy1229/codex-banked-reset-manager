use crate::{
    common::*,
    controller::{barrier, inspect},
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
pub use recovery::{check_recovery, recover, recover_settings};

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
fn backup(tasks: &Tasks, j: Option<&Job>) -> R<Value> {
    let dir = root()?.join("backups").join(Uuid::new_v4().to_string());
    fs::create_dir_all(&dir).map_err(|_| "BACKUP")?;
    let mut data = json!({"format":2,"dir":dir,"tasks":[],"files":[]});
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
    let all = tasks.list()?;
    for name in names {
        let t = all.iter().find(|x| x.name == name);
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
fn restore(tasks: &Tasks, data: &Value) -> R<()> {
    restore_snapshot(tasks, data)?;
    finish()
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
fn restore_snapshot(tasks: &Tasks, data: &Value) -> R<()> {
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
    for e in data["tasks"].as_array().ok_or("BACKUP")? {
        let name = text(e, "name")?;
        check(name == SYNC || name.starts_with("Consume-"), "BACKUP")?;
        if let Some(xml) = e["xml"].as_str() {
            tasks.register(name, xml)?
        } else if tasks.list()?.iter().any(|x| x.name == name) {
            tasks.delete(name)?
        }
    }
    Ok(())
}
fn previous() -> R<Value> {
    if policy()?.exists() {
        read(&policy()?)
    } else {
        Ok(blank())
    }
}
fn verify_sync(p: &Value, sync: &Task) -> R<()> {
    check(!sync.running, "BUSY")?;
    if p["schemaVersion"] != 1 {
        return sync.verify(&binding(p)?, None, None);
    }
    let script = sync.script()?;
    check(
        Path::new(&script)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("codex_reset_manager-")),
        "LEGACY",
    )?;
    sync.verify(&exe()?, None, Some(&script))
}
fn verify_existing(tasks: &Tasks, p: &Value, j: Option<&Job>) -> R<()> {
    inventory(tasks, j)?;
    let sync = tasks.list()?.into_iter().find(|x| x.name == SYNC);
    if !policy()?.exists() {
        return check(sync.is_none(), "EXTRA_TASK");
    }
    if p["uninstalled"] == true && p["enabled"] == false && j.is_none() && sync.is_none() {
        return Ok(());
    }
    let sync = sync.ok_or("MISSING_TASK")?;
    verify_sync(p, &sync)?;
    let Some(j) = j else { return Ok(()) };
    if p["schemaVersion"] == 1 {
        for k in ["codexExe", "codexVersion", "codexSha256", "signerSubject"] {
            check(p["approvedCli"][k] == j.data["runtime"][k], "LEGACY")?
        }
        tasks.get(&j.name)?.verify(
            &exe()?,
            Some((&j.path, j.t)),
            Some(text(p, "runtimeGuard")?),
        )
    } else {
        // Validate the previous runner's task before replacing it. From this
        // point on, registration and live dispatch require the new trigger.
        tasks
            .get(&j.name)?
            .verify_installed(&binding(p)?, (&j.path, j.t))
    }
}
pub fn check_install(apply: bool) -> R<Value> {
    if apply {
        prepare()?
    }
    check(!marker()?.exists(), "MIGRATION")?;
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
    let mut p = previous()?;
    check(
        p["enabled"].is_boolean()
            && p["quarantine"].is_array()
            && p.get("currentJob").is_some()
            && !state("enrollment.json")?.exists(),
        "POLICY",
    )?;
    let mut job = Job::from(&p)?;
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
    if policy()?.exists() && p["enabled"] == true {
        check(valid_hash(text(&p, "accountEmailSha256")?), "ACCOUNT")?;
    }
    let (pin, account, rows, c) = inspect(&p)?;
    let waiting = barrier(&mut p, &rows, c.current()?)?;
    if let Some(ref j) = job {
        check(
            j.armed()
                && p["enabled"] == true
                && p["blocked"].is_null()
                && !waiting
                && available(j.t, c.current()?, now()),
            "NOT_MIGRATABLE",
        )?;
        check(
            earliest(&rows)?.is_some_and(|v| v.target == j.data["target"]),
            "TARGET",
        )?;
        for key in ["codexExe", "codexVersion", "codexSha256", "codexHome"] {
            check(pin[key] == j.data["runtime"][key], "CLI_CHANGED")?
        }
    }
    let result = json!({"ready":true,"time":c.state,"cli":pin["codexVersion"],"migration":policy()?.exists(),"schedule":job.as_ref().map(|j|&j.data["schedule"])});
    if !apply && !policy()?.exists() {
        return Ok(result);
    }
    let tasks = Tasks::open(apply)?;
    verify_existing(&tasks, &p, job.as_ref())?;
    if !apply {
        return Ok(result);
    }
    let src = exe()?;
    let sha = hash(&src)?;
    let bin = runtime(&sha)?;
    if !bin.exists() {
        copy(&src, &bin)?
    }
    check(hash(&bin)? == sha, "BINARY")?;
    let snap = backup(&tasks, job.as_ref())?;
    let change = (|| {
        p["nativeSha256"] = json!(sha);
        p["schemaVersion"] = json!(2);
        p["approvedCli"] = pin;
        p["accountEmailSha256"] = json!(account);
        p["time"] = json!(c.state);
        p["uninstalled"] = json!(false);
        if let Some(ref mut j) = job {
            tasks.disable(&j.name)?;
            j.data["schemaVersion"] = json!(4);
            j.data["nativeSha256"] = p["nativeSha256"].clone();
            j.data["runtime"] = p["approvedCli"].clone();
            j.bind(&mut p);
            j.save()?;
            tasks.register(&j.name, &xml(&bin, Some((&j.path, j.t)))?)?;
            j.verify(&tasks, &bin)?;
            check(available(j.t, c.current()?, now()), "MARGIN")?;
        }
        store(&mut p)?;
        tasks.register(SYNC, &xml(&bin, None)?)?;
        tasks.get(SYNC)?.verify(&bin, None, None)?;
        tasks.shortcut(&bin, &shortcut()?)?;
        let stored = read(&policy()?)?;
        check(
            stored == p && binding(&stored)? == bin && shortcut()?.is_file(),
            "INSTALL",
        )?;
        inventory(&tasks, Job::from(&stored)?.as_ref())?;
        finish()
    })();
    if let Err(code) = change {
        restore(&tasks, &snap)?;
        return Err(code);
    }
    Ok(result)
}
pub fn uninstall() -> R<()> {
    crate::controller::pause()?;
    let _c = lock(&state("controller.lock")?)?;
    let _d = lock(&state("dispatch.lock")?)?;
    let mut p = load()?;
    check(p["currentJob"].is_null(), "BUSY")?;
    let tasks = Tasks::open(false)?;
    verify_existing(&tasks, &p, None)?;
    let snap = backup(&tasks, None)?;
    let change = (|| {
        tasks.delete(SYNC)?;
        let link = shortcut()?;
        if link.exists() {
            fs::remove_file(link).map_err(|_| "SHORTCUT")?
        }
        p["uninstalled"] = json!(true);
        store(&mut p)?;
        finish()
    })();
    if let Err(code) = change {
        restore(&tasks, &snap)?;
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
        let snap = backup(tasks, Some(&j)).unwrap();
        tasks.disable(&j.name).unwrap();
        tasks.delete(SYNC).unwrap();
        save(&file, &Value::Null).unwrap();
        save(&policy().unwrap(), &Value::Null).unwrap();
        assert_eq!(load(), Err("MIGRATION"));
        restore(tasks, &snap).unwrap();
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
