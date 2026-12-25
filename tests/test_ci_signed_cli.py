"""Offline regressions for the Windows release CLI checks."""

import base64
import hashlib
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tests/ci_signed_cli.ps1"
VERSIONS = ("0.178.0", "0.144.1", "0.180.0")


def archive_pins() -> dict[tuple[str, str], bytes]:
    blocks = re.findall(r"'([0-9.]+)'\s*=\s*@\{([^}]+)\}", SCRIPT.read_text(encoding="utf-8"))
    return {
        (version, arch): base64.b64decode(pin, validate=True)
        for version, body in blocks
        for arch, pin in re.findall(r"(x64|arm64)\s*=\s*'([^']+)'", body)
    }


class SignedCliTests(unittest.TestCase):
    def test_six_distinct_sha512_pins_with_baseline_first(self):
        pins = archive_pins()
        self.assertEqual(list(pins), [(v, a) for v in VERSIONS for a in ("x64", "arm64")])
        self.assertEqual(len(set(pins.values())), 6)
        self.assertEqual({len(pin) for pin in pins.values()}, {64})

    def test_both_release_jobs_run_all_versions_once(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertEqual(workflow.count("tests/ci_signed_cli.ps1"), 2)
        for job, arch in (("package", "x64"), ("windows-arm", "arm64")):
            section = workflow.split(f"\n  {job}:\n", 1)[1]
            body = re.split(r"(?m)^  [\w-]+:", section, maxsplit=1)[0]
            self.assertIn(f"tests/ci_signed_cli.ps1 -Architecture {arch} -Version All\n", body)
            self.assertNotIn("continue-on-error", body)


@unittest.skipUnless(sys.platform == "win32", "requires Windows PowerShell 7")
class SignedCliOfflineTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="cli-check-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        manager = self.root / "manager.exe"
        manager.write_bytes(b"never executed")
        digest = hashlib.sha256(manager.read_bytes()).hexdigest()
        (self.root / "SHA256SUMS.txt").write_text(f"{digest}  manager.exe\n", encoding="ascii")

    def rejected(self, args, message, *, ci=False):
        env = dict(os.environ, LOCALAPPDATA=str(self.root), TEMP=str(self.root), TMP=str(self.root),
                   GITHUB_ACTIONS="true" if ci else "", CHECK_SCRIPT=str(SCRIPT))
        # Even a broken offline check must never contact npm or extract our fixture.
        command = ("function Invoke-WebRequest { throw 'unexpected network' }; "
                   "function tar.exe { throw 'unexpected extraction' }; "
                   "& $env:CHECK_SCRIPT -Executable ./manager.exe -Offline -InspectOnly " + args)
        done = subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command", command],
                              cwd=self.root, env=env, capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=30)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn(message, done.stderr)
        self.assertFalse(list(self.root.glob("codex-reset-cli-*")))

    def test_corrupt_archive_fails_before_extraction_for_every_pin(self):
        cache = self.root / "npm-cache/_cacache/content-v2/sha512"
        for (version, arch), digest in archive_pins().items():
            with self.subTest(version=version, architecture=arch):
                key = digest.hex()
                archive = cache / key[:2] / key[2:4] / key[4:]
                archive.parent.mkdir(parents=True, exist_ok=True)
                archive.write_bytes(b"corrupt")
                self.rejected(f"-Architecture {arch} -Version {version}",
                              f"Unexpected npm archive digest for {version}-win32-{arch}")
                archive.unlink()

    def test_default_and_all_require_the_baseline_without_network_fallback(self):
        for option in ("", "-Version All"):
            self.rejected(f"-Architecture x64 {option}", "Not in npm cache: 0.178.0-win32-x64")

    def test_manager_checksum_precedes_package_access(self):
        (self.root / "manager.exe").write_bytes(b"changed after packaging")
        self.rejected("-Architecture x64 -Version All", "Manager checksum mismatch")

    def test_ci_cannot_skip_schema_execution(self):
        self.rejected("-Architecture arm64 -Version All", "CI requires schema execution", ci=True)
