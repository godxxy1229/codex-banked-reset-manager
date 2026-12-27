"""Linux setup when the Python pinned by an installation is gone or changed.

Every test works in a temporary directory with stand-in interpreters and a fake
systemctl. Setup, the manager's bootstrap and the guard's disarm run the project's
real code. Nothing contacts Codex, npm, the network or a real user manager.

One extra test runs only with RUN_SYSTEMD_SESSION_TESTS=1 on native Linux. It
loads one uniquely named unit from $XDG_RUNTIME_DIR whose program is missing.
"""

from __future__ import annotations

import contextlib
import datetime as dt
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import types
import unittest
import uuid
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard_source
import install_linux as installer


PROJECT = Path(installer.__file__).resolve().parent
FLAG = "--pause-and-replace-python"
ACCOUNT = "a" * 64
CREDIT = "c" * 64
GOOD_PYTHON = {
    "implementation": "CPython",
    "version": [3, 13, 0],
    "releaselevel": "final",
    "prefix": "/usr",
    "basePrefix": "/usr",
    "gilDisabled": False,
    "gilEnabled": True,
}


class FakeSystemd:
    """Track unit states and answer the systemctl calls setup makes."""

    def __init__(self, unit_dir: Path) -> None:
        self.unit_dir = unit_dir
        self.enabled: set[str] = set()
        self.active: set[str] = set()
        self.services: dict[str, tuple[str, str]] = {}
        self.drop_ins: dict[str, str] = {}
        self.reload_needed: set[str] = set()
        self.failing: set[tuple[str, str]] = set()
        self.calls: list[tuple[str, ...]] = []

    def __call__(self, *arguments: str, check: bool = True) -> types.SimpleNamespace:
        self.calls.append(arguments)
        verb, name = arguments[0], arguments[-1]
        code, output = 0, ""
        if (verb, name) in self.failing:
            code = 1
        elif verb == "is-enabled":
            code = int(name not in self.enabled)
            output = "disabled" if code else "enabled"
        elif verb == "is-active":
            code = 0 if name in self.active else 3
            output = "inactive" if code else "active"
        elif verb == "show":
            state, pid = self.services.get(name, ("active" if name in self.active else "inactive", "0"))
            values = {
                "Id": name,
                "ActiveState": state,
                "MainPID": pid,
                "LoadState": "loaded" if (self.unit_dir / name).is_file() else "not-found",
                "FragmentPath": str(self.unit_dir / name),
                "DropInPaths": self.drop_ins.get(name, ""),
                "NeedDaemonReload": "yes" if name in self.reload_needed else "no",
                "UnitFileState": ("enabled" if name in self.enabled else
                                  "disabled" if name.endswith(".timer") else "static"),
            }
            wanted = [item.split("=", 1)[1] for item in arguments if item.startswith("--property=")]
            output = "\n".join(
                values[key] if "--value" in arguments else f"{key}={values[key]}" for key in wanted
            )
        elif verb in {"enable", "disable"}:
            groups = [self.enabled, *([self.active] if "--now" in arguments else [])]
            for group in groups:
                group.add(name) if verb == "enable" else group.discard(name)
        elif verb == "start":
            self.active.add(name)
        elif verb == "stop":
            self.active.discard(name)
        elif verb == "daemon-reload":
            self.reload_needed.clear()
        else:
            raise AssertionError(f"unexpected systemctl call: {arguments}")
        if check and code:
            raise installer.InstallError("command failed: systemctl")
        return types.SimpleNamespace(returncode=code, stdout=output, stderr="")

    def show(self, name, properties):
        output = self("show", *(f"--property={key}" for key in properties), name).stdout
        return dict(line.split("=", 1) for line in output.splitlines())


class PythonRecoveryCase(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name).resolve()
        root = self.base / "root"
        self.layout = installer.Layout(
            root=root,
            runners=root / "runners",
            installers=root / "installers",
            manifests=root / "manifests",
            state=root / "state",
            logs=root / "logs",
            unit_dir=self.base / "units",
            wrapper=self.base / ".local" / "bin" / "codex-reset-manager",
        )
        for directory in (
            self.layout.runners,
            self.layout.installers,
            self.layout.manifests,
            self.layout.state,
            self.layout.logs,
            self.layout.unit_dir,
            self.layout.wrapper.parent,
            self.base / "python",
            self.base / "node",
        ):
            directory.mkdir(parents=True, exist_ok=True)
        self.npm = self.base / "node" / "npm"
        self.old_python = self.interpreter("python3.11")
        self.new_python = self.interpreter("python3.13")
        self.probes: dict[Path, object] = {}
        self.systemd = FakeSystemd(self.layout.unit_dir)
        self.manager_calls: list[tuple[installer.RuntimeFiles, tuple[str, ...]]] = []
        self.guard_calls: list[tuple[installer.RuntimeFiles, tuple[str, ...]]] = []
        self.notes = ""

        trusted = {
            "path": str(self.base / "codex"),
            "version": "codex-cli 0.144.1",
            "sha256": "d" * 64,
            "signerSubject": "npm-provenance:test",
        }
        replacements: dict[str, object] = {
            "_require_linux_user_session": lambda: None,
            "_resolve_layout": lambda _root=None: self.layout,
            "_prepare_directories": lambda _layout: None,
            "_select_npm": lambda _layout, _requested: self.npm,
            "_discover_codex": lambda _requested, _npm: self.base / "codex",
            "_select_codex_home": lambda _layout, _requested: self.base / "codex-home",
            "_time_synchronized": lambda: None,
            "_validate_full_cli_trust_pinned": lambda *_arguments: trusted,
            "_systemctl": self.systemd,
            "_invoke_manager": self.run_manager,
            "_invoke_guard_cli": self.run_guard,
            "_python_probe": self.probe,
        }
        if os.name == "nt":
            replacements["_unit_scalar_path"] = os.fspath
            replacements["_installer_locks"] = lambda _layout: contextlib.nullcontext()
        for name, replacement in replacements.items():
            patcher = mock.patch.object(installer, name, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)

    def interpreter(self, name: str) -> Path:
        path = self.base / "python" / name
        path.write_bytes(b"stand-in interpreter")
        return path

    def probe(self, path: Path) -> object:
        result = self.probes.get(path, GOOD_PYTHON)
        if isinstance(result, Exception):
            raise result
        return result

    def run_manager(self, runtime, layout, arguments, *, check=True):
        """Run the installed manager's real code in this process."""
        del check
        self.manager_calls.append((runtime, tuple(arguments)))
        environment = installer._manager_environment(layout, runtime)
        with mock.patch.dict(os.environ, environment):
            manager = installer._load_module(runtime.manager, f"recovery_{uuid.uuid4().hex}")
            services = manager.LinuxServices(layout.root)
            guard = services._guard_module()
            controller = manager.Controller(layout.root, services=services)
            with (
                mock.patch.object(manager.sys, "platform", "linux"),
                mock.patch.object(guard, "_is_linux", return_value=True),
                mock.patch.object(Path, "home", return_value=self.base),
                mock.patch.object(guard, "_systemd_user_unit_directory", return_value=self.layout.unit_dir),
                mock.patch.object(guard, "_systemd_show", self.systemd.show),
                mock.patch.object(guard, "_systemd_query", return_value=""),
                mock.patch.object(guard, "_secure_systemd_unit_directory"),
                mock.patch.object(guard, "_secure_systemd_unit_file"),
                mock.patch.object(guard, "_validate_safe_linux_path"),
                mock.patch.object(
                    guard, "_systemctl_user", lambda words: self.systemd(*words, check=False)
                ),
            ):
                try:
                    self.assertEqual(arguments, ["status", "--json", "--install-bootstrap"])
                    controller.install_bootstrap()
                except manager.ManagerError as error:
                    raise installer.InstallError(f"command failed: {error.code}") from error

    def run_guard(self, runtime, arguments, *, env):
        self.guard_calls.append((runtime, tuple(arguments)))
        self.assertEqual(arguments, ["disarm", "--manifest", str(self.manifest)])
        self.assertEqual(env, installer._manager_environment(self.layout, runtime))
        guard = installer._load_module(runtime.guard, f"disarm_{uuid.uuid4().hex}")
        with (mock.patch.object(guard, "_is_linux", return_value=True),
              mock.patch.object(guard, "_systemctl_user", lambda words: self.systemd(*words, check=False))):
            guard._disarm(self.manifest)

    def setup(self, *options: str, python: Path | None = None) -> dict[str, object]:
        args = installer._build_parser().parse_args(
            ["--python-path", str(python or self.new_python), *options]
        )
        notes = io.StringIO()
        try:
            with contextlib.redirect_stderr(notes):
                return installer._install_normal(args)
        finally:
            self.notes = notes.getvalue()

    def refused(self, *options: str) -> str:
        """Run setup, require a refusal that changed nothing, return its text."""
        before = self.observed()
        calls = len(self.manager_calls)
        guards = len(self.guard_calls)
        with self.assertRaises(installer.InstallError) as caught:
            self.setup(*options)
        self.assertEqual(self.observed(), before)
        self.assertEqual(self.manager_calls[calls:], [])
        self.assertEqual(self.guard_calls[guards:], [])
        return str(caught.exception)

    def observed(self) -> object:
        paths = [
            self.layout.wrapper,
            *self.layout.unit_dir.iterdir(),
            *self.layout.manifests.iterdir(),
            *(path for path in self.layout.state.iterdir() if path.suffix != ".lock"),
        ]
        return (
            {path: path.read_bytes() for path in paths},
            set(self.systemd.enabled),
            set(self.systemd.active),
        )

    def policy(self) -> dict[str, object]:
        return json.loads((self.layout.state / "policy.json").read_text(encoding="utf-8"))

    def change_policy(self, **values: object) -> None:
        policy = {**self.policy(), **values}
        (self.layout.state / "policy.json").write_text(json.dumps(policy), encoding="utf-8")

    def install_with_old_python(self, *, older_release: bool = False) -> None:
        options: list[str] = []
        if older_release:
            for kind in ("guard", "manager"):
                source = self.base / f"codex_reset_{kind}.py"
                source.write_bytes(
                    (PROJECT / source.name).read_bytes() + b"\n# An older release.\n"
                )
                options += [f"--source-{kind}", str(source)]
        self.setup(*options, python=self.old_python)
        self.old_policy = self.policy()
        self.manager_calls.clear()

    def reserve(self, *, enabled: bool = True, expires_in: int = 7 * 86400) -> None:
        """Add the armed reservation a scheduled sync would have created."""
        job_id = uuid.uuid4()
        expires = int(time.time()) + expires_in
        base_name = f"codex-reset-consume-{CREDIT[:12]}-{job_id.hex[:8]}"
        self.timer, self.service = base_name + ".timer", base_name + ".service"
        self.manifest = self.layout.manifests / f"managed-{job_id.hex}.json"
        manifest = {
            "schemaVersion": 2,
            "jobId": str(job_id),
            "createdAtUtc": guard_source._iso_utc(expires - 30 * 86400),
            "armed": True,
            "state": "ARMED",
            "target": {
                "creditIdSha256": CREDIT,
                "expiresAt": expires,
                "grantedAt": expires - 30 * 86400,
                "resetType": "codexRateLimits",
            },
            "account": {"emailSha256": ACCOUNT},
            "runtime": {
                "codexHome": str(self.base / "codex-home"),
                "codexExe": str(self.base / "codex"),
                "codexVersion": "codex-cli 0.144.1",
                "codexSha256": "d" * 64,
                "signerSubject": "npm-provenance:test",
            },
            "schedule": {
                "triggerAtUtc": guard_source._iso_utc(expires - 345),
                "processAtUtc": guard_source._iso_utc(expires - 300),
                "cutoffAtUtc": guard_source._iso_utc(expires - 15),
                "expiresAtUtc": guard_source._iso_utc(expires),
            },
            "task": {"name": self.timer},
            "execution": {
                "phase": "preDispatch",
                "result": None,
                "failureCode": None,
                "terminalAt": None,
            },
        }
        guard_source._validate_manifest(manifest)
        # Setup may need to verify the exact pre-trigger bytes the guard saved.
        guard_source._atomic_write_json(self.manifest, manifest)
        guard = Path(str(self.old_policy["runtimeGuard"]))
        runtime = installer.RuntimeFiles(
            self.old_python, self.base, self.base, guard, None, guard, npm=self.npm
        )
        (self.layout.unit_dir / self.service).write_bytes(
            installer._consume_service(runtime, self.layout, self.manifest)
        )
        trigger = dt.datetime.fromtimestamp(expires - 345, dt.timezone.utc)
        (self.layout.unit_dir / self.timer).write_bytes(
            installer._consume_timer(self.service, trigger)
        )
        self.systemd.enabled.add(self.timer)
        self.systemd.active.add(self.timer)
        self.change_policy(
            enabled=enabled,
            accountEmailSha256=ACCOUNT,
            currentJob={"jobId": str(job_id), "manifestPath": str(self.manifest)},
        )

    def change_manifest(self, state: str, **execution: object) -> None:
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        manifest["state"] = state
        manifest["execution"].update(execution)
        self.manifest.write_text(json.dumps(manifest), encoding="utf-8")

    def remove_old_python(self) -> None:
        self.old_python.unlink()
        # systemd reports a unit whose interpreter is missing as failed.
        self.systemd.services[installer.MANAGER_SERVICE] = ("failed", "0")

    def interrupt_before_disarm(self, *, older_release: bool = False) -> None:
        self.install_with_old_python(older_release=older_release)
        self.reserve()
        self.remove_old_python()
        with (mock.patch.object(installer, "_invoke_guard_cli", side_effect=KeyboardInterrupt),
              self.assertRaises(KeyboardInterrupt)):
            self.setup(FLAG)
        self.assertIs(self.policy()["enabled"], False)
        self.assertTrue((self.layout.state / "python-replacement.json").is_file())
        self.interpreter(self.old_python.name)
        self.assertIsNone(installer._pinned_python_problem(self.old_python))

    def assert_uses_python(self, python: Path) -> None:
        service = (self.layout.unit_dir / installer.MANAGER_SERVICE).read_bytes()
        self.assertEqual(installer._exec_start(service)[0], str(python))
        self.assertIn(
            f"exec {installer.shlex.quote(str(python))} -I ",
            self.layout.wrapper.read_text(encoding="utf-8"),
        )


class ReservationTests(PythonRecoveryCase):
    def test_missing_python_is_explained_and_nothing_changes(self) -> None:
        for enabled in (True, False):
            with self.subTest(enabled=enabled):
                self.setUp()
                self.install_with_old_python()
                self.reserve(enabled=enabled)
                self.remove_old_python()
                message = self.refused()
                self.assertIn(f"needs Python at {self.old_python}, which is missing", message)
                self.assertIn("Nothing was cancelled", message)
                self.assertIn(FLAG, message)
                self.assertIn(f"install with {self.new_python}", message)

    def test_requested_recovery_pauses_then_installs_the_new_python(self) -> None:
        for older_release, enabled in ((False, True), (True, True), (True, False)):
            with self.subTest(older_release=older_release, enabled=enabled):
                self.setUp()
                self.install_with_old_python(older_release=older_release)
                self.reserve(enabled=enabled)
                self.remove_old_python()
                old_manager = installer._exec_start(
                    (self.layout.unit_dir / installer.MANAGER_SERVICE).read_bytes()
                )[2]
                units = [self.layout.unit_dir / name for name in (self.timer, self.service)]
                audit = [path.read_bytes() for path in units]

                result = self.setup(FLAG)

                self.assertEqual(result["automaticUse"], "paused")
                self.assertIn("ended as DISARMED", self.notes)
                # Only the verified guard may disarm this exact reservation.
                [(runtime, arguments)] = self.guard_calls
                self.assertEqual(arguments, ("disarm", "--manifest", str(self.manifest)))
                self.assertEqual(str(runtime.manager), old_manager)
                self.assertEqual(str(runtime.guard), self.old_policy["runtimeGuard"])
                self.assertEqual(runtime.python, self.new_python)
                self.assertEqual([call[1][0] for call in self.manager_calls], ["status"])
                # The old reservation is closed, kept as a record and not replaced.
                manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
                self.assertEqual((manifest["state"], manifest["armed"]), ("DISARMED", False))
                self.assertEqual(manifest["execution"]["phase"], "preDispatch")
                self.assertEqual([path.read_bytes() for path in units], audit)
                self.assertEqual(len(list(self.layout.manifests.glob("*.json"))), 1)
                self.assertNotIn(self.timer, self.systemd.enabled | self.systemd.active)
                # Automatic use stays off, and the installation works again.
                policy = self.policy()
                self.assertIs(policy["enabled"], False)
                self.assertEqual(policy["lastResult"]["state"], "DISARMED")
                self.assertEqual(policy["accountEmailSha256"], ACCOUNT)
                self.assert_uses_python(self.new_python)
                self.assertIn(installer.MANAGER_TIMER, self.systemd.enabled)
                self.assertNotIn(("enable",), self.manager_calls)
                # Repeating the command is harmless.
                self.manager_calls.clear()
                self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
                self.assertEqual(len(self.guard_calls), 1)
                self.assertEqual([call[1][0] for call in self.manager_calls], ["status"])

    def test_working_python_keeps_its_reservation(self) -> None:
        self.install_with_old_python()
        self.reserve()
        for options in ((), (FLAG,)):
            with self.subTest(options=options):
                message = self.refused(*options)
                self.assertIn("pause automatic use before updating", message)
                self.assertNotIn(FLAG, message)
                keep = f"--python-path {installer.shlex.quote(str(self.old_python))}"
                self.assertIn(keep, message)
        # The advice above is accurate: the reservation survives that update.
        reservation = [self.manifest, *(self.layout.unit_dir / n for n in (self.timer, self.service))]
        before = [path.read_bytes() for path in reservation]
        for options in ((), (FLAG,)):
            result = self.setup(*options, python=self.old_python)
            self.assertEqual(result["automaticUse"], "enabled")
            self.assertEqual([path.read_bytes() for path in reservation], before)
            self.assertTrue({self.timer} <= self.systemd.enabled & self.systemd.active)
        self.assertNotIn("pause", [call[1][0] for call in self.manager_calls])

    def test_working_python_with_an_older_guard_has_no_keep_advice(self) -> None:
        self.install_with_old_python(older_release=True)
        self.reserve()
        for options in ((), (FLAG,)):
            message = self.refused(*options)
            self.assertIn("pause automatic use before updating", message)
            self.assertNotIn("--python-path", message)
            self.assertNotIn(FLAG, message)

    def test_changed_python_can_be_recovered(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.probes[self.old_python] = dict(GOOD_PYTHON, version=[3, 10, 0])
        self.assertIn("no longer works as a supported Python", self.refused())
        self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
        self.assert_uses_python(self.new_python)

    def test_python_replaced_by_a_link_is_reported(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.old_python.unlink()
        try:
            self.old_python.symlink_to(self.new_python)
        except OSError as error:
            self.skipTest(f"symbolic links are unavailable: {type(error).__name__}")
        self.assertIn("now points to another file", self.refused())

    def test_slow_python_check_is_not_treated_as_a_change(self) -> None:
        self.install_with_old_python()
        self.reserve()
        slow = installer.InstallError("command failed to run")
        slow.__cause__ = subprocess.TimeoutExpired("python", 20)
        self.probes[self.old_python] = slow
        for options in ((), (FLAG,)):
            self.assertIn("could not be checked", self.refused(*options))

    def test_recovery_refuses_anything_it_cannot_prove(self) -> None:
        def replace(path: Path, old: bytes, new: bytes) -> None:
            data = path.read_bytes()
            self.assertIn(old, data)
            os.chmod(path, 0o600)
            path.write_bytes(data.replace(old, new))
            os.chmod(path, 0o500)

        def manager_unit() -> Path:
            return self.layout.unit_dir / installer.MANAGER_SERVICE

        def manager() -> Path:
            return Path(installer._exec_start(manager_unit().read_bytes())[2])

        def guard() -> Path:
            return Path(str(self.old_policy["runtimeGuard"]))

        cases = {
            "another account": (
                lambda: self.change_policy(accountEmailSha256="b" * 64), "account or current"),
            "no account": (
                lambda: self.change_policy(accountEmailSha256=None), "account or current"),
            "uncommitted job": (
                lambda: self.change_policy(currentJob=None), "account or current"),
            "another current job": (
                lambda: self.change_policy(
                    currentJob={"jobId": str(uuid.uuid4()), "manifestPath": str(self.manifest)}),
                "account or current"),
            "pending enrollment": (
                lambda: (self.layout.state / "enrollment.json").write_text("{}"),
                "still creating"),
            "missing policy": (
                lambda: (self.layout.state / "policy.json").unlink(), "not valid JSON"),
            "another guard": (
                lambda: self.change_policy(runtimeGuard=str(self.base / "guard.py")),
                "different guard"),
            "untrusted installer": (
                lambda: self.change_policy(runtimeInstaller=str(self.base / "install.py")),
                "install_linux path is not valid"),
            "modified manager": (
                lambda: replace(manager(), b"import argparse", b"import  argparse"),
                "codex_reset_manager was modified"),
            "modified guard": (
                lambda: replace(guard(), b"import argparse", b"import  argparse"),
                "codex_reset_guard was modified"),
            "manager outside the installation": (
                lambda: replace(manager_unit(), b"codex_reset_manager-", b"other_manager-"),
                "codex_reset_manager path is not valid"),
            "manager with another Python": (
                lambda: replace(manager_unit(), b"python3.11", b"python3.12"),
                "does not match this reservation"),
            "manager drop-in": (
                lambda: self.systemd.drop_ins.update(
                    {installer.MANAGER_SERVICE: "/etc/override.conf"}),
                "contract differs"),
            "running service": (
                lambda: self.systemd.services.update({self.service: ("activating", "123")}),
                "has not stopped"),
            "changed one-shot service": (
                lambda: replace(
                    self.layout.unit_dir / self.service, b"Restart=no", b"Restart=always"),
                "different one-shot service"),
            "started dispatch": (
                lambda: self.change_manifest("DISPATCHING", phase="postDispatch"),
                "may already have used its reset"),
        }
        for label, (change, expected) in cases.items():
            with self.subTest(label):
                self.setUp()
                self.install_with_old_python(older_release=True)
                self.reserve()
                self.remove_old_python()
                change()
                for options in ((), (FLAG,)):
                    message = self.refused(*options)
                    self.assertIn(expected, message)
                    self.assertNotIn(FLAG, message)

    def test_unconfirmed_dispatch_waits_for_expiry(self) -> None:
        self.install_with_old_python()
        self.reserve(expires_in=-60)
        self.change_manifest("DISPATCHING", phase="postDispatch")
        self.remove_old_python()
        self.assertIn(FLAG, self.refused())
        self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["execution"]["phase"], "postDispatch")

    def test_unconfirmed_result_is_never_rewritten(self) -> None:
        # The guard stores this terminal state before it sends a request.
        self.install_with_old_python()
        self.reserve()
        self.change_manifest(
            "INDETERMINATE",
            phase="postDispatch",
            result="INDETERMINATE",
            failureCode="POST_DISPATCH_UNCONFIRMED",
            terminalAt=guard_source._iso_utc(int(time.time())),
        )
        before = self.manifest.read_bytes()
        self.remove_old_python()
        self.assertEqual(self.setup(FLAG)["automaticUse"], "enabled")
        self.assertEqual(self.manifest.read_bytes(), before)
        self.assertEqual([call[1][0] for call in self.manager_calls], ["status"])

    def test_unconfirmed_cancellation_stops_before_installing(self) -> None:
        for label in ("timer stays enabled", "guard fails"):
            with self.subTest(label):
                self.setUp()
                self.install_with_old_python()
                self.reserve()
                self.remove_old_python()
                kept = [
                    self.layout.wrapper,
                    self.layout.unit_dir / installer.MANAGER_SERVICE,
                    self.layout.unit_dir / installer.MANAGER_TIMER,
                ]
                before = [path.read_bytes() for path in kept]
                failure = contextlib.nullcontext()
                if label == "guard fails":
                    failure = mock.patch.object(
                        installer, "_invoke_guard_cli",
                        side_effect=installer.InstallError("command failed: DISARM_FAILED"),
                    )
                else:
                    self.systemd.failing.add(("disable", self.timer))
                with failure, self.assertRaisesRegex(
                    installer.InstallError, "could not be confirmed as cancelled"
                ):
                    self.setup(FLAG)
                self.assertEqual([path.read_bytes() for path in kept], before)
                self.assertNotIn("status", [call[1][0] for call in self.manager_calls])

    def test_failed_install_after_recovery_stays_paused(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.remove_old_python()
        self.systemd.failing.add(("enable", installer.MANAGER_TIMER))
        with self.assertRaises(installer.InstallError):
            self.setup(FLAG)
        self.assertIn("automatic use is paused", self.notes)
        self.assertIs(self.policy()["enabled"], False)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["state"], "DISARMED")
        self.assertNotIn(self.timer, self.systemd.enabled | self.systemd.active)
        # An ordinary setup finishes the repair.
        self.systemd.failing.clear()
        self.assertEqual(self.setup()["automaticUse"], "paused")
        self.assert_uses_python(self.new_python)

    def fail_timer_disable(self) -> bytes:
        self.install_with_old_python(older_release=True)
        self.reserve()
        self.remove_old_python()
        self.systemd.failing.add(("disable", self.timer))
        with self.assertRaisesRegex(installer.InstallError, "could not be confirmed"):
            self.setup(FLAG)
        cancelled = self.manifest.read_bytes()
        self.assertEqual(json.loads(cancelled)["state"], "DISARMED")
        self.assertIn(self.timer, self.systemd.active)
        self.assertIs(self.policy()["enabled"], False)
        self.assert_uses_python(self.old_python)
        self.systemd.failing.clear()
        return cancelled

    def test_retry_finishes_disabling_the_same_disarmed_timer(self) -> None:
        cancelled = self.fail_timer_disable()
        self.assertIn(FLAG, self.refused())
        self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
        self.assertEqual(self.manifest.read_bytes(), cancelled)
        self.assertEqual(len(self.guard_calls), 1)
        self.assert_uses_python(self.new_python)

    def test_old_disarm_without_installer_record_can_also_finish(self) -> None:
        cancelled = self.fail_timer_disable()
        (self.layout.state / "python-replacement.json").unlink()
        self.refused()
        self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
        self.assertNotIn(self.timer, self.systemd.active | self.systemd.enabled)
        self.assertEqual(self.manifest.read_bytes(), cancelled)

    def test_retry_never_cancels_a_different_job(self) -> None:
        cancelled = self.fail_timer_disable()
        old_manifest, old_timer = self.manifest, self.timer
        self.reserve()
        self.systemd.calls.clear()
        self.refused(FLAG)
        self.assertTrue({self.timer, old_timer} <= self.systemd.active)
        self.assertEqual(old_manifest.read_bytes(), cancelled)
        self.assertNotIn("disable", [call[0] for call in self.systemd.calls])
        self.assertFalse(self.manifest.with_suffix(".json.cancel").exists())
        self.assertIs(self.policy()["enabled"], True)

    def test_retry_rejects_changed_evidence_and_a_running_service(self) -> None:
        self.fail_timer_disable()
        self.systemd.services[self.service] = ("activating", "321")
        self.assertIn("has not stopped", self.refused(FLAG))
        self.systemd.services.clear()
        self.systemd.drop_ins[self.timer] = "/tmp/override.conf"
        self.assertIn("contract differs", self.refused(FLAG))
        self.systemd.drop_ins.clear()
        marker = self.manifest.with_suffix(".json.cancel")
        marker.write_text(json.dumps({"jobId": str(uuid.uuid4())}), encoding="utf-8")
        self.assertIn("different job", self.refused(FLAG))

    def test_guard_interruption_after_disarm_resumes_without_rewriting_result(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.remove_old_python()

        def interrupt(*args, **kwargs):
            self.run_guard(*args, **kwargs)
            raise KeyboardInterrupt

        with (mock.patch.object(installer, "_invoke_guard_cli", interrupt),
              self.assertRaises(KeyboardInterrupt)):
            self.setup(FLAG)
        before = self.manifest.read_bytes()
        self.assertIs(self.policy()["enabled"], False)
        self.assertEqual(self.setup(FLAG)["automaticUse"], "paused")
        self.assertEqual(len(self.guard_calls), 1)
        self.assertEqual(self.manifest.read_bytes(), before)

    def test_restored_python_can_only_finish_the_pending_cancellation(self) -> None:
        for reuse in (False, True):
            with self.subTest(reuse=reuse):
                self.setUp()
                self.interrupt_before_disarm()
                selected = self.old_python if reuse else self.new_python
                original = self.policy()["currentJob"]
                self.assertIn(FLAG, self.refused())
                self.assertEqual(self.setup(FLAG, python=selected)["automaticUse"], "paused")
                self.assert_uses_python(selected)
                self.assertEqual(self.policy()["currentJob"], original)
                self.assertFalse((self.layout.state / "python-replacement.json").exists())
                self.assertEqual(json.loads(self.manifest.read_bytes())["state"], "DISARMED")
                self.assertNotIn(self.timer, self.systemd.enabled | self.systemd.active)
                self.assertEqual(len(self.guard_calls), 1)

    def test_restored_python_does_not_authorize_changed_cancellation(self) -> None:
        self.interrupt_before_disarm()
        data = self.manifest.read_bytes()
        self.change_manifest("DISPATCHING", phase="postDispatch")
        self.refused(FLAG)
        manifest = json.loads(data)
        manifest["target"]["grantedAt"] -= 1
        guard_source._atomic_write_json(self.manifest, manifest)
        self.assertIn("changed", self.refused(FLAG))
        self.manifest.write_bytes(data)
        self.change_policy(accountEmailSha256="b" * 64)
        self.assertIn("account", self.refused(FLAG))
        self.assertTrue((self.layout.state / "python-replacement.json").is_file())
        self.assertIn(self.timer, self.systemd.active & self.systemd.enabled)

    def test_job_change_during_planning_preserves_both_jobs(self) -> None:
        self.install_with_old_python()
        self.reserve()
        old = self.manifest
        self.remove_old_python()
        plan = installer._plan_python_recovery

        def replace(*args):
            result = plan(*args)
            self.reserve()
            return result

        with (mock.patch.object(installer, "_plan_python_recovery", replace),
              self.assertRaisesRegex(installer.InstallError, "changed before cancellation")):
            self.setup(FLAG)
        self.assertEqual(self.policy()["currentJob"]["manifestPath"], str(self.manifest))
        self.assertIs(self.policy()["enabled"], True)
        for path in (old, self.manifest):
            self.assertFalse(path.with_suffix(".json.cancel").exists())
        self.assertFalse(self.guard_calls)
        self.assertNotIn("disable", [call[0] for call in self.systemd.calls])

    def test_active_service_or_changed_timer_prevents_disarm(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.remove_old_python()
        self.systemd.drop_ins[self.service] = "override"
        self.refused(FLAG)
        self.systemd.drop_ins.clear()
        timer = self.layout.unit_dir / self.timer
        timer.write_bytes(timer.read_bytes().replace(b"Persistent=true", b"Persistent=false"))
        self.assertIn("timer definition changed", self.refused(FLAG))


class NoReservationTests(PythonRecoveryCase):
    def test_ordinary_setup_replaces_a_missing_python(self) -> None:
        for enabled in (False, True):
            for options in ((), (FLAG,)):
                with self.subTest(enabled=enabled, options=options):
                    self.setUp()
                    self.install_with_old_python(older_release=True)
                    self.change_policy(enabled=enabled)
                    self.remove_old_python()
                    result = self.setup(*options)
                    self.assertEqual(result["automaticUse"], "enabled" if enabled else "paused")
                    self.assertIs(self.policy()["enabled"], enabled)
                    self.assertEqual([call[1][0] for call in self.manager_calls], ["status"])
                    self.assert_uses_python(self.new_python)


class CommandTests(unittest.TestCase):
    def run_main(self, *arguments: str) -> tuple[int, str]:
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors):
            code = installer.main(arguments)
        return code, errors.getvalue()

    def test_child_mode_rejects_the_recovery_option(self) -> None:
        code, errors = self.run_main("--manager-child-only", FLAG)
        self.assertEqual(code, 1)
        self.assertIn(FLAG, errors)

    def test_missing_requested_python_is_a_plain_error(self) -> None:
        missing = Path(tempfile.gettempdir()) / uuid.uuid4().hex / "python3.11"
        with self.assertRaisesRegex(installer.InstallError, "Python was not found"):
            installer._validate_python(missing)

    def wrapper(self, directory: Path, python: Path) -> Path:
        layout = types.SimpleNamespace(root=directory / "root")
        runtime = installer.RuntimeFiles(
            python=python,
            codex=directory / "codex",
            codex_home=directory / "home",
            guard=directory / "guard.py",
            manager=directory / "manager.py",
            installer=directory / "install.py",
            npm=directory / "npm",
        )
        path = directory / "codex-reset-manager"
        path.write_bytes(installer._wrapper(runtime, layout))
        path.chmod(0o700)
        return path

    @unittest.skipUnless(os.name == "posix", "runs the installed command with a POSIX shell")
    def test_command_explains_a_missing_python(self) -> None:
        with tempfile.TemporaryDirectory(prefix="python recovery ") as temporary:
            directory = Path(temporary).resolve()
            python = directory / "it's python3.11"
            command = self.wrapper(directory, python)
            missing = subprocess.run([command, "status"], capture_output=True, text=True, timeout=20)
            self.assertEqual(missing.returncode, 127)
            self.assertEqual(missing.stdout, "")
            self.assertIn(f"Python is missing: {python}. Run sh setup-linux.sh", missing.stderr)
            python.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\"\n", encoding="utf-8")
            python.chmod(0o700)
            present = subprocess.run([command, "status"], capture_output=True, text=True, timeout=20)
            self.assertEqual(present.returncode, 0, present.stderr)
            self.assertEqual(
                present.stdout.splitlines(),
                ["-I", str(directory / "manager.py"), "--root", str(directory / "root"), "status"],
            )


@unittest.skipUnless(
    sys.platform.startswith("linux") and not guard_source._is_wsl(), "needs native Linux"
)
@unittest.skipIf(sys.prefix != sys.base_prefix, "needs Python outside a virtual environment")
class InstalledProcessTests(PythonRecoveryCase):
    """Start the installed manager as a process with the Python running this test."""

    def test_new_python_process_pauses_and_bootstraps(self) -> None:
        # The guard searches the npm directory first, so this stub answers its
        # systemctl calls. The real user manager is never contacted.
        log = self.base / "systemctl.log"
        stub = self.npm.with_name("systemctl")
        stub.write_text(
            f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {installer.shlex.quote(str(log))}\n",
            encoding="utf-8",
        )
        stub.chmod(0o700)
        self.new_python = Path(sys.executable).resolve()
        self.install_with_old_python(older_release=True)
        self.reserve()
        self.remove_old_python()

        def start(runtime, layout, arguments, *, check=True):
            completed = installer._run(
                [runtime.python, "-I", runtime.manager, "--root", layout.root, *arguments],
                timeout=60,
                env=installer._manager_environment(layout, runtime),
                check=check,
            )
            return completed

        def disarm(runtime, arguments, *, env):
            installer._run([runtime.python, "-I", runtime.guard, *arguments], timeout=60, env=env)
            self.assertEqual(log.read_text(encoding="utf-8"), f"--user disable --now {self.timer}\n")
            self.systemd("disable", "--now", self.timer)

        with (mock.patch.object(installer, "_invoke_manager", start),
              mock.patch.object(installer, "_invoke_guard_cli", disarm)):
            result = self.setup(FLAG)
        self.assertEqual(result["automaticUse"], "paused")
        self.assertIn("ended as DISARMED", self.notes)
        self.assertIs(self.policy()["enabled"], False)
        self.assert_uses_python(self.new_python)


@unittest.skipUnless(
    sys.platform.startswith("linux") and os.environ.get("RUN_SYSTEMD_SESSION_TESTS") == "1",
    "set RUN_SYSTEMD_SESSION_TESTS=1 on native Linux to ask a real user manager",
)
class RealSystemdTests(unittest.TestCase):
    def test_unit_with_a_missing_program_is_loaded_and_stopped(self) -> None:
        name = f"codex-reset-t26-{uuid.uuid4().hex[:12]}.service"
        path = Path(os.environ["XDG_RUNTIME_DIR"]) / "systemd" / "user" / name
        missing = Path(tempfile.gettempdir()).resolve() / uuid.uuid4().hex / "python3.11"
        unit = f"[Service]\nType=oneshot\nExecStart={installer._unit_quote(missing)} \"-I\"\n"

        def clean_up() -> None:
            installer._systemctl("stop", name, check=False)
            path.unlink(missing_ok=True)
            installer._systemctl("daemon-reload", check=False)
            installer._systemctl("reset-failed", name, check=False)

        self.addCleanup(clean_up)
        installer._atomic_write(path, unit.encode(), 0o600)
        installer._systemctl("daemon-reload")
        installer._validate_loaded_unit(name, path, unit.encode())
        self.assertTrue(installer._service_stopped(name))
        self.assertNotEqual(installer._systemctl("start", name, check=False).returncode, 0)
        self.assertTrue(installer._service_stopped(name))
        installer._validate_loaded_unit(name, path, unit.encode())


if __name__ == "__main__":
    unittest.main()
