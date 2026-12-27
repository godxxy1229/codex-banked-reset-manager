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
select_home = installer._select_codex_home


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


class ReservationHomeTests(recovery.PythonRecoveryCase):
    def setUp(self) -> None:
        super().setUp()
        self.install_with_old_python()
        self.home = self.base / "codex-home"
        self.other = self.base / "new home 100%"
        self.enterContext(mock.patch.dict(os.environ, {"CODEX_HOME": str(self.other)}))
        self.enterContext(mock.patch.object(installer, "_select_codex_home", select_home))
        self.enterContext(mock.patch.object(installer, "_validate_codex_home", lambda path: path))

    def test_home_change_cannot_split_an_active_job_or_cancel_it_for_python_repair(self) -> None:
        self.reserve()
        before = self.manifest.read_bytes()
        for options in ((), ("--codex-home", str(self.home))):
            self.assertEqual(self.setup(*options, python=self.old_python)["automaticUse"], "enabled")
            self.assertEqual(installer._existing_codex_home_pin(self.layout), self.home)
            self.assertEqual(self.manifest.read_bytes(), before)
        self.remove_old_python()
        for options in ((), (recovery.FLAG,)):
            self.assertIn("different CODEX_HOME", self.refused("--codex-home", str(self.other), *options))
        self.assertTrue(self.policy()["enabled"])
        self.assertIn(self.timer, self.systemd.active & self.systemd.enabled)

    def test_paused_and_idle_installations_can_change_home_without_changing_consent(self) -> None:
        self.change_policy(enabled=True, accountEmailSha256=recovery.ACCOUNT)
        self.assertEqual(self.setup("--codex-home", str(self.other), python=self.old_python)["automaticUse"],
                         "enabled")
        self.assertEqual(installer._existing_codex_home_pin(self.layout), self.other)
        self.setup("--codex-home", str(self.home), python=self.old_python)
        self.reserve()
        self.remove_old_python()
        self.assertEqual(self.setup(recovery.FLAG)["automaticUse"], "paused")
        evidence = self.manifest.read_bytes()
        before = self.observed()
        self.systemd.failing.add(("enable", installer.MANAGER_TIMER))
        with self.assertRaises(installer.InstallError):
            self.setup("--codex-home", str(self.other))
        self.assertEqual(self.observed(), before)
        self.systemd.failing.clear()
        self.assertEqual(self.setup("--codex-home", str(self.other))["automaticUse"], "paused")
        self.assertEqual(installer._existing_codex_home_pin(self.layout), self.other)
        self.assertEqual(self.policy()["accountEmailSha256"], recovery.ACCOUNT)
        self.assertEqual(self.manifest.read_bytes(), evidence)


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

    def fail_before_dispatch(self, *, disable_fails: bool = False) -> None:
        job = json.loads(self.manifest.read_bytes())
        self.expiry = job["target"]["expiresAt"]
        if disable_fails:
            self.systemd.failing.add(("disable", self.timer))
        with (mock.patch.object(guard, "_is_linux", return_value=True),
              mock.patch.object(guard, "_log_event"),
              mock.patch.object(guard, "_systemctl_user", lambda args: self.systemd(*args, check=False)),
              mock.patch.object(time, "time", return_value=self.expiry - 345)):
            with self.assertRaises(guard.GuardError):
                guard._check_manager_binding(self.manifest, job, committed=True)
            guard._record_live_guard_failure(self.manifest, guard.SafetyCheckError("task", "paused"))
        self.assertEqual(self.timer in self.systemd.active, disable_fails)
        self.assertEqual(self.timer in self.systemd.enabled, disable_fails)
        self.assertEqual(json.loads(self.manifest.read_bytes())["execution"]["failureCode"],
                         "PRE_DISPATCH_TASK_CONTRACT")

    def test_trigger_during_python_replacement_keeps_guard_result_and_consent(self) -> None:
        for reuse, after_expiry in ((True, False), (False, True)):
            with self.subTest(reuse=reuse, after_expiry=after_expiry):
                self.setUp()
                self.interrupt_before_disarm()
                self.fail_before_dispatch(disable_fails=after_expiry)
                self.systemd.failing.clear()
                self.systemd.services[self.service] = ("failed", "0")
                self.assertIn(recovery.FLAG, self.refused())
                evidence, policy = self.manifest.read_bytes(), self.policy()
                selected = self.old_python if reuse else self.new_python
                when = self.expiry + 1 if after_expiry else self.expiry - 300
                with mock.patch.object(time, "time", return_value=when):
                    self.assertEqual(self.setup(recovery.FLAG, python=selected)["automaticUse"], "paused")
                self.assert_uses_python(selected)
                self.assertEqual(self.manifest.read_bytes(), evidence)
                self.assertFalse(self.manifest.with_suffix(".json.cancel").exists())
                self.assertFalse((self.layout.state / "python-replacement.json").exists())
                for key in ("accountEmailSha256", "blocked", "lastResult", "enabled"):
                    self.assertEqual(self.policy()[key], policy[key])
                self.assertEqual(self.policy()["currentJob"]["jobId"], policy["currentJob"]["jobId"])
                self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
                self.assertFalse(self.guard_calls)

    def test_failed_replacement_cannot_release_changed_evidence_or_unknown_runtime(self) -> None:
        self.interrupt_before_disarm(older_release=True)
        self.fail_before_dispatch()
        evidence = self.manifest.read_bytes()
        for change in ({"phase": "postDispatch"}, {"failureCode": "PRE_DISPATCH_CLI_VALIDATION"}):
            self.change_manifest("FAILED", **change)
            self.refused(recovery.FLAG)
            self.manifest.write_bytes(evidence)
        job = json.loads(evidence)
        job["target"]["grantedAt"] -= 1
        guard._atomic_write_json(self.manifest, job)
        self.refused(recovery.FLAG)
        self.manifest.write_bytes(evidence)
        before = self.observed()
        with self.assertRaisesRegex(installer.InstallError, "TASK_CONTRACT_INVALID"):
            self.setup(recovery.FLAG)
        self.assertEqual(self.observed(), before)
        result = self.setup(recovery.FLAG, "--source-guard", str(self.base / "codex_reset_guard.py"))
        self.assertEqual(result["automaticUse"], "paused")
        self.assertEqual(self.manifest.read_bytes(), evidence)

    def test_second_interruption_after_publishing_the_retired_python_pin(self) -> None:
        self.interrupt_before_disarm()
        self.fail_before_dispatch()
        evidence = self.manifest.read_bytes()
        write = installer._atomic_write

        def exit_after_service(path, data, mode):
            write(path, data, mode)
            if path.name == installer.MANAGER_SERVICE:
                self.systemd.reload_needed.add(path.name)
                raise SystemExit

        with (mock.patch.object(installer, "_atomic_write", exit_after_service),
              mock.patch.object(installer, "_rollback_normal_install"), self.assertRaises(SystemExit)):
            self.setup(recovery.FLAG)
        current = self.policy()["currentJob"]
        self.assertIn("retiredPythonSha256", current)
        self.change_policy(currentJob=dict(current, retiredPythonSha256="0" * 64))
        with self.assertRaisesRegex(installer.InstallError, "RETIRED_PYTHON_UNVERIFIED"):
            self.setup(recovery.FLAG)
        self.assertTrue((self.layout.state / "python-replacement.json").exists())
        self.change_policy(currentJob=current)
        self.assertEqual(self.setup(recovery.FLAG)["automaticUse"], "paused")
        self.assertEqual(self.policy()["currentJob"], current)
        self.assertEqual(self.manifest.read_bytes(), evidence)
        self.assertFalse((self.layout.state / "python-replacement.json").exists())

    def test_overlapping_holds_require_both_original_records_until_commit(self) -> None:
        self.lose_final_queries()
        self.remove_old_python()
        with (mock.patch.object(installer, "_invoke_guard_cli", side_effect=KeyboardInterrupt),
              self.assertRaises(KeyboardInterrupt)):
            self.setup(recovery.FLAG)
        self.interpreter(self.old_python.name)
        self.fail_before_dispatch()
        pending = self.layout.state / "python-replacement.json"
        for record in (pending, self.record):
            saved = record.read_bytes()
            record.write_bytes(saved + b" ")
            self.refused(recovery.FLAG)
            record.write_bytes(saved)

        def change_record(*args):
            self.run_manager(*args)
            pending.write_bytes(b"{}")

        intent = pending.read_bytes()
        paused = self.policy()
        with (mock.patch.object(installer, "_invoke_manager", change_record),
              self.assertRaisesRegex(installer.InstallError, "changed during installation")):
            self.setup(recovery.FLAG)
        self.assertEqual(self.policy(), paused)
        self.assertTrue(self.record.exists())
        self.assertEqual(pending.read_bytes(), b"{}")
        pending.write_bytes(intent)
        self.assertEqual(self.setup(recovery.FLAG)["automaticUse"], "paused")
        self.assertIsNone(self.policy()["blocked"])
        self.assertFalse(pending.exists() or self.record.exists())

    def test_failed_disable_retries_only_the_verified_timer_after_bus_recovery(self) -> None:
        self.lose_final_queries(waiting=True)
        self.fail_before_dispatch(disable_fails=True)
        evidence = self.manifest.read_bytes()
        self.assertIn("retry", self.refused())
        self.systemd.failing.clear()
        self.systemd.calls.clear()
        self.systemd.failing.add(("show", self.service))
        self.refused()
        self.systemd.failing.clear()
        for activity in (("activating", "42"), ("inactive", "42")):
            self.systemd.services[self.service] = activity
            self.assertIn("has not stopped", self.refused())
        self.systemd.services.clear()
        self.change_manifest("FAILED", phase="postDispatch")
        self.refused()
        self.manifest.write_bytes(evidence)
        self.assertFalse(any(call[0] == "disable" for call in self.systemd.calls))
        self.assertTrue(self.record.exists())
        with mock.patch.object(time, "time", return_value=self.expiry + 60):
            self.assertEqual(self.setup()["automaticUse"], "paused")
        self.assertEqual([call for call in self.systemd.calls if call[0] == "disable"],
                         [("disable", "--now", self.timer)])
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
        self.assertIsNone(self.policy()["blocked"])
        self.assertFalse(self.record.exists())
        self.assertEqual(self.manifest.read_bytes(), evidence)

    def test_disable_success_requires_a_stopped_timer_and_service_before_bootstrap(self) -> None:
        self.lose_final_queries()
        self.fail_before_dispatch(disable_fails=True)
        self.systemd.failing.clear()
        original = self.policy(), self.manifest.read_bytes(), self.record.read_bytes()

        def stop(*args, **kwargs):
            if args == ("disable", "--now", self.timer):
                if not started:
                    return  # A successful exit without the requested change.
                self.systemd.services[self.service] = ("activating", "123")
            return self.systemd(*args, **kwargs)

        with mock.patch.object(installer, "_systemctl", stop):
            started = False
            self.assertIn("retry", self.refused())
            started = True
            with self.assertRaisesRegex(installer.InstallError, "has not stopped"):
                self.setup()
        self.assertEqual((self.policy(), self.manifest.read_bytes(), self.record.read_bytes()), original)
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
        self.systemd.services.clear()
        self.assertEqual(self.setup()["automaticUse"], "paused")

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
