"""Initialize an already verified CLI in a fresh profile. All lists are synthetic."""

from __future__ import annotations

import os
import sys
import tempfile
from contextlib import chdir
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import codex_reset_guard as guard
from tests.fake_app_server import DEFAULT_RATE_LIMITS


class InitializeOnly(guard.AppServerTransport):
    initialized = False

    def _launch(self, env, options):
        if os.name == "nt":
            # CreateProcess limits the program name to MAX_PATH when inferred from argv[0].
            options = dict(options, executable=str(self.exe))
        super()._launch(env, options)

    def request(self, method, *args, **kwargs):
        if method != "initialize":
            raise RuntimeError("Unexpected CLI request")
        return super().request(method, *args, **kwargs)

    def notify(self, method, *args, **kwargs):
        if method != "initialized":
            raise RuntimeError("Unexpected CLI notification")
        super().notify(method, *args, **kwargs)
        self.initialized = True


def initialize(exe: Path, root: Path) -> None:
    home = root / ".codex"
    home.mkdir(mode=0o700)
    env = {
        "HOME": str(root), "CODEX_HOME": str(home), "PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8",
        "TEMP": str(root), "TMP": str(root), "TMPDIR": str(root),
        "HTTPS_PROXY": "http://127.0.0.1:1", "HTTP_PROXY": "http://127.0.0.1:1",
    }
    if os.name == "nt":
        system = os.environ["SystemRoot"]
        env.update(SystemRoot=system, WINDIR=system, PATH=str(Path(system) / "System32"),
                   USERPROFILE=str(root), APPDATA=str(root), LOCALAPPDATA=str(root))
    with patch.dict(os.environ, env, clear=True), chdir(root):
        client = InitializeOnly(exe, home)
        try:
            client.start()  # Uses the normal deadline and checks the platform and CODEX_HOME.
            child = client.process
        finally:
            client.close()
        if not client.initialized or child is None or child.returncode != 0 or (home / "auth.json").exists():
            raise RuntimeError("Incomplete CLI initialization")


def check_contract(exe: Path, label: str) -> None:
    stage = "initialize"
    try:
        with tempfile.TemporaryDirectory(prefix="codex-init-") as directory:
            initialize(exe, Path(directory).resolve())
        stage = "empty"
        empty = {"rateLimitResetCredits": {"availableCount": 0, "credits": []}}
        if guard._safe_compatibility_rows(empty) != []:
            raise RuntimeError("Unexpected empty list")
        stage = "single"
        rows = guard._safe_compatibility_rows(DEFAULT_RATE_LIMITS)
        credit = DEFAULT_RATE_LIMITS["rateLimitResetCredits"]["credits"][0]
        if (len(rows) != 1 or rows[0]["creditIdSha256"] != guard.sha256_text(credit["id"])
                or rows[0]["expiresAt"] != credit["expiresAt"]):
            raise RuntimeError("Unexpected single credit")
    except Exception as error:
        raise SystemExit(f"CLI_FAILED {label} {stage} ({type(error).__name__})") from error
    print(f"CLI_OK {label} initialized empty single")


if __name__ == "__main__":
    check_contract(Path(sys.argv[1]).resolve(strict=True), sys.argv[2])
