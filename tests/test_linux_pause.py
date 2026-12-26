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
    services.disarm = lambda job: guard._disarm(job.path)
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

    def test_disabled_consent_alone_is_not_proof_of_cancellation(self) -> None:
        def revoke(_):
            policy = self.controller._load_policy()
            policy["enabled"] = False
            self.controller._save_policy(policy)

        with self.assertRaises(guard.GuardError):
            self.run_pipe(revoke)
        self.assertEqual(self.writes, [])
        self.assertNotEqual(self.outcome()[2], guard.FAILURE_USER_CANCELLED)

    def test_clock_can_cross_cutoff_waiting_to_write(self) -> None:
        with self.assertRaises(guard.SafetyCheckError):
            self.run_pipe(lambda _: setattr(self.clock, "value", live.CUTOFF))
        self.assertEqual(self.writes, [])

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
