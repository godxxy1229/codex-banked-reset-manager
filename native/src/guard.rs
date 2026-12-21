use crate::{
    clock::Clock,
    common::*,
    controller::{REMOVED, barrier},
    model::*,
    server::{self, Outcome, earliest},
    tasks::{SYNC, Tasks},
};
use serde_json::Value;
use std::path::Path;
use uuid::Uuid;

// A transient sync error does not invalidate an existing reservation.
pub(crate) fn transient_sync_error(code: &str) -> bool {
    matches!(code, "TIME" | "RPC" | "LOST" | "COMMAND")
}

fn allowed(j: &Job, tasks: &Tasks, live: bool) -> R<Value> {
    let p = load()?;
    check(p["enabled"] == true && !j.cancelled(), "CANCELLED")?;
    check(
        p["blocked"].is_null()
            || p["blocked"]["code"]
                .as_str()
                .is_some_and(transient_sync_error),
        "BLOCKED",
    )?;
    check(
        Job::from(&p)?.is_some_and(|v| v.path == j.path && v.data == j.data),
        "JOB",
    )?;
    inventory(tasks, Some(j))?;
    let bin = exe()?;
    tasks.get(SYNC)?.verify(&bin, None, None)?;
    j.verify(tasks, &bin)?;
    check(!live || tasks.get(&j.name)?.running, "NOT_SCHEDULED")?;
    Ok(p)
}
fn next(t: i64, current: i64) -> i64 {
    let base = t - 300;
    base + ((current - base).max(0) / 15 + 1) * 15
}
fn window(t: i64, current: i64) -> bool {
    current >= t - 300 && current < t - 15
}
#[derive(Debug, PartialEq)]
enum Decision {
    Success,
    NextSlot,
    Replay(i64),
}
fn classify(outcome: R<Outcome>, retries: i64) -> R<Decision> {
    match outcome {
        Ok(Outcome::Success) => Ok(Decision::Success),
        Ok(Outcome::Empty) if retries == 0 => Ok(Decision::NextSlot),
        Err("LOST") if retries < 2 => Ok(Decision::Replay(2 * (retries + 1))),
        Ok(Outcome::Denied) => Err("NO_CREDIT"),
        Ok(Outcome::Empty) => Err("UNCONFIRMED"),
        Err(e) => Err(e),
    }
}
fn dispatch(j: &mut Job, tasks: &Tasks, live: bool) -> R<()> {
    let p = allowed(j, tasks, live)?;
    check(j.armed(), "NOT_ARMED")?;
    let account = text(&p, "accountEmailSha256")?;
    let pin = p["approvedCli"].clone();
    let mut clock = Clock::sample()?;
    let cancel = || j.cancelled() || marker().is_ok_and(|p| p.exists());
    if live {
        clock.wait(j.t - 300, cancel)?;
    }
    let key = Uuid::new_v4();
    let mut selected = None;
    let mut retries = 0;
    let mut sent = false;
    loop {
        if live && clock.current()? >= j.t - 15 {
            if retries > 0 {
                return Err("LOST");
            }
            return j.finish("NO_ACTION", "CUTOFF", sent);
        }
        let mut client = server::open(&pin)?;

        let target = j.data["target"].clone();
        clock = Clock::sample()?;
        let (_, final_rows) = client.list(Some(account))?;
        let policy = allowed(j, tasks, live)?;
        check(
            !barrier(&mut policy.clone(), &final_rows, clock.current()?)?,
            "QUARANTINE",
        )?;
        let present = final_rows
            .iter()
            .any(|v| v.target["creditIdSha256"] == target["creditIdSha256"]);
        if !sent && !present {
            return Err(REMOVED);
        }
        if retries == 0 || present {
            check(
                earliest(&final_rows)?.is_some_and(|v| v.target == target),
                "TARGET",
            )?;
        }
        if retries == 0 {
            selected = Some(
                final_rows
                    .into_iter()
                    .find(|v| v.target == target)
                    .ok_or("TARGET")?,
            );
        }
        if !live {
            return check(clock.current()? < j.t - 15, "CUTOFF");
        }
        if clock.current()? < j.t - 300 {
            clock.wait(j.t - 300, || j.cancelled())?;
            continue;
        }
        if !window(j.t, clock.current()?) {
            if retries > 0 {
                return Err("LOST");
            }
            return j.finish("NO_ACTION", "CUTOFF", sent);
        }
        // The durable default after a write, power loss or protocol failure is
        // always indeterminate. Neither ID nor key can be reconstructed on restart.
        j.finish("INDETERMINATE", "UNCONFIRMED", true)?;
        check(
            !j.cancelled()
                && load()? == policy
                && read(&j.path)? == j.data
                && window(j.t, clock.current()?),
            "CANCELLED",
        )?;
        sent = true;
        let result = client.consume(selected.as_ref().ok_or("TARGET")?, &target, key, 12000);
        drop(client);
        match classify(result, retries)? {
            Decision::Success => return j.finish("SUCCEEDED", "", true),
            Decision::NextSlot => {
                let slot = next(j.t, clock.current()?);
                if slot >= j.t - 15 {
                    return j.finish("NO_ACTION", "NOTHING_TO_RESET", true);
                }
                clock.wait(slot, || j.cancelled())?;
            }
            Decision::Replay(delay) => {
                retries += 1;
                clock.wait(clock.current()? + delay, || j.cancelled())?;
            }
        }
    }
}
pub fn run(file: &Path, live: bool) -> R<()> {
    let _d = lock(&state("dispatch.lock")?)?;
    let mut j = Job::from(&load()?)?.ok_or("JOB")?;
    check(file == j.path && j.armed(), "NOT_ARMED")?;
    let _m = lock(&file.with_extension("json.lock"))?;
    let tasks = Tasks::open(false)?;
    if live {
        allowed(&j, &tasks, true)?;
    }
    let result = dispatch(&mut j, &tasks, live);
    if live {
        if let Err(code) = result {
            let sent = j.data["execution"]["phase"] == "postDispatch";
            j.finish(if sent { "INDETERMINATE" } else { "FAILED" }, code, sent)?;
        }
        tasks.disable(&j.name)?;
        log(
            "guard",
            match j.data["state"].as_str() {
                Some("SUCCEEDED") => "SUCCEEDED",
                Some("NO_ACTION") => "NO_ACTION",
                Some("INDETERMINATE") => "INDETERMINATE",
                _ => "FAILED",
            },
        );
    }
    result
}
#[test]
fn ambiguity() {
    assert_eq!(classify(Err("LOST"), 0), Ok(Decision::Replay(2)));
    assert_eq!(classify(Err("LOST"), 1), Ok(Decision::Replay(4)));
    assert!(classify(Err("LOST"), 2).is_err());
    for n in 1..=2 {
        assert!(classify(Ok(Outcome::Denied), n).is_err());
        assert!(classify(Ok(Outcome::Empty), n).is_err());
        assert_eq!(classify(Ok(Outcome::Success), n), Ok(Decision::Success));
        assert!(classify(Err("PROTOCOL"), n).is_err());
    }
}
#[test]
fn dispatch_edges() {
    let t = 2000;
    assert!(!window(t, 1699));
    assert!(window(t, 1700));
    assert!(window(t, 1984));
    assert!(!window(t, 1985));
    assert_eq!(next(t, 1701), 1715);
    assert_eq!(next(t, 1769), 1775);
    assert_eq!(next(t, 1980), 1985)
}
