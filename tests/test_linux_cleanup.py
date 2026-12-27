"""Offline checks for direct Linux guard cleanup and manager-owned history."""

import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
import uuid

import codex_reset_guard as guard
import codex_reset_manager as manager
from tests import test_linux_python_recovery as recovery
from tests.test_linux_status_reason import LinuxFake
from tests.test_manager import NOW, credit, set_terminal, write_manifest


def cleanup(path: Path, *, purge: bool = True) -> int:
    args = ["cleanup", "--manifest", str(path)]
    if purge:
        args.append("--purge")
    with (
        mock.patch.object(guard, "_is_linux", return_value=True),
        mock.patch.object(guard.sys, "stdout", io.StringIO()),
        mock.patch.object(guard.sys, "stderr", io.StringIO()),
    ):
        return guard.main(args)


class LinuxCleanupTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.state = self.root / "state"
        self.state.mkdir()
        self.policy = self.state / "policy.json"
        self.job = uuid.uuid4()
        self.ref = {"jobId": str(self.job), "manifestPath": str(self.root / "manifests" / "job.json")}
        self.systemctl = self.enterContext(mock.patch.object(
            guard, "_systemctl_user", side_effect=AssertionError("unexpected systemd call"),
        ))

    def history(self, state="DISARMED", *, schema=2, managed=False, failure_code=None):
        return write_manifest(
            self.root, credit("test", NOW + 3600), job_id=str(self.job), state=state,
            schema=schema, suffix=f"managed-{self.job.hex}" if managed else "job",
            failure_code=failure_code,
        )

    def assert_protected(self, path: Path) -> None:
        log = guard._log_path(path, guard._load_json(path))
        log.parent.mkdir(exist_ok=True)
        log.write_bytes(b"history\n")
        marker = guard._cancel_path(path)
        before = path.read_bytes()
        for purge in (False, True):
            self.assertEqual(cleanup(path, purge=purge), 1)
            self.assertEqual(path.read_bytes(), before)
            self.assertFalse(marker.exists())
            self.assertEqual(log.read_bytes(), b"history\n")
        self.systemctl.assert_not_called()

    def test_paused_manager_protects_an_adopted_legacy_job_by_id_or_path(self) -> None:
        path = self.history(schema=1)
        for ref in (
            self.ref,
            dict(self.ref, jobId=str(uuid.uuid4()), retiredPythonSha256="a" * 64),
            dict(self.ref, jobId=self.job.hex, manifestPath=str(path.with_name("other.json"))),
        ):
            with self.subTest(ref=ref):
                guard._atomic_write_json(self.policy, {"enabled": False, "currentJob": ref})
                self.assert_protected(path)

    def test_missing_or_ambiguous_manager_evidence_cannot_authorize_cleanup(self) -> None:
        path = self.history(managed=True)
        self.assert_protected(path)
        for data in (b"{", b"{}", b'{"currentJob": []}', b'{"currentJob": {}}'):
            self.policy.write_bytes(data)
            self.assert_protected(path)
        guard._atomic_write_json(self.policy, {"currentJob": None})
        for name, value in (
            ("enrollment.json", {"jobId": str(self.job)}),
            ("python-replacement.json", {"currentJob": self.ref}),
            ("install-verification.json", {"files": {path.name: "a" * 64}}),
        ):
            with self.subTest(name=name):
                guard._atomic_write_json(self.state / name, value)
                self.assert_protected(path)
                (self.state / name).unlink()

    def test_indeterminate_record_reaches_manager_quarantine_after_refusal(self) -> None:
        self.enterContext(mock.patch.object(manager.sys, "platform", "linux"))
        self.enterContext(mock.patch.object(Path, "home", return_value=self.root))
        (self.root / "installers").mkdir()
        (self.root / "installers" / "install_linux-one.py").write_bytes(b"# fake")
        target = credit("test", NOW + 3600)
        services = LinuxFake(self.root, [target])
        controller = manager.Controller(self.root, services=services, now=lambda: NOW)
        controller.enable()
        ref = controller._load_policy()["currentJob"]
        path = Path(ref["manifestPath"])
        set_terminal(path, "INDETERMINATE", failure_code=guard.FAILURE_POST_DISPATCH_UNCONFIRMED)
        self.assert_protected(path)
        controller.sync(scheduled=True)
        policy = controller._load_policy()
        self.assertEqual(policy["currentJob"], ref)
        self.assertEqual(policy["lastResult"]["state"], "INDETERMINATE")
        self.assertEqual(policy["quarantine"][0]["creditIdSha256"], target["creditIdSha256"])
        self.assertEqual(services.created, 1)

    def test_only_confirmed_terminal_results_can_be_removed(self) -> None:
        for schema in (1, 2):
            for state in ("UNARMED", "ARMED", "WAITING", "DISPATCHING", "INDETERMINATE"):
                with self.subTest(schema=schema, state=state):
                    self.assert_protected(self.history(state, schema=schema))
        path = self.history("FAILED", failure_code=guard.FAILURE_POST_DISPATCH_TRANSPORT)
        record = guard._load_json(path)
        record["execution"]["phase"] = "postDispatch"
        guard._atomic_write_json(path, record)
        self.assert_protected(path)

    def test_busy_lock_leaves_manifest_and_logs_unchanged(self) -> None:
        path = self.history()
        for lock in (manager.FileLock(self.state / "controller.lock", busy_code="BUSY"),
                     guard.DispatchLock(path), guard.ManifestLock(path)):
            with self.subTest(lock=lock.path), lock:
                self.assert_protected(path)
        with guard.ManifestLock(self.state / "logs"):
            self.assertEqual(cleanup(path), 1)
        self.assertTrue(path.exists())

    def test_unreferenced_standalone_and_legacy_history_still_clean_and_purge(self) -> None:
        for schema in (1, 2):
            with self.subTest(schema=schema):
                path = self.history("SUCCEEDED", schema=schema)
                log = guard._log_path(path, guard._load_json(path))
                self.assertEqual(cleanup(path, purge=False), 0)
                record = guard._load_json(path)
                guard._validate_manifest(record)
                self.assertEqual(record["state"], "CLEANED")
                self.assertEqual(json.loads(log.read_bytes())["event"], "cleaned")
                self.assertEqual(cleanup(path), 0)
                self.assertFalse(path.exists())
                self.assertFalse(log.exists())
        self.systemctl.assert_not_called()

    def test_another_current_job_does_not_prevent_cleaning_detached_history(self) -> None:
        path = self.history(managed=True)
        other = write_manifest(self.root, credit("other", NOW + 7200), schema=1)
        current = manager.Controller._current_ref(manager._read_job(other))
        guard._atomic_write_json(self.policy, {"currentJob": current})
        before = self.policy.read_bytes(), other.read_bytes()
        self.assertEqual(cleanup(path), 0)
        self.assertFalse(path.exists())
        self.assertEqual((self.policy.read_bytes(), other.read_bytes()), before)


class InstalledCleanupTests(recovery.PythonRecoveryCase):
    def setUp(self) -> None:
        super().setUp()
        self.install_with_old_python(older_release=True)
        self.reserve()
        for name, value in (
            ("_is_linux", lambda: True),
            ("_systemd_user_unit_directory", lambda: self.layout.unit_dir),
            ("_secure_systemd_unit_directory", lambda path: None),
            ("_secure_systemd_unit_file", lambda path: None),
            ("_systemd_show", self.systemd.show),
            ("_systemctl_user", lambda words: self.systemd(*words, check=False)),
        ):
            self.enterContext(mock.patch.object(guard, name, value))

    def pause(self):
        # The manager and installer use disarm under their own locks.
        with guard.ManifestLock(self.layout.state / "controller"), guard.DispatchLock(self.manifest):
            record, running = guard._disarm(self.manifest)
        self.assertFalse(running)
        self.assertEqual(record["state"], "DISARMED")
        self.change_policy(enabled=False)
        self.systemd.calls.clear()

    def test_paused_history_is_kept_until_reference_is_released(self) -> None:
        self.pause()
        before = self.observed()
        self.assertEqual(cleanup(self.manifest), 1)
        self.assertEqual(self.observed(), before)
        self.assertEqual(self.systemd.calls, [])
        self.change_policy(currentJob=None)
        self.assertEqual(cleanup(self.manifest), 0)
        for path in (self.manifest, guard._cancel_path(self.manifest),
                     self.layout.unit_dir / self.timer, self.layout.unit_dir / self.service):
            self.assertFalse(path.exists())

    def test_inactive_timer_cannot_hide_running_or_unverified_service(self) -> None:
        self.pause()
        self.change_policy(currentJob=None)
        for active, pid in (("activating", "0"), ("active", "22"), ("inactive", "22")):
            self.systemd.services[self.service] = (active, pid)
            before = self.observed()
            self.assertEqual(cleanup(self.manifest), 1)
            self.assertEqual(self.observed(), before)
        with mock.patch.object(guard, "_systemd_show", side_effect=guard.SystemdQueryTimeoutError):
            self.assertEqual(cleanup(self.manifest), 1)
        self.assertTrue(all(call[0] == "show" for call in self.systemd.calls))

    def test_enabled_timer_or_failed_disable_cannot_produce_a_cleaned_record(self) -> None:
        self.pause()
        self.change_policy(currentJob=None)
        self.systemd.enabled.add(self.timer)
        before = self.observed()
        self.assertEqual(cleanup(self.manifest), 1)
        self.assertEqual(self.observed(), before)
        self.systemd.enabled.clear()
        self.systemd.failing.add(("disable", self.timer))
        before = self.observed()
        self.assertEqual(cleanup(self.manifest, purge=False), 1)
        self.assertEqual(self.observed(), before)
        self.systemd.failing.clear()
        self.assertEqual(cleanup(self.manifest, purge=False), 0)
        with mock.patch.object(guard, "_systemd_query") as query:
            query.return_value = f"{self.service} loaded activating start\n"
            self.assertEqual(cleanup(self.manifest), 1)
            self.assertTrue(self.manifest.is_file())
            query.return_value = ""
            self.assertEqual(cleanup(self.manifest), 0)

    def test_foreign_service_or_failed_unit_removal_preserves_the_record(self) -> None:
        self.pause()
        self.change_policy(currentJob=None)
        service = self.layout.unit_dir / self.service
        original = service.read_bytes()
        service.write_bytes(original.replace(self.manifest.name.encode(), b"other.json"))
        before = self.observed()
        self.assertEqual(cleanup(self.manifest), 1)
        self.assertEqual(self.observed(), before)
        service.write_bytes(original)
        with mock.patch.object(guard, "_delete_task_best_effort", return_value=False):
            self.assertEqual(cleanup(self.manifest, purge=False), 1)
        self.assertEqual(guard._load_json(self.manifest)["state"], "DISARMED")
