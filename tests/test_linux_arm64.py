"""ARM64 Linux installer and guard checks using synthetic npm trees only.

Every test builds a temporary fake global npm root. Nothing here contacts npm,
an app-server, a real account, or systemd, and no command passes --live.
Tests that need real fcntl locks across processes run only on Linux.
"""

from __future__ import annotations

import contextlib
import json
import os
import select
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from typing import Iterable
from unittest import mock

import codex_reset_guard as guard
import install_linux as installer
from tests import test_linux_systemd_session as session_tests


VERSION = "0.144.3"
REPO_ROOT = Path(__file__).resolve().parents[1]
IS_LINUX = sys.platform.startswith("linux") and os.name == "posix"
CHILD_TIMEOUT = 20.0

TRIPLES = {
    "x64": "x86_64-unknown-linux-musl",
    "arm64": "aarch64-unknown-linux-musl",
}


def build_npm_root(
    root: Path,
    arches: Iterable[str],
    *,
    version: str = VERSION,
    native_versions: dict[str, str] | None = None,
    binary_version: str | None = None,
) -> dict[str, Path]:
    """Create root/@openai/codex with one native package per architecture."""
    package_root = root / "@openai" / "codex"
    package_root.mkdir(parents=True)
    (package_root / "package.json").write_text(
        json.dumps({"name": "@openai/codex", "version": version}), encoding="utf-8"
    )
    reported = binary_version or version
    binaries: dict[str, Path] = {}
    for arch in arches:
        native_root = package_root / "node_modules" / "@openai" / f"codex-linux-{arch}"
        bin_dir = native_root / "vendor" / TRIPLES[arch] / "bin"
        bin_dir.mkdir(parents=True)
        native_version = (native_versions or {}).get(arch, f"{version}-linux-{arch}")
        (native_root / "package.json").write_text(
            json.dumps({"name": "@openai/codex", "version": native_version}),
            encoding="utf-8",
        )
        binary = bin_dir / "codex"
        binary.write_text(f"#!/bin/sh\necho 'codex-cli {reported}'\n", encoding="utf-8")
        binaries[arch] = binary
    _secure_tree(root)
    return binaries


def _secure_tree(root: Path) -> None:
    """Match the owner-only-writable modes the real Linux guard requires."""
    if not IS_LINUX:
        return
    for path in [root, *root.rglob("*")]:
        if path.is_dir() or path.name == "codex":
            path.chmod(0o755)
        else:
            path.chmod(0o644)


class InstallerArm64DiscoveryTests(unittest.TestCase):
    """Exercise install_linux._discover_codex with mocked npm and --version only."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        base = Path(temporary.name).resolve()
        self.root = base / "lib" / "node_modules"
        self.npm = base / "bin" / "npm"
        self.version_calls: list[list[str]] = []

    def _fake_run(self, reported: str):
        def run(command, *, timeout=60, env=None, check=True):
            arguments = [os.fspath(item) for item in command]
            self.assertNotIn("--live", arguments)
            self.assertEqual(arguments[1:], ["--version"], "only --version may run")
            self.assertLessEqual(timeout, 30)
            self.version_calls.append(arguments)
            return subprocess.CompletedProcess(arguments, 0, f"codex-cli {reported}\n", "")

        return run

    def discover(self, machine: str, *, reported: str = VERSION, requested: Path | None = None) -> Path:
        with (
            mock.patch.object(installer, "_npm_root", return_value=self.root.resolve()),
            mock.patch.object(installer.platform, "machine", return_value=machine),
            mock.patch.object(installer, "_run", side_effect=self._fake_run(reported)),
        ):
            return installer._discover_codex(requested, self.npm)

    def test_aarch64_and_arm64_aliases_select_the_arm64_binary(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        for machine in ("aarch64", "arm64", "AArch64", "ARM64"):
            with self.subTest(machine=machine):
                found = self.discover(machine)
                self.assertEqual(found, binaries["arm64"].resolve())
                self.assertIn("aarch64-unknown-linux-musl", found.as_posix())
        self.assertEqual(len(self.version_calls), 4)

    def test_explicit_request_must_be_the_unique_arm64_binary(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        self.assertEqual(
            self.discover("aarch64", requested=binaries["arm64"]),
            binaries["arm64"].resolve(),
        )
        stray = self.root.parent / "codex"
        stray.write_text("#!/bin/sh\n", encoding="utf-8")
        with self.assertRaisesRegex(installer.InstallError, "unique global npm-native"):
            self.discover("aarch64", requested=stray)

    def test_host_architecture_mismatch_is_rejected(self) -> None:
        build_npm_root(self.root, ["x64"])
        for machine in ("aarch64", "arm64"):
            with self.subTest(machine=machine), self.assertRaisesRegex(installer.InstallError, "codex-linux-arm64"):
                self.discover(machine)
        self.assertEqual(self.version_calls, [])

    def test_arm64_package_on_x64_host_is_rejected(self) -> None:
        build_npm_root(self.root, ["arm64"])
        with self.assertRaisesRegex(installer.InstallError, "codex-linux-x64"):
            self.discover("x86_64")
        self.assertEqual(self.version_calls, [])

    def test_unsupported_machines_are_rejected_before_any_process(self) -> None:
        build_npm_root(self.root, ["arm64"])
        for machine in ("armv7l", "armv8l", "aarch64_be", "riscv64", "i686", ""):
            with self.subTest(machine=machine):
                with self.assertRaisesRegex(installer.InstallError, "Unsupported Linux architecture"):
                    self.discover(machine)
        self.assertEqual(self.version_calls, [])

    def test_mixed_x64_and_arm64_packages_fail_closed(self) -> None:
        build_npm_root(self.root, ["x64", "arm64"])
        for machine in ("aarch64", "x86_64"):
            with self.subTest(machine=machine):
                with self.assertRaisesRegex(installer.InstallError, "exactly one supported"):
                    self.discover(machine)
        self.assertEqual(self.version_calls, [])

    def test_native_package_version_must_name_arm64(self) -> None:
        build_npm_root(self.root, ["arm64"], native_versions={"arm64": f"{VERSION}-linux-x64"})
        with self.assertRaisesRegex(installer.InstallError, "layout or version"):
            self.discover("aarch64")

    def test_native_package_version_must_match_root_package(self) -> None:
        build_npm_root(self.root, ["arm64"], native_versions={"arm64": "0.144.4-linux-arm64"})
        with self.assertRaisesRegex(installer.InstallError, "layout or version"):
            self.discover("aarch64")

    def test_package_below_minimum_version_is_rejected(self) -> None:
        build_npm_root(self.root, ["arm64"], version="0.144.0")
        with self.assertRaisesRegex(installer.InstallError, "layout or version"):
            self.discover("aarch64", reported="0.144.0")

    def test_executable_version_must_match_package_version(self) -> None:
        build_npm_root(self.root, ["arm64"])
        with self.assertRaisesRegex(installer.InstallError, "versions differ"):
            self.discover("aarch64", reported="0.144.4")

    @unittest.skipUnless(IS_LINUX, "executes a synthetic native script on Linux")
    def test_real_version_subprocess_on_linux(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        with (
            mock.patch.object(installer, "_npm_root", return_value=self.root.resolve()),
            mock.patch.object(installer.platform, "machine", return_value="aarch64"),
        ):
            self.assertEqual(installer._discover_codex(None, self.npm), binaries["arm64"].resolve())
        mismatch = self.root.parent / "mismatch" / "node_modules"
        build_npm_root(mismatch, ["arm64"], binary_version="0.144.4")
        with (
            mock.patch.object(installer, "_npm_root", return_value=mismatch.resolve()),
            mock.patch.object(installer.platform, "machine", return_value="arm64"),
        ):
            with self.assertRaisesRegex(installer.InstallError, "versions differ"):
                installer._discover_codex(None, self.npm)


class GuardArm64DiscoveryTests(unittest.TestCase):
    """Exercise guard discovery and local pins against a synthetic tree."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve() / "lib" / "node_modules"
        self.global_root = self.root

    def run_with(self, machine: str, function, *args, reported: str = VERSION):
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(guard, "_is_linux", return_value=True))
            stack.enter_context(mock.patch.object(guard, "_assert_supported_linux_host"))
            stack.enter_context(mock.patch.object(guard.platform, "machine", return_value=machine))
            stack.enter_context(
                mock.patch.object(guard, "_npm_global_root", return_value=self.global_root.resolve())
            )
            stack.enter_context(
                mock.patch.object(guard, "_codex_version", return_value=f"codex-cli {reported}")
            )
            environment = dict(os.environ)
            environment.pop("CODEX_RESET_GUARD_CODEX_PATH", None)
            stack.enter_context(mock.patch.dict(os.environ, environment, clear=True))
            if not IS_LINUX:
                # Owner and mode checks need os.getuid. They run for real on Linux.
                stack.enter_context(mock.patch.object(guard, "_validate_linux_package_tree"))
            return function(*args)

    def test_arch_label_aliases(self) -> None:
        for machine, label in (
            ("aarch64", "arm64"),
            ("arm64", "arm64"),
            ("AARCH64", "arm64"),
            ("ARM64", "arm64"),
            ("x86_64", "x64"),
            ("amd64", "x64"),
        ):
            with self.subTest(machine=machine):
                with mock.patch.object(guard.platform, "machine", return_value=machine):
                    self.assertEqual(guard._linux_arch_label(), label)
        for machine in ("armv7l", "aarch64_be", "riscv64", "i686", ""):
            with self.subTest(machine=machine):
                with mock.patch.object(guard.platform, "machine", return_value=machine):
                    with self.assertRaisesRegex(guard.GuardError, "x64 and arm64"):
                        guard._linux_arch_label()

    def test_observe_cli_pin_on_aarch64_and_arm64(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        for machine in ("aarch64", "arm64"):
            with self.subTest(machine=machine):
                pin = self.run_with(machine, guard.observe_cli_pin)
                self.assertEqual(Path(pin["path"]), binaries["arm64"].resolve())
                self.assertEqual(pin["version"], f"codex-cli {VERSION}")
                self.assertEqual(pin["packageVersion"], VERSION)
                self.assertRegex(pin["sha256"], r"^[0-9a-f]{64}$")
                pinned = self.run_with(machine, guard.observe_pinned_cli_pin, binaries["arm64"])
                self.assertEqual(pinned, pin)

    def test_explicit_path_must_equal_discovered_arm64_binary(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        found = self.run_with("aarch64", guard._find_native_codex, str(binaries["arm64"]))
        self.assertEqual(found, binaries["arm64"].resolve())
        other = build_npm_root(self.root.parent / "other" / "node_modules", ["arm64"])
        with self.assertRaisesRegex(guard.GuardError, "unique global npm native"):
            self.run_with("aarch64", guard._find_native_codex, str(other["arm64"]))

    def test_host_mismatch_is_rejected(self) -> None:
        binaries = build_npm_root(self.root, ["x64"])
        with self.assertRaisesRegex(guard.GuardError, "architecture does not match"):
            self.run_with("aarch64", guard.observe_cli_pin)
        with self.assertRaisesRegex(guard.GuardError, "architecture does not match"):
            self.run_with("arm64", guard.observe_pinned_cli_pin, binaries["x64"])
        arm = build_npm_root(self.root.parent / "arm" / "node_modules", ["arm64"])
        with self.assertRaisesRegex(guard.GuardError, "architecture does not match"):
            self.run_with("x86_64", guard.observe_pinned_cli_pin, arm["arm64"])

    def test_mixed_x64_and_arm64_packages_fail_closed(self) -> None:
        binaries = build_npm_root(self.root, ["x64", "arm64"])
        for machine in ("aarch64", "arm64", "x86_64"):
            with self.subTest(machine=machine):
                with self.assertRaisesRegex(guard.GuardError, "multiple npm Codex Linux"):
                    self.run_with(machine, guard.observe_cli_pin)
                with self.assertRaisesRegex(guard.GuardError, "multiple npm Codex Linux"):
                    self.run_with(machine, guard._find_native_codex, str(binaries["arm64"]))

    def test_missing_native_package_is_reported(self) -> None:
        build_npm_root(self.root, [])
        with self.assertRaisesRegex(guard.GuardError, "native executable was not found"):
            self.run_with("aarch64", guard.observe_cli_pin)

    def test_package_identity_mismatches(self) -> None:
        cases = {
            "wrong-arch-suffix": dict(native_versions={"arm64": f"{VERSION}-linux-x64"}),
            "different-native-version": dict(native_versions={"arm64": "0.144.4-linux-arm64"}),
            "prerelease-root": dict(version="0.145.0-alpha.1"),
        }
        for index, (name, options) in enumerate(cases.items()):
            with self.subTest(case=name):
                self.global_root = self.root.parent / f"case{index}" / "node_modules"
                binaries = build_npm_root(self.global_root, ["arm64"], **options)
                with self.assertRaisesRegex(guard.GuardError, "npm package identity"):
                    self.run_with("aarch64", guard.observe_pinned_cli_pin, binaries["arm64"])
                with self.assertRaisesRegex(guard.GuardError, "npm package identity"):
                    self.run_with("arm64", guard.observe_cli_pin)

    def test_executable_version_must_match_package_version(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        with self.assertRaisesRegex(guard.GuardError, "versions differ"):
            self.run_with("aarch64", guard.observe_cli_pin, reported="0.144.4")
        with self.assertRaisesRegex(guard.GuardError, "pinned Codex binary and npm package versions differ"):
            self.run_with("arm64", guard.observe_pinned_cli_pin, binaries["arm64"], reported="0.144.4")

    @unittest.skipUnless(IS_LINUX, "real owner and mode checks need Linux")
    def test_group_writable_arm64_binary_is_rejected_on_linux(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        binaries["arm64"].chmod(0o775)
        with self.assertRaisesRegex(guard.GuardError, "group- or world-writable"):
            self.run_with("aarch64", guard.observe_cli_pin)

    @unittest.skipUnless(IS_LINUX, "symbolic links are checked on Linux")
    def test_symlinked_arm64_binary_is_rejected_on_linux(self) -> None:
        binaries = build_npm_root(self.root, ["arm64"])
        link = self.root.parent / "codex-link"
        link.symlink_to(binaries["arm64"])
        with self.assertRaisesRegex(guard.GuardError, "symbolic link"):
            self.run_with("aarch64", guard.observe_pinned_cli_pin, link)


class LinuxLogLimitTests(unittest.TestCase):
    """The shared 2 MB cap must hold for arm64 job logs as well."""

    NOW = 1_800_000_000

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.logs = self.root / "logs"

    def _job_log(self, index: int) -> Path:
        return self.logs / f"b5cbda53-5eb8-457a-8e17-{index:012x}.jsonl"

    def _rows(self) -> list[dict[str, object]]:
        return [
            json.loads(line)
            for path in sorted(self.logs.glob("*.jsonl"))
            for line in path.read_text(encoding="utf-8").splitlines()
        ]

    def test_single_writer_stays_under_cap_and_keeps_newest_rows(self) -> None:
        payload = "a" * 60_000
        rows = 45  # about 2.7 MB requested in total
        for index in range(rows):
            rendered = json.dumps(
                {"atUtc": guard._iso_utc(self.NOW + index), "event": "arm64", "n": index, "pad": payload}
            )
            guard.maintain_linux_logs(self._job_log(index % 3), self.NOW + index, rendered)
        total = sum(path.stat().st_size for path in self.logs.glob("*.jsonl"))
        self.assertLessEqual(total, guard.LOG_MAX_BYTES)
        kept = sorted(int(row["n"]) for row in self._rows())
        self.assertEqual(kept, list(range(rows - len(kept), rows)))
        self.assertGreaterEqual(len(kept), guard.LOG_MAX_BYTES // 60_100 - 1)

    @unittest.skipUnless(IS_LINUX, "real multi-process fcntl locking needs Linux")
    def test_concurrent_processes_respect_cap_and_row_integrity(self) -> None:
        script = textwrap.dedent(
            """
            import json, sys
            from pathlib import Path
            sys.path.insert(0, sys.argv[1])
            import codex_reset_guard as guard
            logs, worker, now = sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
            path = Path(logs) / f"b5cbda53-5eb8-457a-8e17-{worker:012x}.jsonl"
            for n in range(30):
                rendered = json.dumps({"atUtc": guard._iso_utc(now + n), "event": "arm64",
                                       "worker": worker, "n": n, "pad": "b" * 40000})
                guard.maintain_linux_logs(path, now + n, rendered)
            """
        )
        self.logs.mkdir(mode=0o700)
        processes = [
            subprocess.Popen(
                [sys.executable, "-c", script, str(REPO_ROOT), str(self.logs), str(worker), str(self.NOW)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            for worker in range(4)
        ]
        try:
            for process in processes:
                _, stderr = process.communicate(timeout=60)
                self.assertEqual(process.returncode, 0, stderr.decode(errors="replace"))
        finally:
            for process in processes:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
        # Force one scheduled sweep to settle any write that raced a busy lock.
        state_lock = self.root / "state" / "logs.lock"
        if state_lock.exists():
            state_lock.write_bytes(b"0")
        guard.maintain_linux_logs(self._job_log(0), self.NOW + 31, None)
        total = 0
        for path in self.logs.iterdir():
            self.assertFalse(path.name.endswith(".tmp"), path.name)
            if path.name.endswith(".jsonl"):
                data = path.read_bytes()
                total += len(data)
                self.assertTrue(data.endswith(b"\n"))
        rows = self._rows()
        self.assertTrue(all(len(str(row["pad"])) == 40000 for row in rows))
        self.assertLessEqual(total, guard.LOG_MAX_BYTES)
        self.assertGreaterEqual(len(rows), 40)


LOCK_HOLDER = textwrap.dedent(
    """
    import sys
    from pathlib import Path
    sys.path.insert(0, sys.argv[1])
    import install_linux as installer
    layout = installer._resolve_layout(Path(sys.argv[2]))
    with installer._installer_locks(layout):
        print("ready", flush=True)
        sys.stdin.readline()
    print("released", flush=True)
    """
)


@unittest.skipUnless(IS_LINUX, "real fcntl locks across processes need Linux")
class LinuxConcurrentLockTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.layout = installer._resolve_layout(Path(temporary.name).resolve())
        self.layout.state.mkdir(parents=True, mode=0o700)
        self.layout.manifests.mkdir(parents=True, mode=0o700)
        self.manifest = self.layout.manifests / "job.json"

    def _start_holder(self) -> subprocess.Popen[str]:
        process = subprocess.Popen(
            [sys.executable, "-c", LOCK_HOLDER, str(REPO_ROOT), str(self.layout.root)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

        def stop() -> None:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
            for stream in (process.stdin, process.stdout, process.stderr):
                if stream is not None:
                    stream.close()

        self.addCleanup(stop)
        self.assertEqual(self._read_line(process), "ready")
        return process

    def _read_line(self, process: subprocess.Popen[str]) -> str:
        ready, _, _ = select.select([process.stdout], [], [], CHILD_TIMEOUT)
        if not ready:
            self.fail("lock holder did not answer in time")
        return process.stdout.readline().strip()

    def test_other_process_holding_locks_blocks_installer_and_guard(self) -> None:
        holder = self._start_holder()
        with self.assertRaisesRegex(installer.InstallError, "controller.lock"):
            with installer._installer_locks(self.layout):
                self.fail("lock must not be acquired twice")
        installer._assert_parent_locks_held(self.layout)
        self.assertEqual(guard.dispatch_lock_path(self.manifest), self.layout.state / "dispatch.lock")
        with self.assertRaisesRegex(guard.GuardError, "already dispatching"):
            with guard.DispatchLock(self.manifest):
                self.fail("dispatch lock must be exclusive")

        holder.stdin.write("release\n")
        holder.stdin.flush()
        self.assertEqual(self._read_line(holder), "released")
        holder.wait(timeout=CHILD_TIMEOUT)

        with installer._installer_locks(self.layout):
            pass
        with guard.DispatchLock(self.manifest):
            pass
        with self.assertRaisesRegex(installer.InstallError, "requires an owned"):
            installer._assert_parent_locks_held(self.layout)

    def test_killed_holder_releases_locks(self) -> None:
        holder = self._start_holder()
        holder.kill()
        holder.wait(timeout=CHILD_TIMEOUT)
        with installer._installer_locks(self.layout):
            with self.assertRaisesRegex(guard.GuardError, "already dispatching"):
                with guard.DispatchLock(self.manifest):
                    pass

    def test_manifest_lock_is_exclusive_across_processes(self) -> None:
        script = textwrap.dedent(
            """
            import sys
            from pathlib import Path
            sys.path.insert(0, sys.argv[1])
            import codex_reset_guard as guard
            try:
                with guard.ManifestLock(Path(sys.argv[2])):
                    print("acquired")
            except guard.GuardError:
                print("busy")
            """
        )
        command = [sys.executable, "-c", script, str(REPO_ROOT), str(self.manifest)]
        options = dict(stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=CHILD_TIMEOUT, check=True)
        with guard.ManifestLock(self.manifest):
            self.assertEqual(subprocess.run(command, **options).stdout.strip(), "busy")
        self.assertEqual(subprocess.run(command, **options).stdout.strip(), "acquired")


class SystemdSessionSkipContractTests(unittest.TestCase):
    """Kept here so the real-session module has no Linux skips of its own."""

    def test_skip_reason_requires_explicit_opt_in(self) -> None:
        with mock.patch.dict(os.environ, {"RUN_SYSTEMD_SESSION_TESTS": "0"}):
            self.assertRegex(session_tests._skip_reason() or "", "RUN_SYSTEMD_SESSION_TESTS=1")
        with mock.patch.dict(os.environ, {"RUN_SYSTEMD_SESSION_TESTS": "1"}):
            with mock.patch.object(session_tests, "IS_LINUX", False):
                self.assertRegex(session_tests._skip_reason() or "", "native Linux")

    def test_throwaway_prefix_cannot_match_production_units(self) -> None:
        name = "codex-reset-t04-0123456789ab-job.timer"
        self.assertIsNone(installer.CONSUME_UNIT_RE.fullmatch(name))
        self.assertFalse(name.startswith(session_tests.PRODUCTION_PREFIXES))


if __name__ == "__main__":
    unittest.main()
