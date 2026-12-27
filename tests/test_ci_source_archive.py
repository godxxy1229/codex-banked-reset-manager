"""Run in the extracted Git archive on both Windows and Linux CI hosts."""

import os
import subprocess
import sys
import tarfile
import unittest
from pathlib import Path

import install_linux


ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = {"setup-linux.sh", "tests/ci_systemd_user_session.sh"}


class SourceArchiveTests(unittest.TestCase):
    def test_shell_scripts_are_lf_in_the_source_and_archive(self):
        self.assertIn("*.sh text eol=lf", (ROOT / ".gitattributes").read_text(encoding="utf-8").splitlines())
        for name in SCRIPTS:
            self.assertNotIn(b"\r", (ROOT / name).read_bytes(), name)
        archive = os.environ.get("CI_SOURCE_ARCHIVE")
        if not archive:
            return
        self.assertEqual(ROOT, Path(archive).resolve().parent / "source")
        with tarfile.open(archive, "r:gz") as bundle:
            self.assertEqual(bundle.pax_headers["comment"], os.environ["GITHUB_SHA"])
            scripts = {m.name.removeprefix("source/") for m in bundle if m.name.endswith(".sh")}
            self.assertTrue(SCRIPTS <= scripts)
            for name in scripts | {"install_linux.py", "codex_reset_guard.py", "codex_reset_manager.py"}:
                entry = bundle.getmember("source/" + name)
                self.assertTrue(entry.isfile(), name)
                data = bundle.extractfile(entry).read()
                self.assertEqual(data, (ROOT / name).read_bytes(), name)
                if name in scripts:
                    self.assertNotIn(b"\r", data, name)

    @unittest.skipUnless(sys.platform == "linux", "exercises the Linux setup entry point")
    def test_setup_version_and_session_script_syntax_without_installing(self):
        result = subprocess.run(
            ["sh", "setup-linux.sh", "--version"], cwd=ROOT, env=dict(os.environ, PYTHON=sys.executable),
            capture_output=True, text=True, timeout=15, check=True,
        )
        self.assertEqual(result.stdout.strip(), f"install_linux.py {install_linux.APP_VERSION}")
        subprocess.run(["bash", "-n", "tests/ci_systemd_user_session.sh"], cwd=ROOT, timeout=15, check=True)

    def test_matrix_runs_suite_inside_the_candidate_archive(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        job = workflow.split("\n  python:\n")[1].split("\n  linux-cli:\n")[0]
        steps = [job.index(s) for s in (
            "autocrlf=true", 'archive --format=tar.gz --prefix=source/ "$GITHUB_SHA" > "$CI_SOURCE_ARCHIVE"',
            "tar -xzf source.tar.gz", "cd source", "python -B tests/ci_python_suite.py",
            "--require-module test_ci_source_archive",
        )]
        self.assertEqual(steps, sorted(steps))
