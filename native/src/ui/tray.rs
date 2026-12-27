//! Keep the last user action separate from the state observed on disk.
use super::*;

pub(super) const TRAY_PAUSE: usize = 12;
pub(super) const TRAY_ENABLE: usize = 13;
pub(super) const TRAY_CLEANUP: usize = 14;
pub(super) const TRAY_CHECK: usize = 15;

#[derive(Clone, Copy)]
pub(super) enum TrayEvent {
    Update,
    Command,
}

#[derive(Clone, Copy)]
pub(super) struct CommandFailure {
    pub(super) op: &'static str,
    pub(super) code: &'static str,
}
impl CommandFailure {
    pub(super) fn pausing(self) -> bool {
        matches!(self.op, "pause" | "finishPause")
    }

    pub(super) fn busy_check(self) -> bool {
        self.op == "check" && self.code == "BUSY"
    }

    // The command reread and the watcher can each be first to see the result.
    // Never infer completion from a timer tick or old history in the same job.
    fn superseded(self, old: &Value, new: &Value) -> bool {
        if !self.busy_check()
            || old["enabled"] != true
            || new["enabled"] != true
            || !matches!(
                new["lastResult"].as_str(),
                Some("SUCCEEDED" | "FAILED" | "NO_ACTION" | "DISARMED")
            )
        {
            return false;
        }
        if old["lastResult"] != new["lastResult"] {
            return true;
        }
        if let (Some(a), Some(b)) = (
            old["lastResultJobId"].as_str(),
            new["lastResultJobId"].as_str(),
        ) {
            return a != b;
        }
        // Older records may omit the ID. Filling it in is not a new result.
        let expiry_changed = old["lastResultExpiresAtUtc"].is_string()
            && new["lastResultExpiresAtUtc"].is_string()
            && old["lastResultExpiresAtUtc"] != new["lastResultExpiresAtUtc"];
        expiry_changed || old["schedule"].is_object() && new["state"] == new["lastResult"]
    }
}

const ACCOUNT_VERIFIED: &str = "ACCOUNT_VERIFIED";

fn clean_history(result: &Value, code: &Value) -> bool {
    (result.is_null() && code.is_null())
        || result == "SUCCEEDED"
        || (result == "DISARMED" && code == "PAUSED")
}

pub(super) fn paused_block(policy: &Value, waiting: bool) -> &'static str {
    let last = &policy["lastResult"];
    if !waiting
        && policy["enabled"] == false
        && policy["currentJob"].is_null()
        && matches!(
            policy["blocked"]["code"].as_str(),
            Some("ACCOUNT" | "LOGIN")
        )
        && clean_history(&last["state"], &last["failureCode"])
    {
        ACCOUNT_VERIFIED
    } else {
        "BLOCKED"
    }
}

impl View {
    pub(super) fn complete_command(
        &mut self,
        op: &'static str,
        error: Option<&'static str>,
        data: Value,
    ) {
        self.msg = if error.is_none() && (op == "doctor" || (op == "check" && !self.on())) {
            "ok"
        } else {
            ""
        };
        // Confirm the paused policy again on reread. Only Enable can clear
        // the saved block, even after successful account verification.
        let error = match error {
            Some(ACCOUNT_VERIFIED)
                if matches!(op, "check" | "doctor")
                    && data["enabled"] == false
                    && data["pausePending"] != true
                    && data["schedule"].is_null()
                    && data["state"].is_null()
                    && data["lastResultProvisional"] != true
                    && clean_history(&data["lastResult"], &data["lastFailureCode"])
                    && matches!(data["blocked"].as_str(), Some("ACCOUNT" | "LOGIN"))
                    && data["blocked"] == self.data["blocked"] =>
            {
                self.msg = "accountReady";
                None
            }
            Some(ACCOUNT_VERIFIED) => Some("BLOCKED"),
            // A pause is confirmed only by reading back a disabled policy.
            None if matches!(op, "pause" | "finishPause") && data["enabled"] != false => {
                Some("POLICY")
            }
            _ => error,
        };
        self.failure = error
            .map(|code| CommandFailure { op, code })
            .filter(|f| !f.superseded(&self.data, &data));
        self.replace_snapshot(data);
    }

    pub(super) fn observe(&mut self, data: Value) {
        // A timer tick or an unrelated write must not dismiss a failed pause.
        if let Some(failure) = self.failure {
            let policy_changed = match data["enabled"].as_bool() {
                Some(true) => self.data["enabled"] == false,
                Some(false) => {
                    self.data["enabled"] != false
                        || self.cleanup_pending() != (data["pausePending"] == true)
                }
                None => false,
            };
            let new_result = data["blocked"] != failure.code
                && (self.data["blocked"] != data["blocked"]
                    || self.data["lastSync"] != data["lastSync"]);
            if policy_changed
                || (!failure.pausing() && new_result)
                || failure.superseded(&self.data, &data)
            {
                self.failure = None;
            }
        }
        self.replace_snapshot(data);
        self.msg = "";
    }

    pub(super) fn tray_status(&self) -> Option<String> {
        if self.busy {
            return None;
        }
        if self.cleanup_pending() {
            return Some(self.t("PAUSE_PENDING").into());
        }
        if self.msg == "accountReady" {
            return Some(self.t("accountStart").into());
        }
        if let Some(issue) = self.sync_issue() {
            return Some(self.t(issue).into());
        }
        let key = self.effective();
        if let Some(summary) = self.hold_summary(key) {
            return Some(summary);
        }
        let failure = self.failure?;
        if failure.pausing() {
            return Some(self.t(self.pause_status()).into());
        }
        if failure.busy_check() {
            let label = match key {
                "pending" => "pending",
                _ if self.check_history(key) => "historyFirst",
                _ => "checkBusy",
            };
            return Some(self.t(label).into());
        }
        let key = match failure.op {
            "check" | "doctor" => "checkFailed",
            "enable" if self.on() => "on",
            "enable" if self.data["enabled"] == false => "startFailed",
            _ => "FAILED",
        };
        Some(format!("{} · {}", self.t(key), self.t(failure.code)))
    }

    // Only DONE requests this notice. UPDATE continues to use state transitions.
    pub(super) fn command_notice(&self, hidden: bool) -> Option<String> {
        let failure = self.failure?;
        if !hidden
            || self.preview
            || self.setup
            || failure.busy_check()
            || !failure.pausing()
                && matches!(
                    failure.code,
                    "CONSUME_MISSING" | "CONSUME_DISABLED" | "EARLIER_TOO_LATE"
                )
            || crate::guard::transient_sync_error(failure.code)
        {
            return None;
        }
        if failure.pausing() && self.on() {
            return Some(self.t("pauseFailedNotice").into());
        }
        self.tray_status()
    }

    // A command suppresses watcher updates. Its reread can be the first
    // observation of a terminal result. Request at most one balloon.
    pub(super) fn notification(
        &self,
        old: &View,
        hidden: bool,
        event: TrayEvent,
    ) -> Option<(&str, String)> {
        if !hidden || self.setup || self.preview {
            return None;
        }
        let code = match event {
            TrayEvent::Update => self.notice(old)?,
            TrayEvent::Command => {
                if let Some(result) = self.result_notice(old) {
                    result
                } else {
                    return Some((self.failure?.code, self.command_notice(hidden)?));
                }
            }
        };
        let pause_failed = self.failure.is_some_and(CommandFailure::pausing) && self.on();
        let mut text = if code == "INDETERMINATE" && (!self.on() || pause_failed) {
            self.t("historyFirst").to_owned()
        } else {
            self.hold_summary(code)
                .unwrap_or_else(|| self.t(code).into())
        };
        if pause_failed && matches!(event, TrayEvent::Command) {
            text = format!("{} {text}", self.t("pauseFailedNotice"));
        }
        Some((code, text))
    }

    pub(super) fn retry_id(&self) -> Option<usize> {
        let failure = self.failure?;
        Some(match failure.op {
            _ if self.cleanup_pending() => TRAY_CLEANUP,
            _ if self.pause_action(self.effective()) => TRAY_PAUSE,
            _ if failure.busy_check() && (self.provisional() || self.check_history("BUSY")) => {
                return None;
            }
            "enable"
                if self.data["enabled"] == false
                    && !matches!(failure.code, "ACCOUNT" | "LOGIN")
                    && !matches!(self.data["blocked"].as_str(), Some("ACCOUNT" | "LOGIN"))
                    && self.data["lastResult"] != "INDETERMINATE" =>
            {
                TRAY_ENABLE
            }
            "uninstall" | "doctor" => return None,
            _ => TRAY_CHECK, // Recheck when the policy is uncertain or already changed.
        })
    }

    // The watcher may have changed the policy while TrackPopupMenu was open.
    // Revalidate the original command instead of toggling the current state.
    pub(super) fn tray_command(&self, id: usize) -> Option<&'static str> {
        if self.setup || self.preview || self.busy {
            return None;
        }
        match id {
            TRAY_PAUSE if self.on() => Some("pause"),
            TRAY_ENABLE if self.data["enabled"] == false => Some("enable"),
            TRAY_CLEANUP if self.cleanup_pending() => Some("finishPause"),
            TRAY_CHECK if !self.cleanup_pending() => Some("check"),
            _ => None,
        }
    }

    pub(super) fn tray_label(&self, id: usize, label: &str) -> String {
        if self.retry_id() == Some(id) {
            format!("{} · {label}", self.t("retryAction"))
        } else {
            label.into()
        }
    }
}

unsafe fn tray_only(h: HWND) -> bool {
    IsWindowVisible(h) == 0 || IsIconic(h) != 0
}

pub(super) unsafe fn update_tray(h: HWND, old: &View, new: &View, event: TrayEvent) {
    let notice = new.notification(old, tray_only(h), event);
    if tray(h, false, notice.as_ref().map(|(_, text)| text.as_str()))
        && let Some((code, _)) = notice
    {
        edit(|v| {
            if v.data["blocked"] == code {
                v.block_notices.insert(code.into(), Instant::now());
            }
        });
    }
}

pub(super) fn send_icon(
    icon: &mut NOTIFYICONDATAW,
    registered: bool,
    remove: bool,
    notice: Option<&str>,
    mut send: impl FnMut(u32, &NOTIFYICONDATAW) -> bool,
) -> bool {
    if remove {
        return send(NIM_DELETE, icon);
    }
    if !registered {
        // TaskbarCreated also occurs on a DPI change with the icon still present.
        let ok = send(NIM_ADD, icon) || send(NIM_MODIFY, icon);
        if !ok || notice.is_none() {
            return ok;
        }
    }
    if let Some(msg) = notice {
        icon.uFlags |= NIF_INFO;
        icon.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
        copy_wide(&mut icon.szInfoTitle, TITLE);
        copy_wide(&mut icon.szInfo, msg);
    }
    send(NIM_MODIFY, icon)
}
