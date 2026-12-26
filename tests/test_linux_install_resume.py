"""Offline regressions for Linux setup across root changes and recovery holds."""

from __future__ import annotations

import json
import os
import time
import unittest
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager
import install_linux as installer
from tests import test_linux_python_recovery as recovery


resolve_layout = installer._resolve_layout


class InstallationRootTests(recovery.PythonRecoveryCase):
    def setUp(self) -> None:
        super().setUp()
        self.enterContext(mock.patch.dict(os.environ, {}, clear=True))
        self.enterContext(mock.patch.object(Path, "home", return_value=self.base))
        self.enterContext(mock.patch.object(installer, "_resolve_layout", resolve_layout))
        self.layout = resolve_layout()
        self.systemd.unit_dir = self.layout.unit_dir
        for directory in (self.layout.runners, self.layout.installers, self.layout.manifests,
                          self.layout.state, self.layout.logs, self.layout.unit_dir):
            directory.mkdir(parents=True)
        self.install_with_old_python()
        self.reserve()
        self.other = self.base / "other"
        self.service_path = self.layout.unit_dir / installer.MANAGER_SERVICE

    def reject_before_writes(self, *args: str) -> str:
        self.systemd.calls.clear()
        with (mock.patch.object(installer, "_prepare_directories") as prepare,
              mock.patch.object(installer, "_validate_python") as python):
            error = self.refused(*args)
        prepare.assert_not_called()
        python.assert_not_called()
        self.assertTrue(all(call[0] == "show" for call in self.systemd.calls))
        self.assertIn(self.timer, self.systemd.active & self.systemd.enabled)
        return error

    def test_changed_xdg_and_explicit_root_leave_original_reservation_alone(self) -> None:
        os.environ["XDG_DATA_HOME"] = str(self.other)
        for args, requested in (((), resolve_layout().root),
                                (("--install-root", str(self.other), recovery.FLAG), self.other)):
            message = self.reject_before_writes(*args)
            self.assertIn(str(requested), message)
            self.assertIn(str(self.layout.root), message)
            self.assertIn("--install-root", message)
            self.assertFalse(self.other.exists())

        current = self.policy()["currentJob"]
        paths = [self.manifest, self.layout.unit_dir / self.timer, self.layout.unit_dir / self.service]
        original = [path.read_bytes() for path in paths]
        # Both an explicit return to the original root and an empty XDG
        # variable must keep the same job, including its trigger and expiry.
        for args in (("--install-root", str(self.layout.root)), ()):
            if not args:
                os.environ["XDG_DATA_HOME"] = ""
            result = self.setup(*args, python=self.old_python)
            self.assertEqual(result["installRoot"], str(self.layout.root))
            self.assertEqual(result["automaticUse"], "enabled")
            self.assertEqual(self.policy()["currentJob"], current)
            self.assertEqual([path.read_bytes() for path in paths], original)
            self.assertIn(self.timer, self.systemd.active & self.systemd.enabled)
            guard._check_manager_binding(self.manifest, json.loads(original[0]), committed=True)

    def test_split_service_wrapper_or_policy_cannot_redirect_setup(self) -> None:
        root = self.layout.root
        for path, quote in ((self.service_path, installer._unit_quote),
                            (self.layout.wrapper, lambda value: installer.shlex.quote(str(value)))):
            original = path.read_bytes()
            path.write_bytes(original.replace(quote(root).encode(), quote(self.other).encode()))
            message = self.reject_before_writes()
            self.assertIn(str(self.other), message)
            self.assertIn(str(root), message)
            path.write_bytes(original)
        for field in ("runtimeGuard", "runtimeInstaller", "currentJob"):
            previous = self.policy()[field]
            if field == "currentJob":
                pin = {**previous, "manifestPath": str(self.other / "manifests" / self.manifest.name)}
            else:
                pin = str(self.other / Path(previous).relative_to(root))
            self.change_policy(**{field: pin})
            self.assertIn(str(self.other), self.reject_before_writes())
            self.change_policy(**{field: previous})

    def test_ambiguous_or_overridden_manager_is_rejected_before_discovery(self) -> None:
        original = self.service_path.read_bytes()
        self.service_path.write_bytes(original + b" ExecStart =/other\n")
        self.reject_before_writes()
        self.service_path.write_bytes(original)
        self.systemd.drop_ins[installer.MANAGER_SERVICE] = "/other.conf"
        self.reject_before_writes("--npm-path", str(self.npm))
        self.systemd.drop_ins.clear()
        self.layout.wrapper.write_bytes(b"#!/bin/sh\nexec broken\n")
        self.reject_before_writes()

    def test_root_is_rechecked_before_cancelling(self) -> None:
        self.remove_old_python()
        original = self.layout.wrapper.read_bytes()
        redirected = original.replace(str(self.layout.root).encode(), str(self.other).encode())
        trust = installer._validate_full_cli_trust_pinned

        def change(*args):
            self.layout.wrapper.write_bytes(redirected)
            return trust(*args)

        with (mock.patch.object(installer, "_validate_full_cli_trust_pinned", change),
              self.assertRaisesRegex(installer.InstallError, "wrapper")):
            self.setup(recovery.FLAG)
        self.assertEqual(self.layout.wrapper.read_bytes(), redirected)
        self.assertTrue(self.policy()["enabled"])
        self.assertIn(self.timer, self.systemd.active & self.systemd.enabled)
        self.assertFalse(self.guard_calls)

    def test_preexisting_split_can_be_paused_at_the_original_root(self) -> None:
        # beta.12 published both launchers and a fresh policy at B, leaving
        # the armed job at A. Even after a sync disables its timer, A owns it.
        old = self.layout
        new = resolve_layout(self.other)
        for directory in (new.state, new.runners, new.installers, new.logs, new.manifests):
            directory.mkdir(parents=True)
        policy = self.old_policy.copy()
        for field in ("runtimeGuard", "runtimeInstaller"):
            policy[field] = str(new.root / Path(policy[field]).relative_to(old.root))
        manager_name = Path(installer._exec_start(self.service_path.read_bytes())[2]).name
        runtime = installer.RuntimeFiles(
            self.old_python, self.base / "codex", self.base / "codex-home",
            Path(policy["runtimeGuard"]), new.runners / manager_name, Path(policy["runtimeInstaller"]),
            npm=self.npm,
        )
        self.service_path.write_bytes(installer._manager_service(runtime, new))
        new.wrapper.write_bytes(installer._wrapper(runtime, new))
        (new.state / "policy.json").write_bytes(installer._json_bytes(policy))
        self.layout = new
        old_policy = old.state / "policy.json"
        for active in (True, False):
            if not active:
                self.systemd("disable", "--now", self.timer)
            before = old_policy.read_bytes(), self.manifest.read_bytes()
            message = self.refused("--install-root", str(new.root))
            self.assertIn(str(new.root), message)
            self.assertIn(f"--root {installer.shlex.quote(str(old.root))} pause", message)
            self.assertEqual((old_policy.read_bytes(), self.manifest.read_bytes()), before)
        with mock.patch.object(installer, "MANIFEST_MAX_BYTES", len(before[1]) - 1):
            self.assertIn("size limit", self.refused("--install-root", str(new.root)))
        # Exercise the suggested recovery with only the simulated systemd.
        services = manager.LinuxServices(old.root)
        controller = manager.Controller(old.root, services=services)
        with (mock.patch.object(controller, "_notify_once"),
              mock.patch.object(services, "_guard_module", return_value=guard),
              mock.patch.object(guard, "_log_event"),
              mock.patch.object(guard, "_is_linux", return_value=True),
              mock.patch.object(guard, "_systemctl_user", lambda args: self.systemd(*args))):
            self.assertFalse(controller.pause()["enabled"])
        self.assertEqual(json.loads(self.manifest.read_bytes())["state"], "DISARMED")
        self.assertFalse(json.loads(old_policy.read_bytes())["enabled"])
        self.assertEqual(self.setup("--install-root", str(new.root))["automaticUse"], "paused")
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)


class VerificationHoldTests(recovery.PythonRecoveryCase):
    def lose_final_queries(self, *, waiting: bool = False) -> None:
        self.install_with_old_python()
        self.reserve(expires_in=1800)
        if waiting:
            guard._update_manifest_state(self.manifest, json.loads(self.manifest.read_bytes()), "WAITING")
        state = installer._unit_state
        queries = 0

        def timeout(name):
            nonlocal queries
            if name == self.timer:
                queries += 1
                if queries in (3, 4):
                    raise installer.InstallError("systemd timed out")
            return state(name)

        with (mock.patch.object(installer, "_unit_state", timeout),
              self.assertRaisesRegex(installer.InstallError, "paused and blocked")):
            self.setup(python=self.old_python)
        self.assertEqual(queries, 4)
        self.assertFalse(self.policy()["enabled"])
        self.assertEqual(self.policy()["blocked"]["code"], "INSTALL_TASK_UNVERIFIED")
        self.record = self.layout.state / "install-verification.json"
        self.assertTrue(self.record.is_file())

    def fail_before_dispatch(self) -> None:
        job = json.loads(self.manifest.read_bytes())
        self.expiry = job["target"]["expiresAt"]
        with (mock.patch.object(guard, "_is_linux", return_value=True),
              mock.patch.object(guard, "_log_event"),
              mock.patch.object(guard, "_systemctl_user", lambda args: self.systemd(*args)),
              mock.patch.object(time, "time", return_value=self.expiry - 345)):
            with self.assertRaises(guard.GuardError):
                guard._check_manager_binding(self.manifest, job, committed=True)
            guard._record_live_guard_failure(self.manifest, guard.SafetyCheckError("task", "paused"))
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
        self.assertEqual(json.loads(self.manifest.read_bytes())["execution"]["failureCode"],
                         "PRE_DISPATCH_TASK_CONTRACT")

    def test_stopped_pre_dispatch_failure_releases_only_the_install_hold(self) -> None:
        for waiting, args in ((False, ()), (True, (recovery.FLAG,))):
            with self.subTest(waiting=waiting):
                self.setUp()
                self.lose_final_queries(waiting=waiting)
                current = self.policy()["currentJob"]
                self.fail_before_dispatch()
                evidence = self.manifest.read_bytes()
                self.systemd.services[self.service] = ("failed", "0")
                with mock.patch.object(time, "time", return_value=self.expiry + 60):
                    self.assertEqual(self.setup(*args, python=self.old_python)["automaticUse"], "paused")
                self.assertFalse(self.record.exists())
                self.assertIsNone(self.policy()["blocked"])
                self.assertFalse(self.policy()["enabled"])
                self.assertEqual(self.policy()["currentJob"]["jobId"], current["jobId"])
                self.assertEqual(self.manifest.read_bytes(), evidence)
                self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
                self.assertFalse(self.guard_calls)

    def test_changed_identity_dispatch_evidence_or_unstopped_job_keeps_hold(self) -> None:
        self.lose_final_queries()
        saved = self.record.read_bytes()
        self.fail_before_dispatch()
        evidence = self.manifest.read_bytes()
        for field, value in (("phase", "postDispatch"), ("failureCode", "PRE_DISPATCH_CLI_VALIDATION"),
                             ("result", "INDETERMINATE")):
            self.change_manifest("FAILED", **{field: value})
            self.refused()
            self.manifest.write_bytes(evidence)
        job = json.loads(evidence)
        job["target"]["grantedAt"] -= 1
        guard._atomic_write_json(self.manifest, job)
        self.refused()
        self.manifest.write_bytes(evidence)
        self.change_policy(accountEmailSha256="b" * 64)
        self.refused(recovery.FLAG)
        self.change_policy(accountEmailSha256=recovery.ACCOUNT)
        self.systemd.services[self.service] = ("inactive", "123")
        self.refused()
        self.systemd.services.clear()
        self.systemd.enabled.add(self.timer)
        self.refused()
        self.systemd.enabled.discard(self.timer)
        self.systemd.drop_ins[self.service] = "/override.conf"
        self.refused()
        self.systemd.drop_ins.clear()
        unit = self.layout.unit_dir / self.service
        unit.write_bytes(unit.read_bytes() + b"# modified\n")
        self.refused()
        self.assertFalse(self.policy()["enabled"])
        self.assertEqual(self.record.read_bytes(), saved)

    def test_oversized_manifest_on_verification_reread_preserves_hold(self) -> None:
        self.lose_final_queries()
        self.fail_before_dispatch()
        verify = installer._verified_hold_failure

        def grow(*args):
            self.manifest.write_bytes(b" " * (installer.MANIFEST_MAX_BYTES + 1))
            return verify(*args)

        with (mock.patch.object(installer, "_verified_hold_failure", grow),
              self.assertRaisesRegex(installer.InstallError, "size limit")):
            self.setup(python=self.old_python)
        self.assertTrue(self.record.is_file())
        self.assertFalse(self.policy()["enabled"])
        self.assertEqual(self.policy()["blocked"]["code"], "INSTALL_TASK_UNVERIFIED")

    def test_account_and_inventory_failures_recheck_both_retired_units(self) -> None:
        for code in ("PRE_DISPATCH_ACCOUNT_MISMATCH", "PRE_DISPATCH_INVENTORY_INVALID"):
            with self.subTest(code=code):
                self.setUp()
                self.install_with_old_python()
                self.reserve(enabled=False)
                self.systemd("disable", "--now", self.timer)
                guard._update_manifest_state(self.manifest, json.loads(self.manifest.read_bytes()),
                                             "FAILED", armed=False, failure_code=code)
                evidence = self.manifest.read_bytes()
                self.systemd.drop_ins[self.timer] = "/override.conf"
                self.assertIn("contract differs", self.refused())
                self.systemd.drop_ins.clear()
                self.systemd.services[self.service] = ("activating", "42")
                self.assertIn("has not stopped", self.refused())
                self.systemd.services.clear()
                self.assertEqual(self.setup()["automaticUse"], "paused")
                self.assertEqual(self.manifest.read_bytes(), evidence)
                self.assertIn("retiredPythonSha256", self.policy()["currentJob"])
                self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)


if __name__ == "__main__":
    unittest.main()
