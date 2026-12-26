"""Linux status explains a reset that remains but cannot be scheduled in time."""

from __future__ import annotations

import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

import codex_reset_manager as manager
from tests.test_manager import NOW, FakeServices, credit, set_terminal, write_manifest


LATE = "INSUFFICIENT_LEAD_TIME"
HINT = "Reason: The remaining reset expires too soon to schedule automatic use safely."
MINIMUM = manager.TASK_START_LEAD_SECONDS + manager.MINIMUM_SCHEDULE_MARGIN_SECONDS


class LinuxFake(FakeServices, manager.LinuxServices):
    supports_approved_cli_cache = False

    def verify_retired(self, job: manager.Job) -> None:
        if not manager._read_job(job.path).terminal:
            raise AssertionError("old timer was not retired")

    def maintain_logs(self, path: Path, now: int, rendered: str | None = None) -> bool:
        return True


class LinuxStatusReasonTests(unittest.TestCase):
    def setUp(self) -> None:
        platform = mock.patch.object(manager.sys, "platform", "linux")
        platform.start()
        self.addCleanup(platform.stop)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "installers").mkdir()
        (self.root / "installers" / "install_linux-one.py").write_text("# fake", encoding="utf-8")
        self.clock = [float(NOW)]
        self.late = credit("late", NOW + MINIMUM - 1)
        self.later = credit("later", NOW + 90_000)
        self.services = LinuxFake(self.root, [self.late, self.later])
        self.controller = manager.Controller(
            self.root, services=self.services, now=lambda: self.clock[0]
        )

    def policy(self) -> dict[str, Any]:
        return json.loads(self.controller.policy_path.read_text(encoding="utf-8"))

    def edit_policy(self, **changes: Any) -> None:
        self.controller.policy_path.write_text(
            json.dumps({**self.policy(), **changes}), encoding="utf-8"
        )

    def run_cli(self, *argv: str) -> tuple[int, str]:
        with (
            mock.patch.object(manager, "Controller", return_value=self.controller),
            mock.patch.object(manager.sys, "stdout", new_callable=io.StringIO) as output,
        ):
            return manager.main(["--root", str(self.root), *argv]), output.getvalue()

    def assert_no_reason(self, status: dict[str, Any]) -> None:
        self.assertIn("reservationReason", status)
        self.assertIsNone(status["reservationReason"])
        self.assertNotIn(HINT, manager._human_status(status))

    def test_remaining_reset_reports_reason_without_changing_other_fields(self) -> None:
        synced = self.controller.enable()
        self.assertEqual(synced["reservationReason"], LATE)
        self.assertEqual(synced["reservationStatus"], "waiting")
        self.assertEqual(synced["automation"], "on")
        self.assertIsNone(synced["blockedCode"])
        self.assertEqual(self.services.created, 0)

        before = self.controller.policy_path.read_bytes()
        code, output = self.run_cli("status", "--json")
        status = json.loads(output)
        self.assertEqual(code, 0)
        self.assertEqual(status["reservationReason"], LATE)
        self.assertEqual(set(status), {
            "automation", "enabled", "nextExpiresAtUtc", "nextProcessAtUtc", "cliStatus",
            "timeStatus", "lastResult", "reservationStatus", "reservationReason", "blockedCode",
        })
        self.assertEqual(status["reservationStatus"], "none")
        code, output = self.run_cli("status")
        self.assertEqual(code, 0)
        self.assertEqual(output.count(HINT), 1)
        self.assertEqual(self.controller.policy_path.read_bytes(), before)

    def test_scheduled_sync_stays_silent_and_sends_no_notification(self) -> None:
        self.controller.enable()
        self.assertEqual(self.run_cli("sync", "--scheduled"), (0, ""))
        self.assertEqual(self.services.notifications, [])

    def test_exact_margin_is_scheduled_without_reason(self) -> None:
        self.services.rows = [credit("exact", NOW + MINIMUM)]
        status = self.controller.enable()
        self.assertEqual(status["reservationStatus"], "scheduled")
        self.assert_no_reason(status)
        self.assert_no_reason(self.controller.bootstrap_status())

    def test_paused_state_is_kept(self) -> None:
        self.controller.enable()
        for status in (self.controller.pause(), self.controller.bootstrap_status()):
            self.assertEqual(status["automation"], "paused")
            self.assert_no_reason(status)

    def test_no_reset_has_no_reason(self) -> None:
        self.services.rows = []
        self.assert_no_reason(self.controller.enable())

    def test_reason_ends_at_expiry_before_the_next_sync(self) -> None:
        self.controller.enable()
        self.clock[0] = float(self.late["expiresAt"] - 1)
        self.assertEqual(self.controller.bootstrap_status()["reservationReason"], LATE)
        self.clock[0] += 1
        self.assert_no_reason(self.controller.bootstrap_status())
        self.assert_no_reason(self.controller.sync())
        self.services.rows = [self.later]
        status = self.controller.sync()
        self.assertEqual(status["reservationStatus"], "scheduled")
        self.assert_no_reason(status)

    def test_absent_unenrolled_reset_does_not_cost_the_next_window(self) -> None:
        first, second = credit("first", NOW + 600), credit("second", NOW + 1500)
        self.services.rows = [first, second]
        self.assertEqual(self.controller.enable()["reservationReason"], LATE)
        self.clock[0] += 1
        self.services.rows = [second]
        status = self.controller.sync()
        self.assertEqual(status["reservationStatus"], "scheduled")
        self.assert_no_reason(status)
        self.assertEqual(status["nextExpiresAtUtc"], manager._utc_text(NOW + 1500))
        entry, = self.policy()["quarantine"]
        self.assertEqual(entry["reason"], manager.SKIPPED_BEFORE_ENROLLMENT)
        self.assertIsNotNone(entry["absentObservedAtUtc"])
        self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 1)
        self.services.rows = [first, second]
        self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.services.disarmed, [])
        self.services.rows = [second]
        self.clock[0] = second["expiresAt"] - MINIMUM + 1
        self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 1)

    def finish_first(self, state: str = "SUCCEEDED", failure: str | None = None) -> Path:
        self.first = credit("first", NOW + 300)
        self.second = credit("second", NOW + 1150)
        self.clock[0] = NOW - 1000
        self.services.rows = [self.second, self.first]
        self.assertEqual(self.controller.enable()["reservationStatus"], "scheduled")
        path = Path(self.policy()["currentJob"]["manifestPath"])
        self.assertEqual(manager._read_job(path).credit_sha256, self.first["creditIdSha256"])
        self.clock[0] = NOW
        set_terminal(path, state, failure_code=failure)
        self.services.rows = [self.second]
        return path

    def assert_only_second(self, status: dict[str, Any]) -> None:
        self.assertEqual(status["reservationStatus"], "scheduled")
        self.assertIsNone(status["blockedCode"])
        self.assert_no_reason(status)
        active = [job for job in self.controller._jobs() if not job.terminal]
        self.assertEqual([job.credit_sha256 for job in active], [self.second["creditIdSha256"]])
        self.assertEqual(self.policy()["currentJob"], self.controller._current_ref(active[0]))
        self.assertEqual([task.name for task in self.services.consume_tasks() if task.enabled],
                         [active[0].task_name])

    def test_success_reappearance_does_not_cost_the_next_window(self) -> None:
        self.finish_first()
        self.assert_only_second(self.controller.sync())
        entry, = self.policy()["quarantine"]
        self.assertEqual(entry["creditIdSha256"], self.first["creditIdSha256"])
        self.assertEqual(entry["absentObservedAtUtc"], manager._utc_text(NOW))
        self.clock[0] += 10
        self.services.rows.append(self.first)
        for operation in (self.controller.sync, self.controller.enable):
            self.assertEqual(operation()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
            self.assertEqual(self.services.created, 2)
        self.assertEqual(self.services.disarmed, [])
        reference = self.policy()["currentJob"]
        path = Path(reference["manifestPath"])
        before = path.read_bytes()
        # B can no longer be enrolled from scratch when A vanishes again.
        for remaining in (946, 945, 944, 850):
            with self.subTest(remaining=remaining):
                self.clock[0] = self.second["expiresAt"] - remaining - 1
                self.services.rows = [dict(self.first, expiresAt=NOW + 15_000), self.second]
                blocked = self.controller.sync()
                self.assertEqual(blocked["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
                self.assertEqual(blocked["reservationStatus"], "attention")
                self.services.rows = [self.second]
                self.clock[0] += 1
                self.assert_only_second(self.controller.sync(scheduled=True))
                self.assertEqual(self.policy()["currentJob"], reference)
                self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.services.created, 2)
        self.assertEqual(self.services.disarmed, [])
        self.assertEqual(self.policy()["quarantine"], [entry])

    def test_returned_expiry_tied_or_null_keeps_distinct_verified_successor(self) -> None:
        self.finish_first()
        self.assert_only_second(self.controller.sync())
        reference = self.policy()["currentJob"]
        self.clock[0] = self.second["expiresAt"] - 850
        for expiry in (None, self.second["expiresAt"]):
            self.services.rows = [dict(self.first, expiresAt=expiry), self.second]
            self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
            self.assertEqual(self.policy()["currentJob"], reference)
            self.services.rows = [self.second]
            self.assert_only_second(self.controller.sync())
        self.assertEqual(self.services.disarmed, [])
        self.assertEqual(self.services.created, 2)

    @unittest.skipUnless(os.name == "posix", "requires POSIX flock")
    def test_live_result_is_provisional_only_while_guard_holds_the_lock(self) -> None:
        import codex_reset_guard as guard

        self.finish_first()
        self.assert_only_second(self.controller.sync())
        path = Path(self.policy()["currentJob"]["manifestPath"])
        lock = path.with_suffix(".json.lock")
        with guard.ManifestLock(path):
            set_terminal(path, "INDETERMINATE", failure_code="POST_DISPATCH_UNCONFIRMED")
            before = lock.read_bytes()
            status = self.controller.bootstrap_status()
            self.assertTrue(status["lastResultProvisional"])
            self.assertIn("result is pending", manager._human_status(status))
            self.assertEqual(lock.read_bytes(), before)
        status = self.controller.bootstrap_status()
        self.assertFalse(status.get("lastResultProvisional"))
        self.assertEqual(status["lastResult"]["state"], "INDETERMINATE")
        self.assertIn("Outcome unknown", manager._human_status(status))

    def test_current_result_overrides_older_success_even_when_sync_fails(self) -> None:
        for outcome, code in (("NO_ACTION", "POST_DISPATCH_NOTHING_TO_RESET"),
                              ("INDETERMINATE", "POST_DISPATCH_UNCONFIRMED")):
            with self.subTest(outcome=outcome):
                if outcome == "NO_ACTION":
                    self.finish_first()
                    self.assert_only_second(self.controller.sync())
                saved = self.policy()
                self.assertEqual(saved["lastResult"]["state"], "SUCCEEDED")
                path = Path(saved["currentJob"]["manifestPath"])
                set_terminal(path, outcome, failure_code=code)
                status = self.controller.bootstrap_status()
                self.assertEqual(status["lastResult"]["state"], outcome)
                self.assertNotIn("Used successfully", manager._human_status(status))
                self.assertEqual(self.policy(), saved)
                with mock.patch.object(self.services, "validate_cli",
                                       side_effect=manager.ManagerError("CLI_VALIDATION_FAILED")):
                    failed = self.controller.sync()
                self.assertEqual(failed["blockedCode"], "CLI_VALIDATION_FAILED")
                self.assertEqual(failed["lastResult"]["state"], outcome)
                if outcome == "INDETERMINATE":
                    with mock.patch.object(self.controller, "_result_pending", return_value=True):
                        pending = self.controller.bootstrap_status()
                    self.assertTrue(pending["lastResultProvisional"])
                    self.assertIn("result is pending", manager._human_status(pending))
                    self.assertNotIn("Outcome unknown", manager._human_status(pending))

    def test_success_needs_verified_absence_and_rejects_changed_expiry_after_restart(self) -> None:
        path = self.finish_first()
        self.controller.pause()
        self.services.rows.append(self.first)
        self.assertEqual(self.controller.enable()["reservationStatus"], "waiting")
        self.services.rows[-1] = dict(self.first, expiresAt=None)
        self.assertEqual(self.controller.sync()["blockedCode"], "TARGET_METADATA_CHANGED")
        self.assertEqual(self.policy()["currentJob"]["manifestPath"], str(path))
        self.assertEqual(self.services.created, 1)
        self.services.rows = []
        self.assertEqual(self.controller.sync()["reservationStatus"], "none")
        self.assertIsNone(self.policy()["currentJob"])
        self.controller = manager.Controller(self.root, services=self.services, now=lambda: self.clock[0])
        self.clock[0] = self.first["expiresAt"] + 1
        self.services.rows = [self.later, dict(self.first, expiresAt=NOW + 1700)]
        self.assertEqual(self.controller.enable()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
        self.assertEqual(self.services.created, 1)

    def test_legacy_job_cannot_displace_an_unrecorded_success(self) -> None:
        path = self.finish_first()
        write_manifest(self.root, self.second, suffix="legacy")
        self.assertEqual(self.controller.sync()["blockedCode"], "MULTIPLE_ACTIVE_JOBS")
        self.assertEqual(self.policy()["currentJob"]["manifestPath"], str(path))
        self.assertEqual(self.services.created, 1)
        self.assert_only_second(self.controller.sync())
        self.assertEqual(self.policy()["quarantine"][0]["creditIdSha256"], self.first["creditIdSha256"])

    def test_interrupted_release_keeps_the_result_and_absence_with_the_reference(self) -> None:
        self.finish_first()
        reference = self.policy()["currentJob"]
        save = self.controller._save_policy

        def interrupt(policy):
            if policy["currentJob"] is None:
                raise OSError("interrupted before enrollment")
            save(policy)

        with mock.patch.object(self.controller, "_save_policy", side_effect=interrupt):
            with self.assertRaisesRegex(OSError, "interrupted"):
                self.controller.sync()
        saved = self.policy()
        self.assertEqual(saved["currentJob"], reference)
        self.assertEqual(saved["lastResult"]["state"], "SUCCEEDED")
        self.assertIsNotNone(saved["quarantine"][0]["absentObservedAtUtc"])
        self.services.rows.append(self.first)
        self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
        self.services.rows.pop()
        self.assert_only_second(self.controller.sync())
        self.assertEqual(self.services.created, 2)

    def test_beta12_late_reappearance_can_recover_once_absent(self) -> None:
        self.finish_first()
        self.services.rows = []
        self.controller.sync()
        entry, = self.policy()["quarantine"]
        self.edit_policy(quarantine=[dict(entry, reason="EARLIER_CREDIT_TOO_LATE", absentObservedAtUtc=None)])
        self.services.rows = [self.second]
        self.assert_only_second(self.controller.sync())
        self.services.rows.append(self.first)
        self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")

    def test_beta12_detached_success_cannot_be_enrolled_again(self) -> None:
        self.finish_first()
        self.assert_only_second(self.controller.sync())
        # beta.12 retained the successful manifest but not its quarantine entry.
        self.edit_policy(quarantine=[])
        self.clock[0] = self.second["expiresAt"] - 850
        self.services.rows.append(dict(self.first, expiresAt=NOW + 1050))
        for _ in range(2):
            self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
            self.assertIsNone(self.policy()["quarantine"][0]["absentObservedAtUtc"])
        self.assertEqual(self.services.disarmed, [])
        self.assertEqual(self.services.created, 2)
        self.services.rows = [self.second]
        self.assert_only_second(self.controller.sync())
        entry, = self.policy()["quarantine"]
        self.assertEqual(entry["creditIdSha256"], self.first["creditIdSha256"])
        self.assertIsNotNone(entry["absentObservedAtUtc"])

    def test_reappearance_does_not_release_a_possibly_dispatched_successor(self) -> None:
        self.finish_first()
        self.assert_only_second(self.controller.sync())
        path = Path(self.policy()["currentJob"]["manifestPath"])
        data = json.loads(path.read_text(encoding="utf-8"))
        data.update(state="WAITING", armed=False)
        data["execution"]["phase"] = "postDispatch"
        path.write_text(json.dumps(data), encoding="utf-8")
        self.services.rows.append(self.first)
        lost = self.controller.sync()
        self.assertEqual(lost["lastResult"]["state"], "INDETERMINATE")
        self.services.rows = [self.second, self.later]
        self.assertEqual(self.controller.enable()["reservationStatus"], "waiting")
        self.services.rows = [self.later]
        self.clock[0] = self.second["expiresAt"] - 1
        self.assertEqual(self.controller.sync()["reservationStatus"], "waiting")
        self.assertEqual(self.services.created, 2)
        self.clock[0] += 1
        self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 3)

    def test_absent_success_does_not_hide_a_late_successor(self) -> None:
        self.finish_first()
        self.clock[0] = self.second["expiresAt"] - MINIMUM + 1
        status = self.controller.sync()
        self.assertEqual(status["lastResult"]["state"], "SUCCEEDED")
        self.assertEqual(status["reservationReason"], LATE)
        self.assertEqual(self.controller.bootstrap_status()["reservationReason"], LATE)
        self.assertEqual(self.services.created, 1)

    def test_absent_unconfirmed_request_still_waits_for_expiry(self) -> None:
        self.finish_first("INDETERMINATE", "POST_DISPATCH_UNCONFIRMED")
        for at in (NOW, self.first["expiresAt"] - 1):
            self.clock[0] = at
            status = self.controller.enable()
            self.assertEqual(status["reservationStatus"], "waiting")
            self.assert_no_reason(status)
        self.clock[0] += 1
        self.assertEqual(self.controller.sync()["reservationReason"], LATE)
        self.assertEqual(self.services.created, 1)

    def test_unfinished_setup_keeps_the_paused_reference_until_verified(self) -> None:
        self.services.rows = [self.later]
        self.controller.enable()
        initial = self.policy()
        task = Path(initial["currentJob"]["manifestPath"])
        before = task.read_bytes()
        for marker, blocked, reason in [
            (None, "INSTALL_TASK_UNVERIFIED", "INSTALL_TASK_UNVERIFIED"),
            ("install-verification.json", "TASK_CONTRACT_INVALID", "TASK_CONTRACT_INVALID"),
            ("python-replacement.json", None, "PYTHON_REPLACEMENT_PENDING"),
        ]:
            with self.subTest(marker=marker, blocked=blocked):
                self.edit_policy(enabled=False, blocked=(
                    {"code": blocked, "atUtc": manager._utc_text(NOW)} if blocked else None
                ))
                if marker:
                    (self.controller.state_dir / marker).write_bytes(b"{}")
                paused = self.policy()
                for operation in (self.controller.enable, self.controller.sync, self.controller.pause,
                                  self.controller.bootstrap_status):
                    status = operation()
                    self.assertFalse(status["enabled"])
                    self.assertEqual(status["blockedCode"], reason)
                    self.assertEqual(manager._human_status(status).lower().count("run setup again"), 1)
                    self.assertEqual(self.policy(), paused)
                    self.assertEqual(task.read_bytes(), before)
                if marker:
                    (self.controller.state_dir / marker).unlink()
        self.edit_policy(blocked=None)
        self.assertEqual(self.controller.enable()["reservationStatus"], "scheduled")
        self.assertEqual(self.policy()["currentJob"], initial["currentJob"])
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.services.disarmed, [])

    def test_wait_has_a_deadline_when_a_prior_job_exists(self) -> None:
        write_manifest(self.root, self.late, state="DISARMED", schema=2)
        self.controller.enable()
        self.services.rows = [self.later]
        status = self.controller.sync()
        self.assertEqual(status["reservationStatus"], "waiting")
        self.assertEqual(status["reservationReason"], manager.WAITING_FOR_PREVIOUS)
        self.assertEqual(status["reservationReasonExpiresAtUtc"], manager._utc_text(self.late["expiresAt"]))
        self.assertIn("Waiting for the previous reset to expire", manager._human_status(status))
        self.assertEqual(self.services.created, 0)
        self.clock[0] = self.late["expiresAt"]
        self.assert_no_reason(self.controller.bootstrap_status())
        self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 1)

    def test_skipped_earlier_candidate_can_release_the_original_job(self) -> None:
        self.services.rows = [self.later]
        self.controller.enable()
        self.services.rows = [self.late, self.later]
        self.assertEqual(self.controller.sync()["reservationReason"], LATE)
        self.services.rows = [self.later]
        self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)

    def test_skipped_candidate_needs_valid_metadata_and_proof_of_absence(self) -> None:
        self.controller.enable()
        entry, = self.policy()["quarantine"]
        self.services.rows = [self.later]
        for key, value in (("grantedAt", True), ("firstSeenAtUtc", None),
                           ("absentObservedAtUtc", "unknown"), ("resetType", "unknown")):
            with self.subTest(key=key):
                self.edit_policy(quarantine=[{**entry, key: value}])
                self.assertEqual(self.controller.sync()["reservationStatus"], "waiting")
                self.assertEqual(self.policy()["quarantine"][0]["reason"], LATE)
        self.edit_policy(quarantine=[dict(entry, reason=manager.SKIPPED_BEFORE_ENROLLMENT)])
        self.assertEqual(self.controller.sync()["blockedCode"], "POLICY_INVALID")
        self.assertEqual(self.services.created, 0)

    def test_unconfirmed_history_or_a_changed_pin_keeps_the_barrier(self) -> None:
        self.controller.enable()
        entry, = self.policy()["quarantine"]
        self.services.rows = [self.later]
        for reason, uncertain in [(LATE, True), ("CLI_CHANGED_TOO_LATE", False)]:
            last = ({"state": "INDETERMINATE", "atUtc": manager._utc_text(NOW - 30),
                     "expiresAtUtc": manager._utc_text(NOW + 180), "failureCode": "LOST"}
                    if uncertain else None)
            self.edit_policy(quarantine=[dict(entry, reason=reason)], lastResult=last)
            status = self.controller.sync()
            self.assertEqual(status["reservationStatus"], "waiting")
            self.assertEqual(self.services.created, 0)
            self.assertEqual(self.policy()["quarantine"][0]["reason"], reason)

    def test_earlier_reset_that_appears_too_late_has_the_same_reason(self) -> None:
        self.services.rows = [self.later]
        self.controller.enable()
        self.services.rows = [self.late, self.later]
        status = self.controller.sync()
        self.assertEqual(self.policy()["quarantine"][0]["reason"], "EARLIER_CREDIT_TOO_LATE")
        self.assertEqual(status["reservationReason"], LATE)
        self.assertEqual(self.controller.bootstrap_status()["reservationReason"], LATE)

    def test_unconfirmed_result_is_not_reported_as_lead_time(self) -> None:
        for state, failure in (
            ("INDETERMINATE", "POST_DISPATCH_UNCONFIRMED"),
            ("NO_ACTION", "POST_DISPATCH_NOTHING_TO_RESET"),
            ("FAILED", "POST_DISPATCH_NO_CREDIT"),
        ):
            with self.subTest(state=state):
                self.controller.policy_path.unlink(missing_ok=True)
                for path in self.controller.manifest_dir.glob("*.json"):
                    path.unlink()
                self.clock[0] = float(NOW)
                self.services.rows = [self.later]
                self.controller.enable()
                path = Path(self.policy()["currentJob"]["manifestPath"])
                set_terminal(path, state, failure_code=failure)
                self.clock[0] = float(self.later["expiresAt"] - 60)
                self.assert_no_reason(self.controller.bootstrap_status())
                status = self.controller.sync()
                self.assertEqual(status["reservationStatus"], "waiting")
                self.assert_no_reason(status)

    def test_unresolved_entry_takes_precedence_until_absence_is_confirmed(self) -> None:
        self.controller.enable()
        late, = self.policy()["quarantine"]
        other = {
            **late, "creditIdSha256": "e" * 64, "reason": "INDETERMINATE",
            "expiresAt": NOW - 1, "absentObservedAtUtc": None,
        }
        self.edit_policy(quarantine=[late, other])
        self.assert_no_reason(self.controller.bootstrap_status())
        other["absentObservedAtUtc"] = manager._utc_text(NOW)
        self.edit_policy(quarantine=[late, other])
        self.assertEqual(self.controller.bootstrap_status()["reservationReason"], LATE)
        other["expiresAt"] = NOW + 60
        self.edit_policy(quarantine=[late, other])
        self.assert_no_reason(self.controller.bootstrap_status())

    def test_cancelled_job_needs_proof_that_nothing_was_sent(self) -> None:
        cases = (
            (self.late, 2, "preDispatch", LATE),
            (self.late, 2, "postDispatch", None),
            (self.later, 2, "postDispatch", None),
            (self.late, 1, None, None),
        )
        for row, schema, phase, expected in cases:
            with self.subTest(schema=schema, phase=phase, late=row is self.late):
                self.controller.policy_path.unlink(missing_ok=True)
                path = write_manifest(self.root, row, state="DISARMED", schema=schema)
                if phase is not None:
                    manifest = json.loads(path.read_text(encoding="utf-8"))
                    manifest["execution"]["phase"] = phase
                    path.write_text(json.dumps(manifest), encoding="utf-8")
                status = self.controller.enable()
                self.assertEqual(self.policy()["quarantine"][0]["reason"], LATE)
                self.assertEqual(status["reservationReason"], expected)
                self.assertEqual(HINT in manager._human_status(status), expected is not None)

    def test_blocked_state_keeps_its_own_explanation(self) -> None:
        self.controller.enable()
        at = manager._utc_text(NOW)
        self.edit_policy(blocked={"code": "ACCOUNT_CHANGED", "atUtc": at})
        self.assert_no_reason(self.controller.bootstrap_status())
        self.edit_policy(blocked={"code": LATE, "atUtc": at})
        status = self.controller.bootstrap_status()
        self.assertEqual(status["reservationReason"], LATE)
        text = manager._human_status(status)
        self.assertNotIn(HINT, text)
        self.assertEqual(text.count(manager.ERROR_MESSAGES[LATE]), 1)

    def test_unverified_clock_hides_the_reason(self) -> None:
        self.controller.enable()
        self.services.time_failure = "TIME_NOT_SYNCHRONIZED"
        self.assert_no_reason(self.controller.bootstrap_status())

    def test_unreadable_manifest_hides_the_reason(self) -> None:
        self.controller.enable()
        policy = self.policy()
        self.controller.manifest_dir.mkdir(exist_ok=True)
        (self.controller.manifest_dir / "bad.json").write_text("{}", encoding="utf-8")
        self.assert_no_reason(self.controller._status_from(policy, None, time_state="unknown"))

    def test_human_output_accepts_status_without_the_new_field(self) -> None:
        self.controller.enable()
        status = self.controller.bootstrap_status()
        del status["reservationReason"]
        self.assertNotIn("Reason:", manager._human_status(status))

    def test_windows_human_output_is_unchanged(self) -> None:
        self.controller.enable()
        status = self.controller.bootstrap_status()
        with mock.patch.object(manager.sys, "platform", "win32"):
            self.assertNotIn("Reason:", manager._human_status(status))


if __name__ == "__main__":
    unittest.main()
