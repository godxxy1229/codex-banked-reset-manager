"""CI runner for the Python tests (not collected by discovery).

Adds checks that unittest discovery lacks: expected Python version and CPU
architecture, Windows-only classes reported as skipped with a reason on other
hosts, failure when too few tests or no test of a required module executed,
and an explicit VERIFIED/UNVERIFIED record for the systemd user session tests.

A host without a systemd user session may leave those tests UNVERIFIED. The
release workflow passes --require-systemd COUNT, which turns a missing session,
any skipped test or fewer than COUNT passing tests into a failure.
"""

from __future__ import annotations

import argparse
import os
import platform
import sys
import unittest
from collections import Counter
from pathlib import Path

TESTS = Path(__file__).resolve().parent
SYSTEMD_MODULE = "test_linux_systemd_session"
INSTALLER = ("runs install.ps1, the Windows installer, through PowerShell 7 against "
             "Task Scheduler and Windows Python rules. Linux uses install_linux.py")
# Test id prefix -> reason. Skipped only on non-Windows hosts.
WINDOWS_ONLY = {
    "test_installer_admission.InstallerPythonRuntimeTests":
        "probes msvcrt, ctypes Windows calls and CREATE_NO_WINDOW through install.ps1",
    "test_installer_admission.InstallerAdmissionTests": INSTALLER,
    "test_installer_admission.InstallerRollbackHelperTests": INSTALLER,
    "test_installer_admission.InstallerActiveOneShotTests": INSTALLER,
    "test_installer_admission.InstallerManagerTaskReadbackTests": INSTALLER,
    "test_manager_subprocess.ManagerTaskPythonContractTests":
        "checks RealServices, the Windows Task Scheduler backend. Linux uses LinuxServices",
    "test_task_contract.ScheduledTaskContractTests":
        "the Scheduled Task XML validator requires Windows",
    "test_manager_ui_integration.ManagerUiIntegrationTests":
        "the legacy Windows tray UI is unavailable on Linux",
}
ARCH = {"x64": {"x86_64", "amd64"}, "arm64": {"aarch64", "arm64"}}


class Excluded(unittest.TestCase):
    def __init__(self, test_id: str, reason: str) -> None:
        super().__init__("skip")
        self._id, self._reason = test_id, reason

    def id(self) -> str:
        return self._id

    def skip(self) -> None:
        raise unittest.SkipTest(f"Windows only: {self._reason}")


class Result(unittest.TextTestResult):
    def __init__(self, *args, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self.ran_by_module: Counter[str] = Counter()
        self.passed_by_module: Counter[str] = Counter()

    def addSuccess(self, test) -> None:
        # Not called for skipped, failed or expected-failure tests.
        super().addSuccess(test)
        self.passed_by_module[test.id().split(".")[0]] += 1

    def stopTest(self, test) -> None:
        super().stopTest(test)
        if not any(t is test for t, _ in self.skipped):
            self.ran_by_module[test.id().split(".")[0]] += 1


def flatten(suite):
    for item in suite:
        yield from flatten(item) if isinstance(item, unittest.TestSuite) else [item]


def positive(value: str) -> int:
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return number


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--label", default=platform.platform())
    p.add_argument("--module", action="append", default=[],
                   help="run only these modules, or one class given as module.Class")
    p.add_argument("--policy", choices=("auto", "windows", "posix"), default="auto")
    p.add_argument("--require-python")
    p.add_argument("--require-arch", choices=sorted(ARCH))
    p.add_argument("--min-executed", type=int, default=1)
    p.add_argument("--require-module", action="append", default=[])
    p.add_argument("--systemd-session", choices=("available", "unavailable"))
    p.add_argument("--systemd-detail", default="")
    p.add_argument("--require-systemd", type=positive, metavar="COUNT",
                   help="fail unless a session is available and at least COUNT of its tests pass")
    args = p.parse_args()
    if args.require_systemd and not args.systemd_session:
        args.systemd_session = "unavailable"

    problems, notes = [], []
    version = "%d.%d" % sys.version_info[:2]
    if args.require_python and version != args.require_python:
        problems.append(f"Python {version} is running, expected {args.require_python}")
    machine = platform.machine().lower()
    if args.require_arch and machine not in ARCH[args.require_arch]:
        problems.append(f"machine is {machine}, expected {args.require_arch}")

    os.chdir(TESTS.parent)
    sys.path[:0] = [str(TESTS), str(TESTS.parent)]
    loader = unittest.TestLoader()
    if args.module:
        missing = [m for m in args.module if not (TESTS / f"{m.split('.')[0]}.py").is_file()]
        problems += [f"test module {m} does not exist" for m in missing]
        found = loader.loadTestsFromNames([m for m in args.module if m not in missing])
    else:
        found = loader.discover(str(TESTS), top_level_dir=str(TESTS))
    tests = list(flatten(found))
    problems += [f"discovery error: {e.strip().splitlines()[-1]}" for e in loader.errors]

    posix = args.policy == "posix" or (args.policy == "auto" and os.name != "nt")
    suite, unused, excluded = unittest.TestSuite(), set(WINDOWS_ONLY), 0
    for test in tests:
        prefix = next((k for k in WINDOWS_ONLY if test.id().startswith(k + ".")), None)
        unused.discard(prefix)
        if posix and prefix:
            excluded += 1
            test = Excluded(test.id(), WINDOWS_ONLY[prefix])
        suite.addTest(test)
    if not args.module:
        problems += [f"WINDOWS_ONLY entry {k} matches no test" for k in sorted(unused)]

    result = unittest.TextTestRunner(resultclass=Result).run(suite)
    executed = result.testsRun - len(result.skipped)
    if not result.wasSuccessful():
        problems.append("unittest reported failures or errors")
    if executed < max(args.min_executed, 0 if args.systemd_session else 1):
        problems.append(f"{executed} test(s) executed, expected at least {max(args.min_executed, 1)}")
    for module in args.require_module:
        if not result.ran_by_module[module]:
            problems.append(f"required module {module} executed no test")

    if args.systemd_session:
        total = sum(t.id().startswith(SYSTEMD_MODULE + ".") for t in tests)
        passed = result.passed_by_module[SYSTEMD_MODULE]
        if not total:
            problems.append(f"{SYSTEMD_MODULE} has no tests")
        elif args.systemd_session == "available" and passed != total:
            problems.append(f"session available but only {passed} of {total} systemd tests passed")
        if args.require_systemd:
            if args.systemd_session != "available":
                problems.append("a systemd user session is required but unavailable. "
                                f"{args.systemd_detail}".rstrip())
            if passed < args.require_systemd:
                problems.append(f"{passed} systemd test(s) passed, "
                                f"at least {args.require_systemd} required")
        state = ("VERIFIED" if args.systemd_session == "available" and passed == total and total
                 else "UNVERIFIED" if args.systemd_session == "unavailable" and total else "FAILED")
        if problems:
            state = "FAILED"
        notes.append(f"systemd user session tests {state}: {passed} of {total} passed. {args.systemd_detail}")
        if state == "UNVERIFIED":
            print(f"::warning::{notes[-1]}")

    reasons = sorted({r for _, r in result.skipped})
    lines = [f"### Python tests ({args.label})", "",
             f"Python {platform.python_version()} on {platform.system()} {machine}. "
             f"Executed {executed}, skipped {len(result.skipped)} ({excluded} Windows-only), "
             f"failures {len(result.failures)}, errors {len(result.errors)}.", ""]
    lines += [f"- {n}" for n in notes]
    lines += [f"- required module {m}: {result.ran_by_module[m]} executed" for m in args.require_module]
    lines += [f"- skip reason: {r}" for r in reasons]
    lines += [f"- **problem**: {p}" for p in problems]
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
            summary.write("\n".join(lines) + "\n\n")
    print("\n".join(lines))
    for problem in problems:
        print(f"::error::{problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
