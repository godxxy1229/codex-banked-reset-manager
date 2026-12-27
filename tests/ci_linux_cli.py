"""Check npm evidence, CLI schemas and initialization in a disposable Linux prefix.

Run as an ordinary user. No existing npm prefix, Codex profile or account is
used. Network access to the npm registry and its signing services is required.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from contextlib import chdir
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import codex_reset_guard as guard

NPM_VERSIONS = ("11.12.0", "12.2.3")
CLI_VERSIONS = ("0.144.1", "0.178.0", "0.180.0")


def run(program: Path, *args: str) -> str:
    return subprocess.run(
        [str(program), *args], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        text=True, encoding="utf-8", check=True, timeout=600,
    ).stdout.strip()


def check_contract(exe: Path, label: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", Path(__file__).with_name("ci_cli_contract.py"), exe, label],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, encoding="utf-8", timeout=30,
    )
    if result.returncode or result.stdout.splitlines() != [f"CLI_OK {label} initialized empty single"]:
        raise RuntimeError(f"CLI contract failed for {label}: {result.stdout.strip()}")
    print(result.stdout.strip(), flush=True)


def check_architecture(exe: Path, arch: str) -> None:
    # A runner with emulation enabled could otherwise execute the wrong package.
    with exe.open("rb") as stream:
        header = stream.read(20)
    machine = {"x64": 62, "arm64": 183}[arch]
    if (len(header) != 20 or not header.startswith(b"\x7fELF\x02\x01")
            or int.from_bytes(header[18:20], "little") != machine):
        raise RuntimeError(f"Expected a 64-bit {arch} Linux CLI")


def verify(root: Path, node: Path, bootstrap: Path, npm_version: str, arch: str) -> None:
    tools = root / "tools"
    tools.mkdir(mode=0o700)
    (tools / "package.json").write_text('{"private": true}', encoding="utf-8")
    options = ("--ignore-scripts", "--no-audit", "--no-fund", "--include=optional")
    run(bootstrap, "install", "--prefix", str(tools), *options, f"npm@{npm_version}")
    launcher = tools / "bin"
    launcher.mkdir(mode=0o700)
    # Hosted tool caches may grant group write access. Use a private copy
    # without changing the shared runner or relaxing the app's path checks.
    runtime = launcher / "node"
    shutil.copyfile(node, runtime)
    runtime.chmod(0o700)
    (launcher / "npm").symlink_to(tools / "node_modules/npm/bin/npm-cli.js")
    os.environ["CODEX_RESET_NPM"] = str(launcher / "npm")
    os.environ["PATH"] = str(launcher) + os.pathsep + os.environ["PATH"]
    npm = guard._validated_npm_launcher()
    if run(npm, "--version") != npm_version:
        raise RuntimeError("Unexpected npm version")
    for version in CLI_VERSIONS:
        # A single native release can occupy hundreds of MB. Retire its
        # prefix and cache before installing the next architecture-specific pin.
        with tempfile.TemporaryDirectory(dir=root, prefix=version + "-") as case:
            prefix = Path(case)
            os.environ["NPM_CONFIG_CACHE"] = str(prefix / "cache")
            os.environ["NPM_CONFIG_PREFIX"] = str(prefix)
            expected = prefix / "lib/node_modules"
            if guard._npm_global_root() != expected:
                raise RuntimeError("npm global prefix escaped the temporary directory")
            run(npm, "install", "--global", "--prefix", str(prefix), *options,
                f"@openai/codex@{version}")
            exe = guard._discover_global_linux_native_codex()
            check_architecture(exe, arch)
            pin = guard.validate_linux_cli_trust(exe)
            if pin["version"] != f"codex-cli {version}":
                raise RuntimeError("Unexpected CLI version")
            guard._validate_linux_provenance_subject(pin["signerSubject"], version)
            guard._validate_cli_schema(exe)
            check_contract(exe, f"{version}-linux-{arch}")
            print(f"Verified Linux {arch}, npm {npm_version}, CLI {version}, provenance and schema",
                  flush=True)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--arch", required=True, choices=("x64", "arm64"))
    parser.add_argument("--npm", required=True, choices=NPM_VERSIONS)
    args = parser.parse_args()
    guard._assert_supported_linux_host()
    if os.geteuid() == 0 or guard._linux_arch_label() != args.arch:
        raise SystemExit("Expected a non-root Linux user on the requested architecture")
    node, npm = shutil.which("node"), shutil.which("npm")
    if not node or not npm:
        raise SystemExit("Node.js and npm are required")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="codex-linux-check-") as directory:
        root = Path(directory).resolve()
        home = root / "home"
        home.mkdir(mode=0o700)
        (home / ".codex").mkdir(mode=0o700)
        env = {
            "PATH": os.pathsep.join([str(Path(node).parent), "/usr/bin", "/bin"]),
            "HOME": str(home), "CODEX_HOME": str(home / ".codex"), "LC_ALL": "C.UTF-8",
        }
        with patch.dict(os.environ, env, clear=True), chdir(root):
            os.environ.update(guard._isolated_npm_env(root, Path(npm)))
            verify(root, Path(node).resolve(), Path(npm), args.npm, args.arch)


if __name__ == "__main__":
    main()
