//! Change only the approved CLI of the existing reservation. Both callers
//! hold dispatch.lock and the manifest lock. A pause can still cancel a
//! guard, so the final comparison and writes also require controller.lock.
use super::*;
use crate::guard::Fault;

pub(crate) fn refresh_live(j: &mut Job, tasks: &Tasks, expected: &Value) -> Result<(), Fault> {
    let mut p = load()?;
    check(p == *expected && j.armed(), "CANCELLED")?;
    let (mut session, (pin, _, rows, clock)) = inspect_session(&p).map_err(Fault::cli_read)?;
    check(pin != p["approvedCli"], "CLI_CHANGED")?;
    eligible(&mut p, j, &rows, clock.current().map_err(Fault::cli_read)?)?;
    let (_, confirmed) = session
        .list(Some(text(&p, "accountEmailSha256")?))
        .map_err(Fault::cli_read)?;
    let _controller = validate(
        &mut p,
        j,
        tasks,
        (&session, &pin),
        &clock,
        &confirmed,
        Some(expected),
    )?;
    // Once staging begins, even an otherwise retryable code is final.
    commit(&mut p, j, &pin, store).map_err(Fault::from)
}

fn eligible(p: &mut Value, j: &Job, rows: &[Credit], at: i64) -> R<()> {
    check(p["enabled"] == true && j.armed(), "CANCELLED")?;
    check(
        j.data["account"]["emailSha256"] == p["accountEmailSha256"],
        "ACCOUNT",
    )?;
    check(at < j.t - 15, "CUTOFF")?;
    let target = &j.data["target"];
    if !rows
        .iter()
        .any(|r| r.target["creditIdSha256"] == target["creditIdSha256"])
    {
        // Sync persists this observation with the block. The guard records
        // REMOVED in the manifest, which reconciliation also quarantines.
        quarantine(p, target, REMOVED)?;
        return Err(REMOVED);
    }
    check(
        earliest(rows)?.is_some_and(|r| r.target == *target),
        "TARGET",
    )?;
    check(!barrier(p, rows, at)?, "QUARANTINE")
}

pub(super) fn confirm(
    p: &mut Value,
    j: &mut Job,
    tasks: &Tasks,
    session: &mut server::Server,
    clock: &Clock,
    pin: &Value,
    sync_lock: &mut SyncLock,
) -> R<()> {
    let (_, confirmed) = sync_lock.query(Some(j), || {
        session.list(Some(text(p, "accountEmailSha256")?))
    })?;
    validate(p, j, tasks, (session, pin), clock, &confirmed, None).map_err(|fault| fault.code)?;
    commit(p, j, pin, store)
}

fn validate(
    p: &mut Value,
    j: &Job,
    tasks: &Tasks,
    (session, pin): (&server::Server, &Value),
    clock: &Clock,
    confirmed: &[Credit],
    guard_policy: Option<&Value>,
) -> Result<Option<File>, Fault> {
    eligible(p, j, confirmed, clock.current().map_err(Fault::cli_read)?)?;
    // The guard holds dispatch.lock in the opposite order. Never wait for
    // another controller, particularly one that's trying to pause this job.
    let controller = if guard_policy.is_some() {
        Some(lock(&state("controller.lock")?).map_err(Fault::cli_read)?)
    } else {
        None
    };
    let disk = load()?;
    check(
        guard_policy.is_none_or(|snapshot| disk == *snapshot)
            && disk["enabled"] == true
            && disk["currentJob"] == p["currentJob"]
            && disk["jobBinding"] == p["jobBinding"]
            && disk["approvedCli"] == p["approvedCli"]
            && disk["accountEmailSha256"] == p["accountEmailSha256"]
            && Job::from(&disk)?.is_some_and(|v| v.path == j.path && v.data == j.data),
        "JOB",
    )?;
    let bin = exe()?;
    inventory(tasks, Some(j))?;
    tasks.get(SYNC)?.verify(&bin, None, None)?;
    let task = tasks.get(&j.name)?;
    task.verify(&bin, Some((&j.path, j.t)), None)?;
    check(task.running == guard_policy.is_some(), "BUSY").map_err(Fault::cli_read)?;
    check(session.checked_pin()? == pin, "CLI_CHANGED")?;
    eligible(p, j, confirmed, clock.current().map_err(Fault::cli_read)?)?;
    Ok(controller)
}

pub(crate) fn commit(
    p: &mut Value,
    j: &mut Job,
    pin: &Value,
    mut persist: impl FnMut(&mut Value) -> R<()>,
) -> R<()> {
    check(j.armed() && read(&j.path)? == j.data, "JOB")?;
    let mut replacement = Job {
        data: j.data.clone(),
        path: j.path.clone(),
        name: j.name.clone(),
        t: j.t,
    };
    replacement.data["runtime"] = pin.clone();
    let mut next = p.clone();
    next["approvedCli"] = pin.clone();
    replacement.bind(&mut next);
    // The only state with two bindings explicitly blocks the guard.
    // Each file is atomically replaced. After a power loss the manifest
    // selects the matching binding on load, never an unapproved third CLI.
    let mut pending = p.clone();
    pending["blocked"] = json!({"code":"CLI_CHANGED","atUtc":utc(now()),
        "nextCli":pin,"nextBinding":next["jobBinding"]});
    persist(&mut pending)?;
    check(j.armed() && read(&j.path)? == j.data, "JOB")?;
    replacement.save()?;
    *j = replacement;
    *p = next;
    persist(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::pause_tests::{Fixture, stored};

    #[test]
    fn same_task_can_follow_a_verified_change_on_either_side_of_the_margin() {
        for left in [2400, 1125, 1124, 1000, 300, 16] {
            let _f = Fixture::new();
            let mut p = stored().unwrap();
            let mut j = Job::from(&p).unwrap().unwrap();
            let original = j.data.clone();
            let old_binding = p["jobBinding"].clone();
            let rows = server::parse(&json!({
                "availableCount":1,
                "credits":[{"id":"fake","expiresAt":j.t,"grantedAt":1,
                    "status":"available","resetType":"codexRateLimits"}]
            }))
            .unwrap();
            eligible(&mut p, &j, &rows, j.t - left).unwrap();
            assert_eq!(eligible(&mut p, &j, &rows, j.t - 15), Err("CUTOFF"));
            let mut missing = p.clone();
            assert_eq!(eligible(&mut missing, &j, &[], j.t - left), Err(REMOVED));
            assert_eq!(
                barrier(&mut missing, &rows, j.t - left + 1),
                Err("QUARANTINE")
            );
            assert_eq!(missing["quarantine"][0]["reason"], REMOVED);
            let new_pin = json!({"codexVersion":"updated"});
            commit(&mut p, &mut j, &new_pin, store).unwrap();
            let policy = stored().unwrap();
            let updated = Job::from(&policy).unwrap().unwrap();
            assert!(updated.armed());
            assert_ne!(policy["jobBinding"], old_binding);
            assert_eq!(policy["approvedCli"], new_pin);
            let mut expected = original;
            expected["runtime"] = new_pin;
            assert_eq!(updated.data, expected);
            assert_eq!(updated.path, j.path);
        }
    }

    #[test]
    fn interrupted_writes_are_blocked_with_only_the_matching_binding() {
        for stop in ["before", "staged", "switched"] {
            let _f = Fixture::new();
            let mut p = stored().unwrap();
            let mut j = Job::from(&p).unwrap().unwrap();
            let pin = json!({"codexVersion":"updated"});
            let mut calls = 0;
            let result = commit(&mut p, &mut j, &pin, |v| {
                calls += 1;
                if stop == "before" || calls == 2 {
                    return Err("WRITE");
                }
                store(v)?;
                if stop == "staged" {
                    return Err("WRITE");
                }
                Ok(())
            });
            assert_eq!(result, Err("WRITE"));
            let raw = stored().unwrap();
            let resolved = resolve_cli_change(raw.clone()).unwrap();
            assert_eq!(Job::from(&resolved).unwrap().unwrap().data, j.data);
            assert_eq!(resolved["approvedCli"] == pin, stop == "switched");
            if stop != "before" {
                assert_eq!(resolved["blocked"]["code"], "CLI_CHANGED");
                assert!(!crate::guard::transient_sync_error("CLI_CHANGED"));
                j.data["runtime"]["codexVersion"] = json!("third");
                j.save().unwrap();
                assert_eq!(resolve_cli_change(raw), Err("JOB_BINDING"));
            }
        }
    }
}
