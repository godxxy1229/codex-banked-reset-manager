//! Native, event-driven Windows front end. No network work on the UI thread.
#![allow(unsafe_op_in_unsafe_fn)]
mod access;
mod guide;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod tests;
mod tray;
mod watch;
use crate::{
    common::*,
    controller,
    lang::{NAMES, language, next_step, tr},
    model::*,
};
use serde_json::{Value, json};
use std::time::Instant;
use std::{
    cell::RefCell,
    ptr::{null, null_mut},
};
use tray::{
    CommandFailure, TRAY_CHECK, TRAY_CLEANUP, TRAY_ENABLE, TRAY_PAUSE, TrayEvent, send_icon,
    update_tray,
};
use watch::UPDATES;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{LibraryLoader::*, Registry::*},
    UI::{
        Accessibility::*,
        Controls::{
            DRAWITEMSTRUCT, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, SetScrollInfo, TOOLTIPS_CLASSW, TTF_IDISHWND,
            TTF_SUBCLASS, TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH, TTS_ALWAYSTIP, TTTOOLINFOW,
        },
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::*,
        WindowsAndMessaging::*,
    },
};

const TITLE: &str = "Codex Usage Limit Reset Manager";
const ICON: u32 = WM_APP + 1;
const RESTORE: u32 = WM_APP + 2;
const DONE: u32 = WM_APP + 3;
const UPDATE: u32 = WM_APP + 4;
const STAGE: u32 = WM_APP + 5;
const PROGRESS_TIMER: usize = 713;
const DETAILS_TIMER: usize = 714;
const CUTOFF_TIMER: usize = 715;
const SYNC_INTERVAL: i64 = 30 * 60;
const SLIDE_MS: u128 = 140;

#[derive(Clone, Copy)]
struct Slide {
    start: Instant,
    from: i32,
    current: i32,
}
impl Slide {
    fn position(self, target: i32, elapsed: u128) -> i32 {
        let t = elapsed.min(SLIDE_MS) as f64 / SLIDE_MS as f64;
        let eased = t * t * (3.0 - 2.0 * t);
        self.from + ((target - self.from) as f64 * eased).round() as i32
    }
}

const BUTTON_ORDER: [i32; 8] = [1, 2, 3, 4, 5, 8, 6, 7];
const LAST_BUTTON: i32 = BUTTON_ORDER.len() as i32;
const SCROLL: i32 = 9;
const STATUS: i32 = 10;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const W: i32 = 452;
const COMPACT: i32 = 254;
const EXPANDED: i32 = 488;
const DETAIL_H: i32 = 39;
const MORE_Y: i32 = 432;
const CLOCK_ICON: usize = 101;
#[derive(Clone, Default)]
struct View {
    data: Value,
    // Keep painting, tray text and the next one-shot timer on the same clock sample.
    as_of: Option<i64>,
    sync_grace_until: i64,
    l: usize,
    pref: usize,
    details: bool,
    slide: Option<Slide>,
    setup: bool,
    preview: bool,
    busy: bool,
    progress: Option<Instant>,
    starting: bool,
    stage: &'static str,
    moving: bool,
    block_notices: std::collections::HashMap<String, Instant>,
    // Cheap to share when cloning a view for painting or the command worker.
    past_results: std::sync::Arc<std::collections::HashSet<String>>,
    icon: bool,
    msg: &'static str,
    failure: Option<CommandFailure>,
    taskbar: u32,
    scale: i32,
    // Only constrain the client on a display too narrow for the normal frame.
    width_scale: Option<i32>,
    // Logical height the monitor allows (0 is unknown) and the scroll offset.
    room: i32,
    scroll: i32,
    // Control that gets focus back, or 0.
    focus: i32,
}

#[test]
fn indicators() {
    for d in [8, 10, 12, 16] {
        let mut blends = 0;
        for x in 0..d {
            for y in 0..d {
                let a = coverage(x, y, d);
                assert_eq!(a, coverage(d - 1 - x, y, d));
                assert_eq!(a, coverage(y, x, d));
                if a > 0 && a < 255 {
                    blends += 1
                }
            }
        }
        assert!(blends > 4);
        assert_eq!(coverage(0, 0, d), 0);
        assert_eq!(coverage(d / 2, d / 2, d), 255)
    }
    assert_eq!(mix(0xabcdef, 0x123456, 0), 0xabcdef);
    assert_eq!(mix(0xabcdef, 0x123456, 255), 0x123456)
}
thread_local! {static UI:RefCell<View>=RefCell::default();}
struct Completion {
    op: &'static str,
    result: R<Value>,
    data: Value,
}
fn view() -> View {
    UI.with_borrow(Clone::clone)
}
fn edit(f: impl FnOnce(&mut View)) {
    UI.with_borrow_mut(f)
}
fn val<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn date(s: &str) -> (String, String) {
    let Ok(d) = epoch(s).and_then(local) else {
        return ("—".into(), "".into());
    };
    (
        format!("{:02}:{:02}", d.wHour, d.wMinute),
        format!("{}.{:02}.{:02}", d.wYear, d.wMonth, d.wDay),
    )
}
impl View {
    fn t(&self, k: &str) -> &'static str {
        tr(self.l, k)
    }
    fn on(&self) -> bool {
        self.data["enabled"] == true
    }
    fn due(&self) -> (String, String) {
        date(val(&self.data["schedule"], "processAtUtc"))
    }
    fn elapsed(&self) -> bool {
        self.on() && self.data["windowClosed"] == true
    }
    fn scheduled(&self) -> bool {
        self.on()
            && !self.elapsed()
            && self.data["schedule"].is_object()
            && matches!(self.data["consumeState"].as_str(), None | Some("ready"))
            // A task can be re-enabled while the saved block still stands.
            && !matches!(
                self.data["blocked"].as_str(),
                Some("CONSUME_MISSING" | "CONSUME_DISABLED")
            )
    }
    fn held(&self) -> bool {
        controller::reservation_status(&self.data) == "BLOCKED"
    }
    fn schedule_label(&self) -> &'static str {
        self.t(if self.held() {
            "onHold"
        } else if self.data["blocked"].is_string() {
            "kept"
        } else {
            "next"
        })
    }
    fn hold_summary(&self, key: &str) -> Option<String> {
        if self.data["blocked"] != key || !self.held() {
            return None;
        }
        let reason = match key {
            "ACCOUNT" | "LOGIN" => "accountCheck",
            _ => key,
        };
        Some(format!("{} · {}", self.t("onHold"), self.t(reason)))
    }
    fn cleanup_pending(&self) -> bool {
        self.data["pausePending"] == true
    }
    fn sync_issue(&self) -> Option<&'static str> {
        let issue = match self.data["syncState"].as_str()? {
            "missing" => "syncMissing",
            "disabled" => "syncDisabled",
            "unknown" => "syncUnknown",
            _ => return None,
        };
        if self.setup || !self.on() || self.data["schedule"].is_object() || self.provisional() {
            return None;
        }
        // A refresh may have recorded the very same task error. Keep unrelated
        // hard stops (account, CLI, etc.) and failed pauses in the foreground.
        let related = |code: &str| {
            matches!(
                code,
                "MISSING_TASK" | "NOT_INSTALLED" | "TASK_ACTION" | "TASK" | "SCHEDULER"
            ) || self.data["syncError"] == code
                || crate::guard::transient_sync_error(code)
        };
        if self
            .failure
            .is_some_and(|f| f.pausing() || !related(f.code))
            || self.data["blocked"]
                .as_str()
                .is_some_and(|code| !related(code))
        {
            return None;
        }
        Some(issue)
    }
    fn late(&self) -> bool {
        self.on()
            && matches!(
                self.data["reservationReason"].as_str(),
                Some(controller::TOO_LATE | controller::WAITING_FOR_PREVIOUS)
            )
            && !self.provisional()
            && (self.data["lastResult"] != "INDETERMINATE"
                || self
                    .result_expiry()
                    .is_some_and(|t| t <= self.as_of.unwrap_or_else(now)))
            && !self.data["schedule"].is_object()
    }
    fn late_hint(&self) -> String {
        let (time, _) = date(val(&self.data, "reservationReasonExpiresAtUtc"));
        if self.data["reservationReason"] == controller::WAITING_FOR_PREVIOUS {
            return format!("{} {time} · {}", self.t("expires"), self.t("auto"));
        }
        format!("{} {time} · {}", self.t("expires"), self.t("manualCheck"))
    }
    fn previous_problem(&self) -> bool {
        !self.provisional()
            && !self.elapsed()
            && !self.scheduled()
            && matches!(val(&self.data, "lastResult"), "FAILED" | "INDETERMINATE")
    }
    fn previous_hint(&self) -> String {
        format!("{} · {}", self.t("result"), self.result_line())
    }
    fn check_history(&self, key: &str) -> bool {
        // A transient refresh failure can coexist with a finished dispatch.
        // Keep the history check visible, with the refresh error in Details.
        (matches!(key, "BUSY" | "BLOCKED")
            || self.on() && (key == "waiting" || crate::guard::transient_sync_error(key)))
            && self.data["lastResult"] == "INDETERMINATE"
            && self.previous_problem()
    }
    fn removed(&self) -> bool {
        self.data["lastResult"] == "DISARMED" && self.data["lastFailureCode"] == controller::REMOVED
    }
    fn result_expiry(&self) -> Option<i64> {
        epoch(val(&self.data, "lastResultExpiresAtUtc")).ok()
    }
    fn current_removal(&self) -> bool {
        self.removed()
            && self
                .result_expiry()
                .is_none_or(|end| end > self.as_of.unwrap_or_else(now))
    }
    fn delay_at(&self) -> Option<i64> {
        if !self.on()
            || self.setup
            || self.preview
            || self.data["blocked"].is_string()
            || self.sync_issue().is_some()
            || self.elapsed()
            || self.provisional()
            || self.late()
            || (!self.scheduled() && self.data["lastResult"] == "MISSED")
        {
            return None;
        }
        // No known success time means there is no age we can safely infer.
        let last = epoch(val(&self.data, "lastSync")).ok()?;
        Some((last + 2 * SYNC_INTERVAL).max(self.sync_grace_until))
    }
    fn delayed(&self) -> bool {
        self.delay_at()
            .is_some_and(|at| self.as_of.unwrap_or_else(now) >= at)
    }
    fn pause_status(&self) -> &'static str {
        match self.data["enabled"].as_bool() {
            Some(true) => "pauseFailed",
            Some(false) if self.cleanup_pending() => "PAUSE_PENDING",
            Some(false) => "pausePartial",
            None => "pauseUnknown",
        }
    }
    fn result_line(&self) -> String {
        let code = val(&self.data, "lastFailureCode");
        let result = val(&self.data, "lastResult");
        let (key, expiry) = if self.elapsed() {
            ("pending", val(&self.data["schedule"], "expiresAtUtc"))
        } else {
            let key = match (result, code) {
                _ if self.provisional() => "pending",
                ("DISARMED", controller::REMOVED) => "removed",
                ("DISARMED", "PAUSED") => "off",
                ("NO_ACTION", "CUTOFF") => "cutoff",
                ("NO_ACTION", reason) if !matches!(reason, "" | "NOTHING_TO_RESET") => "notUsed",
                ("MISSED", _) => "pending",
                ("", _) => return "—".into(),
                _ => result,
            };
            (key, val(&self.data, "lastResultExpiresAtUtc"))
        };
        let (_, day) = date(expiry);
        if day.is_empty() {
            self.t(key).into()
        } else {
            format!("{day} · {}", self.t(key))
        }
    }
    fn previous_code(&self) -> bool {
        self.msg == "accountReady" && self.failure.is_none()
    }
    fn code_label(&self) -> &'static str {
        self.t(if self.previous_code() {
            "previousErrorCode"
        } else {
            "errorCode"
        })
    }
    fn detail_code(&self) -> Option<&str> {
        if let Some(failure) = self.failure {
            Some(failure.code)
        } else if self.msg == "accountReady" {
            self.data["blocked"].as_str()
        } else if let Some(issue) = self.sync_issue() {
            Some(match issue {
                "syncMissing" => "MISSING_TASK",
                "syncDisabled" => "TASK_ACTION",
                _ => self.data["syncError"].as_str().unwrap_or("SCHEDULER"),
            })
        } else if self.warning() {
            Some(self.effective())
        } else if !self.elapsed()
            && (matches!(val(&self.data, "lastResult"), "FAILED" | "INDETERMINATE")
                || (self.data["lastResult"] == "NO_ACTION"
                    && !matches!(
                        val(&self.data, "lastFailureCode"),
                        "" | "NOTHING_TO_RESET" | "CUTOFF"
                    )))
        {
            self.data["lastFailureCode"]
                .as_str()
                .filter(|code| !self.provisional() || *code != "UNCONFIRMED")
        } else {
            None
        }
    }
    fn effective(&self) -> &str {
        if self.busy {
            if self.progress.is_some() || self.stage == "pausing" {
                self.stage
            } else {
                "busy"
            }
        } else if let Some(issue) = self.sync_issue() {
            issue
        } else if let Some(failure) = self.failure {
            if failure.pausing() {
                self.pause_status()
            } else if failure.busy_check() && self.cleanup_pending() {
                "PAUSE_PENDING"
            } else if failure.busy_check() && self.provisional() {
                "pending"
            } else if matches!(failure.op, "check" | "doctor") && self.held() {
                // The saved block still prevents execution. Show the refresh
                // error in Details.
                val(&self.data, "blocked")
            } else {
                failure.code
            }
        } else if self.cleanup_pending() && matches!(self.msg, "" | "ok" | "PAUSE_PENDING") {
            "PAUSE_PENDING"
        } else if !self.msg.is_empty()
            && !(self.msg == "ok"
                && (self.late()
                    || self.elapsed()
                    || self.provisional()
                    || self.data["blocked"].is_string()
                    || self.delayed()
                    || (self.on() && !self.scheduled() && self.current_removal())))
        {
            self.msg
        } else if let Some(s) = self.data["blocked"].as_str() {
            s
        } else if self.setup {
            if self.data["recovered"] == true {
                if self.data["settingsOnly"] == true {
                    "restoredPaused"
                } else {
                    "recovered"
                }
            } else if self.data["recovery"] == true {
                "recoverReady"
            } else if self.data["ready"] == true && self.data["repairRunner"] == true {
                "repairRunnerTitle"
            } else if self.data["ready"] == true {
                "ok"
            } else {
                "setup"
            }
        } else if self.provisional() {
            "pending"
        } else if !self.on() {
            "off"
        } else if self.elapsed() {
            "elapsed"
        } else if self.delayed() {
            "delayed"
        } else if self.scheduled() {
            "ready"
        } else if self.late() {
            val(&self.data, "reservationReason")
        } else if self.data["lastResult"] == "MISSED" {
            "MISSED"
        } else if self.current_removal() {
            "unlisted"
        } else {
            "waiting"
        }
    }
    fn provisional(&self) -> bool {
        controller::provisional(&self.data)
    }
    fn terminal_problem(&self) -> Option<&str> {
        let result = self.data["lastResult"].as_str()?;
        (matches!(result, "FAILED" | "INDETERMINATE") && !self.provisional()).then_some(result)
    }
    fn result_key(&self, result: &str) -> Option<String> {
        if let Some(id) = self.data["lastResultJobId"].as_str() {
            return Some(id.to_owned());
        }
        // Older records have no job ID. Do not merge all undated results.
        let expiry = self.data["lastResultExpiresAtUtc"].as_str()?;
        Some(format!("{result}:{expiry}"))
    }
    fn replace_snapshot(&mut self, data: Value) {
        // Retain the outgoing terminal observation even when the window was
        // visible, or it was the initial snapshot. Enrollment can roll back.
        if let Some(key) = self.terminal_problem().and_then(|r| self.result_key(r))
            && !self.past_results.contains(&key)
        {
            std::sync::Arc::make_mut(&mut self.past_results).insert(key);
        }
        self.data = data;
    }
    fn result_notice(&self, old: &View) -> Option<&str> {
        let result = self.terminal_problem()?;
        // Disabling the policy does not recall an already dispatched request.
        if !(old.on() || old.cleanup_pending() || old.provisional())
            || !self.data["enabled"].is_boolean()
            || (result == "FAILED" && self.data["lastFailureCode"] == "CANCELLED")
            || self
                .result_key(result)
                .is_some_and(|key| self.past_results.contains(&key))
        {
            return None;
        }
        // A watcher can see just the final write. The job ID survives retirement.
        // For older records the expiry is the best available identifier.
        if old.terminal_problem().is_none() {
            return Some(result);
        }
        let same_job = match (
            old.data["lastResultJobId"].as_str(),
            self.data["lastResultJobId"].as_str(),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => {
                old.data["lastResult"] == result
                    && old.data["lastResultExpiresAtUtc"] == self.data["lastResultExpiresAtUtc"]
            }
        };
        (!same_job).then_some(result)
    }
    fn notice(&self, old: &View) -> Option<&str> {
        if let Some(result) = self.result_notice(old) {
            return Some(result);
        }
        if !self.on() || !old.on() || self.provisional() {
            return None;
        }
        let code = self.data["blocked"].as_str()?;
        if old.data["blocked"] == code
            || code == "EARLIER_TOO_LATE"
            // A write can become visible only after the command's own reread.
            || old.failure.is_some_and(|f| f.code == code)
            || crate::guard::transient_sync_error(code)
            || self
                .block_notices
                .get(code)
                .is_some_and(|when| when.elapsed().as_secs() < 24 * 60 * 60)
        {
            return None;
        }
        Some(code)
    }
    fn status_line(&self) -> String {
        match self.effective() {
            "ready" => format!("{} · {}", self.t("on"), self.t("ready")),
            "BUSY" if self.scheduled() => self.t("checkBusy").into(),
            "EARLIER_TOO_LATE" if self.scheduled() => {
                format!("{} · F5", self.t("EARLIER_TOO_LATE"))
            }
            "delayed" if self.scheduled() => format!("{} · {}", self.t("ready"), self.t("delayed")),
            "delayed" if self.previous_problem() || self.removed() => {
                format!("{} · {}", self.t("delayed"), self.check_label())
            }
            "off" if self.terminal_problem() == Some("INDETERMINATE") => {
                self.t("pausedTitle").into()
            }
            "off" => self.t("resumeHint").into(),
            "accountReady" => self.t("pausedTitle").into(),
            "pending" if !self.on() => self.t("pausedTitle").into(),
            "syncMissing" | "syncDisabled" | "syncUnknown"
                if self.terminal_problem() == Some("INDETERMINATE") =>
            {
                self.t("historyFirst").into()
            }
            "ok" if !self.setup && !self.on() => self.t("pausedTitle").into(),
            "PAUSE_PENDING" => self.t("pausedTitle").into(),
            "waiting"
            | "pending"
            | "unlisted"
            | "delayed"
            | controller::TOO_LATE
            | controller::WAITING_FOR_PREVIOUS => self.t("on").into(),
            "TIME" if self.elapsed() || self.scheduled() => self.t(self.summary_key()).into(),
            "elapsed" | "MISSED" => self.t("on").into(),
            _ if self.warning() && !self.scheduled() => self.t("attention").into(),
            // Long CLI diagnostics use the existing hold label above the time.
            key @ ("ACCOUNT" | "LOGIN") => {
                self.hold_summary(key).unwrap_or_else(|| self.t(key).into())
            }
            key => self.t(key).into(),
        }
    }
    // A clock failure blocks new syncs, yet an armed reservation is still
    // dispatched by its scheduled task. Say which of the two applies.
    fn summary_key(&self) -> &str {
        match self.effective() {
            "TIME" if self.elapsed() => "clockCheck",
            "TIME" if self.scheduled() => "TIME_KEPT",
            "elapsed" => "MISSED",
            key if self.check_history(key) => {
                if self.on() {
                    "checkHistory"
                } else {
                    "historyFirst"
                }
            }
            key => key,
        }
    }
    // lastSync is only written after a successful sync, never on failure.
    fn last_success(&self) -> String {
        let (time, day) = date(val(&self.data, "lastSync"));
        if day.is_empty() {
            self.t("never").into()
        } else {
            format!("{} {day} {time}", self.t("last"))
        }
    }
    // Title and hint for the compact view when no reservation is shown.
    fn message(&self) -> (&'static str, String) {
        let key = self.effective();
        if self.starting {
            (self.t("starting"), self.t("startHint").into())
        } else if key == "PAUSE_PENDING" {
            (self.t("cleanupTitle"), self.cleanup_hint().into())
        } else if key == "pausing" {
            (self.t(key), String::new())
        } else if key == "accountReady" {
            (self.t(key), self.t("accountStart").into())
        } else if matches!(key, "CONSUME_MISSING" | "CONSUME_DISABLED") && !self.on() {
            (self.t(key), self.t("checkSetup").into())
        } else if key == "EARLIER_TOO_LATE" && !self.on() {
            (self.t("pausedTitle"), self.t("pausedHint").into())
        } else if matches!(key, "ACCOUNT" | "LOGIN") && self.data["enabled"] == false {
            (self.t(key), self.t("accountVerify").into())
        } else if key == "ok" && self.data["enabled"] == false && !self.previous_problem() {
            (self.t("ok"), self.t("resumeHint").into())
        } else if matches!(key, controller::TOO_LATE | controller::WAITING_FOR_PREVIOUS) {
            (self.t(key), self.late_hint())
        } else if key == "TIME" && self.elapsed() {
            (self.t("clockCheck"), self.last_success())
        } else if key == "unlisted" || (key == "delayed" && self.current_removal()) {
            (self.t("unlisted"), self.t("removedHint").into())
        } else if key == "delayed" && self.removed() {
            // The lower line already explains how to refresh.
            (self.t("waiting"), self.last_success())
        } else if key == "delayed" && !self.previous_problem() {
            (
                self.t(key),
                format!("{} · {} (F5)", self.last_success(), self.check_label()),
            )
        } else if key == "QUARANTINE" && self.removed() {
            (self.t(key), self.t("reappearedHint").into())
        } else if self.warning() && !self.check_history(key) {
            let hint = if key == "TIME" {
                format!("{} · {}", self.t("waiting"), self.last_success())
            } else {
                next_step(self.l, key)
                    .unwrap_or_else(|| self.t("trouble"))
                    .into()
            };
            (self.t(key), hint)
        } else if matches!(key, "elapsed" | "MISSED") {
            let expiry = if self.elapsed() {
                val(&self.data["schedule"], "expiresAtUtc")
            } else {
                val(&self.data, "lastResultExpiresAtUtc")
            };
            let (time, day) = date(expiry);
            (
                self.t("elapsed"),
                format!("{day} {time} · {}", self.t("pending")),
            )
        } else if self.provisional() {
            (self.t("pending"), self.t("pendingHint").into())
        } else if self.previous_problem() {
            (
                self.t(
                    if !self.on() && self.data["lastResult"] == "INDETERMINATE" {
                        "historyFirst"
                    } else if !self.on() {
                        "pausedTitle"
                    } else if self.data["lastResult"] == "INDETERMINATE" {
                        "checkHistory"
                    } else {
                        "waiting"
                    },
                ),
                self.previous_hint(),
            )
        } else if self.on() {
            (self.t("waiting"), self.t("auto").into())
        } else {
            (self.t("pausedTitle"), self.t("pausedHint").into())
        }
    }
    fn cleanup_hint(&self) -> &'static str {
        if self.terminal_problem() == Some("INDETERMINATE") {
            return self.t("historyFirst");
        }
        let code = self
            .failure
            .map_or_else(|| val(&self.data, "blocked"), |f| f.code);
        match code {
            "MISSING_TASK" | "NOT_INSTALLED" | "TASK_ACTION" => self.t("checkSetup"),
            _ => self.t("cleanupHint"),
        }
    }
    // Setup has no Details area, so an unmapped code is shown as is.
    fn setup_hint(&self) -> &str {
        let key = self.effective();
        if key == "recoverReady" {
            self.t(if self.data["settingsOnly"] == true {
                "recoverExpiredHint"
            } else if self.data["schedule"].is_object() {
                "recoverJob"
            } else {
                "recoverSettings"
            })
        } else if matches!(key, "recovered" | "restoredPaused") {
            self.t("recoveredHint")
        } else if matches!(key, "MISSING_TASK" | "NOT_INSTALLED") {
            // Setup is already open. Do not send the user back to setup.
            self.t("checkTaskFolder")
        } else if key == "TASK_ACTION" {
            // A different command cannot be repaired from setup.
            key
        } else if matches!(key, "ACCOUNT" | "LOGIN") {
            self.t("accountSetup")
        } else if self.warning() {
            next_step(self.l, key).unwrap_or(key)
        } else if self.runner_note().is_some() {
            self.t(match self.data["consumeState"].as_str() {
                Some("missing") => "CONSUME_MISSING",
                Some("disabled") => "CONSUME_DISABLED",
                _ => "runnerOnly",
            })
        } else if self.data["migration"] == true || key == "repairRunnerTitle" {
            self.t(match self.data["repair"].as_str() {
                Some("missing") => "repairMissing",
                Some("disabled") => "repairDisabled",
                _ if key == "repairRunnerTitle" => "repairRunner",
                _ => "keep",
            })
        } else {
            self.t("new")
        }
    }
    fn runner_note(&self) -> Option<&'static str> {
        if self.data["runnerOnly"] != true || self.effective() != "repairRunnerTitle" {
            return None;
        }
        Some(self.t(match self.data["syncState"].as_str() {
            Some("disabled") => "runnerSyncDisabled",
            Some("missing") => "runnerSyncMissing",
            _ => "runnerNoSync",
        }))
    }
    fn setup_action(&self) -> &'static str {
        if self.data["recovery"] == true && self.data["token"].is_string() {
            if self.data["settingsOnly"] == true {
                "recoverPaused"
            } else {
                "recover"
            }
        } else if self.data["interrupted"] == true || self.msg == "MIGRATION" {
            "checkRecovery"
        } else if self.data["ready"] == true {
            "install"
        } else {
            "preflight"
        }
    }
    fn primary(&self) -> &'static str {
        self.t(if self.setup {
            match self.setup_action() {
                "install" if self.data["runnerOnly"] == true => "restoreRunner",
                "install" if self.data["migration"] == true => "update",
                "preflight" => "retry",
                key => key,
            }
        } else if self.on() {
            "pause"
        } else {
            "start"
        })
    }
    fn caption(&self) -> String {
        format!(
            "Codex {}",
            self.t(if self.setup { "installer" } else { "title" })
        )
    }
    fn check_label(&self) -> &'static str {
        self.t(if self.cleanup_pending() {
            "finishPause"
        } else if self.on() {
            "check"
        } else {
            "statusCheck"
        })
    }
    fn warning(&self) -> bool {
        !self.busy
            && !matches!(
                self.effective(),
                "ok" | "ready"
                    | "accountReady"
                    | "unlisted"
                    | "delayed"
                    | "waiting"
                    | controller::TOO_LATE
                    | controller::WAITING_FOR_PREVIOUS
                    | "off"
                    | "PAUSE_PENDING"
                    | "repairRunnerTitle"
                    | "setup"
                    | "pending"
                    | "elapsed"
                    | "MISSED"
                    | "recoverReady"
                    | "recovered"
                    | "restoredPaused"
            )
    }
    fn pause_action(&self, key: &str) -> bool {
        self.on() && matches!(key, "pauseFailed" | "CONSUME_MISSING" | "CONSUME_DISABLED")
    }
    fn emphasized(&self, id: u32) -> bool {
        let key = self.effective();
        if matches!(key, "syncMissing" | "syncDisabled" | "pending") {
            // Neither button repairs sync or confirms a pending result.
            false
        } else if self.setup || self.pause_action(key) {
            id == 2
        } else if self.warning() || self.cleanup_pending() || key == "delayed" {
            id == 1
        } else {
            self.data["enabled"] == false && self.data["lastResult"] != "INDETERMINATE" && id == 2
        }
    }
    fn height(&self) -> i32 {
        self.slide
            .map_or_else(|| self.target(), |slide| slide.current)
    }
    fn showing_details(&self) -> bool {
        self.details || self.slide.is_some()
    }
    fn content_height(&self) -> i32 {
        if self.setup {
            200
        } else if self.details {
            EXPANDED
        } else {
            COMPACT
        }
    }
    fn target(&self) -> i32 {
        if self.room > 0 {
            self.content_height().min(self.room)
        } else {
            self.content_height()
        }
    }
    fn client_scale(&self) -> i32 {
        self.width_scale.unwrap_or(self.scale)
    }
    fn px(&self, x: i32) -> i32 {
        // Scrolled controls can have negative origins.
        (x * self.client_scale() + 48).div_euclid(96)
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
    // Keep scrolling and MoveWindow on the same independently rounded origin and size.
    fn button_rect(&self, id: i32) -> Option<RECT> {
        let (x, y, w, h) = match id {
            1 => (18, self.main_y(), 203, 43),
            2 => (231, self.main_y(), 203, 43),
            3 if self.setup => (18, 83, 145, 31),
            8 if self.setup => (163, 83, 126, 31),
            6 if self.setup => (289, 83, 145, 31),
            3 => (321, 142, 112, 34),
            _ if self.setup || !self.showing_details() => return None,
            4 => (18, 390, 203, DETAIL_H),
            5 => (231, 390, 203, DETAIL_H),
            8 => (12, MORE_Y, 128, DETAIL_H),
            6 => (140, MORE_Y, 148, DETAIL_H),
            7 => (288, MORE_Y, 146, DETAIL_H),
            _ => return None,
        };
        let offset = if self.setup || id < 4 {
            self.header_offset()
        } else {
            self.detail_offset()
        };
        let left = self.px(x);
        let top = self.px(y - offset);
        Some(RECT {
            left,
            top,
            right: left + self.px(w),
            bottom: top + self.px(h),
        })
    }
    fn tooltip(&self) -> String {
        let key = self.summary_key();
        let hold = self.hold_summary(key);
        let mut tip = if let Some(summary) = &hold {
            format!("Codex · {summary}")
        } else if key == "delayed"
            && !self.scheduled()
            && (self.previous_problem() || self.removed())
        {
            format!("Codex · {}", self.status_line())
        } else if self.data["enabled"] == false
            && !matches!(key, "off" | "pausePartial" | "PAUSE_PENDING")
        {
            format!("Codex · {} · {}", self.t("off"), self.t(key))
        } else {
            format!("Codex · {}", self.t(key))
        };
        if self.scheduled() {
            let (time, day) = self.due();
            if key == "delayed" {
                tip.push_str(&format!(" · {}", self.t("ready")));
            }
            if self.data["blocked"].is_string() && key != "TIME_KEPT" && hold.is_none() {
                tip.push_str(&format!(" · {}", self.schedule_label()));
            }
            tip.push_str(&format!(" · {day} {time}"));
        } else if matches!(key, controller::TOO_LATE | controller::WAITING_FOR_PREVIOUS) {
            tip.push_str(&format!(" · {}", self.late_hint()));
        } else if key == "delayed" && self.current_removal() {
            tip.push_str(&format!(" · {}", self.t("unlisted")));
        } else if self.previous_problem() && !self.busy {
            tip.push_str(&format!(" · {}", self.previous_hint()));
            if self.sync_issue().is_some() && self.data["lastResult"] == "INDETERMINATE" {
                tip.push_str(&format!(" · {}", self.t("historyFirst")));
            }
        }
        tip
    }
}
#[derive(Clone, Copy)]
struct Colors {
    bg: u32,
    fg: u32,
    sub: u32,
    line: u32,
    accent: u32,
    white: u32,
    good: u32,
    warn: u32,
    dark: bool,
    edge: u32,
    contrast_disabled: Option<u32>,
}
impl Colors {
    // Fill, outline, text and outline style. A custom contrast theme may use
    // the same color for disabled text and normal text, or even the background.
    fn button(&self, id: u32, primary: bool, off: bool, down: bool) -> (u32, u32, u32, i32) {
        if let Some(gray) = self.contrast_disabled {
            if off {
                let ink = if gray == self.bg { self.fg } else { gray };
                return (self.bg, ink, ink, PS_DASH);
            }
            if down || primary {
                return (self.accent, self.accent, self.white, PS_SOLID);
            }
        }
        let primary = primary && !off;
        let fill = if down || off {
            self.line
        } else if primary {
            self.accent
        } else {
            self.bg
        };
        let border = if primary || id >= 3 || off {
            fill
        } else {
            self.edge
        };
        let ink = if off || id == 7 {
            self.sub
        } else if primary && fill == self.accent {
            self.white
        } else {
            self.fg
        };
        (fill, border, ink, PS_SOLID)
    }
}
fn rgb(c: u32) -> u32 {
    c.swap_bytes() >> 8
}
unsafe fn high_contrast() -> bool {
    let mut hc: HIGHCONTRASTW = std::mem::zeroed();
    hc.cbSize = size_of_val(&hc) as _;
    let ok = SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        hc.cbSize,
        (&mut hc as *mut HIGHCONTRASTW).cast(),
        0,
    );
    ok == 0 || hc.dwFlags & HCF_HIGHCONTRASTON != 0
}
thread_local! { static PALETTE: std::cell::Cell<Option<Colors>> = const { std::cell::Cell::new(None) }; }
unsafe fn colors() -> Colors {
    PALETTE.with(|p| {
        p.get().unwrap_or_else(|| {
            let c = read_colors();
            p.set(Some(c));
            c
        })
    })
}
unsafe fn read_colors() -> Colors {
    if high_contrast() {
        let fg = GetSysColor(COLOR_WINDOWTEXT);
        return Colors {
            bg: GetSysColor(COLOR_WINDOW),
            fg,
            sub: fg,
            line: fg,
            accent: GetSysColor(COLOR_HIGHLIGHT),
            white: GetSysColor(COLOR_HIGHLIGHTTEXT),
            good: fg,
            warn: fg,
            dark: false,
            edge: fg,
            contrast_disabled: Some(GetSysColor(COLOR_GRAYTEXT)),
        };
    }
    let mut light = 1u32;
    let mut len = 4;
    RegGetValueW(
        HKEY_CURRENT_USER,
        wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
        wide("AppsUseLightTheme").as_ptr(),
        RRF_RT_REG_DWORD,
        null_mut(),
        (&mut light as *mut u32).cast(),
        &mut len,
    );
    if light == 0 {
        Colors {
            bg: rgb(0x202020),
            fg: rgb(0xf5f5f5),
            sub: rgb(0xbdbdbd),
            line: rgb(0x383838),
            edge: rgb(0x696969),
            accent: rgb(0xf4f4f4),
            white: rgb(0x191919),
            good: rgb(0x66dbbc),
            warn: rgb(0xffb45a),
            dark: true,
            contrast_disabled: None,
        }
    } else {
        Colors {
            bg: rgb(0xffffff),
            fg: rgb(0x202020),
            sub: rgb(0x616161),
            line: rgb(0xe8e8e8),
            edge: rgb(0xbcbcbc),
            accent: rgb(0x202020),
            white: rgb(0xffffff),
            good: rgb(0x00785b),
            warn: rgb(0xa84d16),
            dark: false,
            contrast_disabled: None,
        }
    }
}
unsafe fn shape(dc: HDC, r: RECT, fill: u32, border: u32, radius: i32, style: i32) {
    let b = CreateSolidBrush(fill);
    let p = CreatePen(style, 1, border);
    SetBkMode(dc, TRANSPARENT as i32);
    let ob = SelectObject(dc, b);
    let op = SelectObject(dc, p);
    RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(dc, op);
    SelectObject(dc, ob);
    DeleteObject(b);
    DeleteObject(p);
}
unsafe fn label(dc: HDC, mut r: RECT, s: &str, height: i32, bold: bool, color: u32, align: u32) {
    let f = CreateFontW(
        -height,
        0,
        0,
        0,
        if bold { 600 } else { 400 },
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        wide("Segoe UI").as_ptr(),
    );
    let prev = SelectObject(dc, f);
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    DrawTextW(
        dc,
        wide(s).as_ptr(),
        -1,
        &mut r,
        DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | align,
    );
    SelectObject(dc, prev);
    DeleteObject(f);
}
// Compute circular coverage only inside each tiny indicator's physical bounds.
fn coverage(x: i32, y: i32, d: i32) -> u32 {
    let dx = (2 * x + 1 - d) as f64;
    let dy = (2 * y + 1 - d) as f64;
    (((d as f64 - dx.hypot(dy) + 1.) * 0.5).clamp(0., 1.) * 255.).round() as u32
}
fn mix(a: u32, b: u32, alpha: u32) -> u32 {
    let mut out = 0;
    for shift in [0, 8, 16] {
        let x = (a >> shift) & 255;
        let y = (b >> shift) & 255;
        out |= ((x * (255 - alpha) + y * alpha + 127) / 255) << shift;
    }
    out
}
unsafe fn dot(dc: HDC, s: &View, x: i32, y: i32, fg: u32, bg: u32) {
    let d = s.px(8);
    for dy in 0..d {
        for dx in 0..d {
            SetPixelV(
                dc,
                s.px(x) + dx,
                s.px(y) + dy,
                mix(bg, fg, coverage(dx, dy, d)),
            );
        }
    }
}
fn strip(s: &View) -> RECT {
    s.rect(18, 178 - s.header_offset(), 416, 3)
}
// A moving segment signals activity, never a fabricated percentage.
fn segment(ms: u128) -> i32 {
    let t = (ms % 2000) as f64 / 1000.0;
    (156.0 * (1.0 - (std::f64::consts::PI * t).cos())).round() as i32
}
unsafe fn progress_strip(dst: HDC, s: &View, c: &Colors) {
    let Some(start) = s.progress else { return };
    let area = strip(s);
    let width = area.right - area.left;
    let height = area.bottom - area.top;
    let dc = CreateCompatibleDC(dst);
    let bmp = CreateCompatibleBitmap(dst, width, height);
    let old = SelectObject(dc, bmp);
    let offset = if s.moving {
        segment(start.elapsed().as_millis())
    } else {
        156
    };
    for (x, w, color) in [(0, 416, c.line), (offset, 104, c.accent)] {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &s.rect(x, 0, w, 3), brush);
        DeleteObject(brush);
    }
    BitBlt(dst, area.left, area.top, width, height, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
}
unsafe fn paint(hwnd: HWND, s: &View) {
    let mut ps = std::mem::zeroed();
    let dst = BeginPaint(hwnd, &mut ps);
    let c = colors();
    if s.progress.is_some()
        && ps.rcPaint.top >= strip(s).top
        && ps.rcPaint.bottom <= strip(s).bottom
        && ps.rcPaint.left >= strip(s).left
        && ps.rcPaint.right <= strip(s).right
    {
        progress_strip(dst, s, &c);
        EndPaint(hwnd, &ps);
        return;
    }
    paint_client(hwnd, s, dst, ps.rcPaint, c);
    EndPaint(hwnd, &ps);
}
unsafe fn paint_client(hwnd: HWND, s: &View, dst: HDC, dirty: RECT, c: Colors) {
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut r);
    let dc = CreateCompatibleDC(dst);
    let bmp = CreateCompatibleBitmap(dst, r.right, r.bottom);
    let prev = SelectObject(dc, bmp);
    let bg = CreateSolidBrush(c.bg);
    FillRect(dc, &r, bg);
    DeleteObject(bg);
    let header = s.header_offset();
    let rect = |x, y, w, h| s.rect(x, y - header, w, h);
    let txt = |x, y, w, h, v: &str, size, bold, col, align| {
        label(dc, rect(x, y, w, h), v, s.px(size), bold, col, align)
    };
    let block = |x, y, w, h, col| shape(dc, rect(x, y, w, h), col, col, s.px(h), PS_SOLID);
    let key = s.effective();
    let warn = s.warning();
    // Setup text belongs to the status control, see draw_control.
    if !s.setup {
        let scheduled = s.scheduled();
        if scheduled {
            let (start, day) = s.due();
            let (end, expires) = date(val(&s.data["schedule"], "expiresAtUtc"));
            let held = s.held();
            let ink = if held { c.sub } else { c.fg };
            txt(
                26,
                23,
                157,
                22,
                s.schedule_label(),
                14,
                held,
                if held { c.warn } else { c.sub },
                0,
            );
            txt(268, 23, 158, 22, s.t("expires"), 14, false, c.sub, DT_RIGHT);
            txt(24, 44, 151, 53, &start, 41, true, ink, 0);
            txt(278, 51, 149, 46, &end, 31, true, ink, DT_RIGHT);
            txt(27, 102, 159, 21, &day, 14, false, c.sub, 0);
            txt(267, 102, 159, 21, &expires, 14, false, c.sub, DT_RIGHT);
            block(189, 84, 74, 2, c.line);
            txt(
                159,
                51,
                134,
                23,
                if held { "" } else { s.t("minutes") },
                13,
                false,
                c.sub,
                DT_CENTER,
            );
        } else {
            let (title, hint) = s.message();
            txt(
                12,
                40,
                428,
                35,
                title,
                if warn { 18 } else { 22 },
                true,
                if warn { c.warn } else { c.fg },
                DT_CENTER,
            );
            txt(12, 81, 428, 26, &hint, 14, false, c.sub, DT_CENTER);
        }
        if s.showing_details() {
            let top = s.detail_top();
            let offset = s.detail_offset() - header;
            block(22, top - 1, 408, 1, c.line);
            let saved = SaveDC(dc);
            IntersectClipRect(dc, 0, s.px(top - header), r.right, r.bottom);
            for (idx, (k, v)) in s.detail_rows().iter().enumerate() {
                let y = 261 + idx as i32 * 25 - offset;
                if scheduled
                    && idx == 3
                    && let Some(hint) = next_step(s.l, key)
                {
                    txt(26, y, 402, 24, hint, 14, false, c.fg, 0);
                    continue;
                }
                let split = if idx == 1 { 134 } else { 172 };
                txt(26, y, split - 30, 24, k, 14, false, c.sub, 0);
                txt(split, y, 426 - split, 24, v, 14, true, c.fg, DT_RIGHT);
            }
            if let Some(code) = s.detail_code() {
                let y = 361 - offset;
                txt(26, y, 142, 24, s.code_label(), 14, false, c.sub, 0);
                let color = if s.previous_code() { c.sub } else { c.warn };
                txt(172, y, 254, 24, code, 14, true, color, DT_RIGHT);
            }
            RestoreDC(dc, saved);
        }
    }
    progress_strip(dc, s, &c);
    BitBlt(
        dst,
        dirty.left,
        dirty.top,
        dirty.right - dirty.left,
        dirty.bottom - dirty.top,
        dc,
        dirty.left,
        dirty.top,
        SRCCOPY,
    );
    SelectObject(dc, prev);
    DeleteObject(bmp);
    DeleteDC(dc);
}
unsafe fn draw_control(d: &DRAWITEMSTRUCT, s: &View) {
    let c = colors();
    let id = d.CtlID;
    let dc = CreateCompatibleDC(d.hDC);
    let bitmap = CreateCompatibleBitmap(d.hDC, d.rcItem.right, d.rcItem.bottom);
    let previous = SelectObject(dc, bitmap);
    if id == STATUS as u32 {
        let tone = match s.effective() {
            "ready" | "ok" | "recovered" | "recoverReady" | "restoredPaused"
            | "repairRunnerTitle" => c.good,
            "delayed" => c.warn,
            _ if s.warning() => c.warn,
            _ => c.sub,
        };
        let brush = CreateSolidBrush(c.bg);
        FillRect(dc, &d.rcItem, brush);
        DeleteObject(brush);
        if s.setup {
            let title = s.t(s.effective());
            label(dc, s.rect(0, 0, 402, 25), title, s.px(17), true, tone, 0);
            let hint = s.setup_hint();
            label(dc, s.rect(0, 29, 402, 22), hint, s.px(14), false, c.sub, 0);
            if let Some(note) = s.runner_note() {
                label(dc, s.rect(0, 51, 402, 22), note, s.px(14), false, c.sub, 0);
            }
        } else {
            dot(
                dc,
                s,
                4,
                12,
                if s.progress.is_some() { c.accent } else { tone },
                c.bg,
            );
            label(
                dc,
                s.rect(21, 2, 280, 27),
                &s.status_line(),
                s.px(14),
                true,
                tone,
                0,
            );
        }
    } else {
        let off = d.itemState & ODS_DISABLED != 0;
        let down = d.itemState & ODS_SELECTED != 0;
        let (fill, border, col, style) = c.button(id, s.emphasized(id), off, down);
        let b = CreateSolidBrush(c.bg);
        FillRect(dc, &d.rcItem, b);
        DeleteObject(b);
        shape(dc, d.rcItem, fill, border, s.px(12), style);
        let mut buf = [0; 100];
        let n = GetWindowTextW(d.hwndItem, buf.as_mut_ptr(), 100);
        {
            let mut area = d.rcItem;
            if id == 3 && !s.setup {
                area.right -= s.px(16);
                let cx = area.right + s.px(2);
                let cy = area.bottom / 2;
                let pen = CreatePen(PS_SOLID, s.px(2), col);
                let prev = SelectObject(dc, pen);
                let dy = if s.details { -s.px(2) } else { s.px(2) };
                MoveToEx(dc, cx - s.px(5), cy - dy, null_mut());
                LineTo(dc, cx, cy + dy);
                LineTo(dc, cx + s.px(5), cy - dy);
                SelectObject(dc, prev);
                DeleteObject(pen);
            }
            label(
                dc,
                area,
                &String::from_utf16_lossy(&buf[..n as usize]),
                s.px(14),
                id < 3,
                col,
                DT_CENTER,
            );
        }
        if d.itemState & ODS_FOCUS != 0
            && SendMessageW(d.hwndItem, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0
        {
            let mut focus = d.rcItem;
            InflateRect(&mut focus, -s.px(4), -s.px(4));
            DrawFocusRect(dc, &focus);
        }
    }
    BitBlt(
        d.hDC,
        0,
        0,
        d.rcItem.right,
        d.rcItem.bottom,
        dc,
        0,
        0,
        SRCCOPY,
    );
    SelectObject(dc, previous);
    DeleteObject(bitmap);
    DeleteDC(dc);
}
unsafe fn resize(h: HWND, s: &View, work: Option<RECT>) {
    if IsIconic(h) != 0 {
        return;
    }
    let mut r = s.rect(0, 0, W, s.height());
    AdjustWindowRectExForDpi(&mut r, STYLE, 0, 0, s.scale as _);
    let mut bounds: RECT = std::mem::zeroed();
    if GetWindowRect(h, &mut bounds) == 0 {
        return;
    }
    let width = r.right - r.left;
    let height = r.bottom - r.top;
    let x = work
        .filter(|_| s.width_scale.is_some())
        .map_or(bounds.left, |area| {
            access::fit_left(bounds.left, width, area)
        });
    // A notification can reopen an already expanded window at the taskbar.
    // Check its position even if the frame has exactly the requested size.
    let y = work
        .filter(|_| (s.details && !s.setup) || s.whole_page())
        .map_or(bounds.top, |area| access::fit_top(bounds.top, height, area));
    if bounds.left == x
        && bounds.top == y
        && bounds.right.saturating_sub(bounds.left) == width
        && bounds.bottom.saturating_sub(bounds.top) == height
    {
        return;
    }
    SetWindowPos(
        h,
        null_mut(),
        x,
        y,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
}
unsafe fn theme(h: HWND) {
    let dark = colors().dark as i32;
    DwmSetWindowAttribute(h, 20, (&dark as *const i32).cast(), 4);
}
// A native static exposes the painted text to accessibility clients.
unsafe fn update_status(h: HWND, s: &View) {
    let ctl = GetDlgItem(h, STATUS);
    access::set_text(ctl, &s.spoken());
    InvalidateRect(ctl, null(), 0);
}
// Restoring the window needs a full refresh and the same work-area fit as
// opening Details. A passive refresh must preserve deliberate placement.
enum Layout {
    Refresh,
    Fit,
    Toggle,
    Scroll,
}
unsafe fn layout(h: HWND) {
    layout_controls(h, Layout::Refresh)
}
unsafe fn fit_window(h: HWND) {
    layout_controls(h, Layout::Fit);
    access::ensure_reachable(h);
    access::reveal(h);
}
unsafe fn layout_controls(h: HWND, mode: Layout) {
    let scrolling = matches!(mode, Layout::Scroll);
    let s = if scrolling {
        view()
    } else {
        let work = access::work_area(h);
        let (scale, previous, old_width) = UI.with_borrow(|s| (s.scale, s.room, s.width_scale));
        let (room, width_scale) = access::available(work, scale);
        edit(|v| {
            v.room = room;
            v.width_scale = width_scale;
            v.clamp_scroll();
        });
        let s = view();
        let fit = !matches!(mode, Layout::Refresh)
            || old_width != width_scale
            || (previous != room && s.whole_page());
        resize(h, &s, work.filter(|_| fit));
        s
    };
    let first = match mode {
        Layout::Toggle if !s.whole_page() => 3,
        Layout::Scroll if !s.whole_page() => 4,
        _ => 1,
    };
    let header = s.header_offset();
    let status = GetDlgItem(h, STATUS);
    if matches!(mode, Layout::Toggle) && !s.whole_page() {
        access::set_text(status, &s.spoken());
    } else if !scrolling || s.whole_page() {
        let (x, y, w, ht) = if s.setup && s.runner_note().is_some() {
            (26, 5, 402, 73)
        } else if s.setup {
            (26, 17, 402, 51)
        } else {
            (20, 144, 301, 31)
        };
        MoveWindow(status, s.px(x), s.px(y - header), s.px(w), s.px(ht), 0);
        if !scrolling {
            update_status(h, &s);
            ShowWindow(status, SW_SHOWNA);
        }
    }
    for i in first..=LAST_BUTTON {
        let ctl = GetDlgItem(h, i);
        if ctl.is_null() {
            continue;
        }
        let focused = GetFocus() == ctl;
        if let Some(r) = s.button_rect(i) {
            MoveWindow(ctl, r.left, r.top, r.right - r.left, r.bottom - r.top, 0);
            if i >= 4 && !s.setup {
                access::clip(ctl, &s, r);
            }
            if scrolling {
                continue;
            }
            let t = match i {
                1 if s.setup => s.t("cancel"),
                1 => s.check_label(),
                2 => s.primary(),
                3 if s.setup => s.t("help"),
                3 => s.t(if s.details { "hide" } else { "details" }),
                4 => s.t("doctor"),
                5 => s.t("logs"),
                6 => s.t("lang"),
                7 => s.t("remove"),
                8 => s.t("guide"),
                _ => unreachable!(),
            };
            access::set_text(ctl, t);
            let available = (!s.busy || matches!(i, 3 | 5 | 6 | 8))
                && (i != 2 || s.setup || s.data["enabled"].is_boolean());
            EnableWindow(ctl, available as _);
            if focused && !available {
                access::park(h, i);
            }
            if i >= 4 {
                let style = GetWindowLongW(ctl, GWL_STYLE) as u32;
                let desired = if s.slide.is_some() {
                    style & !WS_TABSTOP
                } else {
                    style | WS_TABSTOP
                };
                if style != desired {
                    SetWindowLongW(ctl, GWL_STYLE, desired as _);
                }
            }
            ShowWindow(ctl, SW_SHOWNA);
        } else {
            ShowWindow(ctl, SW_HIDE);
            if focused {
                access::park(h, i);
            }
        }
    }
    access::scrollbar(h, &s);
    access::restore(h);
    if matches!(mode, Layout::Toggle | Layout::Scroll) {
        if !scrolling {
            InvalidateRect(GetDlgItem(h, 3), null(), 0);
        }
        let start = (s.scroll_top() - 2).max(0);
        let band = s.rect(0, start, W, EXPANDED - start);
        RedrawWindow(
            h,
            &band,
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE | RDW_UPDATENOW,
        );
        return;
    }
    RedrawWindow(
        h,
        null(),
        null_mut(),
        RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE,
    );
}
fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (to, ch) in dst[..n].iter_mut().zip(s.encode_utf16()) {
        *to = ch
    }
}
unsafe fn tray(h: HWND, remove: bool, notice: Option<&str>) -> bool {
    let s = view();
    if s.setup || s.preview {
        return false;
    }
    let mut n: NOTIFYICONDATAW = std::mem::zeroed();
    n.cbSize = size_of_val(&n) as _;
    n.hWnd = h;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    n.uCallbackMessage = ICON;
    n.hIcon = clock_icon(GetDpiForSystem(), true);
    copy_wide(&mut n.szTip, &s.tooltip());
    let ok = send_icon(&mut n, s.icon, remove, notice, |mode, icon| {
        Shell_NotifyIconW(mode, icon) != 0
    });
    edit(|v| v.icon = ok && !remove);
    ok
}
unsafe fn popup(h: HWND, langs: bool) {
    if !langs {
        refresh();
    }
    let s = view();
    let m = CreatePopupMenu();
    if langs {
        for (i, n) in NAMES.iter().enumerate() {
            AppendMenuW(
                m,
                if i == s.pref { MF_CHECKED } else { MF_STRING },
                20 + i,
                wide(if i == 0 { s.t("system") } else { n }).as_ptr(),
            );
        }
    } else {
        if let Some(status) = s.tray_status() {
            AppendMenuW(m, MF_GRAYED, 0, wide(&status).as_ptr());
            AppendMenuW(m, MF_SEPARATOR, 0, null());
        }
        for (i, t) in [
            (10, s.t("open")),
            (8, s.t("guide")),
            (
                if s.cleanup_pending() {
                    TRAY_CLEANUP
                } else {
                    TRAY_CHECK
                },
                s.check_label(),
            ),
            (if s.on() { TRAY_PAUSE } else { TRAY_ENABLE }, s.primary()),
            (11, s.t("exit")),
        ] {
            AppendMenuW(
                m,
                if (s.busy && !matches!(i, 8 | 10))
                    || (matches!(i, TRAY_PAUSE | TRAY_ENABLE) && !s.data["enabled"].is_boolean())
                {
                    MF_GRAYED
                } else {
                    MF_STRING
                },
                i,
                wide(&s.tray_label(i, t)).as_ptr(),
            );
        }
    }
    let mut pt = POINT { x: 0, y: 0 };
    if langs {
        // Open below the button, also when it was pressed from the keyboard.
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(GetDlgItem(h, 6), &mut r);
        pt = POINT {
            x: r.left,
            y: r.bottom,
        };
    } else {
        GetCursorPos(&mut pt);
    }
    SetForegroundWindow(h);
    TrackPopupMenu(m, TPM_RIGHTBUTTON, pt.x, pt.y, 0, h, null());
    DestroyMenu(m);
    PostMessageW(h, WM_NULL, 0, 0);
}
thread_local! {static TIPS:RefCell<(HWND,Vec<u16>)>=const{RefCell::new((null_mut(),Vec::new()))};}
unsafe fn refresh_tip(h: HWND) {
    if view().setup {
        return;
    }
    let mut tip = CreateWindowExW(
        WS_EX_TOPMOST,
        TOOLTIPS_CLASSW,
        null(),
        WS_POPUP | TTS_ALWAYSTIP,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        h,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if tip.is_null() {
        return;
    }
    let s = view();
    let mut value = wide(if s.cleanup_pending() {
        s.cleanup_hint()
    } else {
        s.t("checkTip")
    });
    let mut info: TTTOOLINFOW = std::mem::zeroed();
    info.cbSize = size_of_val(&info) as _;
    info.hwnd = h;
    info.uId = GetDlgItem(h, 1) as _;
    info.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
    info.lpszText = value.as_mut_ptr();
    SendMessageW(tip, TTM_SETMAXTIPWIDTH, 0, view().px(320) as _);
    let old = TIPS.with_borrow_mut(|v| std::mem::replace(v, (null_mut(), Vec::new())));
    if !old.0.is_null() {
        DestroyWindow(old.0);
    }
    if SendMessageW(tip, TTM_ADDTOOLW, 0, (&info as *const TTTOOLINFOW) as _) == 0 {
        DestroyWindow(tip);
        tip = null_mut();
    }
    TIPS.with_borrow_mut(|v| *v = (tip, value));
}
unsafe fn animate_progress(h: HWND, visible: bool) {
    let running = visible
        && UI.with_borrow(|s| s.progress.is_some())
        && animations_enabled()
        && SetTimer(h, PROGRESS_TIMER, 33, None) != 0;
    if !running {
        KillTimer(h, PROGRESS_TIMER);
    }
    edit(|s| s.moving = running);
}
impl View {
    fn refresh_op(&self) -> &'static str {
        if self.cleanup_pending() {
            "finishPause"
        } else {
            "check"
        }
    }
    fn begin_command(&mut self, op: &'static str) -> bool {
        if self.busy || self.preview {
            return false;
        }
        self.busy = true;
        self.failure = None;
        self.progress = matches!(op, "check" | "enable").then(Instant::now);
        self.starting = op == "enable";
        self.stage = if matches!(op, "pause" | "finishPause") {
            "pausing"
        } else if self.starting {
            "verifying"
        } else if !self.on() {
            "busy"
        } else {
            "checking"
        };
        self.msg = "";
        true
    }
    fn end_command(&mut self, result: &R<Value>) {
        self.busy = false;
        self.progress = None;
        self.starting = false;
        if self.setup {
            self.msg = result.as_ref().err().copied().unwrap_or("");
        }
    }
}
fn notify(h: HWND, message: u32) -> bool {
    // A full posted-message queue need not block delivery. Both calls are
    // asynchronous from the worker, and neither carries the payload.
    unsafe { PostMessageW(h, message, 0, 0) != 0 || SendNotifyMessageW(h, message, 0, 0) != 0 }
}
unsafe fn worker(h: HWND, op: &'static str) {
    let s = view();
    if !UI.with_borrow_mut(|v| v.begin_command(op)) {
        return;
    }
    if !s.setup {
        UPDATES.begin_command();
    }
    animate_progress(h, IsWindowVisible(h) != 0 && IsIconic(h) == 0);
    if matches!(op, "pause" | "finishPause") {
        tray(h, false, None);
    }
    layout(h);
    UpdateWindow(h);
    let hwnd = h as usize;
    std::thread::spawn(move || {
        let r = match op {
            "install" => crate::install::apply_preview(s.data["runnerOnly"] == true),
            "finishPause" => controller::finish_pending().map(|()| Value::Null),
            "check" | "doctor"
                if s.data["enabled"] == false
                    && matches!(s.data["blocked"].as_str(), Some("ACCOUNT" | "LOGIN")) =>
            {
                controller::diagnose_with(op == "check", tray::paused_block)
            }
            "checkRecovery" => crate::install::check_recovery(),
            "recover" => text(&s.data, "token").and_then(|token| {
                crate::install::recover(Some(token))?;
                Ok(json!({"recovered":true}))
            }),
            "recoverPaused" => text(&s.data, "token").and_then(|token| {
                crate::install::recover_settings(token)?;
                Ok(json!({"recovered":true,"settingsOnly":true}))
            }),
            _ => crate::command(&[op], &|stage| {
                PostMessageW(hwnd as _, STAGE, stage as usize, 0);
            }),
        };
        UPDATES.complete(op, r, s.setup, read_view, || notify(hwnd as _, DONE));
    });
}
fn read_view() -> Value {
    controller::status().unwrap_or_else(|e| json!({"blocked":e}))
}

#[test]
fn file_only_restore_shows_a_missing_or_disabled_reservation() {
    for l in 0..5 {
        for (state, code) in [
            ("missing", "CONSUME_MISSING"),
            ("disabled", "CONSUME_DISABLED"),
        ] {
            let mut s = View {
                l,
                setup: true,
                data: json!({"ready":true,"runnerOnly":true,"repairRunner":true,
                    "syncState":"disabled","consumeState":state}),
                ..View::default()
            };
            assert_eq!(s.setup_hint(), tr(l, code));
            assert_eq!(s.runner_note(), Some(tr(l, "runnerSyncDisabled")));
            assert_eq!(s.primary(), tr(l, "restoreRunner"));
            s.setup = false;
            s.data = sample();
            s.data["blocked"] = json!(code);
            s.data["consumeState"] = json!(state);
            assert!(!s.scheduled() && s.warning());
            assert!(s.emphasized(2) && !s.emphasized(1));
            assert_eq!(s.message(), (tr(l, code), tr(l, "checkReservation").into()));
            assert!(!s.spoken().contains(&s.due().0));
            assert!(s.tooltip().contains(tr(l, code)));
        }
    }
}
// The desktop shell starts around logon. Allow its first sync interval, without
// restarting the grace period every time the user opens the manager.
unsafe fn logon_grace(at: i64) -> i64 {
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let mut pid = 0;
    if GetWindowThreadProcessId(GetShellWindow(), &mut pid) == 0 {
        return at + SYNC_INTERVAL;
    }
    let shell = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if shell.is_null() {
        return at + SYNC_INTERVAL;
    }
    let mut times: [FILETIME; 4] = std::mem::zeroed();
    let [created, exit, kernel, user] = &mut times;
    let ok = GetProcessTimes(shell, created, exit, kernel, user);
    CloseHandle(shell);
    if ok == 0 {
        return at + SYNC_INTERVAL;
    }
    let ticks = (i64::from(created.dwHighDateTime) << 32) | i64::from(created.dwLowDateTime);
    let started = ticks / 10_000_000 - 11_644_473_600;
    started.min(at) + SYNC_INTERVAL
}
impl View {
    fn display_deadline(&self) -> Option<i64> {
        let cutoff = if self.on() && !self.elapsed() && self.data["schedule"].is_object() {
            epoch(val(&self.data["schedule"], "cutoffAtUtc")).ok()
        } else if self.late() {
            epoch(val(&self.data, "reservationReasonExpiresAtUtc")).ok()
        } else if self.on() && self.current_removal() {
            self.result_expiry()
        } else {
            None
        };
        let at = self.as_of.unwrap_or_else(now);
        let delay = self.delay_at().filter(|&t| t > at);
        cutoff.into_iter().chain(delay).min()
    }
    fn observe_at(&mut self, data: Value, at: i64) -> bool {
        let before = self.as_of.replace(at);
        if self.data != data {
            self.observe(data);
            return true;
        }
        // For an unchanged snapshot only time can change the display. Parse
        // each deadline once and handle corrections in either direction.
        let Some(before) = before else { return true };
        let crossed = |end| (before < end) != (at < end);
        before != at
            && (self.delay_at().is_some_and(crossed)
                || (self.removed() && self.result_expiry().is_some_and(crossed)))
    }
}
// One display timer for the earliest transition. No periodic polling or sync.
unsafe fn cutoff_timer(h: HWND) {
    KillTimer(h, CUTOFF_TIMER);
    let s = view();
    if s.preview || s.setup {
        return;
    }
    if let Some(at) = s.display_deadline() {
        let ms = ((at - now()) * 1000).clamp(100, i32::MAX as i64);
        SetTimer(h, CUTOFF_TIMER, ms as u32, None);
    }
}
fn refresh() {
    // A clock, resume or restore event after the command's read still matters.
    if UI.with_borrow(|s| !s.preview && !s.setup) {
        UPDATES.request();
    }
}
unsafe fn apply_update(h: HWND) {
    let s = view();
    let Some(d) = UPDATES.take_update(&s) else {
        return;
    };
    if UI.with_borrow_mut(|v| v.observe_at(d, now())) {
        let new = view();
        if s.cleanup_pending() != new.cleanup_pending()
            || (new.cleanup_pending() && s.cleanup_hint() != new.cleanup_hint())
        {
            refresh_tip(h);
        }
        update_tray(h, &s, &new, TrayEvent::Update);
        layout(h)
    }
    cutoff_timer(h);
}
unsafe fn show(h: HWND) {
    ShowWindow(h, SW_RESTORE);
    fit_window(h);
    SetForegroundWindow(h);
    refresh();
}
unsafe fn link(h: HWND, path: &str) {
    ShellExecuteW(
        h,
        wide("open").as_ptr(),
        wide(path).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    );
}
unsafe fn animations_enabled() -> bool {
    let mut allow = 0i32;
    SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        (&mut allow as *mut i32).cast(),
        0,
    ) != 0
        && allow != 0
}
// Keep the standard non-client frame and child positions intact. Only the
// window height changes between endpoints. No timer runs while idle.
unsafe fn toggle(h: HWND) {
    let s = view();
    let from = s.height();
    let mut composition = 0;
    let animate = (s.room == 0 || s.room > COMPACT)
        && animations_enabled()
        && !high_contrast()
        && IsWindowVisible(h) != 0
        && IsIconic(h) == 0
        && DwmIsCompositionEnabled(&mut composition) >= 0
        && composition != 0
        && SetTimer(h, DETAILS_TIMER, 15, None) != 0;
    if !animate {
        KillTimer(h, DETAILS_TIMER);
    }
    edit(|v| {
        v.details = !s.details;
        v.slide = animate.then(|| Slide {
            start: Instant::now(),
            from,
            current: from,
        });
    });
    layout_controls(h, Layout::Toggle);
}
unsafe fn stop_slide(h: HWND) {
    if UI.with_borrow_mut(|v| v.slide.take().is_some()) {
        KillTimer(h, DETAILS_TIMER);
    }
}
unsafe fn slide_tick(h: HWND) {
    let s = view();
    let Some(slide) = s.slide else { return };
    let ms = slide.start.elapsed().as_millis();
    if ms >= SLIDE_MS || IsIconic(h) != 0 || IsWindowVisible(h) == 0 {
        stop_slide(h);
        layout_controls(h, Layout::Toggle);
        return;
    }
    let current = slide.position(s.target(), ms);
    if current != slide.current {
        edit(|v| v.slide = Some(Slide { current, ..slide }));
        resize(h, &view(), access::work_area(h));
        // Flush only the newly exposed client region before the next DWM frame.
        RedrawWindow(
            h,
            null(),
            null_mut(),
            RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_NOERASE,
        );
    }
}
unsafe fn action(h: HWND, i: usize) {
    let s = view();
    if i == 8 {
        guide::open(h);
        return;
    }
    if s.slide.is_some() && (4..=LAST_BUTTON as usize).contains(&i) {
        return;
    }
    if s.preview {
        match i {
            2 => {
                edit(|v| {
                    v.data = if v.on() {
                        json!({"enabled":false})
                    } else {
                        sample()
                    };
                });
                layout(h);
            }
            3 => toggle(h),
            _ => {}
        }
        return;
    }
    match i {
        1 if s.setup => {
            DestroyWindow(h);
        }
        1 => worker(h, s.refresh_op()),
        2 if s.setup && !s.busy => {
            let op = s.setup_action();
            if matches!(op, "recover" | "recoverPaused") {
                let mut message = String::from(s.t(if op == "recoverPaused" {
                    "confirmPaused"
                } else {
                    "confirmRecovery"
                }));
                if op == "recover" && s.data["schedule"].is_object() {
                    let (time, day) = s.due();
                    message.push_str(&format!("\n\n{} · {day} {time}", s.t("next")));
                }
                if MessageBoxW(
                    h,
                    wide(&message).as_ptr(),
                    wide(TITLE).as_ptr(),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
                ) != IDYES
                {
                    return;
                }
            }
            worker(h, op)
        }
        2 if s.setup => {}
        2 if s.data["enabled"].is_boolean() => worker(h, if s.on() { "pause" } else { "enable" }),
        3 if s.setup => link(h, "https://developers.openai.com/codex/cli/"),
        3 => toggle(h),
        4 => worker(h, "doctor"),
        5 => {
            if let Ok(dir) = root() {
                link(h, &dir.join("logs").to_string_lossy())
            }
        }
        6 => popup(h, true),
        7 => {
            if MessageBoxW(
                h,
                wide(s.t("confirm")).as_ptr(),
                wide(TITLE).as_ptr(),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
            ) == IDYES
            {
                worker(h, "uninstall")
            }
        }
        10 => show(h),
        TRAY_PAUSE | TRAY_ENABLE | TRAY_CLEANUP | TRAY_CHECK => {
            if let Some(op) = s.tray_command(i) {
                worker(h, op)
            }
        }
        11 => {
            if !s.busy {
                DestroyWindow(h);
            }
        }
        20..=25 => {
            edit(|v| {
                v.pref = i - 20;
                v.l = language(v.pref)
            });
            if let Ok(path) = state("language.json") {
                let _ = save(&path, &json!(i - 20));
            }
            frame(h);
            refresh_tip(h);
            layout(h);
            tray(h, false, None);
        }
        _ => {}
    }
}
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(h, &view()),
        WM_SHOWWINDOW | WM_SIZE => {
            if ((msg == WM_SHOWWINDOW && w == 0)
                || (msg == WM_SIZE && w == SIZE_MINIMIZED as usize))
                && UI.with_borrow(|s| s.slide.is_some())
            {
                stop_slide(h);
                layout_controls(h, Layout::Toggle);
            }
            if UI.with_borrow(|s| s.progress.is_some()) {
                let visible = if msg == WM_SHOWWINDOW {
                    w != 0 && IsIconic(h) == 0
                } else {
                    w != SIZE_MINIMIZED as usize && IsWindowVisible(h) != 0
                };
                animate_progress(h, visible);
            }
            return DefWindowProcW(h, msg, w, l);
        }
        WM_TIMER if w == DETAILS_TIMER => slide_tick(h),
        WM_TIMER if w == CUTOFF_TIMER => {
            KillTimer(h, CUTOFF_TIMER);
            refresh();
        }
        WM_TIMECHANGE => {
            edit(|v| v.as_of = None);
            refresh();
        }
        WM_ACTIVATE if w & 0xffff == WA_INACTIVE as usize => {
            access::remember(h);
            return DefWindowProcW(h, msg, w, l);
        }
        WM_SETFOCUS => access::restore(h),
        WM_VSCROLL if l != 0 => access::on_scroll(h, w),
        WM_MOUSEWHEEL => access::on_wheel(h, w),
        WM_EXITSIZEMOVE => {
            access::refit(h);
            return DefWindowProcW(h, msg, w, l);
        }
        WM_DISPLAYCHANGE => {
            stop_slide(h);
            fit_window(h);
            return DefWindowProcW(h, msg, w, l);
        }
        WM_POWERBROADCAST if w == PBT_APMRESUMEAUTOMATIC as usize => {
            edit(|v| {
                v.sync_grace_until = now() + SYNC_INTERVAL;
                v.as_of = None;
            });
            refresh();
            return 1;
        }
        WM_TIMER if w == PROGRESS_TIMER => {
            if UI.with_borrow(|v| v.moving) {
                InvalidateRect(h, &strip(&view()), 0);
            }
        }
        STAGE if UI.with_borrow(|v| v.progress.is_some()) => {
            let key = match w {
                n if n == controller::Stage::Verifying as usize => "verifying",
                n if n == controller::Stage::Registering as usize => "registering",
                n if n == controller::Stage::Confirming as usize => "confirming",
                _ => return 0,
            };
            edit(|v| v.stage = key);
            update_status(h, &view());
        }
        WM_ERASEBKGND => return 1,
        WM_DRAWITEM if l != 0 => {
            draw_control(&*(l as *const DRAWITEMSTRUCT), &view());
            return 1;
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_DWMCOMPOSITIONCHANGED => {
            animate_progress(h, IsWindowVisible(h) != 0 && IsIconic(h) == 0);
            stop_slide(h);
            PALETTE.set(None);
            edit(|v| v.l = language(v.pref));
            frame(h);
            refresh_tip(h);
            if msg == WM_SETTINGCHANGE && w == SPI_SETWORKAREA as usize {
                fit_window(h);
            } else {
                layout(h);
            }
        }
        WM_DPICHANGED if l != 0 => {
            stop_slide(h);
            let r = &*(l as *const RECT);
            edit(|v| v.scale = (w & 65535) as _);
            SetWindowPos(
                h,
                null_mut(),
                r.left,
                r.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            frame(h);
            refresh_tip(h);
            fit_window(h)
        }
        WM_SYSCOMMAND if w & 0xfff0 == SC_MINIMIZE as usize => {
            access::remember(h);
            return DefWindowProcW(h, msg, w, l);
        }
        WM_SYSCOMMAND if w & 0xfff0 == SC_RESTORE as usize => {
            let result = DefWindowProcW(h, msg, w, l);
            fit_window(h);
            return result;
        }
        WM_COMMAND => {
            // A native Space release can arrive after the button scrolled away.
            if l == 0 || access::usable(h, l as HWND) {
                action(h, w & 65535);
            }
        }
        WM_CLOSE => {
            let s = view();
            if s.preview || s.setup && !s.busy {
                DestroyWindow(h);
            } else if !s.setup {
                if tray(h, false, None) {
                    ShowWindow(h, SW_HIDE);
                } else if !s.busy {
                    DestroyWindow(h);
                }
            }
        }
        WM_DESTROY => {
            KillTimer(h, CUTOFF_TIMER);
            stop_slide(h);
            animate_progress(h, false);
            tray(h, true, None);
            PostQuitMessage(0);
        }
        ICON => match l as u32 {
            WM_LBUTTONDBLCLK => show(h),
            NIN_BALLOONUSERCLICK => {
                stop_slide(h);
                edit(|v| v.details = true);
                show(h);
            }
            WM_RBUTTONUP => popup(h, false),
            _ => {}
        },
        RESTORE => show(h),
        UPDATE => apply_update(h),
        DONE => {
            if let Some(Completion {
                op,
                result: r,
                data,
            }) = UPDATES.take_completion()
            {
                animate_progress(h, false);
                edit(|v| v.end_command(&r));
                if op == "uninstall" && r.is_ok() {
                    DestroyWindow(h);
                    return 0;
                }
                if op == "install" && r.is_ok() {
                    if let Ok(bin) = policy().and_then(|p| read(&p)).and_then(|p| binding(&p))
                        && hidden(&bin).arg("ui").spawn().is_ok()
                    {
                        DestroyWindow(h);
                        return 0;
                    }
                    edit(|v| {
                        if v.data["runnerOnly"] == true {
                            // The file was restored, even if launching the UI failed.
                            v.data = Value::Null;
                        }
                        v.msg = "INSTALL";
                    })
                } else if view().setup {
                    edit(|v| {
                        v.data = match r {
                            Ok(data) => data,
                            Err("NO_MIGRATION") => Value::Null,
                            Err("MIGRATION") => json!({"interrupted":true}),
                            Err(_)
                                if matches!(op, "recover" | "recoverPaused" | "checkRecovery") =>
                            {
                                json!({"interrupted":true})
                            }
                            Err(_) => Value::Null,
                        };
                    });
                } else {
                    let old = view();
                    let error = r.err();
                    edit(|v| {
                        v.as_of = Some(now());
                        v.complete_command(op, error, data);
                    });
                    let new = view();
                    if old.cleanup_pending() || new.cleanup_pending() {
                        refresh_tip(h);
                    }
                    cutoff_timer(h);
                    update_tray(h, &old, &new, TrayEvent::Command);
                }
                layout(h)
            }
        }
        _ if msg >= 0xc000 && msg == view().taskbar => {
            if UI.with_borrow(|v| v.preview || v.setup) {
                return 0;
            }
            edit(|v| v.icon = false);
            if !tray(h, false, None) && IsWindowVisible(h) == 0 {
                // Neither add nor modify worked. Leave a way back without
                // taking focus from the app the user is working in.
                ShowWindow(h, SW_SHOWNOACTIVATE);
                fit_window(h);
                refresh();
            }
        }
        _ => return DefWindowProcW(h, msg, w, l),
    }
    0
}
// LR_SHARED keeps module icons alive for the lifetime of this process.
unsafe fn clock_icon(dpi: u32, small: bool) -> HICON {
    let size = GetSystemMetricsForDpi(if small { SM_CXSMICON } else { SM_CXICON }, dpi);
    let icon = LoadImageW(
        GetModuleHandleW(null()),
        CLOCK_ICON as _,
        IMAGE_ICON,
        size,
        size,
        LR_SHARED,
    );
    if icon.is_null() {
        LoadIconW(null_mut(), IDI_APPLICATION)
    } else {
        icon
    }
}
unsafe fn frame(h: HWND) {
    let s = view();
    SetWindowTextW(h, wide(&s.caption()).as_ptr());
    for (kind, small) in [(ICON_SMALL, true), (ICON_BIG, false)] {
        SendMessageW(
            h,
            WM_SETICON,
            kind as _,
            clock_icon(s.scale as _, small) as _,
        );
    }
    theme(h);
}
unsafe fn focus_cue(h: HWND, keyboard: bool) {
    let mode = if keyboard { UIS_CLEAR } else { UIS_SET };
    SendMessageW(h, WM_CHANGEUISTATE, (mode | (UISF_HIDEFOCUS << 16)) as _, 0);
}
fn sample() -> Value {
    json!({"enabled":true,"schedule":{"processAtUtc":"2030-01-01T00:55:00Z","expiresAtUtc":"2030-01-01T01:00:00Z"},"lastSync":"2029-12-31T09:30:00Z","cli":"codex-cli 0.163.0","time":"synchronized","lastResult":"SUCCEEDED"})
}
pub fn run(preview: bool) -> R<()> {
    let setup = !preview
        && (marker()?.try_exists().map_err(|_| "READ")?
            || policy()
                .and_then(|p| read(&p))
                .and_then(|p| {
                    check(p["uninstalled"] != true, "UNINSTALLED")?;
                    binding(&p)
                })
                .ok()
                != Some(exe()?));
    let class = wide(if preview {
        "CodexReset.Preview"
    } else if setup {
        "CodexReset.Setup"
    } else {
        "CodexReset.Manager"
    });
    let _lock = if !preview && !setup {
        match lock(&state("manager-ui.lock")?) {
            Ok(f) => Some(f),
            Err("BUSY") => unsafe {
                for _ in 0..20 {
                    let other = FindWindowW(class.as_ptr(), null());
                    if !other.is_null() {
                        let mut pid = 0;
                        GetWindowThreadProcessId(other, &mut pid);
                        if pid != 0 {
                            AllowSetForegroundWindow(pid);
                        }
                        PostMessageW(other, RESTORE, 0, 0);
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                return Err("CLOSE_UI");
            },
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let data = if preview {
        sample()
    } else if setup {
        Value::Null
    } else {
        read_view()
    };
    let pref = if preview {
        0
    } else {
        state("language.json")
            .and_then(|p| read(&p))
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.hInstance = instance;
        wc.lpfnWndProc = Some(proc);
        wc.hIcon = clock_icon(GetDpiForSystem(), false);
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = class.as_ptr();
        check(RegisterClassW(&wc) != 0, "WINDOW")?;
        let at = now();
        let sync_grace_until = if setup || preview { 0 } else { logon_grace(at) };
        edit(|v| {
            *v = View {
                as_of: Some(at),
                sync_grace_until,
                pref,
                l: language(pref),
                scale: GetDpiForSystem() as _,
                data,
                setup,
                preview,
                taskbar: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                ..View::default()
            }
        });
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(TITLE).as_ptr(),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            500,
            400,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        check(!h.is_null(), "WINDOW")?;
        edit(|v| v.scale = GetDpiForWindow(h) as _);
        let ic = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
            dwICC: ICC_WIN95_CLASSES,
        };
        InitCommonControlsEx(&ic);
        for i in BUTTON_ORDER {
            let ctl = CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                null(),
                WS_TABSTOP | WS_CHILD | BS_OWNERDRAW as u32,
                0,
                0,
                1,
                1,
                h,
                i as _,
                instance,
                null(),
            );
            check(!ctl.is_null(), "WINDOW")?;
        }
        let status = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            null(),
            WS_CHILD | windows_sys::Win32::System::SystemServices::SS_OWNERDRAW,
            0,
            0,
            1,
            1,
            h,
            STATUS as _,
            instance,
            null(),
        );
        check(!status.is_null(), "WINDOW")?;
        SetWindowSubclass(status, Some(access::status_access), 1, 0);
        let bar = CreateWindowExW(
            0,
            wide("SCROLLBAR").as_ptr(),
            null(),
            WS_CHILD | SBS_VERT as u32,
            0,
            0,
            1,
            1,
            h,
            SCROLL as _,
            instance,
            null(),
        );
        check(!bar.is_null(), "WINDOW")?;
        frame(h);
        refresh_tip(h);
        focus_cue(h, false);
        layout(h);
        ShowWindow(h, SW_SHOWNORMAL);
        #[cfg(test)]
        if preview {
            tests::exercise(h);
            DestroyWindow(h);
        }
        tray(h, false, None);
        if setup {
            worker(h, "preflight")
        } else if !preview {
            watch::start(h)?;
            cutoff_timer(h);
        }
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            // A missing DONE must not strand a completed command. Recover on
            // the next message (including F5), without a polling timer.
            if UI.with_borrow(|v| UPDATES.needs_completion(v, msg.message)) {
                SendMessageW(h, DONE, 0, 0);
                if IsWindow(h) == 0 {
                    break;
                }
            }
            if matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
                focus_cue(h, false)
            }
            if msg.message == WM_KEYDOWN && matches!(msg.wParam as u16, VK_TAB | VK_PRIOR | VK_NEXT)
            {
                if UI.with_borrow(|v| v.slide.is_some()) {
                    stop_slide(h);
                    layout_controls(h, Layout::Toggle);
                }
                focus_cue(h, true)
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_F1 as usize {
                if msg.lParam & (1 << 30) == 0 {
                    guide::open(h);
                }
                continue;
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_F5 as usize && !view().setup {
                if msg.lParam & (1 << 30) == 0 {
                    action(h, 1);
                }
                continue;
            }
            if msg.message == WM_KEYDOWN && matches!(msg.wParam as u16, VK_RETURN | VK_SPACE) {
                let focus = GetFocus();
                if msg.lParam & (1 << 30) != 0 || focus != msg.hwnd || !access::usable(h, focus) {
                    continue;
                }
                if msg.wParam == VK_RETURN as usize {
                    SendMessageW(focus, BM_CLICK, 0, 0);
                    continue;
                }
                // Let the native button handle Space down/up and its pressed state.
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_ESCAPE as usize {
                PostMessageW(h, WM_CLOSE, 0, 0);
                continue;
            }
            if msg.message == WM_KEYDOWN
                && matches!(msg.wParam as u16, VK_PRIOR | VK_NEXT)
                && access::page(h, msg.wParam == VK_NEXT as usize)
            {
                continue;
            }
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if msg.message == WM_KEYDOWN {
                access::reveal_focus(h, msg.wParam as u16 == VK_TAB);
            }
        }
    }
    Ok(())
}
