//! A display-only check. No task enumeration, sync, registration or writes.
use super::*;

/// Use the same bound job for both the CLI and the management window.
pub(crate) fn with_task_status(status: Value, job: Option<&Job>) -> Value {
    observe(status, job, || Tasks::open(false))
}

fn task_state(task: Task, verify: impl FnOnce(&Task) -> R<()>) -> R<TaskState> {
    if task.enabled {
        verify(&task)?;
        Ok(TaskState::Ready)
    } else {
        verify(&task.switched_on()?)?;
        Ok(TaskState::Disabled)
    }
}

// A live observation is not a policy block. In particular, a failed read must
// neither offer to recreate a task nor trigger a new blocked-policy balloon.
fn observe_sync(
    status: &mut Value,
    get: impl FnOnce(&str) -> R<Task>,
    verify: impl FnOnce(&Task) -> R<()>,
) {
    let state = match get(SYNC) {
        Err("NOT_INSTALLED" | "MISSING_TASK") => Ok(TaskState::Missing),
        Err(code) => Err(code),
        Ok(task) => task_state(task, verify),
    };
    status["syncState"] = json!(state.map_or("unknown", TaskState::label));
    if let Err(code) = state {
        status["syncError"] = json!(code);
    }
}

pub(super) fn observe<S: Scheduler>(
    mut status: Value,
    bound: Option<&Job>,
    open: impl FnOnce() -> R<S>,
) -> Value {
    if status["enabled"] != true
        || status["windowClosed"] == true
        || status["consumeState"].is_string()
    {
        return status;
    }
    if !status["schedule"].is_object() {
        // Only a complete, idle snapshot. A bound job may still be in flight.
        if bound.is_none()
            && status["reservationStatus"] == "NONE"
            && status["state"].is_null()
            && status["schedule"].is_null()
            && status["syncState"].is_null()
        {
            // load() already bound this process to the installed executable.
            observe_sync(
                &mut status,
                |name| open()?.get(name),
                |task| task.verify(&exe()?, None, None),
            );
        }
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
            task_state(task, |task| task.verify(&bin, args, None))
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

#[test]
fn empty_status_checks_sync_even_with_recent_or_absent_history() {
    for last in [json!(utc(1_900_000_000)), Value::Null] {
        let input = json!({"enabled":true,"schedule":null,"reservationStatus":"NONE",
            "lastSync":last,"blocked":null});
        for (code, state) in [("NOT_INSTALLED", "missing"), ("SCHEDULER", "unknown")] {
            let read = observe::<Tasks>(input.clone(), None, || Err(code));
            assert_eq!(read["syncState"], state);
            assert_eq!(
                read["syncError"].as_str(),
                (state == "unknown").then_some(code)
            );
            assert!(read["consumeState"].is_null() && read["blocked"].is_null());
            assert_eq!(read["reservationStatus"], "NONE");
            assert_eq!(read["lastSync"], last);
            assert_eq!(observe::<Tasks>(read.clone(), None, || panic!()), read);
        }
        for (field, value) in [
            ("enabled", json!(false)),
            ("state", json!("PREPARED")),
            ("reservationStatus", json!("PENDING")),
            ("windowClosed", json!(true)),
        ] {
            let mut skip = input.clone();
            skip[field] = value;
            assert_eq!(observe::<Tasks>(skip.clone(), None, || panic!()), skip);
        }
    }
}

#[test]
fn one_named_sync_read_distinguishes_disabled_from_unverifiable() {
    let disabled = "<Task><Settings><Enabled>false</Enabled></Settings></Task>";
    for (task, valid, state, error) in [
        (Ok(Task::stored(SYNC, "<Task/>")), true, "ready", None),
        (Ok(Task::stored(SYNC, disabled)), true, "disabled", None),
        (
            Ok(Task::stored(SYNC, disabled)),
            false,
            "unknown",
            Some("TASK_COMMAND"),
        ),
        (Err("MISSING_TASK"), false, "missing", None),
        (Err("TASK"), false, "unknown", Some("TASK")),
    ] {
        let mut status = json!({"blocked":"ACCOUNT"});
        observe_sync(
            &mut status,
            |name| {
                assert_eq!(name, SYNC);
                task
            },
            |task| {
                assert!(task.enabled);
                check(valid, "TASK_COMMAND")
            },
        );
        assert_eq!(status["blocked"], "ACCOUNT");
        assert_eq!(status["syncState"], state);
        assert_eq!(status["syncError"].as_str(), error);
    }
}
