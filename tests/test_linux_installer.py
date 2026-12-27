from __future__ import annotations

import argparse
import contextlib
import json
import os
import stat
import subprocess
import sys
import tempfile
import types
import unittest
import uuid
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from unittest import mock

import install_linux as installer
from tests import test_linux_python_recovery as recovery


UTC = timezone.utc


class LinuxInstallerUnitTests(unittest.TestCase):
    def test_update_cannot_strand_a_timer_pinned_to_an_older_guard(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            timer = "codex-reset-consume-aaaaaaaaaaaa-bbbbbbbb.timer"
            service = root / timer.replace(".timer", ".service")
            manifest = root / "job.json"
            trigger = datetime(2031, 2, 3, 4, 5, 6, tzinfo=UTC)
            manifest.write_text(json.dumps({
                "jobId": str(uuid.UUID("b" * 32)), "state": "ARMED", "task": {"name": timer},
                "target": {"creditIdSha256": "a" * 64},
                "schedule": {"triggerAtUtc": "2031-02-03T04:05:06Z"},
            }))
            (root / timer).write_bytes(installer._consume_timer(service.name, trigger))
            layout = types.SimpleNamespace(root=root, manifests=root, unit_dir=root)
            runtime = installer.RuntimeFiles(root / "python", root, root, root / "new.py", None, root)
            old = installer.RuntimeFiles(runtime.python, root, root, root / "old.py", None, root)
            with (mock.patch.object(installer, "_unit_scalar_path", return_value="/test"),
                  mock.patch.object(installer, "_validate_loaded_unit"),
                  mock.patch.object(installer, "_unit_state", return_value=installer.UnitState(True, True))):
                service.write_bytes(installer._consume_service(old, layout, manifest.resolve()))
                before = service.read_bytes()
                with self.assertRaisesRegex(installer.InstallError, "pause automatic use"):
                    installer._active_manifest_snapshot(layout, runtime)
                self.assertEqual(service.read_bytes(), before)
                files, states = installer._active_manifest_snapshot(layout, old)
                self.assertEqual(len(files), 3)
                self.assertTrue(states[timer].active)

    def test_unit_directory_is_stable_and_ignores_xdg_config_home(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            home = Path(temporary) / "home"
            with mock.patch.object(installer.Path, "home", return_value=home), mock.patch.dict(
                os.environ, {"XDG_CONFIG_HOME": str(Path(temporary) / "other-config")}
            ):
                layout = installer._resolve_layout()
            self.assertEqual(layout.unit_dir, home / ".config" / "systemd" / "user")

    def test_exact_unit_directory_rejects_insecure_mode_without_repair(self) -> None:
        path = Path("/home/test/.config/systemd/user")
        secure = types.SimpleNamespace(st_uid=1000, st_mode=stat.S_IFDIR | 0o755)
        insecure = types.SimpleNamespace(st_uid=1000, st_mode=stat.S_IFDIR | 0o775)
        with mock.patch.object(installer.Path, "mkdir"), mock.patch.object(
            installer.Path, "is_symlink", return_value=False
        ), mock.patch.object(
            installer.Path, "is_dir", return_value=True
        ), mock.patch.object(
            installer.Path, "stat", return_value=secure
        ), mock.patch.object(
            installer.os, "geteuid", create=True, return_value=1000
        ), mock.patch.object(installer.os, "chmod") as chmod:
            installer._ensure_unit_directory(path)
            chmod.assert_not_called()
        with mock.patch.object(installer.Path, "mkdir"), mock.patch.object(
            installer.Path, "is_symlink", return_value=False
        ), mock.patch.object(
            installer.Path, "is_dir", return_value=True
        ), mock.patch.object(
            installer.Path, "stat", return_value=insecure
        ), mock.patch.object(
            installer.os, "geteuid", create=True, return_value=1000
        ), mock.patch.object(installer.os, "chmod") as chmod:
            with self.assertRaisesRegex(installer.InstallError, "world-writable"):
                installer._ensure_unit_directory(path)
            chmod.assert_not_called()

    def test_systemd_argument_quoting_blocks_specifier_and_line_injection(self) -> None:
        self.assertEqual(installer._unit_quote("/tmp/a b%q"), '"/tmp/a b%%q"')
        with self.assertRaises(installer.InstallError):
            installer._unit_quote("bad\nUnit=other.service")
        with self.assertRaises(installer.InstallError):
            installer._unit_quote("")

    def test_systemd_scalar_paths_are_unquoted_and_fail_closed(self) -> None:
        self.assertEqual(installer._unit_scalar_path("/tmp/a-b"), "/tmp/a-b")
        for value in (
            "relative/path",
            "/tmp/a b",
            "/tmp/a/../b",
            "/tmp/a%q",
            "/tmp/a\\b",
            "/tmp/a'b",
            '/tmp/a"b',
            "/tmp/a\nUnit=other.service",
        ):
            with self.subTest(value=value), self.assertRaises(installer.InstallError):
                installer._unit_scalar_path(value)

    def test_manager_sync_starts_after_each_activation_then_every_thirty_minutes(self) -> None:
        timer = installer._manager_timer().decode()
        self.assertIn("OnActiveSec=1min\n", timer)
        self.assertNotIn("OnStartupSec=", timer)
        self.assertIn("OnUnitActiveSec=30min\n", timer)
        self.assertIn("Persistent=true\n", timer)
        self.assertNotIn("RemainAfterElapse=true\n", timer)
        self.assertIn("RandomizedDelaySec=0\n", timer)
        self.assertIn("WakeSystem=false\n", timer)
        self.assertIn(f"Unit={installer.MANAGER_SERVICE}\n", timer)

    def test_one_shot_contract_is_exact_nonrestarting_user_service(self) -> None:
        with tempfile.TemporaryDirectory() as _temporary:
            root = PurePosixPath("/home/test/.local/share/codex-usage-limit-auto-reset")
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            runtime = installer.RuntimeFiles(
                python=root / "python3",
                codex=root / "codex",
                codex_home=root / ".codex",
                guard=root / "guard.py",
                manager=root / "manager.py",
                installer=root / "install.py",
            )
            manifest = root / "manifests" / "job.json"
            service = installer._consume_service(runtime, layout, manifest).decode()
            self.assertIn("Type=oneshot\n", service)
            self.assertIn(f"WorkingDirectory={root}\n", service)
            self.assertNotIn(f'WorkingDirectory="{root}"\n', service)
            self.assertIn("RefuseManualStart=yes\n", service)
            self.assertIn("Restart=no\n", service)
            self.assertIn("TimeoutStartSec=10min\n", service)
            self.assertIn("UMask=0077\n", service)
            self.assertIn("NoNewPrivileges=yes\n", service)
            self.assertIn('"run" "--manifest"', service)
            self.assertIn('"--live"', service)
            self.assertNotIn("CODEX_RESET_NPM", service)
            self.assertIn('Environment="PATH=/usr/bin:/bin"\n', service)

            timer = installer._consume_timer(
                "codex-reset-consume-0123456789ab-01234567.service",
                datetime(2030, 1, 2, 3, 4, 5, tzinfo=UTC),
            ).decode()
            self.assertIn("OnCalendar=2030-01-02 03:04:05 UTC\n", timer)
            self.assertIn("Persistent=true\n", timer)
            self.assertIn("RemainAfterElapse=true\n", timer)
            self.assertIn("AccuracySec=1s\n", timer)
            self.assertIn("RandomizedDelaySec=0\n", timer)
            self.assertIn("WakeSystem=false\n", timer)

    def test_manager_service_pins_exact_content_addressed_paths(self) -> None:
        root = PurePosixPath("/home/test/.local/share/codex-usage-limit-auto-reset")
        layout = installer.Layout(
            root=root,
            runners=root / "runners",
            installers=root / "installers",
            manifests=root / "manifests",
            state=root / "state",
            logs=root / "logs",
            unit_dir=Path("/home/test/.config/systemd/user"),
            wrapper=Path("/home/test/.local/bin/codex-reset-manager"),
        )
        runtime = installer.RuntimeFiles(
            python=Path("/usr/bin/python3.13"),
            codex=Path("/npm/codex"),
            codex_home=Path("/home/test/.codex"),
            guard=root / "runners" / ("codex_reset_guard-" + "a" * 64 + ".py"),
            manager=root / "runners" / ("codex_reset_manager-" + "b" * 64 + ".py"),
            installer=root / "installers" / ("install_linux-" + "c" * 64 + ".py"),
            npm=Path("/opt/node/bin/npm"),
        )
        service = installer._manager_service(runtime, layout).decode()
        self.assertIn(f'{installer._unit_quote(runtime.python)} "-I"', service)
        self.assertIn(f"WorkingDirectory={root}\n", service)
        self.assertNotIn(f'WorkingDirectory="{root}"\n', service)
        self.assertIn(
            f'{installer._unit_quote(runtime.manager)} "--root" '
            f'{installer._unit_quote(root)} "sync" "--scheduled"',
            service,
        )
        self.assertIn("Type=oneshot\n", service)
        self.assertIn("NoNewPrivileges=yes\n", service)
        self.assertIn("TimeoutStartSec=30min\n", service)
        self.assertIn(
            f"Environment={installer._unit_quote('CODEX_HOME=' + str(runtime.codex_home))}\n",
            service,
        )
        deterministic_path = installer._deterministic_path(runtime.npm)
        self.assertIn(
            f"Environment={installer._unit_quote('CODEX_RESET_NPM=' + str(runtime.npm))} "
            f"{installer._unit_quote('PATH=' + deterministic_path)}\n",
            service,
        )
        self.assertEqual(service.count("Environment="), 2)
        wrapper = installer._wrapper(runtime, layout).decode()
        self.assertIn(
            f"export CODEX_HOME={installer.shlex.quote(str(runtime.codex_home))}\n",
            wrapper,
        )
        self.assertIn(
            f"export CODEX_RESET_NPM={installer.shlex.quote(str(runtime.npm))}\n",
            wrapper,
        )
        self.assertIn(
            f"export PATH={installer.shlex.quote(deterministic_path)}\n", wrapper
        )
        with mock.patch.dict(
            os.environ,
            {"PATH": "/interactive/bin", "CODEX_RESET_NPM": "/interactive/bin/npm"},
        ):
            environment = installer._manager_environment(layout, runtime)
        self.assertEqual(environment["CODEX_RESET_NPM"], str(runtime.npm))
        self.assertEqual(environment["PATH"], deterministic_path)

    def test_codex_home_selection_prefers_explicit_then_existing_pin(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            layout.unit_dir.mkdir()
            pinned = root / "pinned-codex-home"
            explicit = root / "explicit-codex-home"
            (layout.unit_dir / installer.MANAGER_SERVICE).write_text(
                "[Service]\n"
                f"Environment={installer._unit_quote('CODEX_HOME=' + str(pinned))}\n"
                f"Environment={installer._unit_quote('CODEX_RESET_NPM=/opt/node/bin/npm')} "
                f"{installer._unit_quote('PATH=/opt/node/bin:' + installer.SYSTEM_PATH)}\n",
                encoding="utf-8",
            )
            with mock.patch.object(
                installer, "_validate_codex_home", side_effect=lambda path: path.resolve()
            ):
                self.assertEqual(installer._select_codex_home(layout, None), pinned.resolve())
                self.assertEqual(
                    installer._select_codex_home(layout, explicit), explicit.resolve()
                )

    def test_existing_manager_environment_rejects_missing_or_unknown_keys(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            layout.unit_dir.mkdir()
            service = layout.unit_dir / installer.MANAGER_SERVICE
            common = (
                "[Service]\n"
                f"Environment={installer._unit_quote('CODEX_HOME=/home/test/.codex')}\n"
                f"Environment={installer._unit_quote('CODEX_RESET_NPM=/opt/node/bin/npm')}"
            )
            variants = {
                "missing": common + "\n",
                "unknown": (
                    common
                    + f" {installer._unit_quote('PATH=/opt/node/bin:' + installer.SYSTEM_PATH)}\n"
                    + f"Environment={installer._unit_quote('INJECTED=value')}\n"
                ),
            }
            for label, content in variants.items():
                with self.subTest(label=label):
                    service.write_text(content, encoding="utf-8")
                    with self.assertRaisesRegex(installer.InstallError, "exactly"):
                        installer._existing_codex_home_pin(layout)

    def test_npm_selection_prefers_explicit_then_verified_service_pin(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            layout.unit_dir.mkdir()
            pinned = Path("/opt/pinned/bin/npm")
            explicit = Path("/opt/explicit/bin/npm")
            service = layout.unit_dir / installer.MANAGER_SERVICE
            service.write_text(
                "[Service]\n"
                f"Environment={installer._unit_quote('CODEX_HOME=/home/test/.codex')}\n"
                f"Environment={installer._unit_quote('CODEX_RESET_NPM=' + str(pinned))} "
                f"{installer._unit_quote('PATH=' + installer._deterministic_path(pinned))}\n",
                encoding="utf-8",
            )
            with mock.patch.object(
                installer, "_validate_npm_launcher", side_effect=lambda path: path
            ) as validate, mock.patch.object(
                installer, "_validate_loaded_unit"
            ) as validate_loaded, mock.patch.object(
                installer.shutil, "which", return_value="/interactive/bin/npm"
            ) as which:
                self.assertEqual(installer._select_npm(layout, None), pinned)
                validate_loaded.assert_called_once_with(
                    installer.MANAGER_SERVICE, service, service.read_bytes()
                )
                which.assert_not_called()
                self.assertEqual(installer._select_npm(layout, explicit), explicit)
            self.assertEqual(validate.call_args_list[-1], mock.call(explicit))

    def test_fresh_npm_selection_uses_interactive_path_then_pins_fixed_path(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            layout.unit_dir.mkdir()
            interactive = Path("/home/test/node/bin/npm")
            with mock.patch.object(
                installer.shutil, "which", return_value=str(interactive)
            ), mock.patch.object(
                installer, "_validate_npm_launcher", return_value=interactive
            ):
                self.assertEqual(installer._select_npm(layout, None), interactive)
            with mock.patch.dict(os.environ, {"PATH": "/different/interactive/path"}):
                environment = installer._pinned_npm_environment(interactive)
            self.assertEqual(environment["CODEX_RESET_NPM"], str(interactive))
            self.assertEqual(
                environment["PATH"], installer._deterministic_path(interactive)
            )

    def test_npm_launcher_keeps_launcher_path_and_requires_same_dir_node(self) -> None:
        with self.assertRaisesRegex(installer.InstallError, "absolute path named npm"):
            installer._validate_npm_launcher(Path("npm"))
        with self.assertRaisesRegex(installer.InstallError, "absolute path named npm"):
            installer._validate_npm_launcher(Path("/opt/node/bin/npm-cli.js"))
        directory = Path(Path.cwd().anchor) / "opt" / "node" / "bin"
        with mock.patch.object(
            installer.Path, "resolve", return_value=directory
        ), mock.patch.object(installer, "_validate_safe_linux_path") as safe, mock.patch.object(
            installer, "_validate_npm_launcher_link"
        ) as link:
            launcher = installer._validate_npm_launcher(directory / "npm")
        self.assertEqual(launcher, directory / "npm")
        safe.assert_called_once_with(
            directory, description="npm launcher directory", directory=True
        )
        self.assertEqual(
            link.call_args_list,
            [
                mock.call(directory / "npm", "npm launcher"),
                mock.call(directory / "node", "npm node runtime"),
            ],
        )

    def test_missing_saved_npm_or_sibling_node_explains_explicit_repair(self) -> None:
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(installer.shutil, "which") as which:
            root = Path(directory).resolve()
            layout = types.SimpleNamespace(unit_dir=root)
            missing, replacement = root / "old" / "npm", root / "new" / "npm"
            service = root / installer.MANAGER_SERVICE
            service.write_text(
                f"Environment={installer._unit_quote('CODEX_HOME=' + str(root))}\n"
                f"Environment={installer._unit_quote('CODEX_RESET_NPM=' + str(missing))} "
                f"{installer._unit_quote('PATH=' + installer._deterministic_path(missing))}\n",
                encoding="utf-8",
            )
            original = service.read_bytes()
            with self.assertRaisesRegex(installer.InstallError, "launcher directory was not found") as error:
                installer._select_npm(layout, None)
            for hint in ("command -v npm", "command -v node", "global", "sh setup-linux.sh --npm-path"):
                self.assertIn(hint, str(error.exception))
            replacement.parent.mkdir()
            replacement.touch()
            with mock.patch.object(installer, "_validate_safe_linux_path"):
                with self.assertRaisesRegex(installer.InstallError, "node runtime was not found") as error:
                    installer._select_npm(layout, replacement)
                self.assertIn("--npm-path", str(error.exception))
                (replacement.parent / "node").touch()
                self.assertEqual(installer._select_npm(layout, replacement), replacement)
            which.assert_not_called()
            self.assertEqual(service.read_bytes(), original)

    def test_child_npm_context_must_match_loaded_service_pins(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            layout.unit_dir.mkdir()
            pinned = Path("/opt/node/bin/npm")
            (layout.unit_dir / installer.MANAGER_SERVICE).write_text(
                "[Service]\n"
                f"Environment={installer._unit_quote('CODEX_HOME=/home/test/.codex')}\n"
                f"Environment={installer._unit_quote('CODEX_RESET_NPM=' + str(pinned))} "
                f"{installer._unit_quote('PATH=' + installer._deterministic_path(pinned))}\n",
                encoding="utf-8",
            )
            exact = {
                "CODEX_RESET_NPM": str(pinned),
                "PATH": installer._deterministic_path(pinned),
            }
            with mock.patch.object(
                installer, "_validate_npm_launcher", return_value=pinned
            ), mock.patch.object(installer, "_validate_loaded_unit") as loaded, mock.patch.dict(
                os.environ, exact
            ):
                self.assertEqual(installer._require_child_npm_context(layout), pinned)
                loaded.assert_called_once()
            with mock.patch.object(
                installer, "_validate_npm_launcher", return_value=pinned
            ), mock.patch.object(installer, "_validate_loaded_unit"), mock.patch.dict(
                os.environ, {**exact, "PATH": "/interactive/bin"}
            ):
                with self.assertRaisesRegex(installer.InstallError, "differs"):
                    installer._require_child_npm_context(layout)

    def test_npm_root_command_uses_only_the_pinned_runtime_path(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            npm = Path("/opt/node/bin/npm")
            completed = types.SimpleNamespace(stdout=str(root) + "\n")
            with mock.patch.object(installer, "_run", return_value=completed) as run:
                self.assertEqual(installer._npm_root(npm), root.resolve())
            environment = run.call_args.kwargs["env"]
            self.assertEqual(environment["CODEX_RESET_NPM"], str(npm))
            self.assertEqual(environment["PATH"], installer._deterministic_path(npm))

    def test_python_admission_accepts_final_gil_base_311_and_future(self) -> None:
        base = {
            "implementation": "CPython",
            "version": [3, 11, 0],
            "releaselevel": "final",
            "prefix": "/usr",
            "basePrefix": "/usr",
            "gilDisabled": False,
            "gilEnabled": True,
        }
        with mock.patch.object(installer, "_canonical_file", return_value=Path("/usr/bin/python3.11")), mock.patch.object(
            installer, "_python_probe", return_value=base
        ):
            self.assertEqual(installer._validate_python(Path("/usr/bin/python3.11")), Path("/usr/bin/python3.11"))
        future = dict(base, version=[3, 15, 1])
        with mock.patch.object(installer, "_canonical_file", return_value=Path("/usr/bin/python3.15")), mock.patch.object(
            installer, "_python_probe", return_value=future
        ):
            self.assertEqual(installer._validate_python(Path("/usr/bin/python3.15")), Path("/usr/bin/python3.15"))

    def test_python_admission_rejects_unsupported_variants(self) -> None:
        good = {
            "implementation": "CPython",
            "version": [3, 11, 0],
            "releaselevel": "final",
            "prefix": "/usr",
            "basePrefix": "/usr",
            "gilDisabled": False,
            "gilEnabled": True,
        }
        variants = (
            dict(good, version=[3, 10, 14]),
            dict(good, releaselevel="candidate"),
            dict(good, implementation="PyPy"),
            dict(good, prefix="/tmp/venv"),
            dict(good, gilDisabled=True, gilEnabled=False),
        )
        for probe in variants:
            with self.subTest(probe=probe), mock.patch.object(
                installer, "_canonical_file", return_value=Path("/usr/bin/python3")
            ), mock.patch.object(installer, "_python_probe", return_value=probe):
                with self.assertRaises(installer.InstallError):
                    installer._validate_python(Path("/usr/bin/python3"))

    def test_content_addressed_copy_is_verified_and_reused(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source.py"
            source.write_bytes(b"print('safe')\n")
            destination = installer._install_immutable(source, root / "runners", "runner")
            digest = installer._sha256(source)
            self.assertEqual(destination.name, f"runner-{digest}.py")
            self.assertEqual(destination.read_bytes(), source.read_bytes())
            self.assertEqual(installer._install_immutable(source, root / "runners", "runner"), destination)
            os.chmod(destination, 0o600)
            destination.write_bytes(b"changed")
            with self.assertRaises(installer.InstallError):
                installer._install_immutable(source, root / "runners", "runner")

    def test_codex_discovery_rejects_two_supported_native_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            npm_root = Path(temporary)
            package = npm_root / "@openai" / "codex"
            x64 = (
                package
                / "node_modules"
                / "@openai"
                / "codex-linux-x64"
                / "vendor"
                / "x86_64-unknown-linux-musl"
                / "bin"
                / "codex"
            )
            arm64 = (
                package
                / "node_modules"
                / "@openai"
                / "codex-linux-arm64"
                / "vendor"
                / "aarch64-unknown-linux-musl"
                / "bin"
                / "codex"
            )
            for path in (x64, arm64):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"binary")
            with mock.patch.object(installer, "_npm_root", return_value=npm_root), mock.patch.object(
                installer.platform, "machine", return_value="x86_64"
            ):
                with self.assertRaisesRegex(installer.InstallError, "exactly one"):
                    installer._discover_codex(x64, Path("/opt/node/bin/npm"))

    def test_file_snapshot_restores_bytes_mode_and_absence(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "policy.json"
            path.write_bytes(b"before")
            os.chmod(path, 0o600)
            snapshot = installer._snapshot(path)
            path.write_bytes(b"after")
            installer._restore(path, snapshot)
            self.assertEqual(path.read_bytes(), b"before")
            absent = installer._snapshot(Path(temporary) / "missing")
            missing = Path(temporary) / "missing"
            missing.write_bytes(b"new")
            installer._restore(missing, absent)
            self.assertFalse(missing.exists())

    def test_full_trust_result_is_strict_and_bound_to_exact_path(self) -> None:
        codex = Path("/npm/codex")
        valid = {
            "path": str(codex),
            "version": "0.144.3",
            "sha256": "a" * 64,
            "signerSubject": "npm-provenance:openai/codex:commit",
        }
        module = types.SimpleNamespace(validate_linux_cli_trust=lambda path: valid)
        with mock.patch.object(installer, "_load_module", return_value=module):
            self.assertEqual(installer._validate_full_cli_trust(Path("guard.py"), codex), valid)
        invalid = dict(valid, extra="unknown")
        module = types.SimpleNamespace(validate_linux_cli_trust=lambda path: invalid)
        with mock.patch.object(installer, "_load_module", return_value=module):
            with self.assertRaises(installer.InstallError):
                installer._validate_full_cli_trust(Path("guard.py"), codex)

    def test_full_trust_runs_with_the_pinned_npm_environment(self) -> None:
        npm = Path("/opt/node/bin/npm")
        observed: dict[str, str | None] = {}

        def validate(_guard: Path, _codex: Path) -> dict[str, str]:
            observed["npm"] = os.environ.get("CODEX_RESET_NPM")
            observed["path"] = os.environ.get("PATH")
            return {"trusted": "yes"}

        with mock.patch.dict(
            os.environ,
            {"CODEX_RESET_NPM": "/interactive/npm", "PATH": "/interactive/bin"},
        ), mock.patch.object(
            installer, "_validate_full_cli_trust", side_effect=validate
        ):
            result = installer._validate_full_cli_trust_pinned(
                Path("guard.py"), Path("codex"), npm
            )
            self.assertEqual(os.environ["CODEX_RESET_NPM"], "/interactive/npm")
            self.assertEqual(os.environ["PATH"], "/interactive/bin")
        self.assertEqual(result, {"trusted": "yes"})
        self.assertEqual(observed["npm"], str(npm))
        self.assertEqual(observed["path"], installer._deterministic_path(npm))

    def test_loaded_unit_rejects_pending_daemon_reload(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "unit.service"
            expected = b"[Service]\nType=oneshot\n"
            path.write_bytes(expected)
            properties = {
                "LoadState": "loaded",
                "FragmentPath": str(path),
                "DropInPaths": "",
                "NeedDaemonReload": "no",
            }
            with mock.patch.object(
                installer, "_loaded_unit_properties", return_value=properties
            ):
                installer._validate_loaded_unit("unit.service", path, expected)
            properties["NeedDaemonReload"] = "yes"
            with mock.patch.object(
                installer, "_loaded_unit_properties", return_value=properties
            ):
                with self.assertRaises(installer.InstallError):
                    installer._validate_loaded_unit("unit.service", path, expected)

    def test_policy_is_validated_by_the_exact_immutable_manager(self) -> None:
        calls: list[object] = []
        module = types.SimpleNamespace(_validate_policy=lambda policy: calls.append(policy))
        policy = {"schemaVersion": 1}
        with mock.patch.object(installer, "_load_module", return_value=module):
            installer._validate_policy_with_manager(Path("manager.py"), policy)
        self.assertEqual(calls, [policy])
        rejecting = types.SimpleNamespace(
            _validate_policy=lambda policy: (_ for _ in ()).throw(ValueError("bad"))
        )
        with mock.patch.object(installer, "_load_module", return_value=rejecting):
            with self.assertRaises(installer.InstallError):
                installer._validate_policy_with_manager(Path("manager.py"), policy)

    def test_child_approved_pin_observation_requires_all_fields(self) -> None:
        codex = Path("/npm/codex")
        approved = {
            "codexExe": str(codex),
            "codexVersion": "0.144.3",
            "codexSha256": "a" * 64,
            "signerSubject": "npm-provenance:openai/codex:commit",
            "approvedAtUtc": "2030-01-01T00:00:00Z",
        }
        module = types.SimpleNamespace(
            observe_cli_pin=lambda path: {
                "path": str(path),
                "version": "0.144.3",
                "sha256": "a" * 64,
                "signerSubject": "npm-provenance:openai/codex:commit",
            }
        )
        installer._observe_approved_cli(module, {"approvedCli": approved}, codex)
        changed = types.SimpleNamespace(
            observe_cli_pin=lambda path: {
                "path": str(path),
                "version": "0.144.4",
                "sha256": "a" * 64,
                "signerSubject": "npm-provenance:openai/codex:commit",
            }
        )
        with self.assertRaises(installer.InstallError):
            installer._observe_approved_cli(changed, {"approvedCli": approved}, codex)

    def test_child_cli_contract_and_unit_name_are_stable(self) -> None:
        args = installer._build_parser().parse_args(
            [
                "--manager-child-only",
                "--install-root",
                "/home/test/.local/share/codex-usage-limit-auto-reset",
                "--python-path",
                "/usr/bin/python3.13",
                "--codex-path",
                "/npm/codex",
                "--runtime-guard",
                "/root/runners/codex_reset_guard-" + "a" * 64 + ".py",
            ]
        )
        self.assertTrue(args.manager_child_only)
        self.assertEqual(args.python_path, Path("/usr/bin/python3.13"))
        self.assertIsNotNone(
            installer.CONSUME_UNIT_RE.fullmatch(
                "codex-reset-consume-0123456789ab-01234567.timer"
            )
        )

    def test_shell_entrypoint_is_thin_and_never_escalates(self) -> None:
        source = (Path(__file__).parents[1] / "setup-linux.sh").read_text(encoding="utf-8")
        self.assertIn('exec "$PYTHON_BIN" -I "$SCRIPT_DIR/install_linux.py" "$@"', source)
        self.assertNotIn('["sudo"', source)
        self.assertNotIn("loginctl", source)

    def test_installer_has_no_linger_or_system_unit_mutation(self) -> None:
        source = (Path(__file__).parents[1] / "install_linux.py").read_text(encoding="utf-8")
        self.assertNotIn("enable-linger", source)
        self.assertNotIn("/etc/systemd", source)
        self.assertNotIn('["sudo"', source)
        self.assertIn('["systemctl", "--user", *arguments]', source)

    @staticmethod
    def shown(activity: str, load: str = "loaded", code: int = 0) -> subprocess.CompletedProcess[str]:
        output = f"LoadState={load}\nActiveState={activity}\n"
        return subprocess.CompletedProcess([], code, output, "")

    def test_missing_sync_units_are_not_bus_failures(self) -> None:
        for code in (0, 4):
            with self.subTest(code=code), mock.patch.object(
                installer, "_run", return_value=self.shown("inactive", "not-found", code)
            ) as run:
                installer._wait_manager_inactive(timeout=0)
                installer._restore_unit_state(installer.MANAGER_TIMER, installer.UnitState(False, False))
                self.assertEqual({call.args[0][2] for call in run.call_args_list}, {"show"})

    def test_invalid_or_incomplete_unit_state_never_triggers_restore(self) -> None:
        loaded = self.shown("inactive")
        disabled = subprocess.CompletedProcess([], 1, "disabled\n", "")
        bus_failure = subprocess.CompletedProcess([], 1, "", "Failed to connect to bus")
        for results in (
            [bus_failure],
            [self.shown("inactive", "not-found", 1)],
            [self.shown("active", "not-found", 4)],
            [self.shown("inactive", "masked")],
            [self.shown("activating")],
            [subprocess.CompletedProcess([], 0, "LoadState=not-found\n", "")],
            [subprocess.CompletedProcess([], 0, loaded.stdout + "ActiveState=inactive\n", "")],
            [loaded, bus_failure],
            [loaded, disabled, bus_failure],
            [loaded, subprocess.CompletedProcess([], 1, "", "")],
            [loaded, subprocess.CompletedProcess([], 0, "disabled", "")],
            [loaded, disabled, subprocess.CompletedProcess([], 1, "inactive", "")],
            [loaded, disabled, subprocess.CompletedProcess([], 3, "inactive", "bus error")],
            [loaded, disabled, subprocess.CompletedProcess([], 3, "unknown", "")],
            [loaded, disabled, subprocess.CompletedProcess([], 0, "active", "")],
        ):
            with self.subTest(results=results), mock.patch.object(
                installer, "_run", side_effect=results
            ) as run, self.assertRaises(installer.InstallError):
                installer._restore_unit_state(installer.MANAGER_TIMER, installer.UnitState(False, False))
            self.assertLessEqual(
                {call.args[0][2] for call in run.call_args_list}, {"show", "is-enabled", "is-active"}
            )

    def test_timer_state_requires_the_expected_exit_code_and_text(self) -> None:
        for enabled, active, expected in (
            ("enabled", "active", installer.UnitState(True, True)),
            ("enabled-runtime", "inactive", installer.UnitState(True, False)),
            ("disabled", "failed", installer.UnitState(False, False)),
            ("disabled", "active", installer.UnitState(False, True)),
        ):
            with self.subTest(enabled=enabled, active=active), mock.patch.object(
                installer, "_run", side_effect=[
                    self.shown(active),
                    subprocess.CompletedProcess([], 0 if expected.enabled else 1, enabled, ""),
                    subprocess.CompletedProcess([], 0 if expected.active else 3, active, ""),
                ]
            ):
                self.assertEqual(installer._unit_state(installer.MANAGER_TIMER), expected)

    @unittest.skipUnless(
        sys.platform == "linux" and os.environ.get("RUN_SYSTEMD_SESSION_TESTS") == "1",
        "requires an opt-in native systemd user session",
    )
    def test_user_session_distinguishes_absent_unit_from_unreachable_bus(self) -> None:
        # Read-only queries against a random name. No unit is ever created.
        name = f"codex-reset-t48-{uuid.uuid4().hex}.timer"
        self.assertEqual(installer._unit_state(name), installer.UnitState(False, False))
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ, {
            "XDG_RUNTIME_DIR": directory,
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={directory}/absent",
        }), self.assertRaises(installer.InstallError):
            installer._unit_state(name)

    def test_unknown_sync_state_blocks_update(self) -> None:
        for value in ("activating", "active", "unknown", ""):
            with self.subTest(value=value), mock.patch.object(
                installer, "_systemctl", return_value=self.shown(value)
            ), self.assertRaises(installer.InstallError):
                installer._wait_manager_inactive(timeout=0)

    def test_update_waits_for_manager_without_stopping_service(self) -> None:
        responses = [self.shown(s) for s in ("activating", "deactivating", "inactive")]
        calls: list[tuple[object, ...]] = []

        def systemctl(*arguments: str, check: bool = True) -> object:
            del check
            calls.append(arguments)
            return responses.pop(0)

        clock = iter((0.0, 0.1, 0.2))
        with mock.patch.object(installer, "_systemctl", side_effect=systemctl):
            installer._wait_manager_inactive(now=lambda: next(clock), sleeper=lambda _: None)
        self.assertEqual(
            calls,
            [("show", "--no-pager", "--property=LoadState", "--property=ActiveState",
              installer.MANAGER_SERVICE)] * 3,
        )
        self.assertFalse(any(call and call[0] == "stop" for call in calls))

    def test_rollback_skips_stale_policy_when_active_one_shot_changed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            layout = installer.Layout(
                root=root,
                runners=root / "runners",
                installers=root / "installers",
                manifests=root / "manifests",
                state=root / "state",
                logs=root / "logs",
                unit_dir=root / "units",
                wrapper=root / "bin" / "manager",
            )
            policy = layout.state / "policy.json"
            service = layout.unit_dir / installer.MANAGER_SERVICE
            snapshots = {
                policy: installer.FileSnapshot(True, b"{}", 0o600),
                service: installer.FileSnapshot(True, b"old-service", 0o600),
            }
            restored: list[Path] = []
            written = {policy: b'{"enabled": true}', service: b"new-service"}
            for path, data in written.items():
                installer._atomic_write(path, data, 0o600)

            def write(path: Path, data: bytes, mode: int) -> None:
                del mode
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)

            with mock.patch.object(
                installer,
                "_assert_snapshots_unchanged",
                side_effect=installer._ReservationChanged("changed"),
            ), mock.patch.object(
                installer,
                "_restore",
                side_effect=lambda path, snapshot: restored.append(path),
            ), mock.patch.object(installer, "_atomic_write", side_effect=write), mock.patch.object(
                installer, "_validate_policy_with_manager"
            ), mock.patch.object(installer, "_systemctl"), mock.patch.object(
                installer, "_restore_unit_state"
            ):
                with self.assertRaisesRegex(installer.InstallError, "paused and blocked"):
                    installer._rollback_normal_install(
                        layout,
                        snapshots,
                        installer.UnitState(False, False),
                        {root / "active.json": "a" * 64},
                        {"consume.timer": installer.UnitState(True, True)},
                        root / "manager.py",
                        written,
                    )
            self.assertNotIn(policy, restored)
            self.assertIn(service, restored)


class InstallRollbackTests(recovery.PythonRecoveryCase):
    """Exercise normal setup with a temporary root and the real manager schema."""

    def setUp(self) -> None:
        super().setUp()
        self.policy_path = self.layout.state / "policy.json"
        self.locked = False

    @contextlib.contextmanager
    def locks(self, layout):
        self.assertEqual(layout, self.layout)
        self.assertFalse(self.locked, "installer locks must not be nested")
        self.locked = True
        try:
            yield
        finally:
            self.locked = False

    def test_bootstrap_race_preserves_pause_and_other_changes(self) -> None:
        self.install_with_old_python()
        for active, enabled in ((False, False), (False, True), (True, False)):
            with self.subTest(active=active, enabled=enabled):
                if active:
                    self.reserve()
                self.change_policy(enabled=True, lastSyncAtUtc=None)
                self.systemd.calls.clear()
                saved = []

                def bootstrap(runtime, layout, arguments):
                    self.assertFalse(self.locked)
                    self.assertNotEqual(layout.state, self.layout.state)
                    self.run_manager(runtime, layout, arguments)
                    self.change_policy(enabled=enabled, lastSyncAtUtc="2031-02-03T04:05:06Z")
                    saved.append(self.policy_path.read_bytes())

                with (mock.patch.object(installer, "_installer_locks", self.locks),
                      mock.patch.object(installer, "_invoke_manager", bootstrap),
                      self.assertRaisesRegex(installer.InstallError, "changed during installation")):
                    self.setup(python=self.old_python)
                self.assertEqual(saved, [self.policy_path.read_bytes()])
                self.assertTrue(all(call[0] in {"show", "is-active", "is-enabled"}
                                    for call in self.systemd.calls))

    def test_failed_bootstrap_cannot_publish_pins_or_remove_new_policy(self) -> None:
        def bootstrap(runtime, layout, arguments):
            self.run_manager(runtime, layout, arguments)
            self.assertFalse(self.policy_path.exists())
            self.policy_path.write_bytes(b'{"enabled": false}')
            raise installer.InstallError("bootstrap interrupted")

        with (mock.patch.object(installer, "_invoke_manager", bootstrap),
              self.assertRaisesRegex(installer.InstallError, "bootstrap interrupted")):
            self.setup()
        self.assertEqual(self.policy_path.read_bytes(), b'{"enabled": false}')
        self.assertFalse(list(self.layout.state.glob(".bootstrap-*")))

    def test_failure_after_policy_commit_preserves_later_pause_even_with_active_job(self) -> None:
        self.install_with_old_python()
        for active in (False, True):
            with self.subTest(active=active):
                if active:
                    self.reserve()
                self.change_policy(enabled=True)
                saved = []

                def fail(name, *args):
                    if name != installer.MANAGER_SERVICE or installer.MANAGER_TIMER in self.systemd.active:
                        return
                    self.assertTrue(self.locked)
                    self.change_policy(enabled=False, lastSyncAtUtc="2031-02-03T04:05:06Z")
                    saved.append(self.policy_path.read_bytes())
                    if active:
                        self.change_manifest("DISARMED")
                    raise installer.InstallError("readback failed")

                with (mock.patch.object(installer, "_installer_locks", self.locks),
                      mock.patch.object(installer, "_validate_loaded_unit", fail),
                      self.assertRaisesRegex(installer.InstallError, "kept the newer state")):
                    self.setup(python=self.old_python)
                self.assertEqual(saved, [self.policy_path.read_bytes()])
                self.assertIn(installer.MANAGER_TIMER, self.systemd.active)

    def test_failed_update_restores_only_installer_writes_before_unlock(self) -> None:
        self.install_with_old_python(older_release=True)
        self.change_policy(enabled=True)
        before = self.observed()
        restore = installer._restore
        restored = []

        def restore_locked(path, snapshot):
            self.assertTrue(self.locked)
            restored.append(path)
            restore(path, snapshot)

        self.systemd.failing.add(("enable", installer.MANAGER_TIMER))
        with (mock.patch.object(installer, "_installer_locks", self.locks),
              mock.patch.object(installer, "_restore", restore_locked),
              self.assertRaisesRegex(installer.InstallError, "command failed")):
            self.setup()
        self.assertIn(self.policy_path, restored)
        self.assertEqual(before, self.observed())

    def test_lock_contention_after_bootstrap_cannot_trigger_rollback(self) -> None:
        self.install_with_old_python()
        self.systemd.calls.clear()
        before = self.observed()
        with (mock.patch.object(installer, "_installer_locks", side_effect=[
                  self.locks(self.layout), installer.InstallError("controller.lock busy")
              ]),
              mock.patch.object(installer, "_rollback_normal_install") as rollback,
              self.assertRaisesRegex(installer.InstallError, "controller.lock busy")):
            self.setup()
        rollback.assert_not_called()
        self.assertEqual(before, self.observed())
        self.assertTrue(all(call[0] in {"show", "is-active", "is-enabled"}
                            for call in self.systemd.calls))

    def test_first_install_failure_after_enable_removes_partial_timer(self) -> None:
        def fail_after_enable(*args, check=True):
            if args[0] in {"stop", "disable"}:
                self.assertTrue((self.layout.unit_dir / installer.MANAGER_TIMER).exists())
            result = self.systemd(*args, check=check)
            if args[0] == "enable":
                raise installer.InstallError("partial enable")
            return result

        with (mock.patch.object(installer, "_systemctl", fail_after_enable),
              self.assertRaisesRegex(installer.InstallError, "partial enable")):
            self.setup()
        self.assertFalse(self.policy_path.exists())
        self.assertFalse(self.layout.wrapper.exists())
        self.assertEqual(list(self.layout.unit_dir.iterdir()), [])
        self.assertFalse(self.systemd.enabled | self.systemd.active)

    def test_bus_loss_precedes_any_timer_or_policy_change(self) -> None:
        self.install_with_old_python()
        before = self.observed()
        self.systemd.calls.clear()

        def disconnected(*args, check=True):
            if args[0] == "is-enabled":
                return subprocess.CompletedProcess(args, 1, "", "Failed to connect to bus")
            return self.systemd(*args, check=check)

        with (mock.patch.object(installer, "_systemctl", disconnected),
              self.assertRaises(installer.InstallError)):
            self.setup()
        self.assertEqual(before, self.observed())
        self.assertFalse(self.manager_calls)
        self.assertTrue(all(call[0] in {"show", "is-active"} for call in self.systemd.calls))

    def test_lost_final_timer_query_rechecks_before_restoring_consent(self) -> None:
        existing = {"code": "TASK_CONTRACT_INVALID", "atUtc": "2026-01-01T00:00:00Z"}
        for failures, block in ((1, None), (2, None), (2, existing)):
            with self.subTest(failures=failures, block=block):
                self.setUp()
                self.install_with_old_python()
                self.reserve()
                self.change_policy(blocked=block)
                before = self.observed()
                original = self.policy()
                data = self.manifest.read_bytes()
                state = installer._unit_state
                queries = 0

                def query(name):
                    nonlocal queries
                    if name == self.timer:
                        queries += 1
                        if 3 <= queries < 3 + failures:
                            raise installer.InstallError("systemd timed out")
                    return state(name)

                with (mock.patch.object(installer, "_unit_state", query),
                      self.assertRaises(installer.InstallError)):
                    self.setup(python=self.old_python)
                self.assertEqual(queries, 4)
                self.assertEqual(self.manifest.read_bytes(), data)
                self.assertEqual(self.policy()["currentJob"], original["currentJob"])
                self.assertIn(self.timer, self.systemd.enabled & self.systemd.active)
                if failures == 1:
                    self.assertEqual(self.observed(), before)
                    continue
                self.assertIs(self.policy()["enabled"], False)
                self.assertEqual(self.policy()["blocked"]["code"],
                                 block["code"] if block else "INSTALL_TASK_UNVERIFIED")
                paused = self.observed()
                for service in (("activating", "123"), ("inactive", "123")):
                    self.systemd.services[self.service] = service
                    with self.assertRaisesRegex(installer.InstallError, "has not stopped"):
                        self.setup(python=self.old_python)
                    self.assertEqual(self.observed(), paused)
                self.systemd.services.clear()
                self.manifest.write_bytes(data + b"\n")
                with self.assertRaisesRegex(installer.InstallError, "original reservation"):
                    self.setup(python=self.old_python)
                self.manifest.write_bytes(data)
                self.systemd.active.discard(self.timer)
                with self.assertRaisesRegex(installer.InstallError, "expected state"):
                    self.setup(python=self.old_python)
                self.systemd.active.add(self.timer)
                self.assertEqual(self.observed(), paused)
                self.assertEqual(self.setup(python=self.old_python)["automaticUse"], "paused")
                self.assertEqual(self.policy()["blocked"], block)
                self.assertEqual(self.policy()["currentJob"], original["currentJob"])
                self.assertEqual(self.manifest.read_bytes(), data)

    def test_interruption_after_atomic_replace_restores_every_published_file(self) -> None:
        self.install_with_old_python(older_release=True)
        self.change_policy(enabled=True)
        before = self.observed()
        write = installer._atomic_write
        for target in (self.policy_path, self.layout.unit_dir / installer.MANAGER_SERVICE,
                       self.layout.unit_dir / installer.MANAGER_TIMER, self.layout.wrapper):
            with self.subTest(target=target.name):
                interrupted = False

                def interrupt(path, data, mode):
                    nonlocal interrupted
                    write(path, data, mode)
                    if path == target and not interrupted:
                        interrupted = True
                        raise KeyboardInterrupt

                with (mock.patch.object(installer, "_atomic_write", interrupt),
                      self.assertRaises(KeyboardInterrupt)):
                    self.setup()
                self.assertEqual(self.observed(), before)
        self.assertEqual(self.setup()["automaticUse"], "enabled")

    def test_confirmed_timer_change_is_not_a_query_failure(self) -> None:
        self.install_with_old_python()
        self.reserve()
        original = self.policy()
        state = installer._unit_state
        queries = 0

        def stop(name):
            nonlocal queries
            if name == self.timer:
                queries += 1
                if queries == 3:
                    self.systemd.active.discard(name)
            return state(name)

        with (mock.patch.object(installer, "_unit_state", stop),
              self.assertRaisesRegex(installer.InstallError, "changed.*paused and blocked")):
            self.setup(python=self.old_python)
        self.assertIs(self.policy()["enabled"], False)
        self.assertEqual(self.policy()["blocked"]["code"], "INSTALL_ROLLBACK_INCOMPLETE")
        self.assertEqual(self.policy()["currentJob"], original["currentJob"])
        self.assertNotIn(self.timer, self.systemd.active)
        self.assertFalse((self.layout.state / "install-verification.json").exists())

    def test_disarm_retirement_is_rechecked_after_bootstrap(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.remove_old_python()

        def start(runtime, layout, arguments):
            self.run_manager(runtime, layout, arguments)
            self.systemd.services[self.service] = ("activating", "32")

        with (mock.patch.object(installer, "_invoke_manager", start),
              self.assertRaisesRegex(installer.InstallError, "has not stopped")):
            self.setup(recovery.FLAG)
        self.assertIs(self.policy()["enabled"], False)
        self.assertEqual(json.loads(self.manifest.read_bytes())["state"], "DISARMED")
        self.assert_uses_python(self.old_python)
        self.assertNotIn(self.timer, self.systemd.enabled | self.systemd.active)

    def test_disarm_never_releases_the_controller_or_dispatch_locks(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.remove_old_python()

        def cancel(*args, **kwargs):
            self.assertTrue(self.locked)
            self.assertIs(self.policy()["enabled"], False)
            self.run_guard(*args, **kwargs)

        with (mock.patch.object(installer, "_installer_locks", self.locks),
              mock.patch.object(installer, "_invoke_guard_cli", cancel)):
            self.assertEqual(self.setup(recovery.FLAG)["automaticUse"], "paused")
        self.assertEqual(len(self.guard_calls), 1)

    def test_dispatch_evidence_appearing_during_update_survives_rollback_and_retry(self) -> None:
        self.install_with_old_python()
        self.reserve()
        reference = self.policy()["currentJob"]

        state = installer._unit_state
        queries = 0

        def publish(name):
            nonlocal queries
            result = state(name)
            if name == self.timer:
                queries += 1
            if name == self.timer and queries == 3:
                self.change_manifest("INDETERMINATE", phase="postDispatch", result="INDETERMINATE",
                                     failureCode="POST_DISPATCH_UNCONFIRMED",
                                     terminalAt="2026-01-01T00:00:00Z")
            return result

        with (mock.patch.object(installer, "_unit_state", publish),
              self.assertRaisesRegex(installer.InstallError, "paused and blocked")):
            self.setup(python=self.old_python)
        evidence = self.manifest.read_bytes()
        self.remove_old_python()
        self.assertEqual(self.setup(recovery.FLAG)["automaticUse"], "paused")
        self.assertEqual(self.manifest.read_bytes(), evidence)
        self.assertEqual(self.policy()["currentJob"], reference)
        self.assertEqual(self.policy()["blocked"]["code"], "INSTALL_ROLLBACK_INCOMPLETE")
        self.assertFalse(self.guard_calls)

    def test_interrupt_before_service_keeps_legacy_policy_then_retries_migration(self) -> None:
        self.install_with_old_python()
        self.reserve()
        self.change_manifest("FAILED", phase="preDispatch", result="FAILED",
                             failureCode="PRE_DISPATCH_CLI_VALIDATION",
                             terminalAt="2026-01-01T00:00:00Z")
        job = json.loads(self.manifest.read_bytes())
        self.manifest.write_text(json.dumps(dict(job, armed=False)), encoding="utf-8")
        self.systemd.enabled.discard(self.timer)
        self.systemd.active.discard(self.timer)
        before = self.observed()
        write = installer._atomic_write
        service = self.layout.unit_dir / installer.MANAGER_SERVICE

        def interrupt(path, data, mode):
            if path == service and data != service.read_bytes():
                self.assertIn("retiredPythonSha256", self.policy()["currentJob"])
                raise KeyboardInterrupt
            write(path, data, mode)

        with (mock.patch.object(installer, "_atomic_write", interrupt),
              self.assertRaises(KeyboardInterrupt)):
            self.setup()
        self.assertEqual(self.observed(), before)
        self.assertEqual(set(self.policy()["currentJob"]), {"jobId", "manifestPath"})
        self.assertEqual(self.setup()["automaticUse"], "enabled")
        self.assertIn("retiredPythonSha256", self.policy()["currentJob"])
        self.assert_uses_python(self.new_python)

    def test_process_exit_before_daemon_reload_checks_hashes_before_resuming(self) -> None:
        self.install_with_old_python(older_release=True)
        self.change_policy(enabled=True)
        service = self.layout.unit_dir / installer.MANAGER_SERVICE
        write = installer._atomic_write

        def exit_after_service(path, data, mode):
            write(path, data, mode)
            if path == service:
                self.systemd.reload_needed.add(path.name)
                raise SystemExit

        # Simulate process death: no Python cleanup code got to run.
        with (mock.patch.object(installer, "_rollback_normal_install"),
              mock.patch.object(installer, "_atomic_write", exit_after_service),
              self.assertRaises(SystemExit)):
            self.setup()
        staged = service.read_bytes()
        self.assertNotIn(installer.MANAGER_TIMER, self.systemd.active)
        self.systemd.calls.clear()
        service.write_bytes(staged + b"# changed\n")
        with self.assertRaisesRegex(installer.InstallError, "Refusing to reload"):
            self.setup()
        self.assertNotIn(("daemon-reload",), self.systemd.calls)
        service.write_bytes(staged)

        def discover(layout, requested):
            installer._validate_loaded_unit(service.name, service, staged)
            return self.npm

        with mock.patch.object(installer, "_select_npm", discover):
            self.assertEqual(self.setup()["automaticUse"], "enabled")
        self.assertIn(installer.MANAGER_TIMER, self.systemd.active)
        self.assertFalse((self.layout.state / "install-reload.json").exists())
        self.assert_uses_python(self.new_python)


if __name__ == "__main__":
    unittest.main()
