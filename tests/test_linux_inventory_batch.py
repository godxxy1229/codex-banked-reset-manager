"""Offline checks for previous Linux installations and manifest history."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock
import weakref

import codex_reset_guard as guard
import codex_reset_manager as manager
import install_linux as installer
from tests import test_manager as base


class PreviousReservationTests(unittest.TestCase):
    def setUp(self) -> None:
        home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(mock.patch.object(Path, "home", return_value=home))
        self.layout = installer._resolve_layout(home / "current")
        self.layout.unit_dir.mkdir(parents=True)
        self.old = home / "previous"
        self.backend = manager.LinuxServices(self.layout.root)
        self.backend._guard = guard
        self.timers = []
        self.calls = []
        self.change = lambda names, reply: None
        self.enterContext(mock.patch.object(guard, "_assert_supported_linux_host"))
        self.enterContext(mock.patch.object(manager.shutil, "which", return_value="systemctl"))
        self.enterContext(mock.patch.object(subprocess, "run", self.systemctl))

    def add_units(self, count, *, local=False):
        root = self.layout.root if local else self.old
        for i in range(len(self.timers), len(self.timers) + count):
            timer = f"codex-reset-consume-{i:012x}-{i:08x}.timer"
            path = root / "manifests" / f"managed-{i:08x}{'0' * 24}.json"
            service = (self.layout.unit_dir / timer).with_suffix(".service")
            service.write_text(
                f"ExecStart=python -I guard run --manifest {installer._unit_quote(path)} --live\n",
                encoding="utf-8",
            )
            self.timers.append(timer)

    def systemctl(self, command, **kwargs):
        self.assertEqual(command[:2], ["systemctl", "--user"])
        action, *args = command[2:]
        if action in ("list-unit-files", "list-units"):
            self.calls.append((action, 0))
            files = "".join(f"{name} disabled enabled\n" for name in self.timers)
            return subprocess.CompletedProcess(command, 0, files if action == "list-unit-files" else "", "")
        self.assertEqual(action, "show")
        names = [arg for arg in args if arg.endswith((".timer", ".service"))]
        self.assertTrue(1 <= len(names) <= 64)
        self.assertEqual(len(names), len(set(names)))
        self.calls.append((Path(names[0]).suffix, len(names)))
        fields = [arg.partition("=")[2] for arg in args if arg.startswith("--property=")]
        blocks = []
        for name in reversed(names):
            row = dict(Id=name, LoadState="loaded", UnitFileState="disabled", ActiveState="inactive", MainPID="0")
            blocks.append("\n".join(f"{key}={row[key]}" for key in reversed(fields)))
        reply = subprocess.CompletedProcess(command, 0, "\n\n".join(blocks) + "\n", "")
        self.change(names, reply)
        return reply

    def check_manager(self):
        tasks = [manager.ScheduledTask(name, False) for name in self.timers]
        self.backend.check_other_reservations(self.layout.root, tasks)

    def check_installer(self):
        installer._check_other_reservations(self.layout)

    def change_output(self, suffix, transform, *, size=None):
        def change(names, reply):
            if names[0].endswith(suffix) and (size is None or len(names) == size):
                reply.stdout = transform(reply.stdout)

        self.change = change

    def assert_both_blocked(self):
        with self.assertRaisesRegex(manager.ManagerError, "TASK_INVENTORY_MISMATCH"):
            self.check_manager()
        with self.assertRaises(installer.InstallError):
            self.check_installer()

    def test_only_previous_installations_need_extra_queries(self):
        self.add_units(1, local=True)
        self.check_manager()
        self.check_installer()
        self.assertEqual(self.calls, [])

    def test_500_units_are_bounded_and_match_by_id_in_reverse_order(self):
        self.add_units(500)
        sizes = [64] * 7 + [52]
        manager.Controller(self.layout.root, services=self.backend)._validate_task_inventory([])
        self.assertEqual(self.calls, [("list-unit-files", 0), ("list-units", 0)]
                         + [(kind, n) for kind in (".timer", ".service") for n in sizes])
        self.calls.clear()
        self.check_installer()
        self.assertEqual(self.calls, [(kind, n) for n in sizes for kind in (".timer", ".service")])

    def test_last_singleton_must_also_be_loaded_and_stopped(self):
        self.add_units(65)
        for original, replacement in (
            ("LoadState=loaded", "LoadState=not-found"),
            ("LoadState=loaded\n", ""),
            ("ActiveState=inactive", "ActiveState=activating"),
            ("MainPID=0", "MainPID=42"),
            ("Id=", "Id=other-"),
        ):
            with self.subTest(original=original, replacement=replacement):
                self.change_output(".service", lambda s: s.replace(original, replacement), size=1)
                self.assert_both_blocked()

    def test_bad_service_batch_never_falls_back_to_individual_queries(self):
        self.add_units(2)
        for fault in (
            lambda s: s.split("\n\n")[0],
            lambda s: s + "\n" + s,
            lambda s: "\n\n".join([s.split("\n\n")[0]] * 2),
            lambda s: s.replace("Id=", "Id=other-", 1),
            lambda s: s.replace("MainPID=0", "MainPID=0\nMainPID=0", 1),
            lambda s: s.replace("MainPID=0\n", "", 1),
            lambda s: s.replace("LoadState=loaded", "LoadState=not-found", 1),
            lambda s: s.replace("LoadState=loaded\n", "", 1),
            lambda s: s.replace("ActiveState=inactive", "ActiveState=active", 1),
            lambda s: s.replace("MainPID=0", "MainPID=1", 1),
        ):
            with self.subTest(fault=fault):
                self.calls.clear()
                self.change_output(".service", fault)
                self.assert_both_blocked()
                self.assertEqual(self.calls, [(".service", 2), (".timer", 2), (".service", 2)])

    def test_partial_service_reply_blocks_local_timer_repair(self):
        self.add_units(2)
        self.change_output(".service", lambda s: s.split("\n\n")[0])
        tasks = [manager.ScheduledTask(name, False) for name in self.timers]
        tasks.append(manager.ScheduledTask("codex-reset-consume-aaaaaaaaaaaa-bbbbbbbb.timer", True))
        with (mock.patch.object(self.backend, "consume_tasks", return_value=tasks),
              mock.patch.object(self.backend, "disable_task") as disable,
              self.assertRaisesRegex(manager.ManagerError, "TASK_INVENTORY_MISMATCH")):
            manager.Controller(self.layout.root, services=self.backend)._validate_task_inventory([])
        disable.assert_not_called()

    def test_timer_must_be_loaded_disabled_and_inactive_before_service_check(self):
        self.add_units(2)
        for before, after in (("loaded", "not-found"), ("disabled", "enabled"), ("inactive", "active"),
                              ("Id=", "Id=other-"), ("LoadState=loaded\n", "")):
            with self.subTest(after=after):
                self.change_output(".timer", lambda s: s.replace(before, after))
                with self.assertRaisesRegex(manager.ManagerError, "TASK_ENUMERATION_FAILED"):
                    self.backend.consume_tasks()
                self.calls.clear()
                with self.assertRaises(installer.InstallError):
                    self.check_installer()
                self.assertEqual(self.calls, [(".timer", 2)])

    def test_legacy_guard_still_checks_each_service_and_its_load_state(self):
        self.add_units(2)
        self.backend._guard = SimpleNamespace(_systemd_show=guard._systemd_show)
        self.check_manager()
        self.assertEqual(self.calls, [(".service", 1)] * 2)
        for before, after in (("loaded", "not-found"), ("inactive", "active")):
            self.change_output(".service", lambda s: s.replace(before, after))
            with self.assertRaisesRegex(manager.ManagerError, "TASK_INVENTORY_MISMATCH"):
                self.check_manager()

    def test_only_unanswered_bus_failures_are_retried(self):
        self.add_units(2)
        bus = "Failed to connect to bus: Connection refused"
        for output, code in (("", 1), ("partial", 1), ("partial", 0)):
            def change(names, reply):
                if names[0].endswith(".service"):
                    reply.stdout, reply.returncode, reply.stderr = output, code, bus

            self.change = change
            self.calls.clear()
            retry = not output
            expected = "TASK_QUERY_BUS_UNAVAILABLE" if retry else "TASK_INVENTORY_MISMATCH"
            with (self.subTest(output=output, code=code), mock.patch.object(manager.time, "sleep") as wait,
                  self.assertRaisesRegex(manager.ManagerError, expected)):
                self.check_manager()
            self.assertEqual(wait.call_count, 2 if retry else 0)
            self.assertEqual(len(self.calls), 3 if retry else 1)
            with self.assertRaises(installer.InstallError):
                self.check_installer()

    def test_stopped_service_alone_cannot_prove_consent_was_revoked(self):
        self.add_units(2)
        self.change_output(".service", lambda s: s.replace("inactive", "failed"))
        row = dict(base.credit("old", base.NOW + 3600), creditIdSha256="000000000001" + "0" * 52)
        job_id = "00000001" + "0" * 24
        path = base.write_manifest(self.old, row, schema=2, job_id=job_id, suffix=f"managed-{job_id}")
        record = json.loads(path.read_bytes())
        record["task"]["name"] = self.timers[-1]
        path.write_text(json.dumps(record), encoding="utf-8")
        self.assert_both_blocked()
        base.set_terminal(path, "DISARMED")
        self.check_manager()
        self.check_installer()
        record = json.loads(path.read_bytes())
        record["armed"] = True
        path.write_text(json.dumps(record), encoding="utf-8")
        self.assert_both_blocked()


class ManifestHistoryTests(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.layout = SimpleNamespace(manifests=root / "manifests", unit_dir=root / "units")
        self.layout.manifests.mkdir()
        self.layout.unit_dir.mkdir()

    def test_absent_directories_are_allowed_on_first_run(self):
        root = self.layout.manifests.parent / "first"
        layout = SimpleNamespace(manifests=root / "manifests", unit_dir=root / "units")
        self.assertEqual(manager.Controller(root, services=base.FakeServices(root, []))._jobs(), [])
        self.assertFalse(installer._has_nonterminal_manifest(layout))
        installer._check_other_reservations(layout)

    def test_listing_failure_is_never_an_empty_inventory(self):
        root = self.layout.manifests.parent
        services = base.FakeServices(root, [base.credit("later", base.NOW + 5000)])
        controller = manager.Controller(root, services=services, now=lambda: base.NOW)
        base.write_manifest(root, base.credit("active", base.NOW + 3600), schema=2)
        self.assertTrue(installer._has_nonterminal_manifest(self.layout))
        for failure in (PermissionError, OSError, FileNotFoundError):
            # The directories exist at the first check. Even disappearance
            # during enumeration must not look like a clean first install.
            with self.subTest(failure=failure), mock.patch.object(os, "listdir", side_effect=failure):
                with self.assertRaisesRegex(manager.ManagerError, "MANIFESTS_UNREADABLE"):
                    controller._jobs()
                with self.assertRaisesRegex(installer.InstallError, "Cannot list"):
                    installer._has_nonterminal_manifest(self.layout)
                with self.assertRaisesRegex(installer.InstallError, "Cannot list"):
                    installer._check_other_reservations(self.layout)
                controller.enable()
                self.assertEqual(controller._load_policy()["blocked"]["code"], "MANIFESTS_UNREADABLE")
                self.assertEqual((services.created, services.disarmed, services.cli_validations), (0, [], 0))
        self.assertEqual(len(controller._jobs()), 1)

    def test_sorted_scan_does_not_retain_decoded_history(self):
        class Record(dict):
            pass

        paths = [self.layout.manifests / f"{i:03d}.json" for i in range(100)]
        live = weakref.WeakValueDictionary()
        reads = []

        def read(path, *args, **kwargs):
            reads.append(path)
            record = Record(state="SUCCEEDED")
            live[path] = record
            self.assertLessEqual(len(live), 3)
            return record

        # No canonical path is consumed for unreferenced, completed jobs.
        # Resolving each one repeats the same directory walk on large histories.
        with (mock.patch.object(os, "listdir", lambda *_: [p.name for p in reversed(paths)]),
              mock.patch.object(installer, "_read_json", read),
              mock.patch.object(type(paths[0]), "resolve", side_effect=AssertionError("unused path"))):
            self.assertFalse(installer._has_nonterminal_manifest(self.layout))
            self.assertIsNone(installer._tracked_one_shot(self.layout, None))
        self.assertEqual(reads, paths * 2)

    def test_last_error_precedes_any_earlier_active_jobs(self):
        last = self.layout.manifests / "z.json"
        valid = b'{"state":"DISARMED"}'.ljust(installer.MANIFEST_MAX_BYTES)
        last.write_bytes(valid)
        self.assertFalse(installer._has_nonterminal_manifest(self.layout))
        for name in ("a.json", "b.json"):
            (self.layout.manifests / name).write_bytes(b'{"state":"ARMED"}')
        self.assertTrue(installer._has_nonterminal_manifest(self.layout))
        with self.assertRaisesRegex(installer.InstallError, "More than one"):
            installer._tracked_one_shot(self.layout, None)
        for data in (valid + b" ", b"{", b'{"state":"\xff"}', b'{"state":false}'):
            last.write_bytes(data)
            with self.subTest(size=len(data)):
                with self.assertRaisesRegex(installer.InstallError, "z.json"):
                    installer._has_nonterminal_manifest(self.layout)
                with self.assertRaisesRegex(installer.InstallError, "z.json"):
                    installer._tracked_one_shot(self.layout, None)

    def test_active_job_takes_priority_over_referenced_terminal_job(self):
        timer = "codex-reset-consume-0123456789ab-01234567.timer"
        (self.layout.unit_dir / timer).with_suffix(".service").touch()
        current = self.layout.manifests / "a.json"
        record = dict(state="DISARMED", jobId="previous", task={"name": timer})
        current.write_text(json.dumps(record), encoding="utf-8")
        ref = dict(jobId="previous", manifestPath=str(current))
        # The same ID in another file must not be enough to select that file.
        (self.layout.manifests / "b.json").write_text(json.dumps(record), encoding="utf-8")
        self.layout.manifests = self.layout.unit_dir / ".." / "manifests"
        self.assertEqual(installer._tracked_one_shot(self.layout, ref)[0], current)
        with self.assertRaisesRegex(installer.InstallError, "missing or changed"):
            installer._tracked_one_shot(self.layout, dict(ref, jobId="changed"))
        active = current.with_name("z.json")
        active.write_text(json.dumps(dict(record, state="WAITING", jobId="next")), encoding="utf-8")
        self.assertTrue(installer._has_nonterminal_manifest(self.layout))
        self.assertEqual(installer._tracked_one_shot(self.layout, ref)[0], active)
