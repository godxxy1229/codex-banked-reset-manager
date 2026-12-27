"""Linux manager adapter tests that do not require a running systemd session."""

from __future__ import annotations

import datetime as dt
import hashlib
import json
import os
import subprocess
import tempfile
import unittest
import uuid
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import codex_reset_guard as guard_module
import codex_reset_manager as manager
import install_linux
from tests.test_manager import NOW, FakeServices, credit, set_terminal, write_manifest


class FakeGuard:
    class SystemdTriggerInProgressError(Exception):
        pass

    class SystemdTriggerElapsedError(Exception):
        pass

    class SystemdQueryTimeoutError(Exception):
        pass

    def __init__(self, binary: dict[str, str] | None = None) -> None:
        self.binary = binary
        self.compatibility_calls: list[dict[str, object]] = []
        self.observe_calls: list[object] = []
        self.validated_task: tuple[str, Path, object] | None = None
        self.disabled: list[str] = []
        self.task_error: Exception | None = None

    def validate_cli_compatibility(self, **kwargs: object) -> dict[str, object]:
        self.compatibility_calls.append(kwargs)
        assert self.binary is not None
        return {
            "compatible": True,
            "binary": self.binary,
            "accountEmailSha256": "a" * 64,
            "availableCount": 0,
            "credits": [],
        }

    def observe_cli_pin(self, *, codex_path: object) -> dict[str, str]:
        self.observe_calls.append(codex_path)
        assert self.binary is not None
        return {
            "path": self.binary["path"],
            "version": self.binary["version"],
            "sha256": self.binary["sha256"],
            "packageVersion": self.binary["version"].removeprefix("codex-cli "),
        }

    def observe_pinned_cli_pin(self, exact_path: object) -> dict[str, str]:
        return self.observe_cli_pin(codex_path=exact_path)

    @staticmethod
    def _load_json(path: Path) -> dict[str, object]:
        return json.loads(path.read_text(encoding="utf-8"))

    @staticmethod
    def _validate_manifest(manifest: object) -> None:
        if not isinstance(manifest, dict):
            raise ValueError

    def _validate_scheduled_task_contract(
        self, task_name: str, path: Path, manifest: object
    ) -> None:
        if self.task_error is not None:
            raise self.task_error
        self.validated_task = (task_name, path, manifest)

    def _disable_task_best_effort(self, task_name: str) -> bool:
        self.disabled.append(task_name)
        return True


class FailingChildLinuxServices(manager.LinuxServices):
    def __init__(
        self,
        root: Path,
        *,
        inventories: list[list[manager.ScheduledTask]],
        on_create: object,
        child_error: BaseException,
    ) -> None:
        super().__init__(root)
        self.inventories = inventories
        self.on_create = on_create
        self.child_error = child_error
        self.disabled: list[str] = []
        self.disarmed: list[manager.Job] = []

    def consume_tasks(self) -> list[manager.ScheduledTask]:
        if len(self.inventories) > 1:
            return self.inventories.pop(0)
        return list(self.inventories[0])

    def create_child(
        self, installer: Path, codex_path: str, runtime_guard: str | None
    ) -> object:
        del installer, codex_path, runtime_guard
        callback = self.on_create
        if callable(callback):
            callback()
        if isinstance(self.child_error, subprocess.TimeoutExpired):
            raise manager.ManagerError("CHILD_INSTALL_FAILED") from self.child_error
        raise self.child_error

    def disable_task(self, task_name: str) -> None:
        self.disabled.append(task_name)

    def disarm(self, job: manager.Job) -> None:
        self.disarmed.append(job)


class LinuxPathAndCliTests(unittest.TestCase):
    def test_default_root_uses_xdg_data_home(self) -> None:
        with (
            mock.patch.object(manager.sys, "platform", "linux"),
            mock.patch.dict(
                manager.os.environ,
                {"XDG_DATA_HOME": "/tmp/xdg-data"},
                clear=True,
            ),
        ):
            root = manager._default_root()

        self.assertTrue(
            root.as_posix().endswith("/tmp/xdg-data/codex-usage-limit-auto-reset")
        )

    def test_default_root_falls_back_to_local_share(self) -> None:
        with (
            mock.patch.object(manager.sys, "platform", "linux"),
            mock.patch.dict(manager.os.environ, {}, clear=True),
            mock.patch.object(manager.Path, "home", return_value=Path("/home/tester")),
        ):
            root = manager._default_root()

        self.assertTrue(
            root.as_posix().endswith(
                "/home/tester/.local/share/codex-usage-limit-auto-reset"
            )
        )

    def test_controller_selects_linux_services(self) -> None:
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(
            manager.sys, "platform", "linux"
        ):
            controller = manager.Controller(Path(directory))

        self.assertIsInstance(controller.services, manager.LinuxServices)

    def test_linux_console_python_accepts_final_base_cpython(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            executable = Path(directory) / "python3.13"
            executable.write_bytes(b"python")
            version = SimpleNamespace(
                major=3,
                minor=13,
                releaselevel="final",
            )
            implementation = SimpleNamespace(name="cpython")
            with (
                mock.patch.object(manager.sys, "platform", "linux"),
                mock.patch.object(manager.sys, "executable", str(executable)),
                mock.patch.object(manager.sys, "version_info", version),
                mock.patch.object(manager.sys, "implementation", implementation),
                mock.patch.object(manager.sys, "prefix", "/usr"),
                mock.patch.object(manager.sys, "base_prefix", "/usr"),
                mock.patch.object(manager.sysconfig, "get_config_var", return_value=0),
            ):
                observed = manager._manager_console_python()

        self.assertEqual(observed, executable.resolve())

    def test_linux_console_python_accepts_canonical_python_basename(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            executable = Path(directory) / "python"
            executable.write_bytes(b"python")
            version = SimpleNamespace(major=3, minor=13, releaselevel="final")
            with (
                mock.patch.object(manager.sys, "platform", "linux"),
                mock.patch.object(manager.sys, "executable", str(executable)),
                mock.patch.object(manager.sys, "version_info", version),
                mock.patch.object(
                    manager.sys, "implementation", SimpleNamespace(name="cpython")
                ),
                mock.patch.object(manager.sys, "prefix", "/usr"),
                mock.patch.object(manager.sys, "base_prefix", "/usr"),
                mock.patch.object(manager.sysconfig, "get_config_var", return_value=0),
            ):
                observed = manager._manager_console_python()

        self.assertEqual(observed, executable.resolve())

    def test_linux_console_python_rejects_venv(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            executable = Path(directory) / "python3.13"
            executable.write_bytes(b"python")
            version = SimpleNamespace(major=3, minor=13, releaselevel="final")
            with (
                mock.patch.object(manager.sys, "platform", "linux"),
                mock.patch.object(manager.sys, "executable", str(executable)),
                mock.patch.object(manager.sys, "version_info", version),
                mock.patch.object(
                    manager.sys, "implementation", SimpleNamespace(name="cpython")
                ),
                mock.patch.object(manager.sys, "prefix", "/tmp/venv"),
                mock.patch.object(manager.sys, "base_prefix", "/usr"),
                self.assertRaisesRegex(manager.ManagerError, "CHILD_INSTALL_FAILED"),
            ):
                manager._manager_console_python()

    def test_ui_is_explicitly_unavailable_on_linux(self) -> None:
        with (
            mock.patch.object(manager.sys, "platform", "linux"),
            self.assertRaisesRegex(manager.ManagerError, "UI_UNAVAILABLE_ON_LINUX"),
        ):
            manager.run_ui(mock.Mock())

    def test_linux_cli_validation_passes_approved_pin_to_guard(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory) / "node_modules" / "@openai" / "codex"
            binary = (
                package
                / "node_modules"
                / "@openai"
                / "codex-linux-x64"
                / "vendor"
                / "x86_64-unknown-linux-musl"
                / "codex"
                / "codex"
            )
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"codex")
            (package / "package.json").write_text(
                json.dumps({"version": "0.145.0"}), encoding="utf-8"
            )
            result_binary = {
                "path": str(binary),
                "version": "codex-cli 0.145.0",
                "sha256": hashlib.sha256(b"codex").hexdigest(),
                "signerSubject": "npm:openai/codex@rust-v0.145.0:abc123",
            }
            guard = FakeGuard(result_binary)
            services = manager.LinuxServices(Path(directory))
            services._guard = guard  # type: ignore[assignment]
            approved = {
                "codexExe": str(binary),
                "codexVersion": "codex-cli 0.145.0",
                "codexSha256": result_binary["sha256"],
                "signerSubject": result_binary["signerSubject"],
                "approvedAtUtc": "2030-01-01T00:00:00Z",
            }

            snapshot = services.validate_cli("a" * 64, approved)

        self.assertTrue(snapshot["compatible"])
        self.assertIs(guard.compatibility_calls[0]["approved_linux_cli"], approved)
        self.assertEqual(guard.observe_calls, [])

    def test_active_job_uses_exact_path_old_pin_observer(self) -> None:
        binary = {
            "path": "/opt/old-npm/node_modules/@openai/codex/native/codex",
            "version": "codex-cli 0.145.0",
            "sha256": "2" * 64,
            "signerSubject": "npm-provenance:test",
        }
        guard = FakeGuard(binary)
        services = manager.LinuxServices(Path("/tmp/test-root"))
        services._guard = guard  # type: ignore[assignment]
        job = SimpleNamespace(
            codex_exe=binary["path"],
            codex_version=binary["version"],
            codex_sha256=binary["sha256"],
        )

        self.assertTrue(services.binary_pin_available(job))
        self.assertEqual(guard.observe_calls, [binary["path"]])

    def test_linux_cli_change_forwards_previous_approval_as_hint_only(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory) / "node_modules" / "@openai" / "codex"
            binary = (
                package
                / "node_modules"
                / "@openai"
                / "codex-linux-x64"
                / "vendor"
                / "x86_64-unknown-linux-musl"
                / "codex"
                / "codex"
            )
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"new-codex")
            (package / "package.json").write_text(
                json.dumps({"version": "0.146.0"}), encoding="utf-8"
            )
            result_binary = {
                "path": str(binary),
                "version": "codex-cli 0.146.0",
                "sha256": hashlib.sha256(b"new-codex").hexdigest(),
                "signerSubject": "npm:openai/codex@rust-v0.146.0:def456",
            }
            guard = FakeGuard(result_binary)
            services = manager.LinuxServices(Path(directory))
            services._guard = guard  # type: ignore[assignment]
            previous = {
                "codexExe": str(binary),
                "codexVersion": "codex-cli 0.145.0",
                "codexSha256": "0" * 64,
                "signerSubject": "npm:openai/codex@rust-v0.145.0:abc123",
                "approvedAtUtc": "2030-01-01T00:00:00Z",
            }

            snapshot = services.validate_cli("a" * 64, previous)

        self.assertTrue(snapshot["compatible"])
        self.assertIs(guard.compatibility_calls[0]["approved_linux_cli"], previous)
        self.assertNotIn("trusted_binary", guard.compatibility_calls[0])

    def test_linux_first_validation_runs_full_provenance_validation(self) -> None:
        guard = FakeGuard(
            {
                "path": "/usr/lib/node_modules/@openai/codex/native/codex",
                "version": "codex-cli 0.146.0",
                "sha256": "1" * 64,
                "signerSubject": "npm:openai/codex@rust-v0.146.0:def456",
            }
        )
        services = manager.LinuxServices(Path("/tmp/test-root"))
        services._guard = guard  # type: ignore[assignment]
        with mock.patch.object(manager, "_assert_npm_package_matches_binary"):
            services.validate_cli(None, None)

        self.assertEqual(guard.observe_calls, [])
        self.assertIsNone(guard.compatibility_calls[0]["approved_linux_cli"])

    def test_cached_validation_preserves_original_approval_time(self) -> None:
        binary = {
            "path": "/usr/lib/node_modules/@openai/codex/native/codex",
            "version": "codex-cli 0.146.0",
            "sha256": "1" * 64,
            "signerSubject": "npm-provenance:test",
        }
        services = mock.Mock()
        services.supports_approved_cli_cache = True
        services.validate_cli.return_value = {
            "compatible": True,
            "binary": binary,
            "accountEmailSha256": "a" * 64,
            "availableCount": 0,
            "credits": [],
        }
        controller = manager.Controller(
            Path("/tmp/test-root"), services=services, now=lambda: 2_000_000_000
        )
        policy = manager._default_policy(1_900_000_000)
        policy["approvedCli"] = {
            "codexExe": binary["path"],
            "codexVersion": binary["version"],
            "codexSha256": binary["sha256"],
            "signerSubject": binary["signerSubject"],
            "approvedAtUtc": "2030-01-01T00:00:00Z",
        }

        controller._validate_runtime(policy)

        self.assertEqual(
            policy["approvedCli"]["approvedAtUtc"], "2030-01-01T00:00:00Z"
        )


class LinuxSystemdServicesTests(unittest.TestCase):
    TASK = "codex-reset-consume-0123456789ab-89abcdef.timer"

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.services = manager.LinuxServices(self.root)

    def test_consume_inventory_treats_active_timer_as_enabled(self) -> None:
        listed = SimpleNamespace(
            returncode=0,
            stdout=f"{self.TASK} disabled enabled\n",
            stderr="",
        )
        loaded = SimpleNamespace(
            returncode=0,
            stdout=f"{self.TASK} loaded active waiting test\n",
            stderr="",
        )
        shown = SimpleNamespace(
            returncode=0,
            stdout=f"Id={self.TASK}\nLoadState=loaded\nUnitFileState=disabled\nActiveState=active\n",
            stderr="",
        )
        with (
            mock.patch.object(manager.shutil, "which", return_value="/usr/bin/systemctl"),
            mock.patch.object(
                manager.subprocess, "run", side_effect=[listed, loaded, shown]
            ) as run,
        ):
            tasks = self.services.consume_tasks()

        self.assertEqual(tasks, [manager.ScheduledTask(self.TASK, True)])
        self.assertEqual(run.call_count, 3)
        for call in run.call_args_list:
            self.assertEqual(
                call.kwargs["creationflags"], manager.WINDOWLESS_SUBPROCESS_FLAGS
            )
            self.assertEqual(call.kwargs["env"]["LC_ALL"], "C")

    def test_batch_timer_inventory_is_bounded_and_order_independent(self) -> None:
        def reply(args, **kwargs):
            if "show" in args:
                requested = [arg for arg in args if arg.endswith(".timer")]
                self.assertTrue(1 <= len(requested) <= 64)
                body = "\n\n".join(
                    f"Id={name}\nLoadState=loaded\nUnitFileState=disabled\nActiveState=inactive"
                    for name in reversed(requested)
                )
            else:
                columns = "disabled enabled" if "list-unit-files" in args else "loaded inactive dead"
                body = "\n".join(f"{name} {columns}" for name in names)
            return subprocess.CompletedProcess(args, 0, body, "")

        for count, calls in [(0, 2), (1, 3), (10, 3), (64, 3), (65, 4), (100, 4)]:
            names = [f"codex-reset-consume-{n:012x}-89abcdef.timer" for n in range(count)]
            with (self.subTest(count=count),
                  mock.patch.object(manager.shutil, "which", return_value="systemctl"),
                  mock.patch.object(manager.subprocess, "run", side_effect=reply) as run):
                tasks = self.services.consume_tasks()
                self.assertEqual(tasks, [manager.ScheduledTask(name, False) for name in names])
                self.assertEqual(run.call_count, calls)

    def test_batch_timer_inventory_rejects_ambiguous_output(self) -> None:
        good = f"Id={self.TASK}\nLoadState=loaded\nUnitFileState=disabled\nActiveState=inactive"
        for body in ("", good + "\n\n" + good, good + "\nId=other", good + "\nunknown",
                     good.replace(self.TASK, "other.timer"), good + "\nExtra=value",
                     good.replace("inactive", "unknown"), good.replace("disabled", "masked")):
            replies = [subprocess.CompletedProcess([], 0, s, "")
                       for s in (f"{self.TASK} disabled enabled", "", body)]
            with (self.subTest(body=body),
                  mock.patch.object(manager.shutil, "which", return_value="systemctl"),
                  mock.patch.object(manager.subprocess, "run", side_effect=replies),
                  self.assertRaisesRegex(manager.ManagerError, "TASK_ENUMERATION_FAILED")):
                self.services.consume_tasks()

    def test_consume_inventory_rejects_unexpected_unit_name(self) -> None:
        completed = SimpleNamespace(
            returncode=0,
            stdout="codex-reset-consume-not-safe.timer enabled enabled\n",
            stderr="",
        )
        with (
            mock.patch.object(manager.shutil, "which", return_value="systemctl"),
            mock.patch.object(
                manager.subprocess,
                "run",
                side_effect=[
                    completed,
                    SimpleNamespace(returncode=0, stdout="", stderr=""),
                ],
            ),
            self.assertRaisesRegex(manager.ManagerError, "TASK_ENUMERATION_FAILED"),
        ):
            self.services.consume_tasks()

    def test_consume_inventory_ignores_unrelated_timers(self) -> None:
        listed = SimpleNamespace(
            returncode=0,
            stdout="systemd-tmpfiles-clean.timer static -\n",
            stderr="",
        )
        loaded = SimpleNamespace(
            returncode=0,
            stdout="dnf-makecache.timer loaded inactive dead test\n",
            stderr="",
        )
        with (
            mock.patch.object(manager.shutil, "which", return_value="/usr/bin/systemctl"),
            mock.patch.object(
                manager.subprocess, "run", side_effect=[listed, loaded]
            ) as run,
        ):
            tasks = self.services.consume_tasks()

        self.assertEqual(tasks, [])
        self.assertEqual(run.call_count, 2)
        for call in run.call_args_list:
            self.assertNotIn("codex-reset-consume-*.timer", call.args[0])

    def test_consume_inventory_keeps_nonzero_enumeration_fail_closed(self) -> None:
        failed = SimpleNamespace(returncode=1, stdout="", stderr="")
        with (
            mock.patch.object(manager.shutil, "which", return_value="systemctl"),
            mock.patch.object(manager.subprocess, "run", return_value=failed),
            self.assertRaisesRegex(manager.ManagerError, "TASK_ENUMERATION_FAILED"),
        ):
            self.services.consume_tasks()

    def test_retirement_checks_service_even_after_timer_is_disabled(self) -> None:
        service = self.TASK.replace(".timer", ".service")
        timer = {"Id": self.TASK, "ActiveState": "inactive", "UnitFileState": "disabled"}
        stopped = {"Id": service, "ActiveState": "inactive", "MainPID": "0"}
        guard = mock.Mock()
        guard._systemd_unit_names.return_value = self.TASK, service
        guard._systemd_show.side_effect = [timer, stopped, timer, dict(stopped, MainPID="42")]
        self.services._guard = guard
        job = SimpleNamespace(task_name=self.TASK, failed_before_dispatch=False)
        self.services.verify_retired(job)
        with self.assertRaisesRegex(manager.ManagerError, "DISARM_FAILED"):
            self.services.verify_retired(job)

    def test_task_validation_and_disable_delegate_to_guard(self) -> None:
        manifest_path = self.root / "manifest.json"
        manifest_path.write_text("{}", encoding="utf-8")
        guard = FakeGuard()
        self.services._guard = guard  # type: ignore[assignment]
        job = SimpleNamespace(task_name=self.TASK, path=manifest_path)

        self.services.validate_task(job)
        self.services.disable_task(self.TASK)

        self.assertEqual(guard.validated_task, (self.TASK, manifest_path, {}))
        self.assertEqual(guard.disabled, [self.TASK])

    def test_task_validation_preserves_trigger_state_classification(self) -> None:
        manifest_path = self.root / "manifest.json"
        manifest_path.write_text("{}", encoding="utf-8")
        guard = FakeGuard()
        self.services._guard = guard  # type: ignore[assignment]
        job = SimpleNamespace(task_name=self.TASK, path=manifest_path)

        guard.task_error = guard.SystemdTriggerInProgressError()
        with self.assertRaises(manager.ManagerError) as raised:
            self.services.validate_task(job)
        self.assertEqual(raised.exception.code, "TASK_TRIGGER_IN_PROGRESS")

        guard.task_error = guard.SystemdTriggerElapsedError()
        with self.assertRaises(manager.ManagerError) as raised:
            self.services.validate_task(job)
        self.assertEqual(raised.exception.code, "PRE_DISPATCH_TRIGGER_ELAPSED")

        for error, code in ((guard.SystemdQueryTimeoutError(), "TASK_QUERY_TIMEOUT"),
                            (PermissionError(), "TASK_CONTRACT_INVALID")):
            guard.task_error = error
            with self.assertRaises(manager.ManagerError) as raised:
                self.services.validate_task(job)
            self.assertEqual(raised.exception.code, code)

    def test_only_an_unanswered_inventory_query_is_a_timeout(self) -> None:
        listed = subprocess.CompletedProcess([], 0, f"{self.TASK} enabled enabled\n", "")
        loaded = subprocess.CompletedProcess([], 0, f"{self.TASK} loaded active waiting\n", "")
        for failure, code in ((subprocess.TimeoutExpired("systemctl", 20), "TASK_QUERY_TIMEOUT"),
                              (PermissionError("denied"), "TASK_ENUMERATION_FAILED")):
            for answered in range(3):
                with (self.subTest(code=code, answered=answered),
                      mock.patch.object(manager.shutil, "which", return_value="systemctl"),
                      mock.patch.object(manager.subprocess, "run",
                                        side_effect=[listed, loaded][:answered] + [failure]) as run,
                      self.assertRaises(manager.ManagerError) as raised):
                    self.services.consume_tasks()
                self.assertEqual(raised.exception.code, code)
                self.assertEqual(run.call_count, answered + 1)
                # systemctl reports its own D-Bus timeout as an error after 25 seconds.
                self.assertTrue(all(call.kwargs["timeout"] < 25 for call in run.call_args_list))

    def test_mixed_install_reads_inventory_without_a_new_guard_api(self) -> None:
        old = self.root / "old_guard.py"
        old.write_text('APP_VERSION = "3.0.0-beta.9"\n', encoding="utf-8")
        controller = manager.Controller(self.root, services=self.services)
        controller._save_policy(dict(manager._default_policy(NOW), runtimeGuard=str(old)))
        with mock.patch.dict(os.environ, {"CODEX_RESET_MANAGER_RUNTIME_GUARD": ""}):
            self.assertEqual(self.services._guard_module().APP_VERSION, "3.0.0-beta.9")
        replies = self.inventory_replies()
        with (mock.patch.object(manager.shutil, "which", return_value="systemctl"),
              mock.patch.object(manager.subprocess, "run", side_effect=replies)):
            self.assertEqual(self.services.consume_tasks(), [manager.ScheduledTask(self.TASK, True)])
        with self.assertRaisesRegex(manager.ManagerError, "GUARD_RUNTIME_OUTDATED"):
            self.services.verify_retired(SimpleNamespace(failed_before_dispatch=True))

    def inventory_replies(self) -> list:
        return [subprocess.CompletedProcess([], 0, text, "") for text in (
            f"{self.TASK} enabled enabled\n",
            f"{self.TASK} loaded active waiting test\n",
            f"Id={self.TASK}\nLoadState=loaded\nUnitFileState=enabled\nActiveState=active\n",
        )]

    def test_bus_retry_restarts_both_lists_and_all_batches(self) -> None:
        replies = self.inventory_replies()
        for index, message in enumerate((
            "Failed to connect to bus: Connection refused",
            "Failed to connect to user scope bus via local transport: Connection reset by peer\n",
            "Failed to connect to bus: Connection timed out\n",
        )):
            failed = subprocess.CompletedProcess([], 1, "", message)
            with (self.subTest(index=index),
                  mock.patch.object(manager.shutil, "which", return_value="systemctl"),
                  mock.patch.object(manager.time, "sleep") as sleep,
                  mock.patch.object(manager.subprocess, "run",
                                    side_effect=replies[:index] + [failed] + replies) as run):
                self.assertEqual(self.services.consume_tasks(), [manager.ScheduledTask(self.TASK, True)])
                self.assertEqual(run.call_count, index + 4)
                self.assertEqual(run.call_args_list[index + 1].args[0][2], "list-unit-files")
                sleep.assert_called_once_with(0.25)

    def test_persistent_bus_failure_is_bounded_for_inventory_and_contract(self) -> None:
        failed = subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: Connection refused")
        with (mock.patch.object(manager.shutil, "which", return_value="systemctl"),
              mock.patch.object(manager.time, "sleep") as sleep,
              mock.patch.object(manager.subprocess, "run", return_value=failed) as run,
              self.assertRaisesRegex(manager.ManagerError, "TASK_QUERY_BUS_UNAVAILABLE")):
            self.services.consume_tasks()
        self.assertEqual(run.call_count, 3)
        self.assertEqual(sleep.call_args_list, [mock.call(0.25), mock.call(0.5)])
        guard = FakeGuard()
        guard.SystemdBusUnavailableError = guard_module.SystemdBusUnavailableError
        guard.task_error = guard.SystemdBusUnavailableError()
        self.services._guard = guard
        path = self.root / "manifest.json"
        path.write_text("{}", encoding="utf-8")
        with (mock.patch.object(manager.time, "sleep") as sleep,
              self.assertRaisesRegex(manager.ManagerError, "TASK_QUERY_BUS_UNAVAILABLE")):
            self.services.validate_task(SimpleNamespace(task_name=self.TASK, path=path))
        self.assertEqual(sleep.call_count, 2)

    def test_ambiguous_command_permission_and_partial_responses_never_retry(self) -> None:
        bus = "Failed to connect to bus: Connection refused"
        for failed in (
            subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: Permission denied"),
            subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: No medium found"),
            subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: No such file or directory"),
            subprocess.CompletedProcess([], 1, "", "Failed to list units: Connection refused"),
            subprocess.CompletedProcess([], 1, "", bus + "\nAccess denied"),
            subprocess.CompletedProcess([], 1, "partial", bus),
            subprocess.CompletedProcess([], 2, "", bus),
            subprocess.CompletedProcess([], 0, "", bus),
            subprocess.CompletedProcess([], 0, self.TASK, ""),
            subprocess.CompletedProcess([], 0, "codex-reset-consume-0123456789", ""),
            subprocess.TimeoutExpired("systemctl", 20, output=b"partial"),
            subprocess.TimeoutExpired("systemctl", 20, stderr=b"Permission denied"),
            FileNotFoundError("systemctl"),
        ):
            with (self.subTest(failed=failed),
                  mock.patch.object(manager.shutil, "which", return_value="systemctl"),
                  mock.patch.object(manager.subprocess, "run", side_effect=[failed]) as run,
                  mock.patch.object(manager.time, "sleep") as sleep,
                  self.assertRaisesRegex(manager.ManagerError, "TASK_ENUMERATION_FAILED")):
                self.services.consume_tasks()
            self.assertEqual(run.call_count, 1)
            sleep.assert_not_called()

    def test_child_installer_receives_exact_linux_runtime_paths(self) -> None:
        python = self.root / "python3.13"
        installer = self.root / "install_linux.py"
        guard = self.root / "codex_reset_guard.py"
        for path in (python, installer, guard):
            path.write_text("# test\n", encoding="utf-8")
        result = {
            "manifestPath": str(self.root / "manifests" / "job.json"),
            "taskName": self.TASK,
            "jobId": "12345678-1234-4234-9234-123456789abc",
        }
        completed = SimpleNamespace(
            returncode=0,
            stdout=json.dumps(result) + "\n",
            stderr="",
        )
        with (
            mock.patch.object(manager, "_manager_console_python", return_value=python),
            mock.patch.object(manager.subprocess, "run", return_value=completed) as run,
        ):
            observed = self.services.create_child(
                installer, "/opt/npm/codex", str(guard)
            )

        self.assertEqual(observed, result)
        command = run.call_args.args[0]
        self.assertEqual(
            command,
            [
                str(python),
                "-I",
                str(installer),
                "--manager-child-only",
                "--install-root",
                str(self.root.resolve()),
                "--python-path",
                str(python),
                "--codex-path",
                "/opt/npm/codex",
                "--runtime-guard",
                str(guard.resolve()),
            ],
        )
        self.assertEqual(run.call_args.kwargs["timeout"], 600)


class LinuxElapsedTimerControllerTests(unittest.TestCase):
    TASK = "codex-reset-consume-aaaaaaaaaaaa-bbbbbbbb.timer"
    NOW = 2_000_000_000

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.job = manager.Job(
            path=self.root / "manifests" / "job.json",
            schema_version=2,
            job_id="12345678-1234-4234-9234-123456789abc",
            state="ARMED",
            armed=True,
            credit_sha256="a" * 64,
            expires_at=self.NOW + 3600,
            granted_at=self.NOW - 3600,
            reset_type="codexRateLimits",
            account_sha256="b" * 64,
            codex_exe="/usr/lib/node_modules/@openai/codex/native/codex",
            codex_version="codex-cli 0.145.0",
            codex_sha256="c" * 64,
            signer_subject="npm-provenance:test",
            task_name=self.TASK,
            trigger_at=self.NOW + 3255,
            process_at=self.NOW + 3300,
            phase="preDispatch",
            result=None,
            failure_code=None,
            terminal_at=None,
        )
        self.policy = manager._default_policy(self.NOW)
        self.policy["enabled"] = True
        self.services = mock.Mock()
        self.services.supports_approved_cli_cache = True
        self.services.consume_tasks.return_value = [
            manager.ScheduledTask(self.TASK, True)
        ]
        self.services.time_status.return_value = "NTPSynchronized=yes"
        self.services.binary_pin_available.return_value = True
        self.services.notify.return_value = False
        self.services.validate_cli.return_value = {
            "compatible": True,
            "binary": {
                "path": self.job.codex_exe,
                "version": self.job.codex_version,
                "sha256": self.job.codex_sha256,
                "signerSubject": self.job.signer_subject,
            },
            "accountEmailSha256": self.job.account_sha256,
            "availableCount": 1,
            "credits": [
                {
                    "creditIdSha256": self.job.credit_sha256,
                    "expiresAt": self.job.expires_at,
                    "grantedAt": self.job.granted_at,
                    "resetType": self.job.reset_type,
                    "status": "available",
                }
            ],
        }
        self.controller = manager.Controller(
            self.root, services=self.services, now=lambda: self.NOW
        )

    def test_trigger_in_progress_keeps_the_existing_job_without_blocking(self) -> None:
        self.services.validate_task.side_effect = manager.ManagerError(
            "TASK_TRIGGER_IN_PROGRESS"
        )

        status = self.controller._sync_locked(self.policy, [self.job])

        self.assertEqual(status["automation"], "on")
        self.assertEqual(status["reservationStatus"], "scheduled")
        self.assertIsNone(status["blockedCode"])
        self.services.disarm.assert_not_called()
        self.services.validate_cli.assert_not_called()

    def test_elapsed_trigger_is_disarmed_and_quarantined_until_expiry(self) -> None:
        self.services.validate_task.side_effect = manager.ManagerError(
            "PRE_DISPATCH_TRIGGER_ELAPSED"
        )

        status = self.controller._sync_locked(self.policy, [self.job])

        self.services.disarm.assert_called_once_with(self.job)
        self.assertIsNone(self.policy["currentJob"])
        self.assertEqual(
            self.policy["lastResult"],
            {
                "state": "NO_ACTION",
                "atUtc": manager._utc_text(self.NOW),
                "expiresAtUtc": manager._utc_text(self.job.expires_at),
                "failureCode": "PRE_DISPATCH_TRIGGER_ELAPSED",
            },
        )
        self.assertEqual(
            self.policy["quarantine"][0]["reason"],
            "PRE_DISPATCH_TRIGGER_ELAPSED",
        )
        self.assertEqual(status["reservationStatus"], "waiting")
        self.assertIsNone(status["blockedCode"])


class LinuxChildCleanupTests(unittest.TestCase):
    TASK = "codex-reset-consume-cccccccccccc-22222222.timer"
    NOW = 2_000_000_000

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.installer = self.root / "install_linux.py"
        self.installer.write_text("# test\n", encoding="utf-8")
        self.credit = manager.Credit(
            credit_sha256="c" * 64,
            expires_at=self.NOW + 7200,
            granted_at=self.NOW - 3600,
            reset_type="codexRateLimits",
            status="available",
        )

    def _policy(self) -> dict[str, object]:
        policy = manager._default_policy(self.NOW)
        policy["runtimeInstaller"] = str(self.installer)
        policy["approvedCli"] = {
            "codexExe": "/opt/npm/codex",
            "codexVersion": "codex-cli 0.145.0",
            "codexSha256": "a" * 64,
            "signerSubject": "npm-provenance:test",
            "approvedAtUtc": manager._utc_text(self.NOW - 60),
        }
        return policy

    def _write_valid_manifest(self) -> Path:
        manifest = {
            "schemaVersion": 2,
            "jobId": "22222222-0000-4000-8000-000000000000",
            "createdAtUtc": manager._utc_text(self.NOW),
            "armed": True,
            "state": "ARMED",
            "target": {
                "creditIdSha256": self.credit.credit_sha256,
                "expiresAt": self.credit.expires_at,
                "grantedAt": self.credit.granted_at,
                "resetType": self.credit.reset_type,
            },
            "account": {"emailSha256": "b" * 64},
            "runtime": {
                "codexHome": "/home/tester/.codex",
                "codexExe": "/opt/npm/codex",
                "codexVersion": "codex-cli 0.145.0",
                "codexSha256": "a" * 64,
                "signerSubject": "npm-provenance:test",
            },
            "schedule": {
                "triggerAtUtc": manager._utc_text(self.credit.expires_at - 345),
                "processAtUtc": manager._utc_text(self.credit.expires_at - 300),
                "cutoffAtUtc": manager._utc_text(self.credit.expires_at - 15),
                "expiresAtUtc": manager._utc_text(self.credit.expires_at),
            },
            "task": {"name": self.TASK},
            "execution": {
                "phase": "preDispatch",
                "result": None,
                "failureCode": None,
                "terminalAt": None,
            },
        }
        path = self.root / "manifests" / "managed-22222222000040008000000000000000.json"
        path.parent.mkdir(parents=True)
        path.write_text(json.dumps(manifest), encoding="utf-8")
        return path

    def _run_failed_child(
        self, *, on_create: object, child_error: BaseException
    ) -> tuple[FailingChildLinuxServices, manager.ManagerError]:
        services = FailingChildLinuxServices(
            self.root,
            inventories=[[manager.ScheduledTask(self.TASK, True), manager.ScheduledTask("unrelated.timer", True)]],
            on_create=on_create,
            child_error=child_error,
        )
        controller = manager.Controller(
            self.root, services=services, now=lambda: self.NOW
        )
        with (
            mock.patch.object(manager.sys, "platform", "linux"),
            mock.patch.object(manager.uuid, "uuid4", return_value=uuid.UUID("22222222-0000-4000-8000-000000000000")),
            self.assertRaises(manager.ManagerError) as raised,
        ):
            controller._create_child(self._policy(), [self.credit])
        return services, raised.exception

    def test_timeout_disables_new_timer_and_disarms_valid_manifest(self) -> None:
        services, error = self._run_failed_child(
            on_create=self._write_valid_manifest,
            child_error=subprocess.TimeoutExpired(["install_linux.py"], 600),
        )

        self.assertEqual(error.code, "CHILD_INSTALL_FAILED")
        self.assertIsInstance(error.__cause__, subprocess.TimeoutExpired)
        self.assertEqual(services.disabled, [self.TASK])
        self.assertEqual(len(services.disarmed), 1)
        self.assertEqual(services.disarmed[0].task_name, self.TASK)

    def test_failure_disables_timer_despite_malformed_manifest(self) -> None:
        def write_partial_manifest() -> None:
            path = self.root / "manifests" / "partial.json"
            path.parent.mkdir(parents=True)
            path.write_text('{"schemaVersion": 2,', encoding="utf-8")

        services, error = self._run_failed_child(
            on_create=write_partial_manifest,
            child_error=manager.ManagerError("CHILD_INSTALL_FAILED"),
        )

        self.assertEqual(error.code, "CHILD_INSTALL_FAILED")
        self.assertEqual(services.disabled, [self.TASK])
        self.assertEqual(services.disarmed, [])

    def test_failure_disables_task_only_enrollment(self) -> None:
        services, error = self._run_failed_child(
            on_create=lambda: None,
            child_error=manager.ManagerError("CHILD_INSTALL_OUTPUT_INVALID"),
        )

        self.assertEqual(error.code, "CHILD_INSTALL_OUTPUT_INVALID")
        self.assertEqual(services.disabled, [self.TASK])
        self.assertEqual(services.disarmed, [])


class FailedJobServices(FakeServices, manager.LinuxServices):
    supports_approved_cli_cache = False

    def maintain_logs(self, *_args: object) -> bool:
        return True


class LinuxFailedJobTests(unittest.TestCase):
    def setUp(self) -> None:
        platform = mock.patch.object(manager.sys, "platform", "linux")
        platform.start()
        self.addCleanup(platform.stop)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "installers").mkdir()
        (self.root / "installers" / "install_linux-test.py").write_text("# fake", encoding="utf-8")
        self.now = NOW
        self.first = credit("old", NOW + 5_000)
        self.next = credit("new", NOW + 15_000)
        self.services = FailedJobServices(self.root, [self.first, self.next])
        self.services.verify_retired = mock.Mock()
        self.controller = manager.Controller(self.root, services=self.services, now=lambda: self.now)
        self.assertEqual(self.controller.enable()["reservationStatus"], "scheduled")
        self.reference = self.policy()["currentJob"]
        self.path = Path(self.reference["manifestPath"])
        self.task = manager._read_job(self.path).task_name
        self.services.rows = [self.next]
        self.now = self.first["expiresAt"]
        self.fail_job()

    def policy(self) -> dict:
        return json.loads(self.controller.policy_path.read_text(encoding="utf-8"))

    def fail_job(self, code: str = "PRE_DISPATCH_CLI_VALIDATION") -> None:
        set_terminal(self.path, "FAILED", failure_code=code)
        self.failed = self.path.read_bytes()

    def assert_old_reference(self, status: dict, code: str) -> None:
        self.assertEqual(status["blockedCode"], code)
        self.assertEqual(self.services.created, 1)
        self.assertEqual(self.policy()["currentJob"], self.reference)

    def assert_successor(self, status: dict) -> None:
        self.assertEqual((status["reservationStatus"], status["blockedCode"]), ("scheduled", None))
        result = status["lastResult"]
        self.assertEqual(result["state"], "FAILED")
        self.assertEqual(result["failureCode"], manager._read_job(self.path).failure_code)
        self.assertEqual(self.controller.sync(scheduled=True)["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)
        self.assertEqual(self.path.read_bytes(), self.failed)
        self.assertEqual(self.policy()["quarantine"][0]["creditIdSha256"], self.first["creditIdSha256"])
        self.assertIsNotNone(self.policy()["quarantine"][0]["absentObservedAtUtc"])
        active = [job for job in self.controller._jobs() if not job.terminal]
        self.assertEqual([job.credit_sha256 for job in active], [self.next["creditIdSha256"]])
        self.assertEqual(self.policy()["currentJob"], self.controller._current_ref(active[0]))
        self.assertEqual([task.name for task in self.services.consume_tasks() if task.enabled],
                         [active[0].task_name])

    def prepare_python_upgrade(
        self, digest: str = "b8afc1b9efccb53a356ca58719c550c2a20f16b4bfbd79f97ab8e21f3f50420e",
    ) -> None:
        """Use actual setup renderers and the guard, with an isolated home and fake user bus."""
        del self.services.verify_retired
        self.services._guard = guard_module
        self.enterContext(mock.patch.object(Path, "home", return_value=self.root))
        self.enterContext(mock.patch.object(subprocess, "run", side_effect=AssertionError("unexpected process")))
        self.enterContext(mock.patch.object(install_linux, "_unit_scalar_path", side_effect=os.fspath))
        self.layout = install_linux._resolve_layout(self.root)
        self.layout.runners.mkdir()
        self.layout.unit_dir.mkdir(parents=True)
        self.layout.wrapper.parent.mkdir(parents=True)
        if os.name == "nt":
            for name in ("_secure_systemd_unit_directory", "_secure_systemd_unit_file",
                         "_validate_safe_linux_path"):
                self.enterContext(mock.patch.object(guard_module, name))
        old_manager = self.layout.runners / f"codex_reset_manager-{hashlib.sha256(b'old').hexdigest()}.py"
        old_manager.write_bytes(b"old")
        old_guard = self.layout.runners / f"codex_reset_guard-{digest}.py"
        old_guard.write_bytes(b"archived guard fixture")
        real_hash = guard_module._sha256_file
        self.enterContext(mock.patch.object(
            guard_module, "_sha256_file", side_effect=lambda p: digest if p == old_guard else real_hash(p)
        ))
        new_guard = self.layout.runners / ("codex_reset_guard-" + "1" * 64 + ".py")
        new_guard.write_bytes(b"new guard fixture")
        self.enterContext(mock.patch.object(guard_module, "__file__", str(new_guard)))
        self.old = install_linux.RuntimeFiles(
            python=self.root / "gone" / "python3.11", codex=self.root / "codex",
            codex_home=self.root / "home", guard=old_guard, manager=old_manager,
            installer=self.layout.installers / "install_linux-test.py", npm=self.root / "npm",
        )
        self.controller._save_policy(dict(self.policy(), runtimeGuard=str(old_guard)))
        self.manager_unit = self.layout.unit_dir / install_linux.MANAGER_SERVICE
        self.manager_unit.write_bytes(install_linux._manager_service(self.old, self.layout))
        self.layout.wrapper.write_bytes(install_linux._wrapper(self.old, self.layout))
        self.service = self.layout.unit_dir / self.task.replace(".timer", ".service")
        self.service.write_bytes(install_linux._consume_service(self.old, self.layout, self.path))
        trigger = dt.datetime.fromtimestamp(manager._read_job(self.path).trigger_at, dt.timezone.utc)
        (self.layout.unit_dir / self.task).write_bytes(install_linux._consume_timer(self.service.name, trigger))
        self.unit_changes = {}

        def show(name, properties):
            values = dict(Id=name, LoadState="loaded", ActiveState="inactive", MainPID="0",
                          UnitFileState="disabled" if name == self.task else "static",
                          FragmentPath=str(self.layout.unit_dir / name), DropInPaths="", NeedDaemonReload="no")
            values.update(self.unit_changes.get(name, {}))
            return {key: values[key] for key in properties}

        self.enterContext(mock.patch.object(guard_module, "_systemd_show", side_effect=show))
        self.enterContext(mock.patch.object(guard_module, "_systemd_query", return_value=""))

    def stage_upgrade(self) -> dict:
        def bootstrap(runtime, staged, arguments):
            self.assertEqual(arguments, ["status", "--json", "--install-bootstrap"])
            services = manager.LinuxServices(staged.root)
            services._guard = guard_module
            with mock.patch.dict(os.environ, {"CODEX_RESET_MANAGER_RUNTIME_GUARD": guard_module.__file__}):
                manager.Controller(staged.root, services=services, now=lambda: self.now).install_bootstrap()

        original = install_linux._snapshot(self.controller.policy_path)
        with mock.patch.object(install_linux, "_invoke_manager", side_effect=bootstrap):
            staged = install_linux._bootstrap_policy(self.layout, self.old, original)
        self.assertEqual(self.controller.policy_path.read_bytes(), original.data)
        return staged

    def test_retired_beta10_python_migrates_only_through_setup_then_expiry_and_absence(self) -> None:
        self.prepare_python_upgrade()
        self.assert_old_reference(self.controller.sync(), "RETIRED_PYTHON_UNVERIFIED")
        self.now -= 1
        staged = self.stage_upgrade()
        self.assertRegex(staged["currentJob"]["retiredPythonSha256"], "^[0-9a-f]{64}$")
        self.assertNotIn("python3.11", json.dumps(staged))
        self.controller._save_policy(staged)
        self.manager_unit.write_bytes(b"replaced")
        self.layout.wrapper.write_bytes(b"replaced")
        self.assertEqual(self.stage_upgrade()["currentJob"], staged["currentJob"])
        self.assertEqual(self.controller.sync()["blockedCode"], manager.FAILED_CLI_CHECK)
        self.now += 1
        self.services.rows.append(self.first)
        self.assertEqual(self.controller.sync()["blockedCode"], manager.FAILED_CLI_CHECK)
        self.services.rows.remove(self.first)
        self.assert_successor(self.controller.sync(scheduled=True))

    def test_retired_python_rejects_untrusted_installation_and_running_service(self) -> None:
        self.prepare_python_upgrade()
        original = self.controller.policy_path.read_bytes()
        for file in (self.manager_unit, self.layout.wrapper, self.old.manager, self.service):
            with self.subTest(file=file.name):
                data = file.read_bytes()
                file.write_bytes(data.replace(b"python3.11", b"python3.12") if file != self.old.manager else b"tampered")
                with self.assertRaisesRegex(manager.ManagerError, "RETIRED_PYTHON_UNVERIFIED"):
                    self.stage_upgrade()
                file.write_bytes(data)
        for name, changes in ((self.manager_unit.name, {"DropInPaths": "override.conf"}),
                              (self.service.name, {"MainPID": "99"}), (self.task, {"UnitFileState": "enabled"})):
            self.unit_changes = {name: changes}
            with self.subTest(name=name), self.assertRaises(manager.ManagerError):
                self.stage_upgrade()
        self.assertEqual(self.controller.policy_path.read_bytes(), original)

    def test_retired_python_pin_does_not_authorize_live_or_modified_commands(self) -> None:
        self.prepare_python_upgrade()
        self.fail_job(manager.FAILED_TASK_CHECK)
        staged = self.stage_upgrade()
        self.controller._save_policy(staged)
        self.assertEqual(self.controller.sync(scheduled=True)["blockedCode"], manager.FAILED_TASK_CHECK)
        with self.assertRaisesRegex(guard_module.GuardError, "command changed"):
            guard_module._validate_systemd_task_files(self.task, self.path, json.loads(self.failed))
        data = self.service.read_bytes()
        for old, new in ((b"python3.11", b"python3.12"), (b"python3.11", b"sh"),
                         (b'"-I"', b'"-c"'), (b"--live", b"--other")):
            self.service.write_bytes(data.replace(old, new))
            with self.subTest(replacement=new):
                self.assertIn(self.controller.enable()["blockedCode"],
                              {"RETIRED_PYTHON_UNVERIFIED", "TASK_CONTRACT_INVALID"})
                self.assertEqual(self.services.created, 1)
        self.service.write_bytes(data)
        self.controller._save_policy(dict(staged, currentJob=dict(staged["currentJob"], retiredPythonSha256="a"*64)))
        self.assertEqual(self.controller.enable()["blockedCode"], "RETIRED_PYTHON_UNVERIFIED")
        with self.assertRaisesRegex(manager.ManagerError, "RETIRED_PYTHON_UNVERIFIED"):
            self.stage_upgrade()
        self.controller._save_policy(staged)
        self.assert_successor(self.controller.enable())

    def test_cli_recovery_requires_expiry_absence_and_a_fresh_successful_check(self) -> None:
        self.now = NOW
        self.services.rows = [self.first, self.next]
        self.assert_old_reference(self.controller.sync(), manager.FAILED_CLI_CHECK)
        self.services.rows = [self.next]
        self.now = self.first["expiresAt"] - 1
        self.assert_old_reference(self.controller.sync(), manager.FAILED_CLI_CHECK)
        self.now += 1
        self.services.rows = [self.first, self.next]
        self.assert_old_reference(self.controller.enable(), manager.FAILED_CLI_CHECK)
        self.services.rows = [self.next]
        self.services.cli_failure = "CLI_VALIDATION_FAILED"
        self.assert_old_reference(self.controller.sync(), "CLI_VALIDATION_FAILED")
        self.services.cli_failure = None
        self.services.time_failure = "TIME_NOT_SYNCHRONIZED"
        self.assert_old_reference(self.controller.sync(), "TIME_NOT_SYNCHRONIZED")
        self.services.time_failure = None
        self.services.verify_retired.assert_not_called()
        self.assert_successor(self.controller.sync(scheduled=True))
        self.services.verify_retired.assert_called_once_with(manager._read_job(self.path))
        self.services.rows.append(self.first)
        self.assertEqual(self.controller.sync()["blockedCode"], "QUARANTINED_CREDIT_REAPPEARED")
        self.assertEqual(self.services.created, 2)

    def test_contract_recovery_requires_explicit_enable_and_successful_revalidation(self) -> None:
        self.fail_job(manager.FAILED_TASK_CHECK)
        for scheduled in (True, False):
            self.assert_old_reference(self.controller.sync(scheduled=scheduled), manager.FAILED_TASK_CHECK)
        self.services.verify_retired.assert_not_called()
        self.controller.pause()
        self.assertEqual(self.services.disarmed, [])
        self.assertEqual(self.services.disabled_tasks, [self.task])
        self.assertFalse(self.path.with_suffix(".json.cancel").exists())
        self.services.verify_retired.side_effect = manager.ManagerError("TASK_CONTRACT_INVALID")
        self.assert_old_reference(self.controller.enable(), "TASK_CONTRACT_INVALID")
        self.services.verify_retired.side_effect = None
        self.assert_old_reference(self.controller.sync(scheduled=True), manager.FAILED_TASK_CHECK)
        self.assert_successor(self.controller.enable())
        self.assertEqual(self.services.verify_retired.call_count, 2)

    def check_restored_failure(self, code: str) -> None:
        self.fail_job(code)
        self.now -= 1
        self.assert_old_reference(self.controller.enable(), code)
        self.now += 1
        self.services.rows.append(self.first)
        self.assert_old_reference(self.controller.enable(), code)
        self.services.rows.remove(self.first)
        self.services.time_failure = "TIME_NOT_SYNCHRONIZED"
        self.assert_old_reference(self.controller.enable(), self.services.time_failure)
        self.services.time_failure = None
        snapshot = self.services.validate_cli(None)
        for change, expected in (
            ({"accountEmailSha256": "d" * 64}, "ACCOUNT_CHANGED"),
            ({"availableCount": 2}, "INVENTORY_INCOMPLETE"),
            ({"credits": [dict(self.first, expiresAt=None)]}, "TARGET_METADATA_CHANGED"),
        ):
            with mock.patch.object(self.services, "validate_cli", return_value={**snapshot, **change}):
                self.assert_old_reference(self.controller.enable(), expected)
        self.assert_old_reference(self.controller.sync(scheduled=True), code)
        self.services.verify_retired.assert_not_called()
        self.controller.pause()
        self.assertFalse(self.path.with_suffix(".json.cancel").exists())
        self.services.verify_retired.side_effect = manager.ManagerError("TASK_CONTRACT_INVALID")
        self.assert_old_reference(self.controller.enable(), "TASK_CONTRACT_INVALID")
        self.services.verify_retired.side_effect = None
        self.assert_old_reference(self.controller.sync(), code)
        self.assert_successor(self.controller.enable())
        self.assertEqual(self.services.verify_retired.call_count, 2)
        self.assertEqual(self.policy()["quarantine"][0]["reason"], code)
        self.assertEqual(self.controller.enable()["reservationStatus"], "scheduled")
        self.assertEqual(self.services.created, 2)

    def test_restored_account_requires_explicit_enable(self) -> None:
        self.check_restored_failure("PRE_DISPATCH_ACCOUNT_MISMATCH")

    def test_restored_inventory_requires_explicit_enable(self) -> None:
        self.check_restored_failure("PRE_DISPATCH_INVENTORY_INVALID")

    def test_pinned_beta12_validator_never_falls_back_to_timer_state(self) -> None:
        del self.services.verify_retired
        validator = mock.Mock()
        self.services._guard = SimpleNamespace(
            APP_VERSION="3.0.0-beta.12", _load_json=FakeGuard._load_json,
            _validate_retired_systemd_task_contract=validator,
        )
        for code in ("PRE_DISPATCH_ACCOUNT_MISMATCH", "PRE_DISPATCH_INVENTORY_INVALID"):
            self.fail_job(code)
            self.assert_old_reference(self.controller.enable(), "GUARD_RUNTIME_OUTDATED")
        validator.assert_not_called()
        self.fail_job(manager.FAILED_TASK_CHECK)
        self.assert_successor(self.controller.enable())
        validator.assert_called_once_with(self.task, self.path, json.loads(self.failed))

    def test_beta12_service_requires_current_validator_and_retirement(self) -> None:
        self.prepare_python_upgrade("56fbba90a5802f56db7f3cc3f791090a9200e0b79260778ed379fbf141c38e60")
        self.fail_job("PRE_DISPATCH_ACCOUNT_MISMATCH")
        staged = self.stage_upgrade()
        self.controller._save_policy(staged)
        self.assertEqual(staged["runtimeGuard"], guard_module.__file__)
        self.assertIn("retiredPythonSha256", staged["currentJob"])
        self.unit_changes[self.service.name] = {"MainPID": "99"}
        self.assertEqual(self.controller.enable()["blockedCode"], "TASK_CONTRACT_INVALID")
        self.assertEqual(self.policy()["currentJob"], staged["currentJob"])
        self.unit_changes.clear()
        self.assertEqual(self.controller.sync()["blockedCode"], "PRE_DISPATCH_ACCOUNT_MISMATCH")
        self.assert_successor(self.controller.enable())

    def test_no_recovery_on_changed_account_unknown_phase_or_cancellation(self) -> None:
        for code in (manager.FAILED_CLI_CHECK, manager.FAILED_TASK_CHECK,
                     "PRE_DISPATCH_ACCOUNT_MISMATCH", "PRE_DISPATCH_INVENTORY_INVALID"):
            self.fail_job(code)
            for change, expected in (
                ({"armed": True}, code),
                ({"execution": {**json.loads(self.failed)["execution"], "phase": "postDispatch"}}, code),
                ({"account": {"emailSha256": "d" * 64}}, "ACCOUNT_CHANGED"),
                ({"task": {"name": None}}, "TASK_CONTRACT_INVALID"),
                ({"task": {"name": LinuxSystemdServicesTests.TASK}}, "TASK_CONTRACT_INVALID"),
            ):
                with self.subTest(code=code, change=change):
                    self.path.write_text(json.dumps({**json.loads(self.failed), **change}), encoding="utf-8")
                    self.assert_old_reference(self.controller.enable(), expected)
            self.path.write_bytes(self.failed)
            marker = self.path.with_suffix(".json.cancel")
            marker.write_text("{}", encoding="utf-8")
            self.assert_old_reference(self.controller.enable(), "TASK_CONTRACT_INVALID")
            self.assertTrue(marker.exists())
            marker.unlink()
        self.services.verify_retired.assert_not_called()

    def test_snapshot_mismatch_missing_account_pin_and_incomplete_list_never_release(self) -> None:
        snapshot = self.services.validate_cli(None)
        for change, expected in (
            ({"accountEmailSha256": "d" * 64}, "ACCOUNT_CHANGED"),
            ({"availableCount": 2}, "INVENTORY_INCOMPLETE"),
            ({"credits": [dict(self.first, expiresAt=None)]}, "TARGET_METADATA_CHANGED"),
        ):
            with mock.patch.object(self.services, "validate_cli", return_value={**snapshot, **change}):
                self.assert_old_reference(self.controller.sync(), expected)
        self.controller._save_policy({**self.policy(), "accountEmailSha256": None})
        self.assert_old_reference(self.controller.enable(), "ACCOUNT_CHANGED")
        self.services.verify_retired.assert_not_called()

    def test_unconfirmed_retirement_or_orphan_never_releases(self) -> None:
        for name in (self.task, LinuxSystemdServicesTests.TASK):
            self.services.extra_tasks = [manager.ScheduledTask(name, True)]
            self.assert_old_reference(self.controller.sync(), "TASK_INVENTORY_MISMATCH")
        self.services.extra_tasks = []
        self.services.task_inventory_override = []
        self.assert_old_reference(self.controller.sync(), "TASK_INVENTORY_MISMATCH")
        self.services.task_inventory_override = None
        self.services.verify_retired.side_effect = manager.ManagerError("DISARM_FAILED")
        self.assert_old_reference(self.controller.sync(), "DISARM_FAILED")
        self.services.verify_retired.side_effect = lambda _job: self.path.with_suffix(".json.cancel").touch()
        self.assert_old_reference(self.controller.sync(), "TASK_CONTRACT_INVALID")
        self.assertEqual(self.policy()["quarantine"], [])

    def test_active_legacy_job_cannot_displace_failure(self) -> None:
        write_manifest(self.root, self.next, suffix="legacy")
        self.assert_old_reference(self.controller.sync(), "MULTIPLE_ACTIVE_JOBS")
        self.services.verify_retired.assert_not_called()

    def test_pause_keeps_contract_failure_reference_even_with_a_legacy_job(self) -> None:
        self.fail_job(manager.FAILED_TASK_CHECK)
        write_manifest(self.root, self.next, suffix="legacy")
        self.controller.pause()
        self.assertEqual(self.policy()["currentJob"], self.reference)
        self.assertEqual(self.policy()["lastResult"]["failureCode"], manager.FAILED_TASK_CHECK)
        self.assertEqual(len(self.services.disarmed), 1)


class ScriptedLinuxServices(manager.LinuxServices):
    """Raise scripted systemd failures first and answer normally afterwards."""

    def __init__(self, root: Path, task: str, snapshot: dict[str, object]) -> None:
        super().__init__(root)
        self.tasks = [manager.ScheduledTask(task, True)]
        self.snapshot = snapshot
        self.inventory: list[str] = []
        self.contract: list[str] = []
        self.disarmed: list[str] = []
        self.children = 0

    def consume_tasks(self) -> list[manager.ScheduledTask]:
        if self.inventory:
            raise manager.ManagerError(self.inventory.pop(0))
        return self.tasks

    def validate_task(self, job: manager.Job) -> None:
        if self.contract:
            raise manager.ManagerError(self.contract.pop(0))

    def validate_cli(self, *_args: object) -> dict[str, object]:
        return self.snapshot

    def disarm(self, job: manager.Job) -> None:
        self.disarmed.append(job.job_id)
        self.tasks = [
            manager.ScheduledTask(task.name, False) if task.name == job.task_name else task
            for task in self.tasks
        ]

    def create_child(self, *_args: object) -> dict[str, object]:
        self.children += 1
        raise manager.ManagerError("CHILD_INSTALL_FAILED")

    def time_status(self) -> str:
        return "NTPSynchronized=yes"

    def binary_pin_available(self, job: manager.Job) -> bool:
        return True

    def maintain_logs(self, *_args: object) -> bool:
        return True


class LinuxQueryTimeoutTests(unittest.TestCase):
    TASK = LinuxChildCleanupTests.TASK
    NOW = LinuxChildCleanupTests.NOW
    TIMEOUT = "TASK_QUERY_TIMEOUT"
    _policy = LinuxChildCleanupTests._policy
    _write_valid_manifest = LinuxChildCleanupTests._write_valid_manifest

    def setUp(self) -> None:
        LinuxChildCleanupTests.setUp(self)  # type: ignore[arg-type]
        self.now = self.NOW
        self.path = self._write_valid_manifest()
        self.original = self.path.read_bytes()
        policy = self._policy()
        approved = policy["approvedCli"]
        self.reference = {"jobId": "22222222-0000-4000-8000-000000000000",
                          "manifestPath": str(self.path.resolve())}
        policy.update(enabled=True, accountEmailSha256="b" * 64, currentJob=self.reference)
        self.services = ScriptedLinuxServices(self.root, self.TASK, {
            "compatible": True,
            "binary": {"path": approved["codexExe"], "version": approved["codexVersion"],
                       "sha256": approved["codexSha256"], "signerSubject": approved["signerSubject"]},
            "accountEmailSha256": "b" * 64, "availableCount": 1,
            "credits": [{"creditIdSha256": self.credit.credit_sha256,
                         "expiresAt": self.credit.expires_at, "grantedAt": self.credit.granted_at,
                         "resetType": self.credit.reset_type, "status": "available"}],
        })
        self.controller = manager.Controller(self.root, services=self.services, now=lambda: self.now)
        self.controller._save_policy(policy)

    def policy(self) -> dict[str, object]:
        return json.loads(self.controller.policy_path.read_text(encoding="utf-8"))

    def set_policy(self, **changes: object) -> None:
        self.controller._save_policy({**self.policy(), **changes})

    def assert_kept(self) -> None:
        self.assertEqual(self.services.disarmed, [])
        self.assertEqual(self.services.children, 0)
        self.assertEqual(self.path.read_bytes(), self.original)
        self.assertEqual(self.policy()["currentJob"], self.reference)

    def test_service_starts_between_timer_and_service_reads(self) -> None:
        job = manager._read_job(self.path)
        self.now = job.trigger_at
        self.services._guard = guard_module
        timer = self.root / self.TASK
        service = timer.with_suffix(".service")
        waiting = dict(UnitFileState="enabled", SubState="waiting", LastTriggerUSec="",
                       NextElapseUSecRealtime=guard_module._systemd_utc_timestamp(self.now),
                       NextElapseUSecMonotonic="0")
        running = dict(waiting, SubState="running", LastTriggerUSec=waiting["NextElapseUSecRealtime"],
                       NextElapseUSecRealtime="", NextElapseUSecMonotonic="infinity")
        inactive = dict(UnitFileState="static", ActiveState="inactive", MainPID="0", InvocationID="")
        starting = dict(inactive, ActiveState="activating", MainPID="9901", InvocationID="c" * 32)

        def sync(*answers):
            with (mock.patch.object(ScriptedLinuxServices, "validate_task", manager.LinuxServices.validate_task),
                  mock.patch.object(guard_module, "_is_linux", return_value=True),
                  mock.patch.object(guard_module, "_validate_systemd_task_files",
                                    return_value=(timer, service, None)),
                  mock.patch.object(guard_module, "_validate_linux_unit_loaded",
                                    side_effect=answers) as read):
                status = self.controller.sync()
            self.assertEqual([call.args[0] for call in read.call_args_list],
                             [timer.name, service.name] * (len(answers) // 2))
            return status["reservationStatus"], status["blockedCode"]

        timeout = guard_module.SystemdQueryTimeoutError()
        self.assertEqual(sync(waiting, starting, running, timeout), ("verifying", self.TIMEOUT))
        self.assert_kept()
        for answers in ((waiting, inactive), (running, starting),
                        (waiting, starting, running, starting)):
            with self.subTest(answers=answers):
                self.assertEqual(sync(*answers), ("scheduled", None))
                self.assert_kept()
        with mock.patch.object(manager.time, "sleep") as sleep:
            bus = guard_module.SystemdBusUnavailableError()
            self.assertEqual(sync(waiting, starting, running, bus, running, starting),
                             ("scheduled", None))
            sleep.assert_called_once_with(0.25)
            self.assert_kept()
        # A restarted Persistent timer also has a separate stamp read. It can
        # fire between the inactive service observation and that last read.
        restarted = dict(waiting, LastTriggerUSec=guard_module._systemd_utc_timestamp(self.NOW))
        fired = dict(running, LastTriggerUSecMonotonic="5min")
        with (mock.patch.object(guard_module.time, "time", return_value=self.now),
              mock.patch.object(guard_module, "_systemd_show", return_value=fired)):
            self.assertEqual(sync(restarted, inactive, running, starting), ("scheduled", None))
            self.assert_kept()
        self.assertEqual(sync(waiting, starting, waiting, starting),
                         ("attention", "TASK_CONTRACT_INVALID"))
        self.assertEqual(self.services.disarmed, [job.job_id])
        self.assertEqual(self.services.children, 0)

    def test_timeouts_keep_the_same_reservation_until_systemd_answers(self) -> None:
        for name, inventory, contract in (("list", 2, 0), ("unit", 0, 2), ("both", 2, 2)):
            with self.subTest(name=name):
                self.services.inventory = [self.TIMEOUT] * inventory
                self.services.contract = [self.TIMEOUT] * contract
                for _ in range(2):
                    status = self.controller.sync(scheduled=True)
                    self.assertEqual(status["reservationStatus"], "verifying")
                    self.assertEqual(status["blockedCode"], self.TIMEOUT)
                    self.assertEqual(status["nextExpiresAtUtc"],
                                     manager._utc_text(self.credit.expires_at))
                    self.assertEqual(self.controller.bootstrap_status()["reservationStatus"],
                                     "verifying")
                    self.assert_kept()
                status = self.controller.sync(scheduled=True)
                self.assertEqual((status["reservationStatus"], status["blockedCode"]),
                                 ("scheduled", None))
                self.assert_kept()

    def test_bus_outage_keeps_one_job_until_the_entire_inventory_is_verified(self) -> None:
        bus = manager.TASK_QUERY_BUS_UNAVAILABLE
        for inventory, contract in (([bus], []), ([], [bus]), ([bus], [self.TIMEOUT])):
            self.services.inventory, self.services.contract = inventory, contract
            status = self.controller.sync(scheduled=True)
            self.assertEqual((status["blockedCode"], status["reservationStatus"]), (bus, "verifying"))
            self.assert_kept()
            self.assertEqual(self.controller.sync()["reservationStatus"], "scheduled")
            self.assert_kept()
        self.services.inventory = [bus]
        self.services.contract = ["TASK_CONTRACT_INVALID"]
        self.assertEqual(self.controller.sync()["blockedCode"], "TASK_CONTRACT_INVALID")
        self.assertEqual(self.services.disarmed, [self.reference["jobId"]])
        self.services.inventory = [bus]
        self.assertEqual(self.controller.sync()["blockedCode"], "TASK_CONTRACT_INVALID")

    def test_status_text_says_that_the_reservation_is_kept(self) -> None:
        self.services.contract = [self.TIMEOUT]
        status = self.controller.sync()
        with mock.patch.object(manager.sys, "platform", "linux"):
            text = manager._human_status(status)
        self.assertIn("Reservation: Kept, waiting for verification", text)
        self.assertIn("Planned use:", text)
        self.assertIn("systemd did not answer in time.", text)

    def test_real_changes_still_cancel_despite_a_timeout(self) -> None:
        for inventory, contract, code in (
            ([self.TIMEOUT], ["TASK_CONTRACT_INVALID"], "TASK_CONTRACT_INVALID"),
            (["TASK_ENUMERATION_FAILED"], [self.TIMEOUT], "TASK_ENUMERATION_FAILED"),
        ):
            with self.subTest(code=code):
                self.services.inventory, self.services.contract = inventory, contract
                self.services.disarmed.clear()
                status = self.controller.sync()
                self.assertEqual((status["reservationStatus"], status["blockedCode"]),
                                 ("attention", code))
                self.assertEqual(self.services.disarmed, [self.reference["jobId"]])

    def test_account_change_after_a_timeout_still_cancels(self) -> None:
        self.services.inventory = [self.TIMEOUT]
        self.controller.sync()
        self.assert_kept()
        self.services.snapshot["accountEmailSha256"] = "d" * 64
        self.assertEqual(self.controller.sync()["blockedCode"], "ACCOUNT_CHANGED")
        self.assertEqual(self.services.disarmed, [self.reference["jobId"]])

    def test_timeout_never_replaces_the_block_of_a_real_change(self) -> None:
        block = {"code": "TASK_INVENTORY_MISMATCH", "atUtc": manager._utc_text(self.NOW)}
        self.set_policy(blocked=block)
        self.services.inventory = [self.TIMEOUT]
        self.assertEqual(self.controller.sync()["reservationStatus"], "attention")
        self.assertEqual(self.policy()["blocked"], block)
        self.assert_kept()

    def test_verification_wait_ends_at_the_cutoff(self) -> None:
        for left, reservation in ((16, "verifying"), (15, "attention")):
            self.now = self.credit.expires_at - left
            self.services.contract = [self.TIMEOUT]
            self.assertEqual(self.controller.sync()["reservationStatus"], reservation)
            self.assert_kept()
        self.services.contract = ["PRE_DISPATCH_TRIGGER_ELAPSED"]
        self.controller.sync()
        self.assertEqual(self.services.disarmed, [self.reference["jobId"]])
        self.assertEqual(self.policy()["quarantine"][0]["reason"], "PRE_DISPATCH_TRIGGER_ELAPSED")
        self.assertEqual(self.services.children, 0)

    def test_trigger_state_is_still_used_when_the_timer_list_times_out(self) -> None:
        self.services.inventory = [self.TIMEOUT]
        self.services.contract = ["TASK_TRIGGER_IN_PROGRESS"]
        status = self.controller.sync()
        self.assertEqual((status["reservationStatus"], status["blockedCode"]), ("scheduled", None))
        self.assert_kept()

        self.services.inventory = [self.TIMEOUT]
        self.services.contract = ["PRE_DISPATCH_TRIGGER_ELAPSED"]
        self.assertEqual(self.controller.sync()["blockedCode"], self.TIMEOUT)
        self.assertIsNone(self.policy()["currentJob"])
        self.assertEqual(self.policy()["quarantine"][0]["reason"], "PRE_DISPATCH_TRIGGER_ELAPSED")
        self.assertEqual(self.services.children, 0)

    def test_pause_while_waiting_cancels_the_reservation(self) -> None:
        self.services.contract = [self.TIMEOUT]
        self.controller.sync()
        self.controller.pause()
        self.assertEqual(self.services.disarmed, [self.reference["jobId"]])
        self.assertEqual((self.policy()["enabled"], self.policy()["blocked"]), (False, None))

    def test_nothing_is_scheduled_from_an_unanswered_list(self) -> None:
        self.path.unlink()
        self.set_policy(currentJob=None)
        self.services.inventory = [self.TIMEOUT]
        status = self.controller.sync()
        self.assertEqual((status["reservationStatus"], status["blockedCode"]),
                         ("attention", self.TIMEOUT))
        self.assertEqual((self.services.children, self.services.disarmed), (0, []))


if __name__ == "__main__":
    unittest.main()
