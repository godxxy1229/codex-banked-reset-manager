"""Opt-in checks against a real systemd user manager using throwaway units.

Runs only when RUN_SYSTEMD_SESSION_TESTS=1 is set on native Linux with a
working "systemctl --user" session. Every other environment skips clearly.

Safety rules kept by this module:
* Units use a unique "codex-reset-t04-<random>" prefix that never matches the
  production ManagerSync or one-shot consume names.
* Unit files live in $XDG_RUNTIME_DIR/systemd/user and enable/disable always
  add --runtime, so ~/.config/systemd/user is never written.
* Only stubs run. One validates the timer and service identity from inside
  the service. It imports the validator but never enters the guard, manager
  or CLI. The contract requires a literal --live argument even for this stub.
* Cleanup stops, disables, and deletes every unit even after a failure, and a
  SIGALRM deadline bounds the whole test.
"""

from __future__ import annotations

import datetime as dt
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager
import install_linux as installer


IS_LINUX = sys.platform.startswith("linux") and os.name == "posix"
TEST_DEADLINE_SECONDS = 240
COMMAND_TIMEOUT = 30
WAIT_TIMEOUT = 20.0
# Leave time for daemon-reload, enable and the first real query on a busy VM.
# The test must observe 'waiting' before the timer actually fires.
TRIGGER_LEAD = 15
PRODUCTION_PREFIXES = ("codex-reset-consume-", "codex-reset-manager-sync")
# setUp blocks this renderer. Only the contract check may call it, with a stub.
RENDER_CONSUME_SERVICE = installer._consume_service


def _skip_reason() -> str | None:
    if os.environ.get("RUN_SYSTEMD_SESSION_TESTS") != "1":
        return "set RUN_SYSTEMD_SESSION_TESTS=1 to run real systemd user-session tests"
    if not IS_LINUX:
        return "real systemd user-session tests need native Linux"
    if os.geteuid() == 0:
        return "real systemd user-session tests must not run as root"
    if not Path("/run/systemd/system").is_dir():
        return "this Linux host is not booted with systemd"
    if not os.environ.get("XDG_RUNTIME_DIR"):
        return "XDG_RUNTIME_DIR is unset; no logged-in user session"
    if shutil.which("systemctl") is None:
        return "systemctl is not installed"
    try:
        probe = subprocess.run(
            ["systemctl", "--user", "show-environment"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return "systemctl --user did not answer"
    if probe.returncode != 0:
        return "systemctl --user is not connected to a user manager"
    return None


SKIP_REASON = _skip_reason()


def _systemctl_raw(*arguments: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["systemctl", "--user", *arguments],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT,
        check=False,
        env={**os.environ, "LC_ALL": "C", "SYSTEMD_PAGER": "cat", "SYSTEMD_COLORS": "0"},
    )


class _Deadline(Exception):
    pass


@unittest.skipIf(SKIP_REASON is not None, SKIP_REASON or "")
class SystemdUserSessionTests(unittest.TestCase):
    def setUp(self) -> None:
        previous = signal.signal(signal.SIGALRM, self._on_deadline)
        signal.alarm(TEST_DEADLINE_SECONDS)
        self.addCleanup(signal.signal, signal.SIGALRM, previous)
        self.addCleanup(signal.alarm, 0)

        token = uuid.uuid4().hex[:12]
        self.prefix = f"codex-reset-t04-{token}"
        self.sync_service = f"{self.prefix}-sync.service"
        self.sync_timer = f"{self.prefix}-sync.timer"
        self.job_service = f"{self.prefix}-job.service"
        self.job_timer = f"{self.prefix}-job.timer"
        self.units = [self.sync_timer, self.job_timer, self.sync_service, self.job_service]
        for name in self.units:
            self.assertFalse(name.startswith(PRODUCTION_PREFIXES), name)
            self.assertIsNone(installer.CONSUME_UNIT_RE.fullmatch(name), name)

        self.unit_dir = Path(os.environ["XDG_RUNTIME_DIR"]) / "systemd" / "user"
        self.root = Path(tempfile.mkdtemp(prefix="codex-reset-t04-")).resolve()
        self.addCleanup(self._cleanup)
        try:
            installer._unit_scalar_path(self.root)
        except installer.InstallError:
            self.fail(f"temporary directory is not a valid systemd scalar path: {self.root}")
        self.layout = installer._resolve_layout(self.root)
        self.layout.state.mkdir(parents=True, mode=0o700)
        self.sync_marker = self.root / "sync.marker"
        self.job_marker = self.root / "job.marker"
        self.calls: list[tuple[str, ...]] = []

        original = installer._systemctl

        def runtime_systemctl(*arguments: str, check: bool = True):
            self.assertNotIn("--live", arguments)
            for argument in arguments:
                self.assertFalse(argument.startswith(PRODUCTION_PREFIXES), argument)
            if arguments and arguments[0] in {"enable", "disable"} and "--runtime" not in arguments:
                arguments = (arguments[0], "--runtime", *arguments[1:])
            self.calls.append(arguments)
            return original(*arguments, check=check)

        for patcher in (
            mock.patch.object(installer, "_systemctl", runtime_systemctl),
            mock.patch.object(installer, "MANAGER_SERVICE", self.sync_service),
            mock.patch.object(installer, "MANAGER_TIMER", self.sync_timer),
            mock.patch.object(
                installer,
                "_consume_service",
                side_effect=AssertionError("real consume services must never be written"),
            ),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def _on_deadline(self, signum, frame) -> None:
        raise _Deadline(f"systemd session test exceeded {TEST_DEADLINE_SECONDS}s")

    def _cleanup(self) -> None:
        signal.alarm(0)
        for name in self.units:
            for arguments in (
                ("disable", "--runtime", "--now", name),
                ("stop", name),
                ("reset-failed", name),
            ):
                try:
                    _systemctl_raw(*arguments)
                except (OSError, subprocess.TimeoutExpired):
                    pass
        for name in self.units:
            for path in (
                self.unit_dir / name,
                self.unit_dir / "timers.target.wants" / name,
                Path.home() / ".local" / "share" / "systemd" / "timers" / f"stamp-{name}",
            ):
                try:
                    if path.is_symlink() or path.exists():
                        path.unlink()
                except OSError:
                    pass
        try:
            _systemctl_raw("daemon-reload")
        except (OSError, subprocess.TimeoutExpired):
            pass
        shutil.rmtree(self.root, ignore_errors=True)

    def _stub_script(self, name: str, marker: Path) -> Path:
        script = self.root / "bin" / name
        script.parent.mkdir(mode=0o700, exist_ok=True)
        script.write_text(f"#!/bin/sh\necho ran >> {marker}\n", encoding="utf-8")
        script.chmod(0o700)
        return script

    def _stub_service(self, description: str, script: Path, *, refuse_manual: bool) -> bytes:
        lines = [
            "[Unit]",
            f"Description={description}",
            *(["RefuseManualStart=yes"] if refuse_manual else []),
            "",
            "[Service]",
            "Type=oneshot",
            f"WorkingDirectory={installer._unit_scalar_path(self.root)}",
            f"ExecStart={installer._unit_scalar_path(script)}",
            "UMask=0077",
            "NoNewPrivileges=yes",
            "",
        ]
        return "\n".join(lines).encode()

    def _install_unit(self, name: str, data: bytes) -> Path:
        self.assertNotIn(b"--live", data)
        path = self.unit_dir / name
        installer._atomic_write(path, data, 0o644)
        return path

    def _wait_for(self, predicate, message: str, *, trigger: int | None = None) -> None:
        # A scheduled wait starts its response budget at the trigger.
        until_trigger = max(0.0, trigger - time.time()) if trigger is not None else 0.0
        deadline = time.monotonic() + until_trigger + WAIT_TIMEOUT
        while not predicate():
            if time.monotonic() >= deadline:
                self.fail(message)
            time.sleep(0.2)

    def _show(self, name: str, prop: str) -> str:
        completed = installer._systemctl("show", "--no-pager", f"--property={prop}", "--value", name)
        return completed.stdout.strip()

    def _listed_timers(self) -> list[str]:
        completed = installer._systemctl(
            "list-units", "--all", "--type=timer", "--no-legend", "--no-pager", "--plain",
            f"{self.prefix}-*",
        )
        return [line.split()[0] for line in completed.stdout.splitlines() if line.split()]

    def _job_timer_state(self) -> dict[str, str]:
        return guard._systemd_show(
            self.job_timer,
            {
                "SubState",
                "LastTriggerUSec",
                "LastTriggerUSecMonotonic",
                "NextElapseUSecRealtime",
                "NextElapseUSecMonotonic",
            },
        )

    @staticmethod
    def _armed_manifest(created: int, trigger: int) -> dict[str, object]:
        return {
            "armed": True,
            "state": "ARMED",
            "createdAtUtc": guard._iso_utc(created),
            "schedule": {"triggerAtUtc": guard._iso_utc(trigger)},
        }

    def _install_contract_service(self, manifest_path: Path, *, probe: bool = False) -> None:
        """Install the production service text around a throwaway runner."""
        runner = self.layout.runners / "codex_reset_guard.py"
        self.assertEqual(runner.parents[1], self.root)
        runner.parent.mkdir(mode=0o700)
        if probe:
            shutil.copyfile(Path(__file__).with_name("systemd_identity_probe.py"), runner)
            shutil.copyfile(guard.__file__, runner.with_name("validator.py"))
        else:
            runner.write_text(
                f"with open({str(self.job_marker)!r}, 'a') as marker:\n"
                "    marker.write('ran\\n')\n",
                encoding="utf-8",
            )
        unused = self.root / "unused"
        runtime = installer.RuntimeFiles(
            python=Path(sys.executable).resolve(),
            codex=unused,
            codex_home=unused,
            guard=runner,
            manager=None,
            installer=unused,
        )
        service = RENDER_CONSUME_SERVICE(runtime, self.layout, manifest_path)
        self.assertIn(installer._unit_quote(runner).encode(), service)
        installer._atomic_write(self.unit_dir / self.job_service, service, 0o600)

        # Point the validator at the throwaway names, directory and runner.
        # Everything else in it runs unchanged against the real user manager.
        original_show = guard._systemd_show

        def runtime_show(unit_name: str, properties: set[str]) -> dict[str, str]:
            self.assertIn(unit_name, {self.job_timer, self.job_service})
            shown = original_show(unit_name, properties)
            if unit_name == self.job_timer and "UnitFileState" in shown:
                # These units use enable --runtime. Production does not.
                self.assertEqual(shown["UnitFileState"], "enabled-runtime")
                shown["UnitFileState"] = "enabled"
            return shown

        for patcher in (
            mock.patch.object(guard, "__file__", str(runner)),
            mock.patch.object(
                guard, "SYSTEMD_CONSUME_TIMER_RE", re.compile(re.escape(self.job_timer))
            ),
            mock.patch.object(
                guard, "_systemd_user_unit_directory", return_value=self.unit_dir
            ),
            mock.patch.object(guard, "_systemd_show", runtime_show),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_mock_install_sync_schedule_pause_restart_without_duplicates(self) -> None:
        services = manager.LinuxServices(self.root)
        self.enterContext(mock.patch.multiple(
            services, _SYNC_TIMER=self.sync_timer, _SYNC_SERVICE=self.sync_service,
        ))
        self.assertEqual(services.sync_timer_issue(), "SYNC_TIMER_MISSING")
        with mock.patch.dict(os.environ, {
            "XDG_RUNTIME_DIR": str(self.root),
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={self.root}/no-bus",
        }):
            self.assertEqual(services.sync_timer_issue(), "SYNC_TIMER_UNVERIFIED")

        # Mock install: installer-rendered sync timer plus a marker-only service.
        # Exercise the actual wrapper and service quoting with an inert
        # recorder in place of the manager. Neither launches npm or Codex.
        sync_script = self.root / "sync-stub.py"
        sync_script.write_text(
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "assert sys.argv[1] == '--root'\n"
            "keys = ('CODEX_HOME', 'CODEX_RESET_NPM', 'PATH', 'NPM_CONFIG_PREFIX')\n"
            "assert 'npm_config_prefix' not in os.environ\n"
            "name = 'sync.marker' if sys.argv[3:] == ['sync', '--scheduled'] else 'shell.marker'\n"
            "(Path(sys.argv[2]) / name).write_text(json.dumps({k: os.environ[k] for k in keys}))\n",
            encoding="utf-8",
        )
        prefix = self.root / "Node's 100% prefix"
        runtime = installer.RuntimeFiles(
            python=Path(sys.executable), manager=sync_script, guard=self.root / "no-guard",
            codex=prefix / "lib/node_modules/@openai/codex/vendor/bin/codex",
            codex_home=self.root / "Codex 100%", installer=self.root / "no-installer",
            npm=self.root / "Node 100%/bin/npm",
        )
        wrapper = self.root / "test-wrapper"
        wrapper.write_bytes(installer._wrapper(runtime, self.layout))
        subprocess.run(
            ["/bin/sh", str(wrapper), "check"], check=True, timeout=COMMAND_TIMEOUT,
            env={"PATH": "/usr/bin:/bin", "NPM_CONFIG_PREFIX": "/other", "npm_config_prefix": "/other"},
        )
        pins = installer._manager_pins(runtime)
        self.assertEqual(pins["NPM_CONFIG_PREFIX"], str(prefix))
        self.assertEqual(json.loads((self.root / "shell.marker").read_bytes()), pins)
        job_script = self._stub_script("job-stub", self.job_marker)
        sync_service = installer._manager_service(runtime, self.layout)
        sync_timer = installer._manager_timer()
        self.assertIn(f"Unit={self.sync_service}\n".encode(), sync_timer)
        sync_timer_path = self._install_unit(self.sync_timer, sync_timer)
        installer._systemctl("daemon-reload")
        self.assertEqual(services.sync_timer_issue(), "SYNC_SERVICE_MISSING")
        sync_service_path = self._install_unit(self.sync_service, sync_service)
        installer._systemctl("daemon-reload")
        self.assertEqual(services.sync_timer_issue(), "SYNC_TIMER_DISABLED")
        installer._validate_loaded_unit(self.sync_service, sync_service_path, sync_service)
        installer._validate_loaded_unit(self.sync_timer, sync_timer_path, sync_timer)
        installer._systemctl("enable", "--now", self.sync_timer)
        # --runtime enablement reports "enabled-runtime". systemctl documents
        # exit status 0 for it, so the installer must still see enabled=True.
        self.assertEqual(_systemctl_raw("is-enabled", self.sync_timer).stdout.strip(), "enabled-runtime")
        self.assertEqual(installer._unit_state(self.sync_timer), installer.UnitState(True, True))
        self.assertEqual(services.sync_timer_issue(), "SYNC_TIMER_RUNTIME_ONLY")

        # The first firing must also be scheduled when repairing the timer
        # in a long-running session. Do not wait a full minute in this test.
        self.assertEqual(services._sync_units()[self.sync_timer]["SubState"], "waiting")
        installer._systemctl("restart", self.sync_timer)
        self.assertEqual(services._sync_units()[self.sync_timer]["SubState"], "waiting")
        if not self.sync_marker.exists():
            installer._systemctl("start", self.sync_service)
        self._wait_for(self.sync_marker.exists, "sync stub never ran")
        installer._wait_manager_inactive(timeout=WAIT_TIMEOUT)

        # One reservation: installer-rendered one-shot timer, one week ahead.
        trigger = (dt.datetime.now(dt.timezone.utc) + dt.timedelta(days=7)).replace(microsecond=0)
        job_timer = installer._consume_timer(self.job_service, trigger)
        job_service = self._stub_service("T04 job stub", job_script, refuse_manual=True)
        job_service_path = self._install_unit(self.job_service, job_service)
        job_timer_path = self._install_unit(self.job_timer, job_timer)
        installer._systemctl("daemon-reload")
        installer._validate_loaded_unit(self.job_service, job_service_path, job_service)
        installer._validate_loaded_unit(self.job_timer, job_timer_path, job_timer)
        installer._systemctl("enable", "--now", self.job_timer)
        self.assertEqual(installer._unit_state(self.job_timer), installer.UnitState(True, True))
        next_elapse = self._show(self.job_timer, "NextElapseUSecRealtime")
        self.assertNotIn(next_elapse, {"", "n/a", "0"})
        refused = installer._systemctl("start", self.job_service, check=False)
        self.assertNotEqual(refused.returncode, 0, "RefuseManualStart must block manual starts")
        self.assertFalse(self.job_marker.exists())

        # Pause: disable and stop both timers, as the installer rollback does.
        for timer in (self.sync_timer, self.job_timer):
            installer._systemctl("disable", "--now", timer, check=False)
            self.assertEqual(_systemctl_raw("is-enabled", timer).stdout.strip(), "disabled")
            self.assertEqual(installer._unit_state(timer), installer.UnitState(False, False))

        # Resume through the installer helper, then reload and restart.
        for timer in (self.sync_timer, self.job_timer):
            installer._restore_unit_state(timer, installer.UnitState(True, True))
            self.assertEqual(installer._unit_state(timer), installer.UnitState(True, True))
        installer._systemctl("daemon-reload")
        installer._systemctl("restart", self.job_timer)
        installer._systemctl("restart", self.sync_timer)

        # Reinstalling the same bytes twice must not create duplicates.
        for _ in range(2):
            self._install_unit(self.job_timer, job_timer)
            installer._systemctl("daemon-reload")
            installer._systemctl("enable", "--now", self.job_timer)
        installer._validate_loaded_unit(self.job_timer, job_timer_path, job_timer)
        self.assertEqual(sorted(self._listed_timers()), sorted([self.sync_timer, self.job_timer]))
        wants = self.unit_dir / "timers.target.wants"
        linked = sorted(path.name for path in wants.iterdir() if path.name.startswith(self.prefix))
        self.assertEqual(linked, sorted([self.sync_timer, self.job_timer]))
        self.assertEqual(self._show(self.job_timer, "NextElapseUSecRealtime"), next_elapse)
        self.assertFalse(self.job_marker.exists(), "the one-shot stub must not have run")
        installer._wait_manager_inactive(timeout=WAIT_TIMEOUT)
        self.assertEqual(json.loads(self.sync_marker.read_bytes()), pins)

        # A second installer in the same root is refused while locks are held.
        with installer._installer_locks(self.layout):
            with self.assertRaisesRegex(installer.InstallError, "controller.lock"):
                with installer._installer_locks(self.layout):
                    pass

        # Every systemctl call stayed on the throwaway names.
        for arguments in self.calls:
            names = [item for item in arguments if item.endswith((".timer", ".service"))]
            self.assertTrue(all(name.startswith(self.prefix) for name in names), arguments)
            self.assertNotIn("--live", arguments)
            if arguments[0] in {"enable", "disable"}:
                self.assertIn("--runtime", arguments)

    def test_wait_manager_inactive_times_out_on_a_running_stub(self) -> None:
        script = self.root / "bin" / "slow-stub"
        script.parent.mkdir(mode=0o700, exist_ok=True)
        script.write_text("#!/bin/sh\nexec sleep 15\n", encoding="utf-8")
        script.chmod(0o700)
        service = self._stub_service("T04 slow stub", script, refuse_manual=False)
        self._install_unit(self.sync_service, service)
        installer._systemctl("daemon-reload")
        installer._systemctl("start", "--no-block", self.sync_service)
        self._wait_for(
            lambda: self._show(self.sync_service, "ActiveState") in {"activating", "active"},
            "slow stub never started",
        )
        started = time.monotonic()
        with self.assertRaisesRegex(installer.InstallError, "still running"):
            installer._wait_manager_inactive(timeout=1.0)
        self.assertLess(time.monotonic() - started, 10)
        installer._systemctl("stop", self.sync_service, check=False)
        installer._wait_manager_inactive(timeout=WAIT_TIMEOUT)

    def test_restarted_future_timer_passes_the_production_contract(self) -> None:
        created = int(time.time())
        trigger = created + 7 * 24 * 60 * 60
        manifest = self._armed_manifest(created, trigger)
        manifest_path = self.layout.manifests / "job.json"
        self._install_contract_service(manifest_path)
        self._install_unit(
            self.job_timer,
            installer._consume_timer(
                self.job_service, dt.datetime.fromtimestamp(trigger, dt.timezone.utc)
            ),
        )
        installer._systemctl("daemon-reload")
        installer._systemctl("enable", "--now", self.job_timer)
        first_start = int(time.time())

        def validate(value: dict[str, object], *, live: bool = False) -> None:
            guard._validate_scheduled_task_contract(
                self.job_timer, manifest_path, value, require_live_identity=live
            )

        # The first start creates the stamp file and reports no last trigger.
        self.assertEqual(self._job_timer_state()["LastTriggerUSec"], "")
        validate(manifest)

        # Inject connection refusals on reads only. Leave the actual user bus
        # and the runtime-only timer intact, then verify the real contract.
        services = manager.LinuxServices(self.root)
        failed = subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: Connection refused\n")
        original = guard._systemctl_user
        for failures in (1, 3):
            attempts = 0

            def read(arguments):
                nonlocal attempts
                self.assertEqual(arguments[0], "show")
                self.assertIn(arguments[1], {self.job_timer, self.job_service})
                if arguments[1] == self.job_timer:
                    attempts += 1
                    if attempts <= failures:
                        return failed
                return original(arguments)

            def check():
                services._read_systemd(lambda: validate(manifest), "TASK_CONTRACT_INVALID", guard)

            with self.subTest(failures=failures), mock.patch.object(guard, "_systemctl_user", read):
                if failures == 1:
                    check()
                    self.assertEqual(attempts, 2)
                else:
                    with self.assertRaisesRegex(manager.ManagerError, "TASK_QUERY_BUS_UNAVAILABLE"):
                        check()
                    self.assertEqual(attempts, 3)
            self.assertEqual(self._listed_timers(), [self.job_timer])
            self.assertFalse(self.job_marker.exists())
        validate(manifest)

        # Restart in a later second, so the stamp cannot be the restart time.
        self._wait_for(lambda: time.time() >= first_start + 2, "the clock did not advance")
        for commands in (
            (("restart", self.job_timer),),
            (("stop", self.job_timer), ("daemon-reload",), ("start", self.job_timer)),
            (("daemon-reload",),),
        ):
            with self.subTest(commands=commands):
                for command in commands:
                    installer._systemctl(*command)
                state = self._job_timer_state()
                stamp = guard._parse_systemd_utc_timestamp(state.pop("LastTriggerUSec"))
                self.assertTrue(created <= stamp <= first_start, stamp)
                self.assertEqual(
                    state,
                    {
                        "SubState": "waiting",
                        "LastTriggerUSecMonotonic": "0",
                        "NextElapseUSecRealtime": guard._systemd_utc_timestamp(trigger),
                        "NextElapseUSecMonotonic": "0",
                    },
                )
                validate(manifest)

        # The same real state is still refused outside this exact case.
        with self.assertRaisesRegex(guard.GuardError, "schedule state changed"):
            validate(dict(manifest, armed=False, state="UNARMED"))
        with self.assertRaisesRegex(guard.GuardError, "schedule state changed"):
            validate(self._armed_manifest(first_start + 1, trigger))
        with self.assertRaisesRegex(guard.GuardError, "identity changed"):
            validate(manifest, live=True)
        self.assertEqual(self._show(self.job_service, "MainPID"), "0")
        self.assertFalse(self.job_marker.exists(), "the contract stub must not have run")

    def test_running_service_verifies_its_own_pid_and_invocation(self) -> None:
        manifest_path = self.root / "probe.json"
        self._install_contract_service(manifest_path, probe=True)
        created = int(time.time())
        trigger = created + TRIGGER_LEAD
        manifest = self._armed_manifest(created, trigger)
        manifest_path.write_text(json.dumps({
            "timer": self.job_timer, "directory": str(self.unit_dir),
            "manifest": manifest,
        }), encoding="utf-8")
        self._install_unit(self.job_timer, installer._consume_timer(
            self.job_service, dt.datetime.fromtimestamp(trigger, dt.timezone.utc)
        ))
        installer._systemctl("daemon-reload")
        installer._systemctl("enable", "--now", self.job_timer)

        # Let the real timer fire between the manager's timer and service reads.
        # The probe checks its own live identity before publishing the marker.
        show = guard._systemd_show
        states: list[str] = []

        def overlap(unit: str, properties: set[str]) -> dict[str, str]:
            row = show(unit, properties)
            states.append(row["SubState" if unit == self.job_timer else "ActiveState"])
            if len(states) == 1:
                self.assertEqual(states, ["waiting"])
                self._wait_for(self.job_marker.exists, "service did not report its identity", trigger=trigger)
            return row

        with (mock.patch.object(guard, "_systemd_show", overlap),
              self.assertRaises(guard.SystemdTriggerInProgressError)):
            guard._validate_scheduled_task_contract(self.job_timer, manifest_path, manifest)
        self.assertEqual(states, ["waiting", "activating", "running", "activating"])
        result = self.job_marker.read_text(encoding="utf-8")
        self.job_marker.unlink()
        self.assertRegex(result, r"^verified [1-9][0-9]*$")
        self.assertNotEqual(result, f"verified {os.getpid()}")
        self._wait_for(lambda: self._show(self.job_service, "ActiveState") == "inactive",
                       "service did not exit normally")

    def test_fired_timer_is_refused_and_does_not_repeat_after_a_restart(self) -> None:
        script = self._stub_script("job-stub", self.job_marker)
        self._install_unit(
            self.job_service,
            self._stub_service("T18 fired stub", script, refuse_manual=True),
        )
        created = int(time.time())
        trigger = created + TRIGGER_LEAD
        manifest = self._armed_manifest(created, trigger)
        self._install_unit(
            self.job_timer,
            installer._consume_timer(
                self.job_service, dt.datetime.fromtimestamp(trigger, dt.timezone.utc)
            ),
        )
        installer._systemctl("daemon-reload")
        installer._systemctl("enable", "--now", self.job_timer)
        self.assertLess(time.time(), trigger, "the timer was started too late to fire")
        self._wait_for(self.job_marker.exists, "the marker stub never ran", trigger=trigger)
        self._wait_for(
            lambda: self._job_timer_state()["SubState"] == "elapsed",
            "the fired timer never became elapsed",
        )

        def assert_fired() -> tuple[int, str]:
            state = self._job_timer_state()
            self.assertEqual(state["SubState"], "elapsed")
            self.assertEqual(state["NextElapseUSecRealtime"], "")
            self.assertEqual(state["NextElapseUSecMonotonic"], "infinity")
            stamp = guard._parse_systemd_utc_timestamp(state["LastTriggerUSec"])
            self.assertGreaterEqual(stamp, trigger)
            with self.assertRaisesRegex(guard.GuardError, "schedule state changed"):
                guard._validate_restarted_timer_stamp(self.job_timer, manifest)
            return stamp, state["LastTriggerUSecMonotonic"]

        fired = assert_fired()
        self.assertNotIn(fired[1], ("", "0", "infinity"))
        installer._systemctl("restart", self.job_timer)
        # A restart can retain the original monotonic timestamp or reload
        # only the persistent wall-clock stamp. Neither may be a new firing.
        restarted = assert_fired()
        self.assertIn(restarted, (fired, (fired[0], "0")))
        time.sleep(2)
        self.assertEqual(assert_fired(), restarted)
        self.assertEqual(self.job_marker.read_text(encoding="utf-8"), "ran\n")


if __name__ == "__main__":
    unittest.main()
