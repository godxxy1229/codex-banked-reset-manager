"""Read-only doctor checks for the recurring Linux sync, without a user bus."""

from __future__ import annotations

import io
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import codex_reset_manager as manager
from install_linux import MANAGER_SERVICE, MANAGER_TIMER
from tests.test_linux_status_reason import LinuxFake
from tests.test_manager import NOW, FakeServices, credit, snapshot


def show(timer: dict[str, str] | None = None, service: dict[str, str] | None = None) -> str:
    common = dict(LoadState="loaded", NeedDaemonReload="no", Result="success")
    units = (
        dict(common, Id=MANAGER_SERVICE, UnitFileState="static", ActiveState="inactive",
             SubState="dead") | (service or {}),
        dict(common, Id=MANAGER_TIMER, Unit=MANAGER_SERVICE, UnitFileState="enabled",
             ActiveState="active", SubState="waiting") | (timer or {}),
    )
    # Deliberately reverse the order requested by the manager.
    return "\n\n".join("\n".join(f"{k}={v}" for k, v in unit.items()) for unit in units) + "\n"


class SyncDiagnosticsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(mock.patch.object(Path, "home", return_value=self.root))
        self.enterContext(mock.patch.object(manager.sys, "platform", "linux"))
        self.enterContext(mock.patch.dict(os.environ, {
            "CODEX_RESET_MANAGER_RUNTIME_INSTALLER": __file__,
            "CODEX_RESET_MANAGER_RUNTIME_GUARD": __file__,
        }))
        self.which = self.enterContext(mock.patch.object(manager.shutil, "which", return_value="systemctl"))
        self.run = self.enterContext(mock.patch.object(manager.subprocess, "run"))
        self.controller = manager.Controller(self.root, now=lambda: NOW)
        self.services = self.controller.services
        self.enterContext(mock.patch.object(self.services, "time_status", return_value="synchronized"))
        self.enterContext(mock.patch.object(self.services, "validate_cli", return_value=snapshot([])))
        self.enterContext(mock.patch.object(self.services, "consume_tasks", return_value=[]))
        self.enterContext(mock.patch.object(self.services, "maintain_logs", return_value=True))
        self.controller.enable()

    def test_doctor_reports_log_trouble_without_changing_the_schedule_or_the_marker(self) -> None:
        import codex_reset_guard as guard

        self.services._guard = guard
        self.run.return_value = subprocess.CompletedProcess([], 0, show(), "")
        marker = self.controller.state_dir / "logs.lock"
        marker.write_bytes(b"0!")
        before = self.controller.policy_path.read_bytes()
        status = self.controller.bootstrap_status()
        self.assertEqual(self.controller.doctor(), {
            "healthy": False, "issues": ["LOG_RECORDS_MAY_BE_MISSING"], "status": status,
        })
        self.assertEqual(self.controller.policy_path.read_bytes(), before)
        self.assertEqual(marker.read_bytes(), b"0!")
        marker.write_bytes(b"0" + str(NOW + 1).encode("ascii"))
        self.assertTrue(self.controller.doctor()["healthy"])

    def test_healthy_idle_and_running_service_need_one_read_per_doctor(self) -> None:
        for body in (
            show(),
            show({"SubState": "running"}, {"ActiveState": "activating", "SubState": "start"}),
            show({"SubState": "running"}, {"ActiveState": "active", "SubState": "running"}),
        ):
            with self.subTest(body=body):
                self.run.reset_mock()
                self.run.return_value = subprocess.CompletedProcess([], 0, body, "")
                status = self.controller.bootstrap_status()
                report = self.controller.doctor()
                self.assertEqual(report, {"healthy": True, "issues": [], "status": status})
                self.run.assert_called_once()
                argv = self.run.call_args.args[0]
                self.assertEqual(argv[:4], ["systemctl", "--user", "show", "--no-pager"])
                self.assertEqual(argv[-2:], [MANAGER_TIMER, MANAGER_SERVICE])
                self.assertEqual(set(argv[4:-2]), {"--property=" + key for key in (
                    "Id", "LoadState", "UnitFileState", "ActiveState", "SubState",
                    "NeedDaemonReload", "Unit", "Result",
                )})
                self.assertLessEqual(self.run.call_args.kwargs["timeout"], 20)

    def test_doctor_distinguishes_sync_problems_without_a_reservation(self) -> None:
        stopped = dict(ActiveState="inactive", SubState="dead")
        missing = dict(stopped, LoadState="not-found", UnitFileState="")
        for timer, service, issue in (
            (stopped, {}, "SYNC_TIMER_STOPPED"),
            ({"SubState": "elapsed"}, {}, "SYNC_TIMER_ELAPSED"),
            ({"UnitFileState": "disabled"}, {}, "SYNC_TIMER_DISABLED"),
            (dict(stopped, UnitFileState="disabled"), {}, "SYNC_TIMER_DISABLED"),
            (dict(missing, Unit=""), {}, "SYNC_TIMER_MISSING"),
            (dict(missing, Unit=""), missing, "SYNC_TIMER_MISSING"),
            (stopped, missing, "SYNC_SERVICE_MISSING"),
            ({"UnitFileState": "enabled-runtime"}, {}, "SYNC_TIMER_RUNTIME_ONLY"),
            ({"Unit": "private-other.service"}, {}, "SYNC_TIMER_WRONG_SERVICE"),
            ({"NeedDaemonReload": "yes"}, {}, "SYNC_RELOAD_NEEDED"),
            ({}, {"NeedDaemonReload": "yes"}, "SYNC_RELOAD_NEEDED"),
            ({"ActiveState": "failed", "SubState": "failed", "Result": "resources"}, {}, "SYNC_TIMER_FAILED"),
            ({}, {"ActiveState": "failed", "SubState": "failed", "Result": "exit-code"}, "SYNC_SERVICE_FAILED"),
            ({}, {"Result": "timeout"}, "SYNC_SERVICE_FAILED"),
        ):
            with self.subTest(timer=timer, service=service):
                self.run.return_value = subprocess.CompletedProcess([], 0, show(timer, service), "")
                report = self.controller.doctor()
                self.assertFalse(report["healthy"])
                self.assertEqual(report["issues"], [issue])
                self.assertNotIn("private", json.dumps(report))
                self.assertEqual(len(manager.ERROR_MESSAGES[issue].splitlines()), 1)

    def test_ambiguous_or_incomplete_replies_do_not_prove_absence_or_health(self) -> None:
        service, timer = show().split("\n\n")
        for body in (
            "", timer, service, show() + "\n" + timer, show() + "Unexpected=private\n",
            show() + "Result=success\n", show() + "invalid\n",
            show().replace("Result=success\n", "", 1),
            show().replace(f"Unit={MANAGER_SERVICE}\n", ""),
            show({"Id": MANAGER_SERVICE}), show(service={"Id": "other.service"}),
            show({"Unit": ""}), show({"NeedDaemonReload": "unknown"}),
            show({"LoadState": "not-found"}), show({"UnitFileState": "masked"}),
            show({"SubState": "unexpected"}), show(service={"LoadState": "masked"}),
            show({"ActiveState": "inactive"}), show(service={"UnitFileState": "masked"}),
            show(service={"ActiveState": "active", "SubState": "exited"}),
        ):
            with self.subTest(body=body):
                self.run.return_value = subprocess.CompletedProcess([], 0, body, "")
                self.assertEqual(self.services.sync_timer_issue(), "SYNC_TIMER_UNVERIFIED")

    def test_query_errors_are_bounded_and_never_report_missing(self) -> None:
        missing = show({"LoadState": "not-found", "ActiveState": "inactive", "SubState": "dead",
                        "UnitFileState": "", "Unit": ""})
        for reply in (
            subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: Connection refused"),
            subprocess.CompletedProcess([], 1, missing, ""),
            subprocess.CompletedProcess([], 4, show(), ""),
            subprocess.CompletedProcess([], 0, missing, "private warning"),
            subprocess.TimeoutExpired("systemctl", 10, output=missing),
            PermissionError("private path"), UnicodeError("private data"),
        ):
            with self.subTest(reply=reply):
                self.run.reset_mock()
                self.run.side_effect = [reply]
                self.assertEqual(self.controller.doctor()["issues"], ["SYNC_TIMER_UNVERIFIED"])
                self.run.assert_called_once()
        self.run.side_effect = [subprocess.CompletedProcess([], 4, missing, "")]
        self.assertEqual(self.controller.doctor()["issues"], ["SYNC_TIMER_MISSING"])
        self.which.return_value = None
        self.assertEqual(self.controller.doctor()["issues"], ["SYNC_TIMER_UNVERIFIED"])

    def test_no_timer_query_for_status_sync_pause_or_non_linux_backend(self) -> None:
        self.controller.bootstrap_status()
        self.controller.sync()
        self.controller.sync(scheduled=True)
        other = manager.Controller(self.root, services=FakeServices(self.root, []), now=lambda: NOW)
        self.assertTrue(other.doctor()["healthy"])
        self.controller.pause()
        self.assertTrue(self.controller.doctor()["healthy"])
        self.run.assert_not_called()
        self.which.assert_not_called()

    def test_linux_fake_never_uses_the_real_sync_query(self) -> None:
        fake = LinuxFake(self.root, [])
        controller = manager.Controller(self.root, services=fake, now=lambda: NOW)
        self.assertTrue(controller.doctor()["healthy"])
        self.which.assert_not_called()
        self.run.assert_not_called()

    def test_doctor_keeps_the_reservation_and_reports_other_issues(self) -> None:
        fake = LinuxFake(self.root, [credit("private", NOW + 5_000)])
        controller = manager.Controller(self.root, services=fake, now=lambda: NOW)
        self.assertEqual(controller.sync()["reservationStatus"], "scheduled")
        fake.cli_failure = "CLI_VALIDATION_FAILED"

        def files() -> dict[Path, bytes]:
            return {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()}

        before = files()
        notifications = list(fake.notifications)
        with mock.patch.object(fake, "sync_timer_issue", return_value="SYNC_TIMER_DISABLED"):
            report = controller.doctor()
        self.assertEqual(report["issues"], ["CLI_VALIDATION_FAILED", "SYNC_TIMER_DISABLED"])
        self.assertEqual(report["status"], controller.bootstrap_status())
        self.assertEqual(report["status"]["reservationStatus"], "scheduled")
        self.assertEqual(files(), before)
        self.assertEqual(fake.notifications, notifications)
        self.assertEqual(fake.disarmed, [])
        self.assertEqual(fake.disabled_tasks, [])
        self.run.assert_not_called()

    def test_doctor_output_is_terse_and_never_includes_raw_values(self) -> None:
        for body, issue in ((show(), None), (show({"Unit": "private.service"}), "SYNC_TIMER_WRONG_SERVICE")):
            self.run.return_value = subprocess.CompletedProcess([], 0, body, "")
            with (mock.patch.object(manager, "Controller", return_value=self.controller),
                  mock.patch.object(manager.sys, "stdout", new_callable=io.StringIO) as output):
                code = manager.main(["--root", str(self.root), "doctor"])
            self.assertEqual(code, int(issue is not None))
            if issue:
                self.assertEqual(output.getvalue().splitlines(), [
                    "One or more safety checks need attention.", "- " + manager.ERROR_MESSAGES[issue],
                ])
                self.assertNotIn("private", output.getvalue())
            else:
                self.assertEqual(output.getvalue(), "All safety checks passed.\n")
