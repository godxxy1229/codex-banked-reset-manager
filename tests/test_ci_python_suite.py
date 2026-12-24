"""The CI runner must not report success when required tests did not run.

The runner is copied next to stand-in test modules in a temporary directory.
The shell script runs against stand-in commands. No systemd manager is used.
"""

from __future__ import annotations

import ast
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TESTS = Path(__file__).resolve().parent
WORKFLOW = TESTS.parent / ".github" / "workflows" / "ci.yml"
SESSION = "test_linux_systemd_session"
RECOVERY = "test_linux_python_recovery"
PASS = "pass"
SKIP = "self.skipTest('no session')"


class RunnerCase(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="ci-suite-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.tests = self.root / "tests"
        self.tests.mkdir()
        shutil.copyfile(TESTS / "ci_python_suite.py", self.tests / "ci_python_suite.py")

    def module(self, name: str, *classes: tuple[str, ...]) -> None:
        """Each class is given as the bodies of its tests."""
        lines = ["import unittest"]
        for number, bodies in enumerate(classes):
            lines.append(f"class Case{number}(unittest.TestCase):")
            for index, body in enumerate(bodies):
                if body == "expected failure":
                    lines.append("    @unittest.expectedFailure")
                    body = "self.fail()"
                lines += [f"    def test_{index}(self):", f"        {body}"]
        (self.tests / f"{name}.py").write_text("\n".join(lines) + "\n", encoding="utf-8")

    def run_suite(self, *arguments: str, summary: Path | None = None):
        env = {k: v for k, v in os.environ.items()
               if k not in {"GITHUB_STEP_SUMMARY", "RUN_SYSTEMD_SESSION_TESTS"}}
        env["PYTHONUTF8"] = "1"
        if summary:
            env["GITHUB_STEP_SUMMARY"] = str(summary)
        return subprocess.run(
            [sys.executable, "-B", str(self.tests / "ci_python_suite.py"), *arguments],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8",
            timeout=60, env=env,
        )

    def session(self, *arguments: str, **options):
        return self.run_suite("--module", SESSION, "--min-executed", "0", *arguments, **options)

    def assert_failed(self, completed, message: str) -> None:
        self.assertEqual(completed.returncode, 1, completed.stdout + completed.stderr)
        self.assertRegex(completed.stdout, rf"(?m)^::error::.*{re.escape(message)}")
        self.assertNotIn(" VERIFIED", completed.stdout)
        self.assertNotIn("UNVERIFIED", completed.stdout)


class RequiredSessionTests(RunnerCase):
    def test_every_required_test_passed(self) -> None:
        self.module(SESSION, (PASS, PASS))
        summary = self.root / "summary.md"
        done = self.session("--systemd-session", "available", "--require-systemd", "2",
                            summary=summary)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertNotIn("::error::", done.stdout)
        self.assertIn("tests VERIFIED: 2 of 2 passed", summary.read_text(encoding="utf-8"))

    def test_missing_session_fails_with_its_reason(self) -> None:
        self.module(SESSION, (SKIP, SKIP))
        done = self.session("--systemd-session", "unavailable", "--require-systemd", "2",
                            "--systemd-detail", "mode=none no bus")
        self.assert_failed(done, "session is required but unavailable. mode=none no bus")
        self.assertIn("tests FAILED: 0 of 2 passed", done.stdout)

    def test_unreported_session_is_treated_as_missing(self) -> None:
        self.module(SESSION, (PASS, PASS))
        self.assert_failed(self.session("--require-systemd", "2"), "required but unavailable")

    def test_every_kind_of_unproven_test_fails(self) -> None:
        for body in (SKIP, "expected failure", "self.fail()", "raise OSError"):
            with self.subTest(body=body):
                self.module(SESSION, (PASS, body))
                done = self.session("--systemd-session", "available", "--require-systemd", "2")
                self.assert_failed(done, "only 1 of 2 systemd tests passed")

    def test_removed_test_fails_although_the_rest_passed(self) -> None:
        self.module(SESSION, (PASS,))
        done = self.session("--systemd-session", "available", "--require-systemd", "2")
        self.assert_failed(done, "1 systemd test(s) passed, at least 2 required")

    def test_required_count_must_be_positive(self) -> None:
        self.module(SESSION, (PASS,))
        done = self.session("--systemd-session", "available", "--require-systemd", "0")
        self.assertEqual(done.returncode, 2)


class OptionalSessionTests(RunnerCase):
    def test_missing_session_stays_a_warning_on_other_hosts(self) -> None:
        self.module(SESSION, (SKIP, SKIP))
        done = self.session("--systemd-session", "unavailable")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertRegex(done.stdout, r"(?m)^::warning::.*UNVERIFIED: 0 of 2 passed")

    def test_available_session_still_needs_every_test(self) -> None:
        self.module(SESSION, (PASS, SKIP))
        done = self.session("--systemd-session", "available")
        self.assert_failed(done, "only 1 of 2 systemd tests passed")


class ClassSelectionTests(RunnerCase):
    def test_only_the_named_class_runs_and_a_skip_fails(self) -> None:
        for body, code in ((PASS, 0), (SKIP, 1)):
            with self.subTest(body=body):
                self.module("test_sample", ("self.fail()",), (body,))
                done = self.run_suite("--module", "test_sample.Case1", "--min-executed", "1")
                self.assertEqual(done.returncode, code, done.stdout + done.stderr)

    def test_unknown_class_fails(self) -> None:
        self.module("test_sample", (PASS,))
        self.assertEqual(self.run_suite("--module", "test_sample.Gone").returncode, 1)


def count_tests(module: str, only: str | None = None) -> int:
    tree = ast.parse((TESTS / f"{module}.py").read_text(encoding="utf-8"))
    return sum(
        isinstance(item, ast.FunctionDef) and item.name.startswith("test")
        for node in tree.body if isinstance(node, ast.ClassDef) and only in (None, node.name)
        for item in node.body
    )


class WorkflowTests(unittest.TestCase):
    """Text checks, because the test environment has no YAML parser."""

    def setUp(self) -> None:
        text = WORKFLOW.read_text(encoding="utf-8")
        jobs = text.split("\njobs:\n", 1)[1]
        parts = re.split(r"(?m)^  ([a-z][a-z0-9-]*):\n", jobs)
        self.jobs = dict(zip(parts[1::2], parts[2::2]))

    def step(self, job: str, marker: str) -> str:
        found = [s for s in re.split(r"(?m)^      - ", self.jobs[job])[1:] if marker in s]
        self.assertEqual(len(found), 1, f"{marker} in {job}")
        return " ".join(found[0].split())

    def test_package_waits_for_python_and_nothing_hides_a_failure(self) -> None:
        needs = re.search(r"(?m)^    needs: \[(.*)\]$", self.jobs["package"])
        self.assertIn("python", [n.strip() for n in needs.group(1).split(",")])
        for job in ("python", "package"):
            self.assertNotIn("continue-on-error", self.jobs[job])
        self.assertNotRegex(self.jobs["package"], r"always\(\)|cancelled\(\)|failure\(\)")

    def test_ubuntu_requires_every_session_test(self) -> None:
        step = self.step("python", f"--module {SESSION}")
        self.assertIn("if: runner.os == 'Linux' env:", step)
        self.assertIn('RUN_SYSTEMD_SESSION_TESTS: "1"', step)
        self.assertIn(f"--require-systemd {count_tests(SESSION)}", step)

    def test_ubuntu_requires_the_missing_python_service_test(self) -> None:
        step = self.step("python", f"--module {RECOVERY}.RealSystemdTests")
        self.assertIn("if: runner.os == 'Linux' env:", step)
        self.assertIn('RUN_SYSTEMD_SESSION_TESTS: "1"', step)
        self.assertIn(f"--min-executed {count_tests(RECOVERY, 'RealSystemdTests')} ", step)

    def test_signed_cli_is_checked_before_the_files_are_saved(self) -> None:
        package = self.jobs["package"]
        order = [package.index(s) for s in (
            "./native/package.ps1", "tests/ci_signed_cli.ps1 -Architecture x64", "upload-artifact@")]
        self.assertEqual(order, sorted(order))
        self.step("windows-arm", "tests/ci_signed_cli.ps1 -Architecture arm64")


@unittest.skipUnless(sys.platform.startswith("linux"), "runs the Linux session script with bash")
class SessionScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="ci-session-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.log = self.root / "sudo.log"
        self.env_file, self.output = self.root / "env", self.root / "output"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name, text in {
            "cat": 'echo "$FAKE_PID1"',
            "id": "echo 4242",
            "sleep": ":",
            "sudo": 'echo "$*" >> "$FAKE_LOG"; exit 1',
            "systemctl": '[ "$1" = --user ] || echo "$FAKE_STATE"',
        }.items():
            path = self.bin / name
            path.write_text(f"#!/bin/sh\n{text}\n", encoding="utf-8")
            path.chmod(0o700)

    def find(self, *, pid1: str = "systemd", state: str = "inactive", actions: bool = False) -> str:
        env = {
            "PATH": f"{self.bin}:{os.environ['PATH']}", "XDG_RUNTIME_DIR": str(self.root),
            "FAKE_PID1": pid1, "FAKE_STATE": state, "FAKE_LOG": str(self.log),
            "GITHUB_OUTPUT": str(self.output), "GITHUB_ENV": str(self.env_file),
        }
        if actions:
            env["GITHUB_ACTIONS"] = "true"
        done = subprocess.run(["bash", str(TESTS / "ci_systemd_user_session.sh")],
                              stdin=subprocess.DEVNULL, capture_output=True, text=True,
                              timeout=30, env=env)
        self.assertEqual(done.returncode, 0, done.stderr)
        return self.output.read_text(encoding="utf-8")

    def test_local_host_without_a_session_is_only_reported(self) -> None:
        output = self.find()
        self.assertIn("status=unavailable\nmode=none\n", output)
        self.assertIn("user@4242.service (inactive) could not be started", output)
        self.assertFalse(self.log.exists(), "sudo must not run outside GitHub Actions")
        self.assertFalse(self.env_file.exists())

    def test_actions_reports_a_manager_that_cannot_start(self) -> None:
        self.assertIn("status=unavailable\n", self.find(actions=True))
        self.assertEqual(self.log.read_text(encoding="utf-8"),
                         "-n systemctl start user@4242.service\n")

    def test_failed_manager_state_is_named(self) -> None:
        self.assertIn("(failed) could not be started", self.find(state="failed", actions=True))
        self.assertFalse(self.log.exists())

    def test_host_without_systemd_is_reported(self) -> None:
        self.assertIn("reason=PID 1 is not systemd\n", self.find(pid1="init"))

    def test_existing_session_is_reused(self) -> None:
        with socket.socket(socket.AF_UNIX) as bus:
            bus.bind(str(self.root / "bus"))
            output = self.find()
        self.assertIn("status=available\nmode=existing\n", output)
        self.assertIn(f"XDG_RUNTIME_DIR={self.root}\n", self.env_file.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
