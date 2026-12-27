"""Offline pin checks with a JSONL child and synthetic CI reports."""

import io
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
from tests import ci_cli_contract as contract
from tests import ci_linux_cli as linux


SERVER = """
import json, os, sys
mode = sys.argv[1]
hello = json.loads(sys.stdin.readline())
assert hello["method"] == "initialize"
home = os.environ["CODEX_HOME"]
assert not os.listdir(home) and "TEST_PARENT_ONLY" not in os.environ
family, platform = ("windows", "windows") if os.name == "nt" else ("unix", "linux")
result = {"codexHome": home, "platformFamily": family, "platformOs": platform}
if mode == "wrong-home":
    result["codexHome"] = "wrong"
print(json.dumps({"id": hello["id"], "result": result}), flush=True)
if mode == "wrong-home":
    sys.exit(0)
assert json.loads(sys.stdin.readline()) == {"method": "initialized"}
assert not sys.stdin.read()
sys.exit(1 if mode == "failed" else 0)
"""


class CliContractTests(unittest.TestCase):
    def probe(self, mode):
        launch = guard.AppServerTransport._launch
        children = []

        def fake(client, env, options):
            self.assertEqual(client.command[1:], ["app-server", "--stdio"])
            self.assertEqual(client.request_timeout, guard.DEFAULT_REQUEST_TIMEOUT_SECONDS)
            if os.name == "nt":
                self.assertEqual(options["executable"], client.command[0])
            client.command = [sys.executable, "-I", "-B", "-c", SERVER, mode]
            launch(client, env, options)
            children.append((client.process, client.codex_home))

        output = io.StringIO()
        try:
            with (mock.patch.dict(os.environ, TEST_PARENT_ONLY="1"),
                  mock.patch.object(guard.AppServerTransport, "_launch", fake), redirect_stdout(output)):
                contract.check_contract(Path(sys.executable), "pin")
        finally:
            self.assertEqual(len(children), 1)
            child, home = children[0]
            self.assertIsNotNone(child.returncode)
            self.assertFalse(home.exists())
        return output.getvalue()

    def test_only_the_two_initialization_messages_reach_the_child(self):
        self.assertEqual(self.probe("ok"), "CLI_OK pin initialized empty single\n")
        for mode in ("wrong-home", "failed"):
            with self.subTest(mode=mode), self.assertRaisesRegex(SystemExit, "CLI_FAILED pin initialize"):
                self.probe(mode)

    def test_each_inventory_must_match_before_reporting_success(self):
        for stage, results in (("empty", [[{}]]), ("single", [[], []]), ("single", [[], [{}]])):
            with (self.subTest(stage=stage), mock.patch.object(contract, "initialize"),
                  mock.patch.object(guard, "_safe_compatibility_rows", side_effect=results),
                  self.assertRaisesRegex(SystemExit, f"CLI_FAILED pin {stage}")):
                contract.check_contract(Path("synthetic"), "pin")

    def test_linux_cli_must_be_64_bit_and_match_the_runner(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "synthetic"
            for arch, machine in (("x64", 62), ("arm64", 183)):
                valid = b"\x7fELF\x02\x01" + bytes(12) + machine.to_bytes(2, "little")
                exe.write_bytes(valid)
                linux.check_architecture(exe, arch)
                with self.assertRaises(RuntimeError):
                    linux.check_architecture(exe, "x64" if arch == "arm64" else "arm64")
                for header in (valid[:19], valid.replace(b"\x02", b"\x01"), valid[:18] + b"\0\0"):
                    exe.write_bytes(header)
                    with self.assertRaisesRegex(RuntimeError, arch):
                        linux.check_architecture(exe, arch)

    def test_linux_requires_exact_success_for_the_current_pin_even_on_exit_zero(self):
        for version in linux.CLI_VERSIONS:
            for arch in ("x64", "arm64"):
                pin = f"{version}-linux-{arch}"
                ok = f"CLI_OK {pin} initialized empty single\n"
                with mock.patch.object(subprocess, "run") as run, redirect_stdout(io.StringIO()):
                    run.return_value = subprocess.CompletedProcess([], 0, ok)
                    linux.check_contract(Path("synthetic"), pin)
                    for code, text in ((0, ""), (0, ok.replace(pin, "another-pin")), (1, ok),
                                       (0, ok + f"CLI_FAILED {pin} single\n"), (0, ok + ok)):
                        run.return_value = subprocess.CompletedProcess([], code, text)
                        with self.subTest(pin=pin, text=text), self.assertRaisesRegex(RuntimeError, pin):
                            linux.check_contract(Path("synthetic"), pin)
