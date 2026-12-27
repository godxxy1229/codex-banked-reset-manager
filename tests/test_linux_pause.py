"""Offline Linux pause tests at the actual JSONL write boundary."""

from __future__ import annotations

import contextlib
import json
import os
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager
from tests import test_linux_dispatch_retry as live
from tests import test_manager as base
from tests.test_linux_status_reason import LinuxFake


def controller(root, clock):
    services = LinuxFake(root, [base.credit("next", live.EXPIRY + 18_000)])
    # A timer can be stopped while its service still owns the manifest.
    # Model timer state separately from the guard's terminal audit record.
    disabled = set()
    inventory = services.consume_tasks

    def disarm(job):
        guard._disarm(job.path)
        disabled.add(job.task_name)

    services.disarm = disarm
    services.consume_tasks = lambda: [
        manager.ScheduledTask(task.name, task.enabled and task.name not in disabled)
        for task in inventory()
    ]
    return manager.Controller(root, services=services, now=clock.now)


def pause_child(root: str) -> None:
    with (mock.patch.object(sys, "platform", "linux"),
          mock.patch.object(guard, "_is_linux", return_value=True),
          mock.patch.object(guard, "_disable_task_best_effort", return_value=True)):
        controller(Path(root), live.Clock(live.PROCESS)).pause()


class LinuxPauseTests(live.LinuxRunCase):
    def setUp(self) -> None:
        super().setUp()
        for patcher in (mock.patch.object(sys, "platform", "linux"),
                        mock.patch.object(base, "ACCOUNT_HASH", guard.hash_account_email(live.EMAIL))):
            patcher.start()
            self.addCleanup(patcher.stop)
        (self.root / "installers").mkdir()
        (self.root / "installers" / "install_linux-test.py").write_text("# fake", encoding="ascii")
        self.clock = live.Clock(live.PROCESS)
        self.controller = controller(self.root, self.clock)
        job = manager._read_job(self.path)
        policy = manager._default_policy(live.TRIGGER)
        policy.update(enabled=True, accountEmailSha256=job.account_sha256,
                      currentJob=self.controller._current_ref(job))
        self.controller._save_policy(policy)
        self.marker = guard._cancel_path(self.path)
        self.writes = []

    def assert_one_successor(self) -> None:
        self.clock.value = live.EXPIRY + 1
        for operation in (self.controller.enable, self.controller.sync, self.controller.enable):
            status = operation()
            self.assertIsNone(status["blockedCode"])
            self.assertEqual(status["reservationStatus"], "scheduled")
            reference = self.controller._load_policy()["currentJob"]
            job = manager._read_job(Path(reference["manifestPath"]))
            self.assertEqual(job.credit_sha256, guard.sha256_text("next"))
            self.assertEqual(self.controller.services.created, 1)

    def pause_in_child(self) -> None:
        subprocess.run(
            [sys.executable, "-B", "-c",
             "import sys; from tests.test_linux_pause import pause_child; pause_child(sys.argv[1])",
             str(self.root)], cwd=live.ROOT, check=True, timeout=15,
        )
        self.assertFalse(self.controller._load_policy()["enabled"])
        self.assertTrue(self.marker.is_file())

    def run_pipe(self, before_write, first_reply=live.RESET, after_flush=None):
        """Keep account reads fake, but send consume through AppServerTransport and an OS pipe."""
        server = live.Server()
        read = server.request
        wire = guard.AppServerTransport(self.root / "unused", self.root)
        inner = wire._write_lock

        @contextlib.contextmanager
        def local_lock():
            with inner:
                before_write(len(self.writes))
                yield
            if after_flush is not None:
                after_flush()
            wire._pending[request_id].put(reply)

        def request(method, *args, **kwargs):
            if method == guard.CONSUME_METHOD:
                wire._write_lock = local_lock()
                return wire.request(method, *args, **kwargs)
            return read(method, *args, **kwargs)

        def write(line):
            self.assert_write_locked()
            return writer.write(line)

        def flush():
            nonlocal reply, request_id
            self.assert_write_locked()
            writer.flush()
            item = json.loads(reader.readline())
            request_id = item["id"]
            self.assertEqual(item["method"], guard.CONSUME_METHOD)
            self.assertEqual(self.outcome()[:2], ("INDETERMINATE", "postDispatch"))
            self.writes.append(item["params"])
            reply = first_reply if len(self.writes) == 1 else live.RESET
            if not isinstance(reply, Exception):
                reply = {"id": item["id"], "result": reply}

        request_id = reply = None
        rfd, wfd = os.pipe()
        with os.fdopen(rfd, "r") as reader, os.fdopen(wfd, "w") as writer:
            server.request = request
            wire.process = SimpleNamespace(stdin=SimpleNamespace(write=write, flush=flush))
            try:
                return self.run_live(server, self.clock)
            finally:
                self.assertFalse(wire._pending)

    def assert_write_locked(self) -> None:
        with self.assertRaisesRegex(manager.ManagerError, "BUSY"):
            with manager.FileLock(self.root / "state" / "consume.lock", busy_code="BUSY"):
                self.fail("consume.lock is not held")

    def test_pause_checks_for_enabled_timers_from_another_installation(self) -> None:
        other = manager.ScheduledTask("codex-reset-consume-previous.timer", True)
        self.controller.services.extra_tasks.append(other)
        with mock.patch.object(guard, "_disable_task_best_effort", return_value=True):
            result = self.controller.pause()
        self.assertEqual(result["automation"], "attention")
        self.assertEqual(result["blockedCode"], "TASK_INVENTORY_MISMATCH")
        self.assertFalse(self.controller._load_policy()["enabled"])
        self.assertEqual(self.controller.services.extra_tasks, [other])
        self.assertTrue(self.marker.exists())

    def test_pause_does_not_claim_success_without_a_timer_reply(self) -> None:
        with (mock.patch.object(guard, "_disable_task_best_effort", return_value=True),
              mock.patch.object(self.controller.services, "consume_tasks",
                                side_effect=manager.ManagerError(manager.TASK_QUERY_TIMEOUT))):
            result = self.controller.pause()
        self.assertEqual(result["automation"], "attention")
        self.assertEqual(result["blockedCode"], manager.TASK_QUERY_TIMEOUT)
        self.assertFalse(self.controller._load_policy()["enabled"])

    def test_pause_waits_for_a_sync_lock_only_before_writing(self) -> None:
        busy = manager.ManagerError("CONTROLLER_BUSY")
        busy.__cause__ = BlockingIOError()
        lock = self.controller._controller_lock()
        with (mock.patch.object(self.controller, "_controller_lock", side_effect=[busy, lock]) as get,
              mock.patch.object(manager.time, "sleep") as wait,
              mock.patch.object(guard, "_disable_task_best_effort", return_value=True),
              mock.patch.object(self.controller, "_publish_pause", wraps=self.controller._publish_pause) as write):
            result = self.controller.pause()
        self.assertEqual(get.call_count, 2)
        wait.assert_called_once()
        write.assert_called_once()
        self.assertEqual(result["automation"], "paused")

    def test_pause_timeout_keeps_existing_consent_and_reports_busy(self) -> None:
        busy = manager.ManagerError("CONTROLLER_BUSY")
        busy.__cause__ = BlockingIOError()
        with (mock.patch.object(self.controller, "_controller_lock", side_effect=busy),
              mock.patch.object(manager.time, "monotonic", side_effect=[100, 101, 105]),
              mock.patch.object(manager.time, "sleep") as wait,
              self.assertRaisesRegex(manager.ManagerError, "CONTROLLER_BUSY")):
            self.controller.pause()
        wait.assert_called_once()
        self.assertTrue(self.controller._load_policy()["enabled"])
        self.assertFalse(self.marker.exists())

    def test_pause_can_finish_before_reply_and_success_is_preserved(self) -> None:
        result = self.run_pipe(lambda _: None, after_flush=self.pause_in_child)
        self.assertEqual(len(self.writes), 1)
        self.assertEqual(result.state, "SUCCEEDED")
        self.assertEqual(self.outcome(), ("SUCCEEDED", "postDispatch", None))
        status = self.controller.bootstrap_status()
        self.assertFalse(status["enabled"])
        self.assertEqual(status["lastResult"]["state"], "SUCCEEDED")

    def test_pause_publishes_cancellation_and_consent_under_the_write_lock(self) -> None:
        writes = []
        save = manager._atomic_json

        def observe(path, value):
            if len(writes) < 2:
                self.assert_write_locked()
                writes.append(path)
            return save(path, value)

        with mock.patch.object(manager, "_atomic_json", side_effect=observe):
            self.controller.pause()
        self.assertEqual(writes, [self.marker, self.controller.policy_path])

    def run_task_pause(self, when, change=None):
        """Exercise the real loaded-unit and live identity checks without systemd."""
        timer = self.root / self.manifest()["task"]["name"]
        service = timer.with_suffix(".service")
        seen = []
        server = live.Server()
        binding = guard._check_manager_binding

        def check_binding(*args, **kwargs):
            if when == "before" and not self.marker.exists():
                self.controller.pause()
            return binding(*args, **kwargs)

        def show(name, properties):
            seen.append(name)
            if name == timer.name and when == "during":
                self.controller.pause()
                if change == "marker":
                    marker = guard._load_json(self.marker)
                    marker["jobId"] = "00000000-0000-4000-8000-000000000000"
                    guard._atomic_write_json(self.marker, marker)
                if change in {"enabled", "another job", "blocked"}:
                    policy = self.controller._load_policy()
                    if change == "enabled":
                        policy["enabled"] = True
                    elif change == "another job":
                        policy["currentJob"] = None
                    else:
                        policy["blocked"] = {"code": "TASK_CONTRACT_INVALID", "atUtc": live.utc(live.PROCESS)}
                    guard._atomic_write_json(self.controller.policy_path, policy)
            row = dict(LoadState="loaded", FragmentPath=str(self.root / name),
                       NeedDaemonReload="no", DropInPaths="")
            if name == timer.name:
                disabled = when == "during"
                row.update(UnitFileState="disabled" if disabled else "enabled",
                           ActiveState="inactive" if disabled else "active",
                           SubState="dead" if disabled else "running",
                           LastTriggerUSec=guard._systemd_utc_timestamp(live.TRIGGER),
                           NextElapseUSecRealtime="", NextElapseUSecMonotonic="infinity")
                if change == "timer":
                    row["DropInPaths"] = "unexpected.conf"
            else:
                self.assertEqual(name, service.name)
                if change == "read":
                    raise guard.GuardError("independent systemd read failure")
                if change == "timeout":
                    raise guard.SystemdQueryTimeoutError("independent systemd timeout")
                row.update(UnitFileState="static", ActiveState="activating",
                           MainPID=str(os.getpid()), InvocationID="c" * 32)
                if change in {"MainPID", "InvocationID", "FragmentPath", "UnitFileState"}:
                    row[change] = "changed"
            return {key: row[key] for key in properties}

        def verify(*args):
            guard._validate_live_scheduled_task_contract(*args)
            if when == "after":
                self.controller.pause()

        with (mock.patch.object(guard, "_validate_systemd_task_files", return_value=(timer, service, None)),
              mock.patch.object(guard, "_systemd_show", side_effect=show),
              mock.patch.object(guard, "_check_manager_binding", side_effect=check_binding),
              mock.patch.object(server, "start", side_effect=AssertionError("unexpected server start"))):
            try:
                result = self.run_live(server, self.clock, task_verifier=verify)
            finally:
                self.assertEqual((server.connections, server.consumed), (0, []))
        self.assertEqual(seen, [] if when == "before" else [timer.name, service.name])
        self.assertEqual(result.state, "DISARMED")
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", guard.FAILURE_USER_CANCELLED))
        self.assert_one_successor()

    def test_pause_before_task_check_skips_server_and_resumes_once(self) -> None:
        self.run_task_pause("before")

    def test_pause_during_task_check_skips_server_and_resumes_once(self) -> None:
        self.run_task_pause("during")

    def test_pause_after_task_check_skips_server_and_resumes_once(self) -> None:
        self.run_task_pause("after")

    def test_disabled_timer_cannot_hide_independent_changes(self) -> None:
        original = self.controller._load_policy()
        for change in ("marker", "enabled", "another job", "blocked", "timer", "MainPID",
                       "InvocationID", "FragmentPath", "UnitFileState", "read", "timeout"):
            with self.subTest(change=change):
                self.path = live.write_job(self.root)
                self.marker.unlink(missing_ok=True)
                self.controller._save_policy(original)
                with self.assertRaises(guard.SafetyCheckError):
                    self.run_task_pause("during", change)
                failure = (guard.FAILURE_PRE_DISPATCH_TASK_QUERY if change == "timeout"
                           else guard.FAILURE_PRE_DISPATCH_TASK)
                self.assertEqual(self.outcome(), ("FAILED", "preDispatch", failure))

    def test_cancelled_job_cannot_advance_without_evidence_or_retirement(self) -> None:
        self.run_pipe(lambda _: self.controller.pause())
        self.clock.value = live.EXPIRY + 1
        with mock.patch.object(self.controller.services, "verify_retired",
                               side_effect=manager.ManagerError("DISARM_FAILED")):
            self.assertEqual(self.controller.enable()["blockedCode"], "DISARM_FAILED")
        self.marker.write_text("{}", encoding="ascii")
        self.assertEqual(self.controller.enable()["blockedCode"], "DISARM_FAILED")
        self.assertEqual(self.controller.services.created, 0)

    def test_normal_replay_uses_one_key(self) -> None:
        result = self.run_pipe(lambda _: None, live.network_down())
        self.assertEqual(result.state, "SUCCEEDED")
        self.assertEqual(len(self.writes), 2)
        self.assertEqual(self.writes[0], self.writes[1])

    def test_pause_before_nothing_to_reset_retry_preserves_first_reply(self) -> None:
        result = self.run_pipe(lambda n: n == 1 and self.controller.pause(),
                               {"outcome": "nothingToReset"})
        self.assertEqual(len(self.writes), 1)
        self.assertEqual((result.state, result.outcome), ("NO_ACTION", "nothingToReset"))
        self.assertEqual(self.outcome(), ("NO_ACTION", "postDispatch", guard.FAILURE_POST_DISPATCH_NOTHING))
        self.assertEqual(self.controller.enable()["reservationStatus"], "waiting")
        self.assert_one_successor()

    def test_pause_during_retry_ends_wait_even_after_a_two_hour_rollback(self) -> None:
        original = self.controller._load_policy()
        for prior, expected in (({"outcome": "nothingToReset"}, guard.FAILURE_POST_DISPATCH_NOTHING),
                                (live.network_down(), guard.FAILURE_POST_DISPATCH_TRANSPORT)):
            with self.subTest(code=expected):
                self.path = live.write_job(self.root)
                self.marker.unlink(missing_ok=True)
                self.clock.value = live.PROCESS
                self.clock.sleeps.clear()
                self.controller._save_policy(original)
                server = live.Server([prior, live.RESET])

                def pause(count):
                    if count == 1:
                        self.clock.value -= 7200
                        self.controller.pause()

                self.clock.on_sleep = pause
                result = self.run_live(server, self.clock)
                self.assertEqual(result.state, "INDETERMINATE" if isinstance(prior, Exception) else "NO_ACTION")
                self.assertEqual(self.outcome()[1:], ("postDispatch", expected))
                self.assertEqual(len(server.consumed), 1)
                self.assertLessEqual(self.clock.monotonic(), 1)
                with guard.DispatchLock(self.path):
                    pass

    def test_disabled_consent_alone_is_not_proof_of_cancellation(self) -> None:
        def revoke(_):
            policy = self.controller._load_policy()
            policy["enabled"] = False
            self.controller._save_policy(policy)

        with self.assertRaises(guard.GuardError):
            self.run_pipe(revoke)
        self.assertEqual(self.writes, [])
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", guard.FAILURE_PRE_DISPATCH_GUARD))

    def test_clock_can_cross_cutoff_waiting_to_write(self) -> None:
        result = self.run_pipe(lambda _: setattr(self.clock, "value", live.CUTOFF))
        self.assertEqual(result.state, "NO_ACTION")
        self.assertEqual(self.outcome(), ("NO_ACTION", "preDispatch", guard.FAILURE_PRE_DISPATCH_CUTOFF))
        self.assertEqual(self.writes, [])

    def test_serialized_request_at_the_last_50ms(self) -> None:
        for delay in (49, 50, 51):
            with self.subTest(milliseconds=delay):
                self.path = live.write_job(self.root)
                self.clock.value = live.CUTOFF - 0.050
                self.writes.clear()
                self.run_pipe(lambda _: setattr(self.clock, "value", live.CUTOFF + (delay - 50) / 1000))
                self.assertEqual(len(self.writes), int(delay < 50))
                if delay >= 50:
                    self.assertEqual(self.outcome(), ("NO_ACTION", "preDispatch",
                                                      guard.FAILURE_PRE_DISPATCH_CUTOFF))

    def test_cutoff_during_replay_leaves_only_one_write(self) -> None:
        result = self.run_pipe(lambda n: n == 1 and setattr(self.clock, "value", live.CUTOFF),
                               live.network_down())
        self.assertEqual(len(self.writes), 1)
        self.assertEqual(result.state, "INDETERMINATE")

    def test_pause_between_crash_record_and_request_is_still_pre_dispatch(self) -> None:
        update = guard._update_manifest_state

        def pause_after_record(path, job, state, **kwargs):
            update(path, job, state, **kwargs)
            if state == "INDETERMINATE":
                self.controller.pause()

        with mock.patch.object(guard, "_update_manifest_state", side_effect=pause_after_record):
            self.run_pipe(lambda _: None)
        self.assertEqual(self.writes, [])
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))

    def test_cancellation_alone_stops_the_first_write(self) -> None:
        result = self.run_pipe(lambda _: guard._request_cancellation(self.path, self.manifest()))
        self.assertEqual(result.state, "DISARMED")
        self.assertEqual(self.writes, [])
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))

    def test_invalid_marker_cannot_create_a_user_cancellation(self) -> None:
        self.marker.write_text("{}", encoding="ascii")
        server = live.Server()
        with self.assertRaises(guard.GuardError):
            self.run_live(server, self.clock)
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", guard.FAILURE_PRE_DISPATCH_GUARD))
        self.assertEqual(server.consumed, [])

    def test_real_read_error_during_pause_stays_blocked(self) -> None:
        server = live.Server()
        read = server.request

        def request(method, *args, **kwargs):
            if method == "account/rateLimits/read":
                self.controller.pause()
                raise guard.GuardError("read failed independently")
            return read(method, *args, **kwargs)

        server.request = request
        with self.assertRaisesRegex(guard.GuardError, "independently"):
            self.run_live(server, self.clock)
        self.assertEqual(server.consumed, [])
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", guard.FAILURE_PRE_DISPATCH_GUARD))
        self.clock.value = live.EXPIRY + 1
        self.assertEqual(self.controller.enable()["blockedCode"], guard.FAILURE_PRE_DISPATCH_GUARD)
        self.assertEqual(self.controller.services.created, 0)

    def test_pause_in_another_process_before_first_write(self) -> None:
        result = self.run_pipe(lambda _: self.pause_in_child())
        self.assertEqual(self.writes, [])
        self.assertEqual(result.state, "DISARMED")
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))
        self.assert_one_successor()

    def test_pause_in_another_process_before_replay(self) -> None:
        result = self.run_pipe(lambda n: n == 1 and self.pause_in_child(), live.network_down())
        self.assertEqual(len(self.writes), 1)
        self.assertEqual(result.state, "INDETERMINATE")
        self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                          guard.FAILURE_POST_DISPATCH_TRANSPORT))
        self.assertEqual(self.controller.enable()["reservationStatus"], "waiting")
        self.assertEqual(self.controller.services.created, 0)

    def test_pause_during_list_read_and_resume(self) -> None:
        server = live.Server()
        read = server.request

        def request(method, *args, **kwargs):
            if method == "account/rateLimits/read":
                self.controller.pause()
            return read(method, *args, **kwargs)

        server.request = request
        self.assertEqual(self.run_live(server, self.clock).state, "DISARMED")
        self.assertEqual(server.consumed, [])
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))
        self.assert_one_successor()

    def test_pause_during_close_preserves_proven_removal_and_suppresses_schedule(self) -> None:
        data = json.loads(self.path.read_bytes())
        timer = "codex-reset-consume-{}-{}.timer".format(
            data["target"]["creditIdSha256"][:12], data["jobId"][:8])
        data["task"]["name"] = timer
        self.path.write_text(json.dumps(data), encoding="utf-8")
        server = live.Server(rates=[live.rates(present=False)])
        statuses = []
        server.close = lambda: statuses.append(self.controller.pause())
        with self.assertRaises(guard.GuardError):
            self.run_live(server, self.clock)
        self.assertEqual(server.consumed, [])
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", manager.REMOVED_BEFORE_DISPATCH))
        self.assertEqual(len(statuses), 1)
        cancelled, = statuses
        self.assertEqual(cancelled["reservationStatus"], "cancelling")
        self.assertIsNone(cancelled["nextProcessAtUtc"])
        self.assertNotIn("Automatic use scheduled", manager._human_status(cancelled))
        self.assertIn("Cancellation requested", manager._human_status(cancelled))
        original = self.marker.read_bytes()
        for invalid in ({}, {**json.loads(original), "jobId": "0" * 32}):
            self.marker.write_text(json.dumps(invalid), encoding="utf-8")
            self.assertEqual(self.controller.enable()["blockedCode"], "TASK_CONTRACT_INVALID")
            self.assertEqual(self.controller.services.created, 0)
        self.marker.write_bytes(original)
        with mock.patch.object(self.controller.services, "verify_retired",
                               side_effect=manager.ManagerError("DISARM_FAILED")):
            self.assertEqual(self.controller.enable()["blockedCode"], "DISARM_FAILED")
            self.assertEqual(self.controller.services.created, 0)
        self.assert_one_successor()
        entry, = self.controller._load_policy()["quarantine"]
        self.assertEqual(entry["reason"], manager.REMOVED_BEFORE_DISPATCH)

    def test_foreign_service_must_stop_and_lose_consent_even_with_disabled_timer(self) -> None:
        service = self.controller.services
        previous = self.root / "other"
        path = live.write_job(previous)
        job = manager._read_job(path)
        timer = f"codex-reset-consume-{job.credit_sha256[:12]}-{job.job_id[:8]}.timer"
        data = json.loads(path.read_bytes())
        data["task"]["name"] = timer
        path.write_text(json.dumps(data), encoding="utf-8")
        directory = self.root / ".config/systemd/user"
        directory.mkdir(parents=True)
        unit = (directory / timer).with_suffix(".service")
        unit.write_text(f'ExecStart="python" "-I" "guard" "run" "--manifest" "{path}" "--live"\n',
                        encoding="utf-8")
        original = path.read_bytes()
        service.extra_tasks.append(manager.ScheduledTask(timer, False))
        record = {"Id": unit.name, "LoadState": "loaded", "ActiveState": "activating", "MainPID": "123"}
        with (mock.patch.object(Path, "home", return_value=self.root),
              mock.patch.object(service, "_guard_module", return_value=guard),
              mock.patch.object(guard, "_systemd_show", return_value=record),
              mock.patch.object(guard, "_disable_task_best_effort", return_value=True)):
            for activity, pid in (("activating", "123"), ("inactive", "0")):
                record.update(ActiveState=activity, MainPID=pid)
                self.assertEqual(self.controller.pause()["blockedCode"], "TASK_INVENTORY_MISMATCH")
                self.assertEqual(path.read_bytes(), original)
                self.assertFalse(guard._cancel_path(path).exists())
            base.set_terminal(path, "DISARMED", failure_code="USER_CANCELLED")
            record.update(ActiveState="active", MainPID="123")
            self.assertEqual(self.controller.pause()["blockedCode"], "TASK_INVENTORY_MISMATCH")
            record.update(ActiveState="inactive", MainPID="0")
            self.assertEqual(self.controller.pause()["automation"], "paused")

    def test_pause_after_removed_keeps_evidence_and_resumes_once(self) -> None:
        server = live.Server(rates=[live.rates(present=False)])
        with self.assertRaises(guard.GuardError):
            self.run_live(server, self.clock)
        self.controller.pause()
        self.assertEqual(server.consumed, [])
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", manager.REMOVED_BEFORE_DISPATCH))
        self.assertEqual(self.controller._load_policy()["lastResult"]["failureCode"],
                         manager.REMOVED_BEFORE_DISPATCH)
        self.assert_one_successor()
