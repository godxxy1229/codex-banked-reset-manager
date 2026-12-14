use crate::{
    clock::Clock,
    common::*,
    model::*,
    server::{self, Credit, earliest},
    tasks::{SYNC, Tasks, xml},
    trust,
};
use serde_json::{Value, json};

fn quarantine(p: &mut Value, target: &Value, reason: &str) -> R<()> {
    let q = p["quarantine"].as_array_mut().ok_or("POLICY")?;
    if !q
        .iter()
        .any(|e| e["creditIdSha256"] == target["creditIdSha256"])
    {
        let mut entry = target.clone();
        entry["reason"] = json!(reason);
        entry["firstSeenAtUtc"] = json!(utc(now()));
        entry["absentObservedAtUtc"] = Value::Null;
        q.push(entry);
    }
    Ok(())
}
pub fn barrier(p: &mut Value, rows: &[Credit], at: i64) -> R<bool> {
    let mut wait = false;
    for e in p["quarantine"].as_array_mut().ok_or("POLICY")? {
        check(valid_hash(text(e, "creditIdSha256")?), "QUARANTINE")?;
        let expiry = e["expiresAt"].as_i64().ok_or("QUARANTINE")?;
        if let Some(c) = rows
            .iter()
            .find(|c| c.target["creditIdSha256"] == e["creditIdSha256"])
        {
            check(
                e["absentObservedAtUtc"].is_null()
                    && ["expiresAt", "grantedAt", "resetType"]
                        .iter()
                        .all(|k| c.target[*k] == e[*k]),
                "QUARANTINE",
            )?;
            wait = true;
        } else {
            if e["absentObservedAtUtc"].is_null() {
                e["absentObservedAtUtc"] = json!(utc(now()))
            }
            if e["reason"] != "SUCCEEDED" && at < expiry {
                wait = true
            }
        }
    }
    Ok(wait)
}
pub enum Stage {
    Verifying,
    Registering,
    Confirming,
}
type Inspection = (Value, String, Vec<Credit>, Clock);
pub fn inspect(p: &Value) -> R<Inspection> {
    inspect_session(p).map(|(_, inspection)| inspection)
}
fn inspect_session(p: &Value) -> R<(server::Server, Inspection)> {
    let a = if p["accountEmailSha256"].is_null() {
        None
    } else {
        Some(text(p, "accountEmailSha256")?)
    };
    let ((session, account, rows), mut clock) = std::thread::scope(|scope| -> R<_> {
        let sample = scope.spawn(Clock::sample);
        let result = server::probe(a, p)?;
        Ok((result, sample.join().map_err(|_| "TIME")??))
    })?;
    let pin = session.checked_pin()?.clone();
    if let Some(home) = p["approvedCli"]["codexHome"].as_str() {
        check(pin["codexHome"] == home, "PLATFORM")?
    }
    if clock.current().is_err() {
        clock = Clock::sample()?
    }
    earliest(&rows)?;
    Ok((session, (pin, account, rows, clock)))
}
pub fn doctor() -> R<Value> {
    let mut p = load()?;
    let tasks = Tasks::open(false)?;
    let job = Job::from(&p)?;
    inventory(&tasks, job.as_ref())?;
    tasks.get(SYNC)?.verify(&exe()?, None, None)?;
    let (pin, _, rows, c) = inspect(&p)?;
    let waiting = barrier(&mut p, &rows, c.current()?)?;
    if let Some(j) = job {
        check(
            j.armed()
                && p["enabled"] == true
                && !waiting
                && (j.data["runtime"] == pin || trust::pinned(&j.data["runtime"]).is_ok())
                && earliest(&rows)?.is_some_and(|x| x.target == j.data["target"])
                && c.current()? < j.t - 15,
            "TARGET",
        )?;
        j.verify(&tasks, &exe()?)?
    } else if p["enabled"] == true && !waiting && earliest(&rows)?.is_some() {
        return Err("NOT_SCHEDULED");
    }
    check(p["blocked"].is_null(), "BLOCKED")?;
    Ok(json!({"status":"ok","time":c.state,"waiting":waiting,"cli":pin["codexVersion"]}))
}
pub fn status() -> R<Value> {
    let p = load()?;
    let j = Job::from(&p)?;
    let schedule = j
        .as_ref()
        .filter(|x| x.armed())
        .map(|x| &x.data["schedule"]);
    let result = j
        .as_ref()
        .filter(|x| !x.armed() && x.data["execution"]["result"].is_string())
        .map(|x| &x.data["execution"]["result"])
        .unwrap_or(&p["lastResult"]["state"]);
    Ok(
        json!({"version":env!("CARGO_PKG_VERSION"),"enabled":p["enabled"],"blocked":p["blocked"]["code"],"lastSync":p["lastSyncAtUtc"],"lastResult":result,"cli":p["approvedCli"]["codexVersion"],"time":p["time"],"schedule":schedule,"state":j.as_ref().map(|j|j.data["state"].clone())}),
    )
}
pub fn pause() -> R<()> {
    let _controller = lock(&state("controller.lock")?)?;
    let mut p = load()?;
    p["enabled"] = json!(false);
    store(&mut p)?;
    if let Some(j) = Job::from(&p)? {
        j.cancel()?;
        let tasks = Tasks::open(false)?;
        if tasks.get(&j.name)?.enabled {
            j.verify(&tasks, &exe()?)?;
            tasks.disable(&j.name)?;
        }
        if let Ok(_d) = lock(&state("dispatch.lock")?) {
            let _m = lock(&j.path.with_extension("json.lock"))?;
            if let Some(mut current) = Job::from(&p)? {
                if current.data["execution"]["phase"] == "preDispatch" {
                    current.finish("DISARMED", "PAUSED", false)?;
                } else {
                    let result = match current.data["state"].as_str() {
                        Some("SUCCEEDED") => "SUCCEEDED",
                        Some("NO_ACTION") => "NO_ACTION",
                        _ => "INDETERMINATE",
                    };
                    quarantine(&mut p, &current.data["target"], result)?;
                    p["lastResult"] = json!({"state":result,"atUtc":current.data["execution"]["terminalAt"],"expiresAtUtc":utc(current.t)});
                }
                clear(&mut p);
                store(&mut p)?
            }
        }
    }
    Ok(())
}
fn clear(p: &mut Value) {
    p["currentJob"] = Value::Null;
    p["jobBinding"] = Value::Null;
}
fn reconcile(
    p: &mut Value,
    tasks: &Tasks,
    j: &mut Job,
    rows: &[Credit],
    pin: &Value,
    clock: &Clock,
) -> R<bool> {
    let t = clock.current()?;
    let target = j.data["target"].clone();
    let task = tasks.list()?.into_iter().find(|x| x.name == j.name);
    if let Some(ref x) = task {
        check(!x.running, "BUSY")?;
        if x.enabled {
            x.verify(&exe()?, Some((&j.path, j.t)), None)?
        }
    }
    let state = text(&j.data, "state")?.to_owned();
    if j.data["execution"]["phase"] == "postDispatch"
        || matches!(state.as_str(), "NO_ACTION" | "SUCCEEDED" | "INDETERMINATE")
    {
        let result = if matches!(state.as_str(), "NO_ACTION" | "SUCCEEDED") {
            &state
        } else {
            "INDETERMINATE"
        };
        quarantine(p, &target, result)?;
        p["lastResult"] = json!({"state":result,"atUtc":j.data["execution"]["terminalAt"],"expiresAtUtc":utc(j.t),"failureCode":j.data["execution"]["failureCode"]});
    } else {
        check(j.data["execution"]["phase"] == "preDispatch", "JOB")?;
        let same = earliest(rows)?.is_some_and(|x| x.target == target);
        let present = rows
            .iter()
            .find(|x| x.target["creditIdSha256"] == target["creditIdSha256"]);
        check(present.is_none_or(|x| x.target == target), "TARGET")?;
        if j.armed()
            && same
            && t < j.t - 15
            && task.as_ref().is_some_and(|x| x.enabled)
            && (&j.data["runtime"] == pin || trust::pinned(&j.data["runtime"]).is_ok())
        {
            check(!barrier(p, rows, t)?, "QUARANTINE")?;
            return Ok(true);
        }
        if present.is_none() || t >= j.t - 15 {
            quarantine(p, &target, "MISSED")?
        }
        j.finish("DISARMED", "RECONCILED", false)?;
    }
    if task.is_some_and(|x| x.enabled) {
        tasks.disable(&j.name)?
    }
    clear(p);
    store(p)?;
    Ok(false)
}
fn enroll(
    p: &mut Value,
    tasks: &Tasks,
    c: &Clock,
    candidate: &Credit,
    session: &mut server::Server,
    notify: &dyn Fn(Stage),
) -> R<()> {
    let mut j = Job::new(p, &candidate.target)?;
    if !available(j.t, c.current()?, now()) {
        return quarantine(p, &candidate.target, "INSUFFICIENT_LEAD_TIME");
    }
    notify(Stage::Registering);
    let _m = lock(&j.path.with_extension("json.lock"))?;
    check(
        !j.path.exists() && !tasks.list()?.iter().any(|x| x.name == j.name),
        "COLLISION",
    )?;
    // Persist consent, pin and the prepared job BEFORE registering. A crash
    // leaves a non-executable PREPARED record that sync can safely reconcile.
    j.save()?;
    j.bind(p);
    store(p)?;
    let bin = exe()?;
    let result = (|| {
        tasks.register(&j.name, &xml(&bin, Some((&j.path, j.t)))?)?;
        j.verify(tasks, &bin)?;
        notify(Stage::Confirming);
        session.confirm(text(p, "accountEmailSha256")?, &candidate.target)?;
        check(session.checked_pin()? == &p["approvedCli"], "CLI_CHANGED")?;
        check(available(j.t, c.current()?, now()), "TARGET")?;
        check(
            load()? == *p && !j.cancelled() && read(&j.path)? == j.data,
            "POLICY",
        )?;
        j.data["state"] = json!("ARMED");
        j.data["armed"] = json!(true);
        j.save()
    })();
    if result.is_err() {
        let _ = tasks.disable(&j.name);
        j.finish("DISARMED", "ENROLLMENT", false)?;
        clear(p)
    }
    result
}
fn update(p: &mut Value, enable: bool, notify: &dyn Fn(Stage)) -> R<()> {
    let tasks = Tasks::open(false)?;
    tasks.get(SYNC)?.verify(&exe()?, None, None)?;
    let mut current = Job::from(p)?;
    inventory(&tasks, current.as_ref())?;
    let _m = current
        .as_ref()
        .map(|j| lock(&j.path.with_extension("json.lock")))
        .transpose()?;
    notify(Stage::Verifying);
    let (mut session, (pin, account, rows, c)) = inspect_session(p)?;
    if enable {
        p["enabled"] = json!(true)
    }
    p["accountEmailSha256"] = json!(account);
    p["time"] = json!(c.state);
    p["blocked"] = Value::Null;
    if let Some(ref mut j) = current
        && reconcile(p, &tasks, j, &rows, &pin, &c)?
    {
        return Ok(());
    }
    p["approvedCli"] = pin;
    if !barrier(p, &rows, c.current()?)?
        && let Some(next) = earliest(&rows)?
    {
        enroll(p, &tasks, &c, next, &mut session, notify)?
    }
    Ok(())
}
pub fn sync(enable: bool, notify: &dyn Fn(Stage)) -> R<()> {
    let _controller = lock(&state("controller.lock")?)?;
    let _dispatch = lock(&state("dispatch.lock")?)?;
    let mut p = load()?;
    if !enable && p["enabled"] == false {
        return Ok(());
    }
    let res = update(&mut p, enable, notify);
    if let Err(code) = res {
        if code == "BUSY" {
            return res;
        }
        p["blocked"] = json!({"code":code,"atUtc":utc(now())});
        if code == "TIME" {
            p["time"] = json!("unknown")
        }
    }
    if res.is_ok() {
        p["lastSyncAtUtc"] = json!(utc(now()));
    }
    store(&mut p)?;
    res
}
#[test]
fn later_jobs() {
    let list=server::parse(&json!({"availableCount":1,"credits":[{"id":"fake-id","expiresAt":2000,"grantedAt":1,"status":"available","resetType":"codexRateLimits"}]})).unwrap();
    for state in ["SUCCEEDED", "INDETERMINATE", "NO_ACTION", "MISSED"] {
        let mut p = json!({"quarantine":[]});
        quarantine(&mut p, &list[0].target, state).unwrap();
        assert!(!p.to_string().contains("fake-id"));
        assert!(barrier(&mut p, &list, 2010).unwrap());
        assert_eq!(barrier(&mut p, &[], 1999).unwrap(), state != "SUCCEEDED");
        assert!(!barrier(&mut p, &[], 2000).unwrap());
        assert!(barrier(&mut p, &list, 2010).is_err())
    }
}
