"""Linux controller cutovers. Every scheduled task and inventory is a test double."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import codex_reset_manager as manager
from tests.test_linux_status_reason import LinuxFake
from tests.test_manager import NOW, credit


class Interrupted(BaseException):
    """Simulate losing the controller between two durable steps."""


class Services(LinuxFake):
    def __init__(self, root, rows):
        super().__init__(root, rows)
        self.disabled = set()
        self.stop_at = None
        self.running = False

    def check_other_reservations(self, root, tasks):
        # A separate directory is never inspected by this fixture.
        pass

    def consume_tasks(self):
        return [
            manager.ScheduledTask(t.name, t.enabled and t.name not in self.disabled)
            for t in super().consume_tasks()
        ]

    def disarm(self, job):
        if self.stop_at == "disable":
            raise Interrupted
        self.disabled.add(job.task_name)
        if self.stop_at == "retire":
            raise Interrupted
        super().disarm(job)
        if self.stop_at == "after_retire":
            raise Interrupted

    def verify_retired(self, job, **kwargs):
        if self.running or job.task_name not in self.disabled:
            raise manager.ManagerError("DISARM_FAILED")


class ReservationRecoveryTests(unittest.TestCase):
    def setUp(self):
        linux = mock.patch.object(sys, "platform", "linux")
        linux.start()
        self.addCleanup(linux.stop)
        self.reset()

    def reset(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "installers").mkdir()
        (self.root / "installers/install_linux-test.py").write_text("# stub", encoding="ascii")
        self.now = NOW
        self.later = credit("later", NOW + 3600)
        self.early = credit("early", NOW + 1700)
        self.services = Services(self.root, [self.later])
        self.controller = self.reopen()
        self.assertEqual(self.controller.enable()["reservationStatus"], "scheduled")
        self.original = self.policy()["currentJob"]
        self.path = Path(self.original["manifestPath"])
        self.marker = self.path.with_suffix(".json.cancel")

    def reopen(self):
        return manager.Controller(self.root, services=self.services, now=lambda: self.now)

    def policy(self):
        return json.loads(self.controller.policy_path.read_bytes())

    def active(self):
        return [task.name for task in self.services.consume_tasks() if task.enabled]

    def interrupt(self, operation, point):
        self.services.stop_at = point
        try:
            with self.assertRaises(Interrupted):
                operation()
        finally:
            self.services.stop_at = None
        self.controller = self.reopen()

    def test_pause_recovery_preserves_consent_marker_and_one_successor(self):
        for point in ("disable", "retire", "after_retire"):
            with self.subTest(point=point):
                self.reset()
                self.interrupt(self.controller.pause, point)
                self.assertFalse(self.policy()["enabled"])
                old = self.marker.read_bytes()
                before = self.controller.policy_path.read_bytes()
                status = self.controller.bootstrap_status()
                self.assertNotEqual(status["reservationStatus"], "scheduled")
                self.assertIsNone(status["nextProcessAtUtc"])
                if point != "after_retire":
                    self.assertIn("CANCELLATION_CLEANUP_PENDING", self.controller.doctor()["issues"])
                self.assertEqual(before, self.controller.policy_path.read_bytes())
                self.assertFalse(self.controller.sync(scheduled=True)["enabled"])
                self.assertEqual(self.active(), [])
                self.assertEqual(self.services.created, 1)
                self.assertEqual(self.reopen().enable()["reservationStatus"], "scheduled")
                self.assertNotEqual(self.policy()["currentJob"], self.original)
                self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
                self.assertEqual(self.services.created, 2)
                self.assertEqual(len(self.active()), 1)
                self.assertEqual(self.marker.read_bytes(), old)

    def test_immediate_reenable_cannot_keep_cancelled_job_or_skip_a_running_service(self):
        self.interrupt(self.controller.pause, "disable")
        old = self.marker.read_bytes()
        self.services.running = True
        error = self.controller.enable()
        self.assertEqual(error["blockedCode"], "DISARM_FAILED")
        self.assertFalse(self.policy()["enabled"])
        self.assertEqual(self.services.created, 1)
        self.services.running = False
        self.assertEqual(self.reopen().enable()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)
        self.assertNotEqual(self.policy()["currentJob"], self.original)
        self.assertEqual(self.marker.read_bytes(), old)

    def test_unknown_marker_never_authorizes_automatic_replacement(self):
        manager._atomic_json(self.marker, {
            "schemaVersion": 1, "jobId": self.original["jobId"], "requestedAtUtc": manager._utc_text(NOW)
        })
        original = self.marker.read_bytes()
        self.services.rows = [self.early, self.later]
        for op in (self.controller.bootstrap_status, self.controller.sync, self.reopen().sync):
            status = op()
            self.assertEqual(status["blockedCode"], "CANCELLATION_PENDING")
            self.assertIsNone(status["nextProcessAtUtc"])
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.marker.read_bytes(), original)
        self.assertEqual(self.reopen().enable()["reservationStatus"], "scheduled")
        self.assertEqual(self.marker.read_bytes(), original)
        self.assertEqual(self.services.created, 2)

    def test_wrong_marker_or_task_stops_recovery_before_disarm(self):
        for fault in ("wrong_marker", "different_task", "extra_task", "contract"):
            with self.subTest(fault=fault):
                self.reset()
                self.interrupt(self.controller.pause, "disable")
                task, = self.services.consume_tasks()
                if fault == "wrong_marker":
                    self.marker.write_text("{}", encoding="ascii")
                elif fault == "different_task":
                    self.services.task_inventory_override = [manager.ScheduledTask("different.timer", True)]
                elif fault == "extra_task":
                    self.services.extra_tasks = [manager.ScheduledTask("extra.timer", True)]
                else:
                    self.services.task_failure = "TASK_CONTRACT_INVALID"
                original = self.marker.read_bytes()
                status = self.controller.enable()
                self.assertTrue(status["blockedCode"])
                self.assertFalse(self.policy()["enabled"])
                self.assertEqual(self.services.created, 1)
                self.assertNotIn(task.name, self.services.disabled)
                self.assertEqual(self.marker.read_bytes(), original)

    def test_automatic_replacement_only_resumes_with_matching_evidence(self):
        for point in ("disable", "retire", "after_retire"):
            with self.subTest(point=point):
                self.reset()
                self.services.rows = [self.later, self.early]
                self.interrupt(self.controller.sync, point)
                old = self.marker.read_bytes()
                self.assertEqual(self.controller.bootstrap_status()["blockedCode"], "REPLACEMENT_VERIFYING")
                self.services.rows = [self.later, credit("different", self.early["expiresAt"])]
                self.assertEqual(self.controller.sync()["blockedCode"], "CANCELLATION_PENDING")
                self.assertEqual(self.services.created, 1)
                self.services.rows = [self.later, self.early]
                self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
                ref = self.policy()["currentJob"]
                self.assertNotEqual(ref, self.original)
                self.assertEqual(manager._read_job(Path(ref["manifestPath"])).credit_sha256,
                                 self.early["creditIdSha256"])
                self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
                self.assertEqual(self.marker.read_bytes(), old)
                self.assertEqual(len(self.active()), 1)
                self.assertEqual(self.services.created, 2)

    def test_transient_stop_error_keeps_the_exact_replacement_for_recovery(self):
        self.services.rows = [self.later, self.early]
        with mock.patch.object(self.services, "disarm", side_effect=manager.ManagerError("DISARM_FAILED")):
            self.assertEqual(self.controller.sync()["blockedCode"], "DISARM_FAILED")
        self.assertEqual(self.controller.bootstrap_status()["blockedCode"], "REPLACEMENT_VERIFYING")
        old = self.marker.read_bytes()
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.reopen().sync(scheduled=True)["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)
        self.assertEqual(len(self.active()), 1)
        self.assertEqual(self.marker.read_bytes(), old)

    def test_retry_after_retirement_rechecks_the_selection_without_losing_the_intent(self):
        self.services.rows = [self.later, self.early]
        self.interrupt(self.controller.sync, "after_retire")
        blocked = self.policy()["blocked"]
        old = self.marker.read_bytes()
        read = self.services.validate_cli
        calls = 0

        def fail_second_check(expected):
            nonlocal calls
            calls += 1
            if calls == 2:
                raise manager.ManagerError("CLI_VALIDATION_FAILED")
            return read(expected)

        with mock.patch.object(self.services, "validate_cli", side_effect=fail_second_check):
            result = self.reopen().sync(scheduled=True)
        self.assertEqual(calls, 2)
        self.assertEqual(result["blockedCode"], "CLI_VALIDATION_FAILED")
        self.assertEqual(self.policy()["blocked"], blocked)
        self.assertEqual(self.marker.read_bytes(), old)
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.reopen().sync(scheduled=True)["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)
        self.assertEqual(len(self.active()), 1)

    def test_pause_replaces_an_interrupted_automatic_change(self):
        self.services.rows = [self.early, self.later]
        self.interrupt(self.controller.sync, "disable")
        old = self.marker.read_bytes()
        self.assertFalse(self.controller.pause()["enabled"])
        self.assertFalse(self.reopen().sync(scheduled=True)["enabled"])
        self.assertEqual(self.marker.read_bytes(), old)
        self.assertEqual(self.active(), [])
        self.assertEqual(self.services.created, 1)

    def test_replacement_cannot_adopt_a_marker_written_during_validation(self):
        self.services.rows = [self.early, self.later]
        read = self.services.validate_cli

        def publish(expected):
            response = read(expected)
            manager._atomic_json(self.marker, {
                "schemaVersion": 1, "jobId": self.original["jobId"], "requestedAtUtc": manager._utc_text(NOW)
            })
            return response

        with mock.patch.object(self.services, "validate_cli", side_effect=publish):
            self.assertEqual(self.controller.sync()["blockedCode"], "CANCELLATION_PENDING")
        self.assertEqual(self.controller.sync()["blockedCode"], "CANCELLATION_PENDING")
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.services.disarmed, [])

    def hold_for_earlier(self):
        self.now = self.later["expiresAt"] - 840
        self.services.rows = [self.later, credit("first", self.now + 300)]
        status = self.controller.sync()
        self.assertEqual(status["blockedCode"], manager.EARLIER_TOO_LATE)
        self.assertEqual(status["reservationStatus"], "attention")
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.original, self.policy()["currentJob"])
        self.assertEqual(len(self.active()), 1)
        self.now += 60

    def test_full_refresh_releases_the_same_late_reservation(self):
        self.hold_for_earlier()
        self.assertEqual(self.reopen().sync()["blockedCode"], manager.EARLIER_TOO_LATE)
        self.services.rows = [self.later]
        self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.original, self.policy()["currentJob"])
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.services.disarmed, [])

    def test_incomplete_check_cannot_downgrade_an_inventory_hold(self):
        self.hold_for_earlier()
        held = self.policy()["blocked"]
        self.services.rows = [self.later]
        for attr, error in (("cli_failure", "CLI_VALIDATION_FAILED"), ("time_failure", "TIME_NOT_SYNCHRONIZED"),
                            ("cli_failure", "CLI_PACKAGE_MISMATCH"), ("task_failure", manager.TASK_QUERY_TIMEOUT)):
            with self.subTest(error=error), mock.patch.object(self.services, attr, error):
                for method in (self.reopen().sync, self.reopen().enable):
                    self.assertEqual(method()["blockedCode"], manager.EARLIER_TOO_LATE)
                    self.assertEqual(held, self.policy()["blocked"])
        self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
        self.assertEqual(self.original, self.policy()["currentJob"])
        self.assertEqual(self.services.disarmed, [])

    def test_failed_local_inventory_then_clock_error_still_requires_a_complete_refresh(self):
        for code in ("MANIFESTS_UNREADABLE", "MANIFEST_INVALID", "CURRENT_JOB_MISSING"):
            with self.subTest(code=code):
                self.reset()
                self.hold_for_earlier()
                self.services.rows = [self.later]
                saved = self.path.read_bytes()
                if code == "MANIFESTS_UNREADABLE":
                    with mock.patch.object(manager.os, "listdir", side_effect=PermissionError):
                        failed = self.reopen().sync()
                else:
                    if code == "MANIFEST_INVALID":
                        self.path.write_bytes(b"{")
                    else:
                        self.path.unlink()
                    try:
                        failed = self.reopen().sync()
                    finally:
                        self.path.write_bytes(saved)
                self.assertEqual(failed["blockedCode"], code)
                held = self.policy()["blocked"]
                for attr, error in (("time_failure", "TIME_NOT_SYNCHRONIZED"),
                                    ("cli_failure", "CLI_VALIDATION_FAILED")):
                    with mock.patch.object(self.services, attr, error):
                        for method in (self.reopen().sync, self.reopen().enable):
                            self.assertEqual(method()["reservationStatus"], "attention")
                            self.assertEqual(self.policy()["blocked"], held)
                self.assertEqual(self.reopen().sync()["reservationStatus"], "scheduled")
                self.assertEqual(self.original, self.policy()["currentJob"])
                self.assertEqual((self.services.created, self.services.disarmed), (1, []))

    def test_pause_always_wins_during_an_earlier_credit_hold(self):
        self.hold_for_earlier()
        self.assertFalse(self.controller.pause()["enabled"])
        self.services.rows = [self.later]
        self.assertFalse(self.reopen().sync(scheduled=True)["enabled"])
        self.assertEqual(self.active(), [])
        self.assertEqual(self.services.created, 1)

    def test_timer_start_does_not_mislabel_a_held_reservation(self):
        self.hold_for_earlier()
        self.services.task_failure = "TASK_TRIGGER_IN_PROGRESS"
        status = self.controller.sync()
        self.assertEqual(status["reservationStatus"], "attention")
        self.assertEqual(status["blockedCode"], manager.EARLIER_TOO_LATE)
        self.assertNotIn("Automatic use scheduled", manager._human_status(status))

    def test_disabled_consent_precedes_marker_only_while_idle(self):
        save = manager._atomic_json

        def stop_at_marker(path, data):
            if path == self.marker:
                self.assertFalse(self.policy()["enabled"])
                with self.assertRaisesRegex(manager.ManagerError, "LIVE_DISPATCH_ACTIVE"):
                    with self.reopen()._dispatch_lock():
                        self.fail("Guard entered before cancellation was durable")
                raise Interrupted
            save(path, data)

        with mock.patch.object(manager, "_atomic_json", side_effect=stop_at_marker):
            with self.assertRaises(Interrupted):
                self.controller.pause()
        self.assertFalse(self.policy()["enabled"])
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.policy()["blocked"]["code"], "PAUSE_SAVING")
        self.assertFalse(self.reopen().sync(scheduled=True)["enabled"])
        self.assertTrue(self.marker.is_file())
        self.assertEqual(self.active(), [])
        self.assertIsNone(self.policy()["blocked"])
        self.assertEqual(self.services.created, 1)

    def test_attention_shows_persisted_consent_and_stop_action(self):
        self.services.cli_failure = "CLI_VALIDATION_FAILED"
        status = self.controller.enable()
        text = manager._human_status(status)
        self.assertTrue(self.policy()["enabled"])
        self.assertIn("still enabled", text)
        self.assertIn("npm", text)
        self.assertIn("codex-reset-manager pause", text)
        self.assertNotIn("codex-reset-manager enable", text)
        self.assertNotIn("A later sync", manager._human_status(dict(status, enabled=False)))
        for state in ("FAILED", "INDETERMINATE"):
            self.assertNotIn("A later sync", manager._human_status(dict(status, lastResult={"state": state})))

    def test_interrupted_publication_never_displays_the_old_job_as_scheduled(self):
        self.interrupt(self.controller.pause, "disable")
        status = self.reopen().bootstrap_status()
        self.assertEqual(status["reservationStatus"], "cancelling")
        self.assertIsNone(status["nextProcessAtUtc"])
        self.assertIsNone(status["nextExpiresAtUtc"])
        self.assertNotIn("Scheduled", manager._human_status(status))
        resumed = self.reopen().enable()
        self.assertEqual(resumed["reservationStatus"], "scheduled")
        self.assertNotEqual(self.original, self.policy()["currentJob"])
        self.assertEqual(self.services.created, 2)


if __name__ == "__main__":
    unittest.main()
