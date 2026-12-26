"""Offline tests of Windows CLI coverage and the final artifact gate."""

import hashlib
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TESTS = Path(__file__).resolve().parent
WORKFLOW = TESTS.parent / ".github/workflows/ci.yml"
EXE = "CodexResetManager-x64.exe"


class WorkflowTests(unittest.TestCase):
    def test_only_the_original_package_can_be_selected_after_all_jobs(self):
        body = WORKFLOW.read_text(encoding="utf-8").split("\njobs:\n")[1]
        parts = re.split(r"(?m)^  ([a-z][a-z0-9-]*):\n", body)
        jobs = dict(zip(parts[1::2], parts[2::2]))
        gate = jobs["release-candidate"]
        required = re.search(r"(?m)^    needs: \[(.+)\]$", gate).group(1).split(", ")
        self.assertEqual(set(required), {
            "rust", "python", "com", "linux-cli", "package", "windows-arm", "com-tests-x64", "windows-arm-com",
        })
        self.assertIn("if: github.event_name != 'pull_request'", gate)
        self.assertNotRegex(gate, r"always\(|failure\(|cancelled\(|continue-on-error|upload-artifact|package\.ps1")
        self.assertIn("name: windows-x64-${{ github.sha }}", jobs["package"])
        self.assertIn("artifact-id: ${{ steps.bundle.outputs.artifact-id }}", jobs["package"])
        for job in ("windows-arm", "release-candidate"):
            self.assertIn("artifact-ids: ${{ needs.package.outputs.artifact-id }}", jobs[job])
        self.assertIn("EXE_SHA256: ${{ needs.package.outputs.sha256 }}", gate)
        self.assertIn("run: tests/ci_release_candidate.ps1", gate)
        self.assertIn('python: ["3.11", "3.12", "3.14"]', jobs["python"])
        self.assertIn('os: [ubuntu-24.04, ubuntu-24.04-arm]', jobs["linux-cli"])
        self.assertIn('npm: ["11.12.0", "12.2.3"]', jobs["linux-cli"])
        self.assertIn('tests/ci_linux_cli.py --arch "${{ matrix.arch }}" --npm "${{ matrix.npm }}"',
                      jobs["linux-cli"])
        self.assertIn('npm: "11.12.0", python: "3.11"', jobs["linux-cli"])
        self.assertIn('npm: "12.2.3", python: "3.14"', jobs["linux-cli"])
        self.assertIn('actions/setup-python@', jobs["linux-cli"])
        self.assertNotIn("continue-on-error", jobs["linux-cli"])
        self.assertIn("CARGO_TARGET_DIR", jobs["package"])
        self.assertIn("Get-FileHash -LiteralPath $built", jobs["package"])
        for job, host in (("package", "X64"), ("windows-arm", "Arm64")):
            self.assertIn("tests/ci_windows_arm.ps1 -Executable dist/CodexResetManager-x64.exe "
                          f"-HostArchitecture {host}", jobs[job])
        self.assertIn('CODEX_RESET_TEST_X64_ON_ARM64: "1"', jobs["windows-arm"])
        self.assertIn("ci_signed_cli.ps1 -Architecture arm64 -Version All", jobs["windows-arm"])


@unittest.skipUnless(sys.platform == "win32", "requires Windows PowerShell 7")
class CandidateTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="release-check-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dist = self.root / "dist"
        self.dist.mkdir()
        self.output = self.root / "output"
        self.summary = self.root / "summary"
        self.sha = self.package(b"temporary fixture only")
        self.env = dict(os.environ, TEMP=temp.name, TMP=temp.name, LOCALAPPDATA=temp.name,
                        GITHUB_OUTPUT=str(self.output), GITHUB_STEP_SUMMARY=str(self.summary),
                        GITHUB_SERVER_URL="https://example.invalid", GITHUB_REPOSITORY="test/repo",
                        GITHUB_SHA="a" * 40, GITHUB_RUN_ID="12", ARTIFACT_ID="34", EXE_SHA256=self.sha,
                        ARTIFACT_URL="https://example.invalid/test/repo/actions/runs/12/artifacts/34")

    def package(self, data):
        (self.dist / EXE).write_bytes(data)
        digest = hashlib.sha256(data).hexdigest()
        (self.dist / "SHA256SUMS.txt").write_text(f"{digest}  {EXE}\n", encoding="ascii")
        return digest

    def pwsh(self, *args):
        return subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", *args],
                              cwd=self.root, env=self.env, capture_output=True,
                              text=True, encoding="utf-8", errors="replace", timeout=30)

    def candidate(self, error=None):
        files = {f.name: f.read_bytes() for f in self.dist.iterdir()}
        result = self.pwsh("-File", TESTS / "ci_release_candidate.ps1")
        self.assertEqual(files, {f.name: f.read_bytes() for f in self.dist.iterdir()})
        if error:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)
            self.assertFalse(self.output.exists())
            self.assertFalse(self.summary.exists())
        else:
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_original_artifact_identity_and_digest(self):
        self.candidate()
        self.assertEqual(self.output.read_text(encoding="utf-8").splitlines(), [
            "artifact-id=34", "artifact-name=windows-x64-" + "a" * 40, "sha256=" + self.sha,
        ])
        self.assertIn(self.env["ARTIFACT_URL"], self.summary.read_text(encoding="utf-8"))

    def test_rejects_wrong_run_and_extra_files(self):
        self.env["GITHUB_RUN_ID"] = "13"
        self.candidate("package identity")
        self.env["GITHUB_RUN_ID"] = "12"
        (self.dist / "CodexResetComTests-x64.exe").write_bytes(b"test only")
        self.candidate("Unexpected package contents")

    def test_rejects_bad_checksum_and_replacement_with_matching_manifest(self):
        (self.dist / "SHA256SUMS.txt").write_text(f"{self.sha}  other.exe\n", encoding="ascii")
        self.candidate("Package checksum mismatch")
        self.package(b"rebuilt")
        self.candidate("Package checksum mismatch")

    def test_cli_cleanup_retries_a_locked_image_but_rejects_persistent_locks(self):
        self.env["CLI_SCRIPT"] = str(TESTS / "ci_signed_cli.ps1")
        self.env["GITHUB_ACTIONS"] = ""
        (self.dist / EXE).write_bytes(b"invalid checksum")
        result = self.pwsh("-Command", r"""
            try { . $env:CLI_SCRIPT -Architecture x64 -InspectOnly -Offline }
            catch { if ($_.Exception.Message -ne 'Manager checksum mismatch') { throw } }
            function Start-Sleep([int]$Milliseconds) {
                $script:waits++
                if ($script:release) { $script:lock.Dispose() }
            }
            foreach ($script:release in @($true, $false)) {
                $script:waits = 0
                $image = Join-Path $env:TEMP 'codex.exe'
                $script:lock = [IO.File]::Create($image)
                $failed = $false
                try { Remove-TestCliImage $image }
                catch [IO.IOException], [UnauthorizedAccessException] { $failed = $true }
                finally { $script:lock.Dispose() }
                if ($failed -eq $script:release -or $failed -ne (Test-Path -LiteralPath $image)) {
                    throw 'unexpected cleanup result'
                }
                if ($script:waits -ne $(if ($script:release) { 1 } else { 6 })) {
                    throw 'unexpected retry count'
                }
            }
            'cleanup passed'
        """)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cleanup passed", result.stdout)

    def test_cli_architecture_matrix(self):
        # Load the real selection function, stopping before any archive access.
        self.env["CLI_SCRIPT"] = str(TESTS / "ci_signed_cli.ps1")
        self.env["GITHUB_ACTIONS"] = ""
        (self.dist / EXE).write_bytes(b"invalid checksum")
        result = self.pwsh("-Command", r"""
            function Invoke-WebRequest { throw 'unexpected network' }
            try {
                . $env:CLI_SCRIPT -Architecture x64 -InspectOnly -Offline
                throw 'expected checksum failure'
            } catch {
                if ($_.Exception.Message -ne 'Manager checksum mismatch') { throw }
            }
            if ((Get-CliArchitectures Arm64 $true arm64 $true) -join ',' -cne 'arm64,x64') { throw 'matrix' }
            if ((Get-CliArchitectures Arm64 $true x64 $false) -cne 'x64') { throw 'emulation' }
            if ((Get-CliArchitectures X64 $true x64 $false) -cne 'x64') { throw 'native' }
            foreach ($case in @(
                { Get-CliArchitectures X64 $true arm64 $false },
                { Get-CliArchitectures Arm64 $false x64 $false },
                { Get-CliArchitectures Arm64 $false arm64 $true }
            )) {
                try { & $case } catch { continue }
                throw 'accepted unsupported combination'
            }
            'matrix passed'
        """)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("matrix passed", result.stdout)
