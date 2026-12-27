use crate::{
    clock::Clock,
    common::*,
    model::*,
    server::{self, Credit, earliest},
    tasks::{SYNC, Task, Tasks, xml},
    trust,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};

#[cfg(test)]
pub(crate) mod pause_tests;
#[cfg(test)]
mod reservation_tests;

mod repin;
#[cfg(test)]
pub(crate) use repin::commit as test_commit_cli;
pub(crate) use repin::refresh_live;

pub const REMOVED: &str = "REMOVED_BEFORE_DISPATCH";
pub const TOO_LATE: &str = "INSUFFICIENT_LEAD_TIME";
pub const WAITING_FOR_PREVIOUS: &str = "WAITING_FOR_PREVIOUS";
pub const CONSUME_MISSING: &str = "CONSUME_MISSING";
pub const CONSUME_DISABLED: &str = "CONSUME_DISABLED";
pub const EARLIER_TOO_LATE: &str = "EARLIER_TOO_LATE";
const NEVER_ENROLLED: &str = "SKIPPED_BEFORE_ENROLLMENT";
// Only local state transitions and writing a request need to exclude pause.
const PAUSE_WAIT: Duration = Duration::from_secs(10);
const PAUSE_POLL: Duration = Duration::from_millis(100);

fn quarantine(p: &mut Value, target: &Value, reason: &str) -> R<()> {
    let q = p["quarantine"].as_array_mut().ok_or("POLICY")?;
    if !q
        .iter()
        .any(|e| e["creditIdSha256"] == target["creditIdSha256"])
    {
        let mut entry = target.clone();
        entry["reason"] = json!(reason);
        entry["firstSeenAtUtc"] = json!(utc(now()));
        entry["absentObservedAtUtc"] = if reason == REMOVED {
            entry["firstSeenAtUtc"].clone()
        } else {
            Value::Null
        };
        q.push(entry);
    }
    Ok(())
}
fn valid_skipped_target(entry: &Value) -> bool {
    let date = |key: &str| entry[key].as_str().is_some_and(|s| epoch(s).is_ok());
    entry["resetType"] == "codexRateLimits"
        && entry["creditIdSha256"].as_str().is_some_and(valid_hash)
        && matches!((entry["grantedAt"].as_i64(), entry["expiresAt"].as_i64()),
            (Some(start), Some(end)) if 0 < start && start < end && end < 253402300800)
        && date("firstSeenAtUtc")
        && (entry.get("absentObservedAtUtc") == Some(&Value::Null) || date("absentObservedAtUtc"))
}
// Only a full sync with a freshly verified inventory can make this transition.
// Preserve the absent hash so that reappearing credits always stop a successor.
fn release_unenrolled(p: &mut Value, rows: &[Credit], at: i64) -> R<()> {
    if !p["currentJob"].is_null() {
        return Ok(());
    }
    release_skipped(p, rows, at, None)
}
fn release_skipped(p: &mut Value, rows: &[Credit], at: i64, current: Option<&Job>) -> R<()> {
    if unresolved_previous(p, &p["lastResult"], at) {
        return Ok(());
    }
    let pending = |e: &Value| {
        e["reason"] == TOO_LATE
            && valid_skipped_target(e)
            && e["expiresAt"].as_i64().is_some_and(|t| t > at)
            && !rows
                .iter()
                .any(|r| r.target["creditIdSha256"] == e["creditIdSha256"])
    };
    let entries = p["quarantine"].as_array_mut().ok_or("POLICY")?;
    if !entries.iter().any(pending) {
        return Ok(());
    }
    let mut candidates: std::collections::HashSet<_> = entries
        .iter()
        .filter(|e| pending(e))
        .filter_map(|e| e["creditIdSha256"].as_str().map(str::to_owned))
        .collect();
    inspect_other_jobs(current, |data| {
        let target = &data["target"];
        let Some(id) = target["creditIdSha256"].as_str().filter(|v| valid_hash(v)) else {
            candidates.clear();
            return;
        };
        candidates.remove(id);
        if !matches!(
            data["state"].as_str(),
            Some("DISARMED" | "FAILED" | "NO_ACTION" | "INDETERMINATE" | "SUCCEEDED")
        ) || (data["state"] != "SUCCEEDED"
            && (data["state"] == "INDETERMINATE" || data["execution"]["phase"] != "preDispatch")
            && target["expiresAt"].as_i64().is_none_or(|t| t > at))
        {
            candidates.clear();
        }
    })?;
    for entry in entries.iter_mut().filter(|e| pending(e)) {
        if candidates.contains(text(entry, "creditIdSha256")?) {
            entry["reason"] = json!(NEVER_ENROLLED);
            if entry["absentObservedAtUtc"].is_null() {
                entry["absentObservedAtUtc"] = json!(utc(at));
            }
        }
    }
    Ok(())
}
pub fn barrier(p: &mut Value, rows: &[Credit], at: i64) -> R<bool> {
    let mut wait = false;
    for e in p["quarantine"].as_array_mut().ok_or("POLICY")? {
        check(valid_hash(text(e, "creditIdSha256")?), "QUARANTINE")?;
        if e["reason"] == NEVER_ENROLLED {
            check(
                valid_skipped_target(e) && !e["absentObservedAtUtc"].is_null(),
                "QUARANTINE",
            )?;
        }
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
            if !matches!(
                e["reason"].as_str(),
                Some("SUCCEEDED" | REMOVED | NEVER_ENROLLED)
            ) && at < expiry
            {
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
// A paused status check can clear a failed first start after fresh validation.
// Neither the read-only doctor nor this path may opt the user in.
fn checked_pause(p: &Value, waiting: bool) -> R<bool> {
    if p["blocked"].is_null() {
        return Ok(false);
    }
    check(
        !waiting
            && p["enabled"] == false
            && p["currentJob"].is_null()
            && p["lastResult"]["state"] != "INDETERMINATE"
            && p["blocked"]["code"]
                .as_str()
                .is_some_and(crate::guard::transient_sync_error),
        "BLOCKED",
    )?;
    Ok(true)
}
pub fn diagnose(refresh_paused: bool) -> R<Value> {
    diagnose_with(refresh_paused, |_, _| "BLOCKED")
}

// A saved block and a live wait both return BLOCKED to the CLI. Let the
// manager distinguish them only after this same inspection has succeeded.
pub(crate) fn diagnose_with(
    refresh_paused: bool,
    blocked: impl FnOnce(&Value, bool) -> &'static str,
) -> R<Value> {
    let mut p = load()?;
    let job = Job::from(&p)?;
    check(p["enabled"] != false || job.is_none(), "PAUSE_PENDING")?;
    let tasks = Tasks::open(false)?;
    inventory(&tasks, job.as_ref())?;
    tasks.get(SYNC)?.verify(&exe()?, None, None)?;
    let (pin, _, rows, c) = inspect(&p)?;
    // Discovery of an absent credit here is not a sync.
    let waiting = barrier(&mut p.clone(), &rows, c.current()?)?;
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
    let can_clear = match checked_pause(&p, waiting) {
        Err("BLOCKED") => return Err(blocked(&p, waiting)),
        result => result?,
    };
    if can_clear && refresh_paused {
        let _controller = SyncLock::acquire(load)?;
        let _dispatch = lock(&state("dispatch.lock")?)?;
        check(load()? == p, "BUSY")?;
        p["blocked"] = Value::Null;
        p["time"] = json!(c.state);
        store(&mut p)?;
    }
    Ok(json!({"status":"ok","time":c.state,"waiting":waiting,"cli":pin["codexVersion"]}))
}
#[test]
fn paused_check_resolves_only_a_transient_first_start_failure() {
    let p = json!({"enabled":false,"currentJob":null,"blocked":{"code":"TIME"}});
    assert_eq!(checked_pause(&p, false), Ok(true));
    assert_eq!(checked_pause(&p, true), Err("BLOCKED"));
    for (key, value) in [
        ("enabled", json!(true)),
        ("currentJob", json!({"jobId":"pending"})),
        ("lastResult", json!({"state":"INDETERMINATE"})),
        ("blocked", json!({"code":"ACCOUNT"})),
        ("blocked", json!({"code":"CLI_CHANGED"})),
    ] {
        let mut changed = p.clone();
        changed[key] = value;
        assert_eq!(checked_pause(&changed, false), Err("BLOCKED"));
    }
}
pub fn status() -> R<Value> {
    let p = load()?;
    let j = Job::from(&p)?;
    Ok(crate::install::with_task_status(
        status_at(&p, j.as_ref(), now()),
        j.as_ref(),
    ))
}

fn outcome(j: &Job) -> Value {
    let exec = &j.data["execution"];
    let code = exec["failureCode"].as_str();
    let (result, code) = match (exec["result"].as_str(), code) {
        (Some("DISARMED"), Some("MISSED")) => ("MISSED", code),
        (Some("FAILED"), Some(REMOVED)) => ("DISARMED", code),
        // The guard stopped before sending because of a pause. Without the
        // cancel file the cause was something else, such as a migration.
        (Some("FAILED"), Some("CANCELLED"))
            if exec["phase"] == "preDispatch" && j.cancel_matches() =>
        {
            ("DISARMED", Some("PAUSED"))
        }
        (Some(state), _) => (state, code),
        _ => ("INDETERMINATE", code),
    };
    json!({"state": result, "jobId": j.data["jobId"], "atUtc": exec["terminalAt"],
        "expiresAtUtc": utc(j.t), "failureCode": code})
}

// Keep waiting for a previous reservation distinct from a manual-use hint.
fn lead_reason(p: &Value, at: i64) -> Option<(&'static str, i64)> {
    if p["enabled"] != true || !p["blocked"].is_null() {
        return None;
    }
    let mut expiry = None;
    let mut waiting = None;
    for item in p["quarantine"].as_array()? {
        let t = item["expiresAt"].as_i64()?;
        if t <= at {
            continue;
        }
        match item["reason"].as_str()? {
            TOO_LATE if item["absentObservedAtUtc"].is_null() => {
                if !valid_hash(item["creditIdSha256"].as_str()?) {
                    return None;
                }
                expiry = Some(expiry.map_or(t, |previous: i64| previous.min(t)));
            }
            TOO_LATE => {
                if !valid_hash(item["creditIdSha256"].as_str()?) {
                    return None;
                }
                waiting = Some(waiting.map_or(t, |previous: i64| previous.max(t)));
            }
            NEVER_ENROLLED | REMOVED | "SUCCEEDED" => {}
            _ => return None,
        }
    }
    waiting
        .map(|t| (WAITING_FOR_PREVIOUS, t))
        .or_else(|| expiry.map(|t| (TOO_LATE, t)))
}

// Local time is a display hint only. The guard and reconciliation use their
// own verified clocks. Do not turn an elapsed window into a claim of use.
fn status_at(p: &Value, j: Option<&Job>, at: i64) -> Value {
    let active = j.filter(|x| x.armed());
    let closed = active.is_some_and(|x| at >= x.t - 15);
    let current = j
        .filter(|x| x.data["execution"]["result"].is_string())
        .map(outcome);
    let result = current.as_ref().unwrap_or(&p["lastResult"]);
    let late = if j.is_none() {
        lead_reason(p, at).filter(|_| !unresolved_previous(p, result, at))
    } else {
        None
    };
    let mut status = json!({
        "version": env!("CARGO_PKG_VERSION"), "enabled": p["enabled"],
        "blocked": p["blocked"]["code"], "lastSync": p["lastSyncAtUtc"],
        "lastResult": result["state"], "lastResultExpiresAtUtc": result["expiresAtUtc"],
        "lastResultJobId": result["jobId"],
        "lastFailureCode": result["failureCode"], "cli": p["approvedCli"]["codexVersion"],
        "time": p["time"], "schedule": active.map(|x| &x.data["schedule"]),
        "windowClosed": closed, "state": j.map(|x| &x.data["state"]),
        "pausePending": p["enabled"] == false && j.is_some(),
        "reservationReason": late.map(|(reason, _)| reason),
        "reservationReasonExpiresAtUtc": late.map(|(_, t)| utc(t))
    });
    status["lastResultProvisional"] = json!(
        j.and_then(|x| x.data["execution"]["provisional"].as_bool())
            .unwrap_or_else(|| provisional(&status))
    );
    status["reservationStatus"] = json!(reservation_status(&status));
    status
}

// Never recommend manual use while a previous request may concern this
// credit. A retired job also has a quarantine record with its target hash.
fn unresolved_previous(p: &Value, result: &Value, at: i64) -> bool {
    if result["state"] != "INDETERMINATE" {
        return false;
    }
    let Some(end) = result["expiresAtUtc"].as_str().and_then(|s| epoch(s).ok()) else {
        return true;
    };
    if end > at {
        return true;
    }
    let Some(entries) = p["quarantine"].as_array() else {
        return true;
    };
    let late_ids: std::collections::HashSet<_> = entries
        .iter()
        .filter(|e| e["reason"] == TOO_LATE)
        .filter_map(|e| e["creditIdSha256"].as_str())
        .collect();
    let mut identified = false;
    for prior in entries.iter().filter(|v| v["reason"] == "INDETERMINATE") {
        let Some(hash) = prior["creditIdSha256"].as_str().filter(|h| valid_hash(h)) else {
            return true;
        };
        if prior["expiresAt"].as_i64().is_none_or(|t| t > at)
            || !prior["absentObservedAtUtc"]
                .as_str()
                .is_some_and(|s| epoch(s).is_ok_and(|v| v <= at))
            || late_ids.contains(hash)
        {
            return true;
        }
        identified |= prior["expiresAt"] == end;
    }
    !identified
}

// Older jobs had no flag. Only UNCONFIRMED could be written before dispatch.
// After reconciliation the result belongs to history, even after a crash.
pub(crate) fn provisional(s: &Value) -> bool {
    s["state"] == "INDETERMINATE"
        && s["lastResult"] == "INDETERMINATE"
        && s["lastResultProvisional"]
            .as_bool()
            .unwrap_or_else(|| matches!(s["lastFailureCode"].as_str(), None | Some("UNCONFIRMED")))
}

// The previous outcome may belong to another credit. Never infer the current
// reservation from that outcome or promise execution before the live checks.
pub(crate) fn reservation_status(s: &Value) -> &'static str {
    if s["pausePending"] == true {
        "PAUSE_PENDING"
    } else if s["enabled"] == false {
        "PAUSED"
    } else if s["enabled"] != true {
        "UNKNOWN"
    } else if s["windowClosed"] == true {
        "WINDOW_CLOSED"
    } else if provisional(s) {
        "PENDING"
    } else if !s["schedule"].is_object() {
        "NONE"
    } else if s["blocked"]
        .as_str()
        .is_some_and(|code| !crate::guard::transient_sync_error(code))
    {
        "BLOCKED"
    } else {
        "SCHEDULED"
    }
}

// Only accept a complete pre-dispatch record written by Job::finish.
fn unsent_terminal(j: &Job, state: &str, code: &str) -> bool {
    unsent_record(&j.data, state, code)
}

fn unsent_record(data: &Value, state: &str, code: &str) -> bool {
    let exec = &data["execution"];
    data["armed"] == false
        && data["state"] == state
        && exec.as_object().is_some_and(|fields| fields.len() == 4)
        && exec["phase"] == "preDispatch"
        && exec["result"] == state
        && exec["failureCode"] == code
        && exec["terminalAt"]
            .as_str()
            .is_some_and(|s| epoch(s).is_ok())
}

fn recorded_removal(j: &Job) -> bool {
    removal_record(&j.data)
}

fn removal_record(data: &Value) -> bool {
    unsent_record(data, "FAILED", REMOVED) || unsent_record(data, "DISARMED", REMOVED)
}

// Earlier versions could detach a failed pre-dispatch removal during pause
// before sync saved its hash. Recover it as part of the normal inventory pass.
// Do not reinterpret another account, the current job or a stronger barrier.
pub(crate) fn recover_removals(
    p: &mut Value,
    current: Option<&Job>,
    tasks: Option<&Tasks>,
) -> R<()> {
    let dir = root()?.join("manifests");
    let scan = || {
        let known: std::collections::HashSet<_> = p["quarantine"]
            .as_array()
            .ok_or("POLICY")?
            .iter()
            .filter_map(|item| item["creditIdSha256"].as_str())
            .collect();
        let mut missing = std::collections::BTreeMap::new();
        inspect_history(&dir, current, |path, data| {
            if data["execution"]["failureCode"] != REMOVED
                || !p["accountEmailSha256"].is_string()
                || data["account"]["emailSha256"] != p["accountEmailSha256"]
            {
                return Ok(());
            }
            check(removal_record(data), "JOB")?;
            Job::check_archived(p, path, data)?;
            let target = &data["target"];
            let id = text(target, "creditIdSha256")?;
            if !known.contains(id) {
                let mut entry = target.clone();
                entry["reason"] = json!(REMOVED);
                for key in ["firstSeenAtUtc", "absentObservedAtUtc"] {
                    entry[key] = data["execution"]["terminalAt"].clone();
                }
                missing.insert(id.to_owned(), entry);
            }
            Ok(())
        })?;
        Ok(missing)
    };
    let missing = match tasks {
        Some(tasks) => tasks.check_inventory(current.map(|j| j.name.as_str()), scan)?,
        None => scan()?,
    };
    if !missing.is_empty() {
        p["quarantine"]
            .as_array_mut()
            .ok_or("POLICY")?
            .extend(missing.into_values());
    }
    Ok(())
}

// Leave the original terminal evidence intact, including a guard failure
// observed before a pause or a second cleanup after an interrupted sync.
fn retire_unsent(p: &mut Value, j: &mut Job, reason: &str) -> R<()> {
    if j.data["execution"]["result"].is_null() {
        j.finish("DISARMED", reason, false)?;
    }
    p["lastResult"] = outcome(j);
    Ok(())
}
fn possibly_sent(j: &Job) -> bool {
    j.data["execution"]["phase"] == "postDispatch"
        || matches!(
            j.data["state"].as_str(),
            Some("NO_ACTION" | "SUCCEEDED" | "INDETERMINATE")
        )
}
fn retire_sent(p: &mut Value, j: &Job) -> R<()> {
    let result = match j.data["state"].as_str() {
        Some("SUCCEEDED") => "SUCCEEDED",
        Some("NO_ACTION") => "NO_ACTION",
        _ => "INDETERMINATE",
    };
    quarantine(p, &j.data["target"], result)?;
    p["lastResult"] = outcome(j);
    p["lastResult"]["state"] = json!(result);
    Ok(())
}
/// The scheduler operations needed to retire a reservation.
trait JobTasks {
    fn list_for(&self, current: &str) -> R<Vec<Task>>;
    fn get(&self, name: &str) -> R<Task>;
    fn disable_checked(&self, name: &str, verify: impl FnOnce(&Task) -> R<()>) -> R<()>;
}
impl JobTasks for Tasks {
    fn list_for(&self, current: &str) -> R<Vec<Task>> {
        self.inventory_list(Some(current))
    }
    fn get(&self, name: &str) -> R<Task> {
        Tasks::get(self, name)
    }
    fn disable_checked(&self, name: &str, verify: impl FnOnce(&Task) -> R<()>) -> R<()> {
        Tasks::disable_checked(self, name, verify)
    }
}
/// Task::verify rejects every disabled task. Drop only the switch that
/// disabling adds to the settings, so any other change is still rejected.
fn verify_job_task(task: &Task, j: &Job) -> R<()> {
    check(task.name == j.name, "TASK_ACTION")?;
    let on;
    let definition = if task.enabled {
        task
    } else {
        on = task.switched_on()?;
        &on
    };
    definition.verify(&exe()?, Some((&j.path, j.t)), None)
}
/// Disables the verified task. A missing or altered task is left alone.
/// Returns whether an instance is still running.
fn disable_job_task(tasks: &impl JobTasks, j: &Job) -> R<bool> {
    let mut task = tasks.get(&j.name)?;
    verify_job_task(&task, j)?;
    if task.enabled {
        tasks.disable_checked(&j.name, |live| {
            verify_job_task(live, j)?;
            check(!live.enabled || live.xml == task.xml, "TASK_ACTION")
        })?;
        task = tasks.get(&j.name)?;
        check(!task.enabled, "TASK")?;
        verify_job_task(&task, j)?;
    }
    Ok(task.running)
}
fn confirm_absence(list: &[Task], j: &Job) -> R<()> {
    check(
        !list.iter().any(|t| t.name.eq_ignore_ascii_case(&j.name)),
        "TASK",
    )?;
    inventory_of(list, Some(j))
}
fn request_cancel(j: &Job) -> R<()> {
    if j.cancelled() { Ok(()) } else { j.cancel() }
}
/// Local cleanup of a paused job. It uses no network and never enrolls.
/// The caller holds controller.lock and dispatch.lock. Returns false while the
/// job is still in use, which leaves it bound for a later attempt.
fn finish_pause(p: &mut Value, tasks: R<&impl JobTasks>, explicit: bool) -> R<bool> {
    check(p["enabled"] == false, "POLICY")?;
    let Some(bound) = Job::from(p)? else {
        return Ok(true);
    };
    let _manifest = match lock(&bound.path.with_extension("json.lock")) {
        Err("BUSY") => return Ok(false),
        result => result?,
    };
    // The guard may have written its result before releasing the lock.
    let mut j = Job::from(p)?.ok_or("JOB")?;
    request_cancel(&j)?;
    let missing = match tasks {
        Ok(tasks) => match disable_job_task(tasks, &j) {
            Ok(true) => return Ok(false),
            Ok(false) => None,
            Err("MISSING_TASK") if explicit => Some(tasks.list_for(&j.name)?),
            Err(code) => return Err(code),
        },
        Err("NOT_INSTALLED") if explicit => Some(Vec::new()),
        Err(code) => return Err(code),
    };
    if let Some(list) = missing {
        // Only a direct pause may resolve a missing task. A lookup failure
        // alone is not proof of absence. Never discard an uncertain result.
        confirm_absence(&list, &j)?;
        let execution = &j.data["execution"];
        // Enrollment binds PREPARED before registering a task. A power loss
        // in between cannot have sent anything. Reject partially changed records.
        let prepared = j.data["armed"] == false
            && j.data["state"] == "PREPARED"
            && execution
                == &json!({"phase":"preDispatch","result":null,"terminalAt":null,"failureCode":null});
        let interrupted = unsent_terminal(&j, "DISARMED", "PAUSED")
            || unsent_terminal(&j, "DISARMED", "ENROLLMENT");
        check(
            j.cancel_matches()
                && execution["phase"] == "preDispatch"
                && (j.pristine() || prepared || interrupted),
            "MISSING_TASK",
        )?;
    }
    // An unknown phase cannot prove that nothing was sent.
    if possibly_sent(&j) || j.data["execution"]["phase"] != "preDispatch" {
        retire_sent(p, &j)?;
    } else {
        // A pause creates a cancel marker. It cannot undo an absence already
        // confirmed by the guard. Persist it atomically with the unbinding.
        if j.data["execution"]["failureCode"] == REMOVED {
            check(recorded_removal(&j), "JOB")?;
            quarantine(p, &j.data["target"], REMOVED)?;
        }
        retire_unsent(p, &mut j, "PAUSED")?;
    }
    clear(p);
    store(p)?;
    Ok(true)
}
/// A scheduled sync completes a pause that was interrupted or that found the
/// guard at work. A clean paused policy needs no scheduler access.
fn resume_pause<T: JobTasks>(p: &mut Value, open: impl FnOnce() -> R<T>) -> R<()> {
    if Job::from(p)?.is_none() {
        return Ok(());
    }
    check(finish_pause(p, Ok(&open()?), false)?, "BUSY")
}
fn lock_within(path: &Path, limit: Duration) -> R<File> {
    let start = Instant::now();
    loop {
        match lock(path) {
            Err("BUSY") if start.elapsed() < limit => {
                std::thread::sleep(PAUSE_POLL.min(limit.saturating_sub(start.elapsed())))
            }
            result => return result,
        }
    }
}
/// A guard owns dispatch.lock, but pause can still revoke its consent.
pub(crate) fn begin_send(j: &Job, expected: &Value) -> R<File> {
    // No controller waits for dispatch.lock. Only hold the controller until
    // the request has been written, never while waiting for the reply.
    let controller = lock_within(&state("controller.lock")?, PAUSE_WAIT)?;
    check(!j.cancelled(), "CANCELLED")?;
    let disk = read(&policy()?)?;
    check(disk["enabled"] == true, "CANCELLED")?;
    check(disk == *expected && read(&j.path)? == j.data, "JOB")?;
    check(
        disk["blocked"].is_null()
            || disk["blocked"]["code"]
                .as_str()
                .is_some_and(crate::guard::transient_sync_error),
        "BLOCKED",
    )?;
    Ok(controller)
}

/// Success means that automatic use is off. When the guard is still at work,
/// status reports pausePending until a later pause or scheduled sync cleans up.
pub fn pause() -> R<()> {
    pause_with(PAUSE_WAIT, load, || Tasks::open(false))
}
// A stale menu or keyboard action must never pause an already resumed policy.
pub fn finish_pending() -> R<()> {
    finish_pending_with(load, || Tasks::open(false))
}
fn finish_pending_with<T: JobTasks>(
    load_policy: impl FnOnce() -> R<Value>,
    open: impl FnOnce() -> R<T>,
) -> R<()> {
    let _controller = lock(&state("controller.lock")?)?;
    let _dispatch = lock(&state("dispatch.lock")?)?;
    let mut p = load_policy()?;
    check(p["enabled"] == false, "BUSY")?;
    check(
        finish_pause(&mut p, open().as_ref().map_err(|&e| e), true)?,
        "BUSY",
    )
}
fn pause_with<T: JobTasks>(
    limit: Duration,
    load: impl FnOnce() -> R<Value>,
    open: impl FnOnce() -> R<T>,
) -> R<()> {
    // Nothing else is held during this wait.
    let _controller = lock_within(&state("controller.lock")?, limit)?;
    let mut p = load()?;
    // Never wait for a guard or an in-flight sync. An explicit pause while
    // enable is verifying a still-paused policy must invalidate its snapshot.
    let dispatch = lock(&state("dispatch.lock")?);
    if p["enabled"] == false && matches!(dispatch, Err("BUSY")) {
        p["pauseRevision"] = json!(uuid::Uuid::new_v4().to_string());
        store(&mut p)?;
    } else if p["enabled"] != false {
        p["enabled"] = json!(false);
        store(&mut p)?;
    }
    let Some(j) = Job::from(&p)? else {
        return Ok(());
    };
    // Cancel first, so a guard at work stops even if the scheduler fails.
    request_cancel(&j)?;
    // One attempt only. The guard can own this lock for several minutes.
    match dispatch {
        Ok(_dispatch) => finish_pause(&mut p, open().as_ref().map_err(|&e| e), true).map(|_| ()),
        Err("BUSY") => disable_job_task(&open()?, &j).map(|_| ()),
        Err(code) => Err(code),
    }
}
fn clear(p: &mut Value) {
    if reservation_hold(p).is_some() || p["blocked"]["code"] == EARLIER_TOO_LATE {
        p["blocked"] = Value::Null;
    }
    p["currentJob"] = Value::Null;
    p["jobBinding"] = Value::Null;
}
fn removed_before_dispatch(j: &Job, present: bool, enabled: bool, at: i64) -> bool {
    recorded_removal(j) || (!present && j.armed() && enabled && at < j.t - 15)
}
// A missing or disabled reservation needs an explicit pause and cleanup.
// Merely enabling the task in the scheduler cannot restore consent.
fn reservation_hold(p: &Value) -> Option<&'static str> {
    match p["blocked"]["code"].as_str() {
        Some(CONSUME_MISSING) => Some(CONSUME_MISSING),
        Some(CONSUME_DISABLED) => Some(CONSUME_DISABLED),
        _ => None,
    }
}
fn check_reservation(tasks: &impl JobTasks, j: &Job) -> R<()> {
    match tasks.get(&j.name) {
        Err("MISSING_TASK") => {
            confirm_absence(&tasks.list_for(&j.name)?, j)?;
            Err(CONSUME_MISSING)
        }
        Ok(task) => {
            verify_job_task(&task, j)?;
            check(task.enabled, CONSUME_DISABLED)
        }
        Err(code) => Err(code),
    }
}
fn reconcile(
    p: &mut Value,
    tasks: &impl JobTasks,
    j: &mut Job,
    rows: &[Credit],
    t: i64,
) -> R<bool> {
    let target = j.data["target"].clone();
    let list = tasks.list_for(&j.name)?;
    check_active(&list, Some(j))?;
    let mut matching = list.iter().filter(|x| x.name.eq_ignore_ascii_case(&j.name));
    let task = matching.next();
    check(matching.next().is_none(), "TASK")?;
    if let Some(x) = task {
        verify_job_task(x, j)?;
        check(x.enabled || !j.pristine(), CONSUME_DISABLED)?;
    } else {
        match tasks.get(&j.name) {
            Err("MISSING_TASK") => (),
            Ok(_) => return Err("TASK"),
            Err(code) => return Err(code),
        }
        check(!j.pristine(), CONSUME_MISSING)?;
        check(
            j.data["state"] != "PREPARED" && j.data["execution"]["failureCode"] != "ENROLLMENT",
            "MISSING_TASK",
        )?;
    }
    let running = task.is_some_and(|x| x.running);
    text(&j.data, "state")?;
    if possibly_sent(j) {
        check(!running, "BUSY")?;
        retire_sent(p, j)?;
    } else {
        check(j.data["execution"]["phase"] == "preDispatch", "JOB")?;
        check(
            j.data["execution"]["failureCode"] != REMOVED || recorded_removal(j),
            "JOB",
        )?;
        check(!j.cancelled(), "CANCELLED")?;
        let first = earliest(rows)?;
        let present = rows
            .iter()
            .find(|x| x.target["creditIdSha256"] == target["creditIdSha256"]);
        check(present.is_none_or(|x| x.target == target), "TARGET")?;
        if j.armed() && present.is_some() && t < j.t - 15 {
            let first = first.ok_or("TARGET")?;
            if first.target == target {
                check(!running, "BUSY")?;
                // Exclude only the verified successor from the history scan.
                release_skipped(p, rows, t, Some(j))?;
                check(!barrier(p, rows, t)?, "QUARANTINE")?;
                return Ok(true);
            }
            // Keep the original trigger only if neither credit can be scheduled
            // afresh. Publish the hold even if the guard has just started
            // and is waiting for our dispatch lock.
            let local = now();
            let late =
                !available(j.t, t, local) && !available(first.expiry().ok_or("TARGET")?, t, local);
            let waiting = barrier(p, rows, t)?;
            if late && (!waiting || p["blocked"]["code"] == EARLIER_TOO_LATE) {
                quarantine(p, &first.target, TOO_LATE)?;
                return Err(EARLIER_TOO_LATE);
            }
            check(!waiting, "QUARANTINE")?;
        }
        check(!running, "BUSY")?;
        // An absence is not a redemption. Persist the observation before
        // retiring A, so a restart cannot silently re-arm it.
        let removed =
            removed_before_dispatch(j, present.is_some(), task.is_some_and(|x| x.enabled), t);
        let reason = if removed {
            quarantine(p, &target, REMOVED)?;
            p["lastResult"] = json!({"state":"DISARMED","failureCode":REMOVED,"atUtc":utc(now()),"expiresAtUtc":utc(j.t)});
            store(p)?;
            REMOVED
        } else if present.is_none() || t >= j.t - 15 {
            quarantine(p, &target, "MISSED")?;
            "MISSED"
        } else {
            "RECONCILED"
        };
        retire_unsent(p, j, reason)?;
    }
    if task.is_some() {
        check(!disable_job_task(tasks, j)?, "TASK")?;
    }
    clear(p);
    store(p)?;
    Ok(false)
}
// dispatch.lock still excludes other syncs, installations and guards while
// external reads are in progress. Pause only needs controller.lock to revoke
// consent. Never publish even an error from a stale inspection after a pause.
struct SyncLock {
    controller: Option<File>,
    load: fn() -> R<Value>,
}

impl SyncLock {
    fn acquire(load: fn() -> R<Value>) -> R<Self> {
        Ok(Self {
            controller: Some(lock(&state("controller.lock")?)?),
            load,
        })
    }
    fn query<T>(&mut self, job: Option<&Job>, read_remote: impl FnOnce() -> R<T>) -> R<T> {
        let before = (self.load)()?;
        let cancelled = job.map(Job::cancelled);
        drop(self.controller.take().ok_or("BUSY")?);
        let result = read_remote();
        let controller = lock_within(&state("controller.lock")?, PAUSE_WAIT)?;
        check((self.load)()? == before, "BUSY")?;
        if let Some(j) = job {
            check(
                Some(j.cancelled()) == cancelled && read(&j.path)? == j.data,
                "BUSY",
            )?;
        }
        self.controller = Some(controller);
        result
    }
}

// Keep scheduling, policy writes and lock ordering in the controller. Only
// the scheduler, verified clock and CLI transport vary in offline tests.
type Verified<S> = (Value, String, Vec<Credit>, &'static str, S);
trait SyncBackend: JobTasks {
    type Session;
    fn recover(&self, p: &mut Value, current: Option<&Job>) -> R<()>;
    fn create(&self, name: &str, xml: &str) -> R<()>;
    fn inspect(&self, p: &Value) -> R<Verified<Self::Session>>;
    fn current(session: &Self::Session) -> R<i64>;
    fn confirm(session: &mut Self::Session, p: &Value, target: &Value) -> R<Vec<Credit>>;
    fn check_pin(session: &Self::Session, pin: &Value) -> R<()>;
    fn repin(
        &self,
        sync: &mut SyncLock,
        session: &mut Self::Session,
        p: &mut Value,
        j: &mut Job,
        pin: &Value,
    ) -> R<()>;
}
impl SyncBackend for Tasks {
    type Session = (server::Server, Clock);
    fn recover(&self, p: &mut Value, current: Option<&Job>) -> R<()> {
        recover_removals(p, current, Some(self))
    }
    fn create(&self, name: &str, xml: &str) -> R<()> {
        Tasks::create(self, name, xml)
    }
    fn inspect(&self, p: &Value) -> R<Verified<Self::Session>> {
        let (client, (pin, account, rows, clock)) = inspect_session(p)?;
        Ok((pin, account, rows, clock.state, (client, clock)))
    }
    fn current((_, clock): &Self::Session) -> R<i64> {
        clock.current()
    }
    fn confirm((client, _): &mut Self::Session, p: &Value, target: &Value) -> R<Vec<Credit>> {
        client.confirm(text(p, "accountEmailSha256")?, target)
    }
    fn check_pin((client, _): &Self::Session, pin: &Value) -> R<()> {
        check(client.checked_pin()? == pin, "CLI_CHANGED")
    }
    fn repin(
        &self,
        sync: &mut SyncLock,
        (client, clock): &mut Self::Session,
        p: &mut Value,
        j: &mut Job,
        pin: &Value,
    ) -> R<()> {
        repin::confirm(p, j, self, client, clock, pin, sync)
    }
}

fn enroll<T: SyncBackend>(
    sync: &mut SyncLock,
    p: &mut Value,
    tasks: &T,
    candidate: &Credit,
    session: &mut T::Session,
    notify: &dyn Fn(Stage),
) -> R<()> {
    let mut j = Job::new(p, &candidate.target)?;
    if !available(j.t, T::current(session)?, now()) {
        return quarantine(p, &candidate.target, TOO_LATE);
    }
    notify(Stage::Registering);
    let _m = lock(&j.path.with_extension("json.lock"))?;
    check(
        !j.path.exists()
            && !tasks
                .list_for(&j.name)?
                .iter()
                .any(|x| x.name.eq_ignore_ascii_case(&j.name)),
        "COLLISION",
    )?;
    // Persist consent, pin and the prepared job BEFORE registering. A crash
    // leaves a non-executable PREPARED record that sync can safely reconcile.
    j.save()?;
    j.bind(p);
    store(p)?;
    let bin = exe()?;
    let result = (|| {
        tasks.create(&j.name, &xml(&bin, Some((&j.path, j.t)))?)?;
        tasks
            .get(&j.name)?
            .verify(&bin, Some((&j.path, j.t)), None)?;
        notify(Stage::Confirming);
        let confirmed = sync.query(Some(&j), || T::confirm(session, p, &candidate.target))?;
        check(
            !barrier(&mut p.clone(), &confirmed, T::current(session)?)?,
            "QUARANTINE",
        )?;
        T::check_pin(session, &p["approvedCli"])?;
        check(available(j.t, T::current(session)?, now()), "TARGET")?;
        check(
            (sync.load)()? == *p && !j.cancelled() && read(&j.path)? == j.data,
            "POLICY",
        )?;
        j.data["state"] = json!("ARMED");
        j.data["armed"] = json!(true);
        j.save()
    })();
    if result.is_err() && sync.controller.is_some() {
        j.finish("DISARMED", "ENROLLMENT", false)?;
        // A terminal record denies execution. Keep its binding for cleanup
        // unless this attempt proved the task inactive or never registered.
        let inactive = match disable_job_task(tasks, &j) {
            Ok(running) => !running,
            Err("MISSING_TASK") => tasks
                .list_for(&j.name)
                .and_then(|list| confirm_absence(&list, &j))
                .is_ok(),
            Err(_) => false,
        };
        if inactive {
            clear(p)
        }
    }
    result
}
fn update<T: SyncBackend>(
    sync: &mut SyncLock,
    p: &mut Value,
    enable: bool,
    notify: &dyn Fn(Stage),
    tasks: T,
) -> R<()> {
    let mut current = Job::from(p)?;
    if let Some(j) = current.as_ref().filter(|j| j.pristine()) {
        check_reservation(&tasks, j)?;
    }
    tasks.get(SYNC)?.verify(&exe()?, None, None)?;
    tasks.recover(p, current.as_ref())?;
    let _m = current
        .as_ref()
        .map(|j| lock(&j.path.with_extension("json.lock")))
        .transpose()?;
    notify(Stage::Verifying);
    let (pin, account, rows, time, mut session) =
        sync.query(current.as_ref(), || tasks.inspect(p))?;
    check(
        p["accountEmailSha256"].is_null() || p["accountEmailSha256"] == account,
        "ACCOUNT",
    )?;
    tasks.get(SYNC)?.verify(&exe()?, None, None)?;
    if enable {
        p["enabled"] = json!(true)
    }
    p["accountEmailSha256"] = json!(account);
    p["time"] = json!(time);
    if let Some(ref mut j) = current
        && reconcile(p, &tasks, j, &rows, T::current(&session)?)?
    {
        p["blocked"] = Value::Null;
        // A valid task can keep its original trigger, even inside the
        // minimum lead time for creating a brand new reservation.
        if j.data["runtime"] != pin
            && sync.query(Some(j), || Ok(trust::pinned(&j.data["runtime"]).is_err()))?
        {
            notify(Stage::Confirming);
            tasks.repin(sync, &mut session, p, j, &pin)?;
        }
        return Ok(());
    }
    p["blocked"] = Value::Null;
    p["approvedCli"] = pin;
    release_unenrolled(p, &rows, T::current(&session)?)?;
    if !barrier(p, &rows, T::current(&session)?)?
        && let Some(next) = earliest(&rows)?
    {
        enroll(sync, p, &tasks, next, &mut session, notify)?
    }
    Ok(())
}
// A failed read cannot clear a prior hard stop, particularly after
// recovering an interrupted change of CLI. A full sync can clear it.
fn next_block(previous: Value, code: &str) -> Value {
    // Keep the hold through a failed refresh. Loss of the task, ownership
    // or target needs its own diagnosis, even while the credit is held.
    let held = previous["code"] == EARLIER_TOO_LATE
        && !matches!(
            code,
            CONSUME_MISSING | CONSUME_DISABLED | REMOVED | "EXTRA_TASK"
        )
        && !code.starts_with("TASK_");
    let transient = crate::guard::transient_sync_error(code)
        && !previous.is_null()
        && !previous["code"]
            .as_str()
            .is_some_and(crate::guard::transient_sync_error);
    if held || transient {
        previous
    } else {
        json!({"code":code,"atUtc":utc(now())})
    }
}

#[test]
fn transient_read_cannot_downgrade_a_hard_stop() {
    for code in ["TIME", "LOST", "RPC", "COMMAND"] {
        for prior in ["CLI_CHANGED", "ACCOUNT", REMOVED] {
            let block = json!({"code":prior,"atUtc":"original"});
            assert_eq!(next_block(block.clone(), code), block);
        }
        assert_eq!(next_block(Value::Null, code)["code"], code);
        assert_eq!(
            next_block(json!({"code":code}), "ACCOUNT")["code"],
            "ACCOUNT"
        );
    }
}
pub fn sync(enable: bool, notify: &dyn Fn(Stage)) -> R<()> {
    sync_with(enable, notify, load, || Tasks::open(false))
}
fn sync_with<T: SyncBackend>(
    enable: bool,
    notify: &dyn Fn(Stage),
    load_policy: fn() -> R<Value>,
    open: impl FnOnce() -> R<T>,
) -> R<()> {
    let mut sync = SyncLock::acquire(load_policy)?;
    let _dispatch = lock(&state("dispatch.lock")?)?;
    let mut p = load_policy()?;
    if !enable && p["enabled"] == false {
        return resume_pause(&mut p, open);
    }
    if !p["currentJob"].is_null() {
        check(p["enabled"] == true, "PAUSE_PENDING")?;
        if let Some(code) = reservation_hold(&p) {
            return Err(code);
        }
    }
    let mut previous = p["blocked"].clone();
    let held = (previous["code"] == EARLIER_TOO_LATE).then(|| p["currentJob"]["jobId"].clone());
    let res = match open() {
        Ok(tasks) => update(&mut sync, &mut p, enable, notify, tasks),
        Err("NOT_INSTALLED") if Job::from(&p)?.is_some_and(|j| j.pristine()) => {
            Err(CONSUME_MISSING)
        }
        Err(code) => Err(code),
    };
    if let Err(code) = res {
        if code == "BUSY" || sync.controller.is_none() {
            return res;
        }
        if held.is_some_and(|id| id != p["currentJob"]["jobId"]) {
            previous = Value::Null;
        }
        p["blocked"] = next_block(previous, code);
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
fn old_uncertain_result_and_a_distinct_late_reset_can_coexist() {
    let old = json!({"expiresAt":900,"creditIdSha256":"b".repeat(64),
        "reason":"INDETERMINATE","absentObservedAtUtc":utc(950)});
    let new = json!({"expiresAt":1600,"creditIdSha256":"a".repeat(64),
        "reason":TOO_LATE,"absentObservedAtUtc":null});
    let p = json!({"enabled":true,"quarantine":[old,new],
        "lastResult":{"state":"INDETERMINATE","expiresAtUtc":utc(900),"failureCode":"LOST"}});
    let data = status_at(&p, None, 1000);
    assert_eq!(data["reservationReason"], TOO_LATE);
    assert_eq!(data["lastResult"], "INDETERMINATE");
    assert_eq!(data["lastFailureCode"], "LOST");
    assert_eq!(data["reservationReasonExpiresAtUtc"], utc(1600));
    assert!(status_at(&p, None, 1600)["reservationReason"].is_null());
    for (field, value) in [
        ("absentObservedAtUtc", Value::Null),
        ("absentObservedAtUtc", json!(utc(1001))),
        ("expiresAt", json!(800)),
        ("expiresAt", json!(1200)),
        ("creditIdSha256", json!("a".repeat(64))),
        ("creditIdSha256", json!("invalid")),
    ] {
        let mut other = p.clone();
        other["quarantine"][0][field] = value;
        assert!(
            status_at(&other, None, 1000)["reservationReason"].is_null(),
            "{field}"
        );
    }
}

#[test]
fn short_lead_is_a_display_reason_not_an_execution_result() {
    let mut p = json!({"enabled":true,"blocked":null, "quarantine":[],
        "lastResult":{"state":"SUCCEEDED","expiresAtUtc":utc(800)}});
    assert!(status_at(&p, None, 1000)["reservationReason"].is_null());
    let target = json!({"expiresAt":2000,"creditIdSha256":"a".repeat(64)});
    quarantine(&mut p, &target, TOO_LATE).unwrap();
    let data = status_at(&p, None, 1000);
    assert_eq!(data["reservationStatus"], "NONE");
    assert_eq!(data["reservationReason"], TOO_LATE);
    assert_eq!(data["reservationReasonExpiresAtUtc"], utc(2000));
    assert_eq!(data["lastResult"], "SUCCEEDED");
    assert!(status_at(&p, None, 2000)["reservationReason"].is_null());
    for (k, v) in [
        ("enabled", json!(false)),
        ("blocked", json!({"code":"ACCOUNT"})),
        ("lastResult", json!({"state":"INDETERMINATE"})),
    ] {
        let mut other = p.clone();
        other[k] = v;
        assert!(status_at(&other, None, 1000)["reservationReason"].is_null());
    }
    assert!(barrier(&mut p, &[], 1100).unwrap());
    assert_eq!(
        status_at(&p, None, 1100)["reservationReason"],
        WAITING_FOR_PREVIOUS
    );
    assert!(available(2125, 1000, 1000));
    assert!(!available(2124, 1000, 1000));
}

#[test]
fn only_a_never_enrolled_absent_credit_can_release_the_next_window() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
    let dir = temp.path().join("manifests");
    std::fs::create_dir(&dir).unwrap();
    let at = now();
    let row = |id: &str, seconds: i64| json!({"id":id,"expiresAt":at+seconds,"grantedAt":at-1,"status":"available","resetType":"codexRateLimits"});
    let both = server::parse(
        &json!({"availableCount":2,"credits":[row("first",600), row("second",1500)]}),
    )
    .unwrap();
    let second = &both[1..];
    let mut original = json!({"enabled":true,"currentJob":null,"quarantine":[],"blocked":null});
    quarantine(&mut original, &both[0].target, TOO_LATE).unwrap();
    let mut p = original.clone();
    release_unenrolled(&mut p, &both, at).unwrap();
    assert_eq!(p, original);
    assert!(barrier(&mut p, &both, at).unwrap());
    release_unenrolled(&mut p, second, at + 1).unwrap();
    assert!(!barrier(&mut p, second, at + 1).unwrap());
    assert_eq!(p["quarantine"][0]["reason"], NEVER_ENROLLED);
    assert!(status_at(&p, None, at + 1)["reservationReason"].is_null());
    assert!(available(at + 1500, at + 1, at + 1));
    assert!(!available(at + 1500, at + 600, at + 600));
    assert_eq!(barrier(&mut p, &both, at + 2), Err("QUARANTINE"));
    p["quarantine"][0]["absentObservedAtUtc"] = Value::Null;
    assert_eq!(barrier(&mut p, second, at + 2), Err("QUARANTINE"));
    for (key, value) in [
        ("firstSeenAtUtc", Value::Null),
        ("absentObservedAtUtc", json!("unverified")),
        ("grantedAt", json!(at + 700)),
        ("resetType", json!("unknown")),
    ] {
        let mut p = original.clone();
        p["quarantine"][0][key] = value;
        release_unenrolled(&mut p, second, at + 1).unwrap();
        assert!(barrier(&mut p, second, at + 1).unwrap());
    }
    for (field, value) in [
        ("currentJob", json!({"jobId":"another"})),
        (
            "lastResult",
            json!({"state":"INDETERMINATE","expiresAtUtc":utc(at+10)}),
        ),
    ] {
        let mut p = original.clone();
        p[field] = value;
        release_unenrolled(&mut p, second, at + 1).unwrap();
        assert!(barrier(&mut p, second, at + 1).unwrap());
    }
    for (idx, phase) in [(0, "preDispatch"), (0, "postDispatch"), (1, "postDispatch")] {
        let evidence = json!({"state":"DISARMED","armed":false,"target":both[idx].target,"execution":{"phase":phase}});
        save(&dir.join("old.json"), &evidence).unwrap();
        let mut p = original.clone();
        release_unenrolled(&mut p, second, at + 1).unwrap();
        assert!(barrier(&mut p, second, at + 1).unwrap());
        let held = status_at(&p, None, at + 1);
        assert_eq!(held["reservationReason"], WAITING_FOR_PREVIOUS);
        assert_eq!(held["reservationReasonExpiresAtUtc"], utc(at + 600));
        assert!(status_at(&p, None, at + 600)["reservationReason"].is_null());
    }
    TEST_ROOT.with_borrow_mut(|r| *r = None);
}

#[test]
fn uncertain_status_survives_the_dispatch_and_retirement_writes() {
    for final_code in [Some("LOST"), Some("UNCONFIRMED"), None] {
        let _fixture = pause_tests::Fixture::new();
        let mut p = pause_tests::stored().unwrap();
        let mut j = Job::from(&p).unwrap().unwrap();
        let at = j.t - 300;
        j.finish("INDETERMINATE", DISPATCH_PENDING, true).unwrap();
        let pending = status_at(&p, Some(&j), at);
        assert_eq!(pending["lastFailureCode"], "UNCONFIRMED");
        assert_eq!(pending["reservationStatus"], "PENDING");
        assert_eq!(pending["lastResultProvisional"], true);
        assert_eq!(pending["lastResultJobId"], p["currentJob"]["jobId"]);
        if let Some(code) = final_code {
            j.finish("INDETERMINATE", code, true).unwrap();
            let reread = Job::from(&p).unwrap().unwrap();
            assert!(!reread.armed());
            let finished = status_at(&p, Some(&reread), at);
            assert_eq!(finished["reservationStatus"], "NONE");
            assert_eq!(finished["lastResultProvisional"], false);
            assert_eq!(finished["lastFailureCode"], code);
            assert_eq!(finished["lastResultJobId"], pending["lastResultJobId"]);
        }
        // A crash leaves only the provisional record. Retiring it still
        // requires a history check, with no claim of success or new request.
        retire_sent(&mut p, &j).unwrap();
        clear(&mut p);
        let retired = status_at(&p, None, at);
        assert_eq!(retired["lastResult"], "INDETERMINATE");
        assert_eq!(retired["lastResultProvisional"], false);
        assert_eq!(retired["lastResultJobId"], pending["lastResultJobId"]);
        assert_eq!(
            retired["lastFailureCode"],
            final_code.unwrap_or("UNCONFIRMED")
        );
    }
}

#[test]
fn expired_windows_and_terminal_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let mut p = json!({"enabled":true, "lastResult":{"state":"SUCCEEDED","expiresAtUtc":utc(900)}});
    let mut j = Job {
        t: 2000,
        name: "sample".into(),
        path: temp.path().join("job.json"),
        data: json!({"state":"ARMED","armed":true,"schedule":schedule(2000),
            "execution":{"phase":"preDispatch","result":null,"failureCode":null,"terminalAt":null}}),
    };
    let original = p.clone();
    assert_eq!(status_at(&p, Some(&j), 1984)["windowClosed"], false);
    let late = status_at(&p, Some(&j), 1985);
    assert_eq!(late["windowClosed"], true);
    assert_eq!(late["reservationStatus"], "WINDOW_CLOSED");
    for (code, expected) in [
        ("TIME", "SCHEDULED"),
        ("RPC", "SCHEDULED"),
        ("LOST", "SCHEDULED"),
        ("COMMAND", "SCHEDULED"),
        ("ACCOUNT", "BLOCKED"),
        ("CLI_PATH", "BLOCKED"),
    ] {
        let mut blocked = p.clone();
        blocked["blocked"] = json!({"code":code});
        let data = status_at(&blocked, Some(&j), 1984);
        assert_eq!(data["reservationStatus"], expected);
        assert!(data["schedule"].is_object());
        assert_eq!(status_at(&blocked, None, 1984)["reservationStatus"], "NONE");
    }
    let off = json!({"enabled":false});
    assert_eq!(
        status_at(&off, Some(&j), 1984)["reservationStatus"],
        "PAUSE_PENDING"
    );
    assert_eq!(status_at(&off, None, 1984)["reservationStatus"], "PAUSED");
    assert_eq!(late["lastResultExpiresAtUtc"], utc(900));
    assert_eq!(p, original);
    assert!(j.armed() && !j.path.exists());
    retire_unsent(&mut p, &mut j, "MISSED").unwrap();
    for job in [Some(&j), None] {
        let data = status_at(&p, job, 2001);
        assert_eq!(data["lastResult"], "MISSED");
        assert_eq!(data["lastResultExpiresAtUtc"], utc(2000));
        assert!(data["schedule"].is_null());
    }
    j.finish("FAILED", "CLI_CHANGED", false).unwrap();
    let before = j.data.clone();
    for reason in ["RECONCILED", "PAUSED", "MISSED"] {
        retire_unsent(&mut p, &mut j, reason).unwrap();
        assert_eq!(j.data, before);
        assert_eq!(read(&j.path).unwrap(), before);
        let data = status_at(&p, None, 2001);
        assert_eq!(data["lastResult"], "FAILED");
        assert_eq!(data["lastFailureCode"], "CLI_CHANGED");
    }
    j.finish("FAILED", REMOVED, false).unwrap();
    assert_eq!(status_at(&p, Some(&j), 1500)["lastResult"], "DISARMED");
    retire_unsent(&mut p, &mut j, REMOVED).unwrap();
    assert!(removed_before_dispatch(&j, false, false, 2001));
    assert_eq!(p["lastResult"]["failureCode"], REMOVED);
}
#[test]
fn later_jobs() {
    let list=server::parse(&json!({"availableCount":1,"credits":[{"id":"fake-id","expiresAt":2000,"grantedAt":1,"status":"available","resetType":"codexRateLimits"}]})).unwrap();
    for state in [
        "SUCCEEDED",
        "INDETERMINATE",
        "NO_ACTION",
        "MISSED",
        "TARGET_MISSING",
        "NO_CREDIT",
    ] {
        let mut p = json!({"quarantine":[]});
        quarantine(&mut p, &list[0].target, state).unwrap();
        assert!(!p.to_string().contains("fake-id"));
        assert!(barrier(&mut p, &list, 2010).unwrap());
        quarantine(&mut p, &list[0].target, REMOVED).unwrap();
        assert_eq!(barrier(&mut p, &[], 1999).unwrap(), state != "SUCCEEDED");
        assert!(!barrier(&mut p, &[], 2000).unwrap());
        assert!(barrier(&mut p, &list, 2010).is_err())
    }
}
#[test]
fn only_proven_unsent_removals_can_advance() {
    let mut j = Job {
        path: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
        name: "fake".into(),
        data: json!({"state":"ARMED","armed":true,"execution":{"phase":"preDispatch","result":null,"failureCode":null,"terminalAt":null}}),
        t: 2000,
    };
    assert!(removed_before_dispatch(&j, false, true, 1700));
    assert!(!removed_before_dispatch(&j, true, true, 1700));
    assert!(!removed_before_dispatch(&j, false, false, 1700));
    assert!(!removed_before_dispatch(&j, false, true, 1985));
    j.data = json!({"state":"FAILED","armed":false,"execution":{"phase":"preDispatch","result":"FAILED","failureCode":REMOVED,"terminalAt":utc(1700)}});
    assert!(removed_before_dispatch(&j, false, false, 1700));
    j.data["execution"]["phase"] = json!("postDispatch");
    assert!(!removed_before_dispatch(&j, false, false, 1700));
}

#[test]
fn removed_is_not_success_and_reappearance_blocks_even_a_later_expiry() {
    let row = |id: &str, expiry| json!({"id":id,"expiresAt":expiry,"grantedAt":1,"status":"available","resetType":"codexRateLimits"});
    let a = row("old", 2000);
    let b = row("next", 4000);
    let both = server::parse(&json!({"availableCount":2,"credits":[a,b]})).unwrap();
    let next = server::parse(&json!({"availableCount":1,"credits":[b]})).unwrap();
    let mut p = json!({"quarantine":[]});
    quarantine(&mut p, &both[0].target, REMOVED).unwrap();
    assert!(!barrier(&mut p, &next, 1500).unwrap());
    assert_eq!(p["quarantine"][0]["reason"], REMOVED);
    assert_eq!(barrier(&mut p, &both, 1500), Err("QUARANTINE"));
    let changed =
        server::parse(&json!({"availableCount":2,"credits":[b,row("old",5000)]})).unwrap();
    assert_eq!(earliest(&changed).unwrap().unwrap().target, next[0].target);
    assert_eq!(barrier(&mut p, &changed, 3000), Err("QUARANTINE"));
}

#[test]
#[ignore = "Creates and removes an isolated Windows scheduler folder"]
fn retire_before_selecting_successor() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
    std::fs::create_dir(temp.path().join("state")).unwrap();
    std::fs::create_dir(temp.path().join("manifests")).unwrap();
    Tasks::isolated(|tasks| {
        let at = now();
        let mut p = json!({"schemaVersion":2,"enabled":true,"quarantine":[],"approvedCli":{},"accountEmailSha256":"a".repeat(64),"nativeSha256":"b".repeat(64)});
        let row = |id: &str, seconds: i64| json!({"id":id,"expiresAt":at+seconds,"grantedAt":at-1,"status":"available","resetType":"codexRateLimits"});
        let a = server::parse(&json!({"availableCount":1,"credits":[row("first",3600)]})).unwrap();
        let b = server::parse(&json!({"availableCount":1,"credits":[row("second",7200)]})).unwrap();
        let mut j = Job::new(&p, &a[0].target).unwrap();
        j.data["state"] = json!("ARMED");
        j.data["armed"] = json!(true);
        j.save().unwrap();
        j.bind(&mut p);
        let action = xml(&exe().unwrap(), Some((&j.path, j.t))).unwrap();
        tasks.register(&j.name, &action).unwrap();
        // Inside the new-job cutoff the existing task is still valid.
        let t = j.t;
        let before = tasks.get(&j.name).unwrap().xml;
        for left in [1125, 1124, 1000] {
            assert!(reconcile(&mut p, tasks, &mut j, &a, t - left).unwrap());
        }
        repin::commit(&mut p, &mut j, &json!({"codexVersion":"new"}), store).unwrap();
        let bound = Job::from(&read(&policy().unwrap()).unwrap())
            .unwrap()
            .unwrap();
        assert!(bound.armed());
        assert_eq!(bound.data, j.data);
        assert_eq!(tasks.list().unwrap().len(), 1);
        assert_eq!(tasks.get(&j.name).unwrap().xml, before);
        assert!(!reconcile(&mut p, tasks, &mut j, &b, at).unwrap());
        assert!(!tasks.get(&j.name).unwrap().enabled);
        assert_eq!(read(&j.path).unwrap()["execution"]["failureCode"], REMOVED);
        let mut persisted = read(&policy().unwrap()).unwrap();
        assert!(persisted["currentJob"].is_null());
        assert!(!barrier(&mut persisted, &b, at).unwrap());
        assert_eq!(barrier(&mut persisted, &a, at), Err("QUARANTINE"));
    });
    TEST_ROOT.with_borrow_mut(|r| *r = None);
}
