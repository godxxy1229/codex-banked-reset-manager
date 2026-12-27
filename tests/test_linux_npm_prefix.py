"""Offline npm discovery through the installed shell, ManagerSync and child."""

from __future__ import annotations

import dataclasses
import os
import shlex
import subprocess
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager
import install_linux as installer
from tests import test_linux_python_recovery as recovery
from tests.test_guard_v2 import account_response, rate_response
from tests.test_linux_arm64 import VERSION, build_npm_root


discover = installer._discover_codex
validate_pinned = installer._validate_full_cli_trust_pinned
select_npm = installer._select_npm


class NpmPrefixTests(recovery.PythonRecoveryCase):
    def setUp(self) -> None:
        super().setUp()
        self.default = self.base / "Node 100%"
        self.npm = self.default / "bin" / "npm"
        self.unit = self.layout.unit_dir / installer.MANAGER_SERVICE
        self.enterContext(mock.patch.object(Path, "home", return_value=self.base))
        self.enterContext(mock.patch.object(installer, "_select_npm", select_npm))
        self.enterContext(mock.patch.object(installer.shutil, "which", return_value=str(self.npm)))
        self.enterContext(mock.patch.object(installer, "_validate_npm_launcher", lambda path: path))
        self.enterContext(mock.patch.object(installer, "_discover_codex", discover))
        self.enterContext(mock.patch.object(installer, "_validate_full_cli_trust_pinned", validate_pinned))
        self.enterContext(mock.patch.object(installer, "_validate_full_cli_trust", self.observe))
        self.enterContext(mock.patch.object(guard, "_is_linux", return_value=True))
        self.enterContext(mock.patch.object(guard, "_assert_supported_linux_host"))
        self.enterContext(mock.patch.object(guard, "_validate_linux_package_tree"))
        self.enterContext(mock.patch.object(guard, "_validated_npm_launcher", return_value=self.npm))
        self.enterContext(mock.patch.object(subprocess, "run", self.command))
        self.enterContext(mock.patch.dict(os.environ, {"NPM_CONFIG_CACHE": "shell-only"}, clear=True))

    def command(self, argv, *, env=None, **kwargs):
        if argv == [str(self.npm), "root", "-g"]:
            prefix = Path(env.get("NPM_CONFIG_PREFIX", self.default))
            output = str(prefix / "lib" / "node_modules")
        else:
            self.assertEqual(argv, [str(self.exe), "--version"])
            output = f"codex-cli {VERSION}"
        return subprocess.CompletedProcess(argv, 0, output + "\n", "")

    def observe(self, _guard, codex):
        # Use real global discovery in place of the registry audit.
        self.assertEqual(os.environ["NPM_CONFIG_PREFIX"], str(self.prefix))
        self.assertNotIn("NPM_CONFIG_CACHE", os.environ)
        pin = guard.observe_cli_pin(str(codex))
        pin.pop("packageVersion")
        pin["signerSubject"] = guard._linux_provenance_identity(VERSION, "a" * 40)
        return pin

    def install_package(self, arch, prefix):
        self.prefix = prefix
        self.exe = build_npm_root(prefix / "lib" / "node_modules", [arch])[arch].resolve()

    def check_launchers(self, inherited):
        unit = self.unit.read_bytes()
        service = installer._parse_manager_environment(unit)
        lines = self.layout.wrapper.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 9)
        self.assertIn("unset npm_config_prefix", lines)
        self.assertIn(b"UnsetEnvironment=npm_config_prefix\n", unit)
        shell = dict(word.split("=", 1) for line in lines if line.startswith("export ")
                     for word in shlex.split(line)[1:])
        self.assertEqual(shell, service)
        self.assertEqual(set(service), {"PATH", "CODEX_RESET_NPM", "CODEX_HOME", "NPM_CONFIG_PREFIX"})
        self.assertEqual(service["NPM_CONFIG_PREFIX"], str(self.prefix))
        self.assertEqual(service["CODEX_RESET_NPM"], str(self.npm))
        services = manager.LinuxServices(self.layout.root)
        services._guard = guard
        for pins in (shell, service):
            with (mock.patch.dict(os.environ, inherited | pins, clear=True),
                  mock.patch.object(guard, "_validate_cli_schema"),
                  mock.patch.object(guard, "AppServerTransport") as transport):
                request = transport.return_value.__enter__.return_value.request
                request.side_effect = [account_response(), rate_response()]
                self.assertEqual(installer._require_child_npm_context(self.layout), self.npm)
                result = services.validate_cli(None, self.policy()["approvedCli"])
                self.assertEqual(result["binary"]["path"], str(self.exe))
                self.assertEqual(discover(self.exe, self.npm), self.exe)

    def test_custom_default_and_conflicting_service_prefixes_on_both_architectures(self) -> None:
        cases = (("tools", None), ("tools", "tools"), (None, None), ("tools", "other"),
                 ("user's tools 100% %h", None), (None, "other"))
        for machine, arch in (("x86_64", "x64"), ("aarch64", "arm64")):
            for configured, inherited in cases:
                with self.subTest(machine=machine, configured=configured, inherited=inherited):
                    self.setUp()
                    self.install_package(arch, self.base / configured if configured else self.default)
                    if configured:
                        os.environ["NPM_CONFIG_PREFIX"] = str(self.prefix)
                    before = dict(os.environ)
                    with mock.patch.object(installer.platform, "machine", return_value=machine):
                        self.setup()
                        self.assertEqual(dict(os.environ), before)
                        background = {"NPM_CONFIG_PREFIX": str(self.base / inherited)} if inherited else {}
                        self.check_launchers(background)

    def test_invalid_or_ambiguous_prefix_is_never_reused(self) -> None:
        base = b'Environment="PATH=/bin" "CODEX_RESET_NPM=/bin/npm" "CODEX_HOME=/home/test"\n'
        absolute = installer._unit_quote("NPM_CONFIG_PREFIX=" + str(self.default))
        for extra in ('"NPM_CONFIG_PREFIX=relative"', absolute + " " + absolute,
                      absolute.replace("%%", "%h"), '"NPM_CONFIG_USERCONFIG=/other"'):
            with self.subTest(extra=extra), self.assertRaises(installer.InstallError):
                installer._parse_manager_environment(base + f"Environment={extra}\n".encode())

    def test_update_reuses_verified_prefix_and_child_rejects_drift(self) -> None:
        self.install_package("x64", self.base / "tools")
        os.environ["NPM_CONFIG_PREFIX"] = str(self.prefix)
        with mock.patch.object(installer.platform, "machine", return_value="x86_64"):
            self.setup()
            self.change_policy(enabled=True, accountEmailSha256=recovery.ACCOUNT)
            os.environ["NPM_CONFIG_PREFIX"] = str(self.default)
            self.assertEqual(self.setup()["automaticUse"], "enabled")
        self.assertEqual(os.environ["NPM_CONFIG_PREFIX"], str(self.default))
        self.assertEqual(self.policy()["accountEmailSha256"], recovery.ACCOUNT)
        pins = installer._existing_manager_environment(self.layout)
        self.assertEqual(pins["NPM_CONFIG_PREFIX"], str(self.prefix))
        with mock.patch.dict(os.environ, pins):
            os.environ["NPM_CONFIG_PREFIX"] = str(self.default)
            with self.assertRaisesRegex(installer.InstallError, "differs"):
                installer._require_child_npm_context(self.layout)
            del os.environ["NPM_CONFIG_PREFIX"]
            with self.assertRaisesRegex(installer.InstallError, "differs"):
                installer._require_child_npm_context(self.layout)

    def test_legacy_update_checks_service_discovery_before_replacing_launchers(self) -> None:
        self.install_package("x64", self.base / "tools")
        os.environ["NPM_CONFIG_PREFIX"] = str(self.prefix)
        with mock.patch.object(installer.platform, "machine", return_value="x86_64"):
            self.setup()
            runtime = self.manager_calls[-1][0]
            legacy = dataclasses.replace(runtime, codex=self.base / "codex")
            self.unit.write_bytes(installer._manager_service(legacy, self.layout))
            self.layout.wrapper.write_bytes(installer._wrapper(legacy, self.layout))
            self.assertEqual(set(installer._existing_manager_environment(self.layout)),
                             installer.MANAGER_ENVIRONMENT_KEYS)
            before = dict(os.environ)
            with mock.patch.object(installer, "_validate_full_cli_trust",
                                   side_effect=installer.InstallError("global package changed")):
                self.assertIn("global package changed", self.refused())
            self.assertEqual(dict(os.environ), before)
            self.setup()
            self.check_launchers({})
