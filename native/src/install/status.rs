//! A display-only check. No task enumeration, sync, registration or writes.
use super::*;

/// Use the same bound job for both the CLI and the management window.
pub(crate) fn with_task_status(status: Value, job: Option<&Job>) -> Value {
    observe(status, job, || Tasks::open(false))
}

pub(super) fn observe<S: Scheduler>(
    mut status: Value,
    bound: Option<&Job>,
    open: impl FnOnce() -> R<S>,
) -> Value {
    if status["enabled"] != true
        || !status["schedule"].is_object()
        || status["windowClosed"] == true
        || status["consumeState"].is_string()
    {
        return status;
    }
    let probe = || {
        let job = bound.ok_or("JOB")?;
        check(
            job.armed() && job.data["schedule"] == status["schedule"],
            "JOB",
        )?;
        let bin = runtime(text(&job.data, "nativeSha256")?)?;
        let tasks = match open() {
            Err("NOT_INSTALLED") => return Ok((Ok(TaskState::Missing), Ok(TaskState::Missing))),
            other => other?,
        };
        let query = |name: &str, args| {
            let task = match tasks.get(name) {
                Err("MISSING_TASK") => return Ok(TaskState::Missing),
                other => other?,
            };
            if task.enabled {
                task.verify(&bin, args, None)?;
                Ok(TaskState::Ready)
            } else {
                task.switched_on()?.verify(&bin, args, None)?;
                Ok(TaskState::Disabled)
            }
        };
        let consume = query(&job.name, Some((job.path.as_path(), job.t)));
        Ok((consume, query(SYNC, None)))
    };
    // A failed sync lookup must not hide a confirmed missing consume task.
    let (consume, sync) = probe().unwrap_or_else(|e| (Err(e), Err(e)));
    status["consumeState"] = json!(consume.map_or("unknown", TaskState::label));
    status["syncState"] = json!(sync.map_or("unknown", TaskState::label));
    let reason = match (consume, sync) {
        (Ok(TaskState::Missing), _) => "CONSUME_MISSING",
        (Ok(TaskState::Disabled), _) => "CONSUME_DISABLED",
        (Err(code), _) | (_, Err(code)) => code,
        (_, Ok(TaskState::Missing)) => "MISSING_TASK",
        (_, Ok(TaskState::Disabled)) => "TASK_ACTION",
        _ => return status,
    };
    if status["blocked"].as_str().is_none_or(|code| {
        crate::guard::transient_sync_error(code)
            || matches!(reason, "CONSUME_MISSING" | "CONSUME_DISABLED")
                && matches!(code, "MISSING_TASK" | "NOT_INSTALLED" | "TASK_ACTION")
    }) {
        status["blocked"] = json!(reason);
    }
    status["reservationStatus"] = json!(crate::controller::reservation_status(&status));
    status
}
