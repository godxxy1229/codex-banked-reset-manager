"""Dispatch lock waits and retries before the first request on Linux.

Every test is offline. The transports are fakes, and only the two classes at the
end use real processes. The deterministic tests also run on other hosts by
reporting Linux to the guard.
"""

from __future__ import annotations

import contextlib
import copy
import json
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import codex_reset_guard as guard
import codex_reset_manager as manager

EMAIL = "linux.dispatch@example.com"
CREDIT = "linux-dispatch-fake-credit"
JOB_ID = "5f03547e-c2af-46a1-8a50-b8d2f1151b8a"
EXPIRY = 2_000_000_100
TRIGGER = EXPIRY - guard.TASK_START_LEAD_SECONDS
PROCESS = EXPIRY - guard.PROCESS_LEAD_SECONDS
CUTOFF = EXPIRY - guard.CUTOFF_LEAD_SECONDS
RESET = {"outcome": "reset"}


def utc(epoch: int) -> str:
    return datetime.fromtimestamp(epoch, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def account(email: str = EMAIL) -> dict:
    return {
        "requiresOpenaiAuth": True,
        "account": {"type": "chatgpt", "email": email, "planType": "plus"},
    }


def rates(expiry: int = EXPIRY, *, present: bool = True) -> dict:
    credits = [{
        "id": CREDIT, "expiresAt": expiry, "grantedAt": 1_700_000_000,
        "resetType": "codexRateLimits", "status": "available",
        "title": None, "description": None,
    }] if present else []
    return {
        "rateLimits": {}, "rateLimitsByLimitId": None,
        "rateLimitResetCredits": {"availableCount": len(credits), "credits": credits},
    }


def write_job(root: Path, expiry: int = EXPIRY) -> Path:
    path = root / "manifests" / f"managed-{JOB_ID.replace('-', '')}.json"
    email_hash = guard.hash_account_email(EMAIL)
    manifest = {
        "schemaVersion": 2, "jobId": JOB_ID, "createdAtUtc": utc(expiry - 86400),
        "armed": True, "state": "ARMED",
        "target": {"creditIdSha256": guard.sha256_text(CREDIT), "expiresAt": expiry,
                   "grantedAt": 1_700_000_000, "resetType": "codexRateLimits"},
        "account": {"emailSha256": email_hash},
        "runtime": {"codexHome": str(root), "codexExe": str(root / "codex"),
                    "codexVersion": "codex-cli 0.144.1", "codexSha256": "a" * 64,
                    "signerSubject": "fake"},
        "schedule": {"triggerAtUtc": utc(expiry - guard.TASK_START_LEAD_SECONDS),
                     "processAtUtc": utc(expiry - guard.PROCESS_LEAD_SECONDS),
                     "cutoffAtUtc": utc(expiry - guard.CUTOFF_LEAD_SECONDS),
                     "expiresAtUtc": utc(expiry)},
        "task": {"name": "codex-reset-consume-0123456789ab-01234567.timer"},
        "execution": {"phase": "preDispatch", "result": None, "failureCode": None,
                      "terminalAt": None},
    }
    policy = {"enabled": True, "accountEmailSha256": email_hash,
              "currentJob": {"jobId": JOB_ID, "manifestPath": str(path.resolve())}}
    for target, value in ((path, manifest), (root / "state" / "policy.json", policy)):
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(json.dumps(value), encoding="utf-8")
    return path


def observe(manifest) -> dict:
    runtime = manifest["runtime"]
    return {"path": runtime["codexExe"], "version": runtime["codexVersion"],
            "sha256": runtime["codexSha256"]}


class Clock:
    """A clock that moves only through sleep. A hook runs after each sleep."""

    def __init__(self, now: float, on_sleep=None) -> None:
        self.value = float(now)
        self.sleeps: list[float] = []
        self.on_sleep = on_sleep

    def now(self) -> float:
        return self.value

    def monotonic(self) -> float:
        return sum(self.sleeps)

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        if len(self.sleeps) > 5000:
            raise AssertionError("the wait is not bounded")
        self.value += seconds
        if self.on_sleep is not None:
            self.on_sleep(len(self.sleeps))


class Server:
    """Create fake app-server connections that share one scripted sequence."""

    def __init__(self, consume=(RESET,), **scripts) -> None:
        self.scripts = {"start": list(scripts.get("start", ())),
                        "account/read": list(scripts.get("account", ())),
                        "account/rateLimits/read": list(scripts.get("rates", ())),
                        guard.CONSUME_METHOD: list(consume)}
        self.defaults = {"start": {}, "account/read": account(),
                         "account/rateLimits/read": rates()}
        self.connections = self.closed = 0
        self.consumed: list[dict] = []

    def __call__(self, _exe: Path, _home: Path) -> "Server":
        self.connections += 1
        return self

    def _next(self, name: str):
        script = self.scripts[name]
        if not script and name not in self.defaults:
            raise AssertionError("unexpected consume request")
        action = script.pop(0) if script else self.defaults[name]
        if isinstance(action, BaseException):
            raise action
        return copy.deepcopy(action)

    def start(self):
        return self._next("start")

    restart = start

    def close(self) -> None:
        self.closed += 1

    def request(self, method, params=None, *, timeout=None, write_guard=None):
        if method == guard.CONSUME_METHOD:
            with write_guard or contextlib.nullcontext():
                self.consumed.append(dict(params))
        return self._next(method)


def network_down(after_write: bool = True) -> guard.TransportError:
    return guard.TransportError("fake network failure", after_write=after_write)


def rpc_error(code: int, message: str, method: str = "account/rateLimits/read"):
    return guard.RpcError(method, {"code": code, "message": message})


def unsynchronized() -> guard.SafetyCheckError:
    return guard.SafetyCheckError("time", "fake unsynchronized clock", transient=True)


class LinuxRunCase(unittest.TestCase):
    linux = True

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.path = write_job(self.root)
        self.time_actions: list[BaseException] = []
        self.checks: list[str] = []
        self.task_error: guard.GuardError | None = None
        for name, options in (("_is_linux", {"return_value": self.linux}),
                              ("_disable_task_best_effort", {"return_value": True})):
            patcher = mock.patch.object(guard, name, **options)
            patcher.start()
            self.addCleanup(patcher.stop)

    def verify_time(self) -> str:
        self.checks.append("time")
        if self.time_actions:
            raise self.time_actions.pop(0)
        return "synchronized"

    def verify_task(self, _name, _path, _manifest) -> None:
        self.checks.append("task")
        if self.task_error is not None:
            raise self.task_error

    def observe(self, manifest) -> dict:
        self.checks.append("cli")
        return observe(manifest)

    def run_live(self, server: Server, clock: Clock, **overrides) -> guard.RunResult:
        options = {"transport_factory": server, "sleeper": clock.sleep,
                   "now_func": clock.now, "binary_observer": self.observe,
                   "time_verifier": self.verify_time, "task_verifier": self.verify_task}
        # Do not charge real filesystem or test-runner latency to this clock.
        if guard.time is time:
            simulated = types.SimpleNamespace(time=time.time, sleep=time.sleep, monotonic=clock.monotonic)
            with mock.patch.object(guard, "time", simulated):
                return guard.run_guard(self.path, live=True, **{**options, **overrides})
        return guard.run_guard(self.path, live=True, **{**options, **overrides})

    def hold_lock(self) -> guard.DispatchLock:
        lock = guard.DispatchLock(self.path)
        lock.__enter__()
        self.addCleanup(lock.__exit__, None, None, None)
        return lock

    def manifest(self) -> dict:
        return json.loads(self.path.read_text(encoding="utf-8"))

    def outcome(self) -> tuple:
        value = self.manifest()
        return value["state"], value["execution"]["phase"], value["execution"]["failureCode"]

    def events(self) -> list[dict]:
        log = self.root / "logs" / f"{JOB_ID}.jsonl"
        if not log.exists():
            return []
        return [json.loads(row) for row in log.read_text(encoding="utf-8").splitlines() if row]

    def event_names(self) -> list[str]:
        return [row["event"] for row in self.events()]


class DispatchLockWaitTests(LinuxRunCase):
    def test_job_survives_a_busy_lock_and_checks_everything_afterwards(self) -> None:
        lock = self.hold_lock()
        seen: list[list[str]] = []

        def release(count: int) -> None:
            if count == 6:
                seen.append(list(self.checks))
                lock.__exit__(None, None, None)

        clock, server = Clock(TRIGGER, release), Server()
        result = self.run_live(server, clock)

        self.assertEqual((result.state, result.outcome), ("SUCCEEDED", "reset"))
        self.assertEqual(seen, [[]])
        self.assertEqual(self.checks[:3], ["task", "time", "cli"])
        self.assertEqual(len(server.consumed), 1)
        self.assertGreaterEqual(clock.now(), PROCESS)
        self.assertEqual(self.event_names(),
                         ["dispatch-lock-wait", "dispatch-lock-acquired", "succeeded"])
        with guard.DispatchLock(self.path):
            pass

    def test_policy_and_task_changes_during_the_wait_stop_the_dispatch(self) -> None:
        for change in ("policy", "task"):
            with self.subTest(change=change):
                self.path = write_job(self.root)
                self.task_error = None
                lock = self.hold_lock()

                def release(count: int) -> None:
                    if count != 2:
                        return
                    if change == "policy":
                        policy = self.root / "state" / "policy.json"
                        value = json.loads(policy.read_text(encoding="utf-8"))
                        policy.write_text(json.dumps({**value, "enabled": False}), encoding="utf-8")
                    else:
                        self.task_error = guard.GuardError("fake unit change")
                    lock.__exit__(None, None, None)

                clock, server = Clock(PROCESS, release), Server()
                with self.assertRaises(guard.GuardError):
                    self.run_live(server, clock)
                self.assertEqual(self.outcome(),
                                 ("FAILED", "preDispatch", "PRE_DISPATCH_TASK_CONTRACT"))
                self.assertEqual((server.connections, len(clock.sleeps)), (0, 2))

    def test_pause_during_the_wait_ends_the_run(self) -> None:
        self.hold_lock()
        pending: list[bool] = []

        def pause(count: int) -> None:
            if count == 2:
                pending.append(guard._disarm(self.path)[1])

        clock, server = Clock(PROCESS, pause), Server()
        self.assertEqual(self.run_live(server, clock).state, "DISARMED")
        self.assertEqual((pending, len(clock.sleeps), server.connections), ([False], 2, 0))
        self.assertEqual(self.manifest()["state"], "DISARMED")

    def test_marker_of_a_lost_requester_is_still_completed(self) -> None:
        self.hold_lock()
        guard._request_cancellation(self.path, self.manifest())
        clock, server = Clock(PROCESS), Server()
        self.assertEqual(self.run_live(server, clock).state, "DISARMED")
        self.assertEqual(len(clock.sleeps), guard.DISPATCH_LOCK_CANCEL_POLLS)
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))

    def test_lock_busy_until_the_cutoff_leaves_a_recorded_result(self) -> None:
        self.hold_lock()
        clock, server = Clock(TRIGGER), Server()
        self.assertEqual(self.run_live(server, clock).state, "NO_ACTION")
        self.assertEqual(clock.now(), CUTOFF)
        self.assertEqual(server.connections, 0)
        self.assertEqual(self.outcome(), ("NO_ACTION", "preDispatch", "PRE_DISPATCH_CUTOFF"))
        self.assertEqual(self.events()[-1]["reason"], "dispatch-lock-busy")

    def test_wait_is_bounded_when_the_clock_does_not_advance(self) -> None:
        self.hold_lock()
        clock = Clock(TRIGGER)
        self.assertEqual(self.run_live(Server(), clock, now_func=lambda: TRIGGER).state, "NO_ACTION")
        self.assertLessEqual(sum(clock.sleeps), guard.LINUX_PRE_DISPATCH_WAIT_SECONDS)

    def test_result_of_another_guard_for_the_same_job_is_never_replaced(self) -> None:
        self.hold_lock()

        def finish(_count: int) -> None:
            value = self.manifest()
            guard._update_manifest_state(self.path, value, "INDETERMINATE", armed=False,
                                         phase="postDispatch",
                                         failure_code="POST_DISPATCH_UNCONFIRMED")

        clock, server = Clock(PROCESS, finish), Server()
        with self.assertRaisesRegex(guard.GuardError, "not armed"):
            self.run_live(server, clock)
        self.assertEqual(self.outcome(),
                         ("INDETERMINATE", "postDispatch", "POST_DISPATCH_UNCONFIRMED"))
        self.assertEqual(server.connections, 0)

        # At the deadline the other guard may still hold its manifest lock.
        self.path = write_job(self.root)
        with guard.ManifestLock(self.path), self.assertRaisesRegex(guard.GuardError, "already running"):
            self.run_live(server, Clock(CUTOFF))
        self.assertEqual(self.manifest()["state"], "ARMED")


class TransientRetryTests(LinuxRunCase):
    def test_unknown_read_errors_do_not_authorize_a_retry(self) -> None:
        error = {"code": -32603, "message": "upstream error"}
        for payload in (dict(error, data={}), dict(error, code=-32603.0), {"code": -32603},
                        dict(error, message=[]), dict(error, message="not logged in")):
            with self.subTest(payload=payload):
                self.path = write_job(self.root)
                server = Server(rates=[guard.RpcError("account/rateLimits/read", payload)])
                clock = Clock(PROCESS)
                with self.assertRaises(guard.RpcError):
                    self.run_live(server, clock)
                self.assertEqual((clock.sleeps, server.consumed), ([], []))
        self.assertFalse(guard._is_transient_pre_dispatch_failure(guard.RpcError("initialize", error)))

    def test_transient_failures_recover_with_fresh_checks_and_one_request(self) -> None:
        cases = {
            "clock": ([unsynchronized(), unsynchronized()], {}),
            "start": ([], {"start": [network_down(False), network_down()]}),
            "account": ([], {"account": [network_down(), network_down()]}),
            "second read": ([], {"rates": [rates(), network_down()]}),
            "upstream": ([], {"rates": [rpc_error(-32603, "failed to fetch codex rate limits: "
                                                  "error sending request")]}),
            "overload": ([], {"account": [rpc_error(-32001, "Server overloaded; retry later.",
                                                    "account/read")]}),
        }
        for name, (time_actions, scripts) in cases.items():
            with self.subTest(name=name):
                self.path = write_job(self.root)
                self.checks.clear()
                self.time_actions = list(time_actions)
                failures = len(time_actions) or sum(
                    isinstance(item, BaseException) for value in scripts.values() for item in value)
                clock, server = Clock(PROCESS), Server(**scripts)
                self.assertEqual(self.run_live(server, clock).state, "SUCCEEDED")
                self.assertEqual(len(server.consumed), 1)
                self.assertEqual(server.connections, server.closed)
                self.assertEqual(self.checks.count("cli"), server.connections)
                self.assertEqual(self.checks.count("task"), failures + 1)
                self.assertEqual(sum(clock.sleeps), 2 ** failures - 1)
        self.assertIn("pre-dispatch-retry", self.event_names())

    def test_lasting_outage_stops_at_the_cutoff_with_its_own_failure_code(self) -> None:
        for name, code in (("network", "PRE_DISPATCH_TRANSPORT_ERROR"),
                           ("clock", "PRE_DISPATCH_TIME_SYNC")):
            with self.subTest(name=name):
                self.path = write_job(self.root)
                clock, server = Clock(TRIGGER), Server()
                server.defaults["start"] = network_down()
                self.time_actions = [unsynchronized() for _ in range(200)] if name == "clock" else []
                with self.assertRaises(guard.GuardError):
                    self.run_live(server, clock)
                self.assertEqual(clock.now(), CUTOFF)
                self.assertEqual(self.outcome(), ("FAILED", "preDispatch", code))
                self.assertEqual(server.consumed, [])
        retries = [row for row in self.events() if row["event"] == "pre-dispatch-retry"]
        self.assertLess(len(retries), 60)
        self.assertLessEqual(max(row["delaySeconds"] for row in retries),
                             guard.PRE_DISPATCH_RETRY_MAX_SECONDS)
        self.assertEqual(self.events()[-1]["event"], "guard-error")

    def test_identity_pin_target_and_policy_failures_are_never_retried(self) -> None:
        def wrong_pin(manifest) -> dict:
            return {**observe(manifest), "sha256": "b" * 64}

        def lingering() -> str:
            raise guard.GuardError("Linux user lingering must be disabled")

        unhealthy = network_down(False)
        unhealthy.__cause__ = guard.ProtocolError("fake contract change")
        cases = {
            "account": (Server(account=[account("other@example.com")]), {}),
            "target": (Server(rates=[rates(present=False)]), {}),
            "metadata": (Server(rates=[rates(EXPIRY + 1)]), {}),
            "pin": (Server(), {"binary_observer": wrong_pin}),
            "linger": (Server(), {"time_verifier": lingering}),
            "signed out": (Server(rates=[rpc_error(-32600, "authentication required")]), {}),
            "rejected login": (Server(rates=[rpc_error(-32603, "failed: 401 Unauthorized")]), {}),
            "protocol": (Server(start=[guard.ProtocolError("fake contract change")]), {}),
            "protocol seen late": (Server(account=[unhealthy]), {}),
        }
        for name, (server, overrides) in cases.items():
            with self.subTest(name=name):
                self.path = write_job(self.root)
                clock = Clock(PROCESS)
                with self.assertRaises(guard.GuardError):
                    self.run_live(server, clock, **overrides)
                self.assertEqual((clock.sleeps, server.consumed), ([], []))
                self.assertEqual(self.outcome()[:2], ("FAILED", "preDispatch"))
                self.assertNotIn("pre-dispatch-retry", self.event_names())

    def test_pause_during_the_backoff_ends_the_run(self) -> None:
        clock = Clock(PROCESS, lambda count: count == 1 and guard._disarm(self.path))
        server = Server(start=[network_down()])
        self.assertEqual(self.run_live(server, clock).state, "DISARMED")
        self.assertEqual((clock.sleeps, server.connections, server.consumed), ([1.0], 1, []))
        self.assertEqual(self.manifest()["state"], "DISARMED")

    def test_marker_during_the_backoff_cuts_the_delay_short(self) -> None:
        def mark(count: int) -> None:
            if count == 4:  # One second into the third delay of four seconds.
                guard._request_cancellation(self.path, self.manifest())

        clock, server = Clock(PROCESS, mark), Server(start=[network_down() for _ in range(3)])
        self.assertEqual(self.run_live(server, clock).state, "DISARMED")
        self.assertEqual((sum(clock.sleeps), server.consumed), (4.0, []))
        self.assertEqual(self.outcome(), ("DISARMED", "preDispatch", "USER_CANCELLED"))


class TaskQueryTimeoutTests(LinuxRunCase):
    """No connection is opened before systemd confirms the timer, service and PID."""

    def setUp(self) -> None:
        super().setUp()
        self.answers: list[guard.GuardError | None] = []
        self.lasting: guard.GuardError | None = None
        self.query_seconds = 0.0
        self.clock = Clock(PROCESS)
        self.server = Server()

    @staticmethod
    def timeout() -> guard.SystemdQueryTimeoutError:
        return guard.SystemdQueryTimeoutError("fake systemctl timeout")

    def verify_task(self, _name, _path, _manifest) -> None:
        self.checks.append("task")
        self.assertEqual(self.server.connections, 0)
        self.clock.value += self.query_seconds
        answer = self.answers.pop(0) if self.answers else self.lasting
        if answer is not None:
            raise answer

    def block(self, code: str) -> None:
        path = self.root / "state" / "policy.json"
        policy = json.loads(path.read_text(encoding="utf-8"))
        policy["blocked"] = {"code": code, "atUtc": utc(TRIGGER)}
        path.write_text(json.dumps(policy), encoding="utf-8")

    def test_recovery_repeats_every_check_and_sends_one_request(self) -> None:
        self.answers = [self.timeout(), self.timeout()]
        self.assertEqual(self.run_live(self.server, self.clock).state, "SUCCEEDED")
        self.assertEqual((self.server.connections, len(self.server.consumed)), (1, 1))
        self.assertEqual(self.checks, ["task"] * 3 + ["time", "cli", "time"])
        self.assertEqual(self.clock.sleeps, [1.0, 1.0, 1.0])
        retries = [row for row in self.events() if row["event"] == "pre-dispatch-retry"]
        self.assertEqual({row["failureCode"] for row in retries},
                         {"PRE_DISPATCH_TASK_QUERY_TIMEOUT"})

    def test_lasting_timeout_stops_at_the_cutoff_without_a_connection(self) -> None:
        self.clock.value, self.lasting = float(TRIGGER), self.timeout()
        with self.assertRaises(guard.GuardError):
            self.run_live(self.server, self.clock)
        self.assertEqual(self.clock.now(), CUTOFF)
        self.assertEqual(self.server.connections, 0)
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_TASK_QUERY_TIMEOUT"))
        self.assertIn(self.outcome()[2], manager.TRANSIENT_PRE_DISPATCH_FAILURES)

    def test_timeouts_leave_both_bus_retries_under_the_same_lock(self) -> None:
        def check_lock(_count: int) -> None:
            with self.assertRaises(guard.DispatchLockBusyError), guard.DispatchLock(self.path):
                pass

        self.clock.on_sleep = check_lock
        self.answers = [self.timeout(), self.timeout(),
                        guard.SystemdBusUnavailableError(), guard.SystemdBusUnavailableError()]
        self.assertEqual(self.run_live(self.server, self.clock).state, "SUCCEEDED")
        self.assertEqual(self.clock.sleeps, [1, 1, 1, 0.25, 0.5])
        retries = [(row["attempt"], row["delaySeconds"]) for row in self.events()
                   if row["event"] == "pre-dispatch-retry"]
        self.assertEqual(retries, [(1, 1), (2, 2), (1, 0.25), (2, 0.5)])
        self.assertEqual(self.checks, ["task"] * 5 + ["time", "cli", "time"])
        self.assertEqual((self.server.connections, len(self.server.consumed)), (1, 1))

    def test_interleaved_timeouts_do_not_reset_or_spend_bus_retries(self) -> None:
        self.answers = [guard.SystemdBusUnavailableError(), self.timeout(),
                        guard.SystemdBusUnavailableError(), self.timeout(),
                        guard.SystemdBusUnavailableError()]
        with self.assertRaises(guard.SafetyCheckError):
            self.run_live(self.server, self.clock)
        self.assertEqual(self.clock.sleeps, [0.25, 1, 0.5, 1, 1])
        self.assertEqual(self.outcome()[2], "PRE_DISPATCH_TASK_QUERY_BUS_UNAVAILABLE")
        self.assertEqual((self.server.connections, self.server.consumed), (0, []))

    def test_mixed_retries_stop_at_the_original_cutoff_or_cancellation(self) -> None:
        self.answers = [self.timeout(), guard.SystemdBusUnavailableError(),
                        guard.SystemdBusUnavailableError()]
        self.clock = Clock(CUTOFF - 1.375)
        with self.assertRaises(guard.SafetyCheckError):
            self.run_live(self.server, self.clock)
        self.assertEqual(self.clock.sleeps, [1, 0.25, 0.125])
        self.assertEqual(self.clock.now(), CUTOFF)

        self.path = write_job(self.root)
        self.answers = [self.timeout(), guard.SystemdBusUnavailableError()]
        self.clock = Clock(PROCESS, lambda count: count == 2 and guard._disarm(self.path))
        self.assertEqual(self.run_live(self.server, self.clock).state, "DISARMED")
        self.assertEqual(self.clock.sleeps, [1, 0.25])
        self.assertEqual((self.server.connections, self.server.consumed), (0, []))

    def test_bus_outage_requires_fresh_inventory_and_live_identity_before_dispatch(self) -> None:
        self.block("TASK_QUERY_BUS_UNAVAILABLE")
        name = self.manifest()["task"]["name"]
        listed = f"{name} enabled enabled\n"
        loaded = f"{name} loaded active running test\n"
        self.answers = [guard.SystemdBusUnavailableError(), None]
        with mock.patch.object(guard, "_systemd_query", side_effect=[
            listed, guard.SystemdBusUnavailableError(), listed, loaded, listed, loaded
        ]) as query:
            self.assertEqual(self.run_live(self.server, self.clock).state, "SUCCEEDED")
        self.assertEqual([call.args[0][0] for call in query.call_args_list],
                         ["list-unit-files", "list-units"] * 3)
        self.assertEqual(self.checks, ["task", "task", "time", "cli", "time"])
        self.assertEqual(self.clock.sleeps, [0.25, 0.5])
        self.assertEqual((self.server.connections, len(self.server.consumed)), (1, 1))

    def test_persistent_bus_outage_is_bounded_and_never_opens_a_connection(self) -> None:
        self.block("TASK_QUERY_BUS_UNAVAILABLE")
        failed = subprocess.CompletedProcess([], 1, "", "Failed to connect to bus: Connection refused")
        with (mock.patch.object(guard, "_systemctl_user", return_value=failed) as query,
              self.assertRaises(guard.SafetyCheckError)):
            self.run_live(self.server, self.clock)
        self.assertEqual(query.call_count, 3)
        self.assertEqual(self.clock.sleeps, [0.25, 0.5])
        self.assertEqual((self.server.connections, self.server.consumed), (0, []))
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_TASK_QUERY_BUS_UNAVAILABLE"))
        self.assertIn(self.outcome()[2], manager.TRANSIENT_PRE_DISPATCH_FAILURES)

    def test_bus_recovery_rejects_missing_partial_or_additional_live_timers(self) -> None:
        name = self.manifest()["task"]["name"]
        other = "codex-reset-consume-fedcba987654-01234567.timer"
        listed = f"{name} enabled enabled\n"
        loaded = f"{name} loaded active running test\n"
        for replies in (
            [""], [name], [listed + listed], [listed + f"{other} enabled enabled\n"],
            [listed, ""], [listed, f"{name} loaded active"],
            [listed, loaded + f"{other} loaded active waiting orphan\n"],
        ):
            self.path = write_job(self.root)
            self.block("TASK_QUERY_BUS_UNAVAILABLE")
            with (self.subTest(replies=replies),
                  mock.patch.object(guard, "_systemd_query", side_effect=replies),
                  self.assertRaises(guard.SafetyCheckError)):
                self.run_live(self.server, self.clock)
            self.assertEqual(self.outcome()[2], "PRE_DISPATCH_TASK_CONTRACT")
            self.assertEqual((self.server.connections, self.clock.sleeps), (0, []))

    def test_bus_retry_observes_cutoff_and_cancellation(self) -> None:
        self.lasting = guard.SystemdBusUnavailableError()
        self.clock = Clock(CUTOFF - 0.125)
        with self.assertRaises(guard.SafetyCheckError):
            self.run_live(self.server, self.clock)
        self.assertEqual(self.clock.now(), CUTOFF)
        self.assertEqual(self.checks.count("task"), 1)
        self.path = write_job(self.root)
        self.clock = Clock(PROCESS, lambda _: guard._request_cancellation(self.path, self.manifest()))
        self.assertEqual(self.run_live(self.server, self.clock).state, "DISARMED")
        self.assertEqual(self.server.connections, 0)

    def test_answer_at_the_cutoff_is_too_late(self) -> None:
        for late, state in ((-1, "SUCCEEDED"), (0, "NO_ACTION")):
            with self.subTest(late=late):
                self.path = write_job(self.root)
                self.server, self.query_seconds = Server(), 20.0
                self.answers = [self.timeout()]
                # Two queries of 20 seconds and one second of backoff.
                self.clock = Clock(CUTOFF - 41 + late)
                self.assertEqual(self.run_live(self.server, self.clock).state, state)
                self.assertEqual(len(self.server.consumed), int(state == "SUCCEEDED"))

    def test_real_change_after_a_timeout_is_final(self) -> None:
        self.answers = [self.timeout(), guard.GuardError("systemd consume service command changed")]
        with self.assertRaisesRegex(guard.GuardError, "command changed"):
            self.run_live(self.server, self.clock)
        self.assertEqual((self.checks.count("task"), self.server.connections), (2, 0))
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_TASK_CONTRACT"))

    def test_cancellation_ends_the_wait(self) -> None:
        for name, cancel in (
            ("pause", lambda: guard._disarm(self.path)),
            ("marker", lambda: guard._request_cancellation(self.path, self.manifest())),
        ):
            with self.subTest(name=name):
                self.path = write_job(self.root)
                self.path.with_suffix(".json.cancel").unlink(missing_ok=True)
                self.lasting = self.timeout()
                self.clock = Clock(PROCESS, lambda count: count == 1 and cancel())
                self.assertEqual(self.run_live(self.server, self.clock).state, "DISARMED")
                self.assertEqual((self.clock.sleeps, self.server.connections), ([1.0], 0))
                self.assertEqual(self.manifest()["state"], "DISARMED")

    def test_manager_block_for_a_timeout_does_not_replace_the_live_check(self) -> None:
        for code, change, state in (
            ("TASK_QUERY_TIMEOUT", None, "SUCCEEDED"),
            ("TASK_QUERY_TIMEOUT", guard.GuardError("identity changed"), None),
            ("TASK_CONTRACT_INVALID", None, None),
            ("TASK_ENUMERATION_FAILED", None, None),
        ):
            with self.subTest(code=code, change=change):
                self.path = write_job(self.root)
                self.block(code)
                self.server, self.lasting = Server(), change
                self.clock = Clock(PROCESS)
                if state is None:
                    with self.assertRaises(guard.GuardError):
                        self.run_live(self.server, self.clock)
                    self.assertEqual((self.server.connections, self.clock.sleeps), (0, []))
                    self.assertEqual(self.outcome()[2], "PRE_DISPATCH_TASK_CONTRACT")
                else:
                    self.assertEqual(self.run_live(self.server, self.clock).state, state)
                    self.assertEqual(len(self.server.consumed), 1)
        self.path = write_job(self.root)
        self.block("TASK_QUERY_TIMEOUT")
        with (mock.patch.object(guard, "_is_linux", return_value=False),
              self.assertRaisesRegex(guard.GuardError, "blocked")):
            guard._check_manager_binding(self.path, self.manifest(), committed=True)

    def test_reservation_kept_by_the_manager_is_used_once(self) -> None:
        policy = manager._default_policy(TRIGGER)
        job = manager._read_job(self.path)
        policy.update(enabled=True, accountEmailSha256=job.account_sha256,
                      currentJob=manager.Controller._current_ref(job))
        services = mock.Mock(spec=manager.LinuxServices)
        services.consume_tasks.side_effect = manager.ManagerError("TASK_QUERY_TIMEOUT")
        services.validate_task.side_effect = manager.ManagerError("TASK_QUERY_TIMEOUT")
        services.notify.return_value = False
        controller = manager.Controller(self.root, services=services, now=lambda: TRIGGER - 60)
        controller._save_policy(policy)

        self.assertEqual(controller.sync()["reservationStatus"], "verifying")
        services.disarm.assert_not_called()
        self.assertEqual(self.manifest()["jobId"], JOB_ID)

        self.clock, self.answers = Clock(TRIGGER), [self.timeout()]
        self.assertEqual(self.run_live(self.server, self.clock).state, "SUCCEEDED")
        self.assertEqual(len(self.server.consumed), 1)


class ClockCorrectionTests(LinuxRunCase):
    def run_with_write_step(self, server, clock, step, *, attempt=1):
        wall = mock.Mock(side_effect=clock.now)
        simulated = types.SimpleNamespace(time=wall, sleep=clock.sleep, monotonic=clock.monotonic)
        request = server.request
        self.attempts = []

        def correct(method, *args, **kwargs):
            if method != guard.CONSUME_METHOD:
                return request(method, *args, **kwargs)
            self.assertEqual(self.outcome()[:2], ("INDETERMINATE", "postDispatch"))
            self.attempts.append(args[0])
            if len(self.attempts) == attempt:
                clock.value += step
            before = wall.call_count
            result = request(method, *args, **kwargs)
            # A second wall sample could fall before the already checked start.
            self.assertEqual(wall.call_count - before, 1)
            return result

        with mock.patch.object(guard, "time", simulated), mock.patch.object(server, "request", correct):
            return self.run_live(server, clock, now_func=simulated.time, sleeper=simulated.sleep)

    def test_correction_at_first_write_rechecks_the_job_and_keeps_the_key(self) -> None:
        for step in (-5, -0.5, 5):
            with self.subTest(step=step):
                self.path = write_job(self.root)
                self.checks.clear()
                clock, server = Clock(PROCESS), Server()
                self.assertEqual(self.run_with_write_step(server, clock, step).state, "SUCCEEDED")
                self.assertEqual(self.checks, ["task", "time", "cli", "time"] * 2)
                self.assertEqual((server.connections, server.closed), (2, 2))
                self.assertEqual(len(server.consumed), 1)
                self.assertEqual(self.attempts, server.consumed * 2)
                self.assertGreaterEqual(clock.now(), PROCESS)
                self.assertLess(clock.now(), CUTOFF)

    def test_pause_during_clock_recovery_stops_the_first_write(self) -> None:
        def cancel(_count):
            guard._request_cancellation(self.path, self.manifest())

        clock, server = Clock(PROCESS, cancel), Server()
        self.assertEqual(self.run_with_write_step(server, clock, -5).state, "DISARMED")
        self.assertFalse(server.consumed)

    def test_changed_inventory_stops_clock_recovery(self) -> None:
        server = Server(rates=[rates(), rates(), rates(), rates(present=False)])
        with self.assertRaises(guard.SafetyCheckError):
            self.run_with_write_step(server, Clock(PROCESS), 5)
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "REMOVED_BEFORE_DISPATCH"))
        self.assertFalse(server.consumed)

    def test_clock_recovery_cannot_extend_the_original_deadline(self) -> None:
        clock, server = Clock(CUTOFF - 3), Server(start=[{}, network_down()])
        with self.assertRaises(guard.TransportError):
            self.run_with_write_step(server, clock, -5)
        self.assertEqual(clock.monotonic(), 3)
        self.assertFalse(server.consumed)

    def test_last_moment_clock_step_never_rearms_a_lost_write(self) -> None:
        server = Server([network_down(), RESET])
        result = self.run_with_write_step(server, Clock(PROCESS), 5, attempt=2)
        self.assertEqual(result.state, "INDETERMINATE")
        self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                          guard.FAILURE_POST_DISPATCH_TRANSPORT))
        self.assertEqual(len(server.consumed), 1)
        self.assertEqual(self.attempts, server.consumed * 2)
        self.assertNotIn("pre-dispatch-retry", self.event_names())

    def test_slow_validation_does_not_delay_an_eligible_first_write(self) -> None:
        for remaining in (0.001, 0):
            with self.subTest(remaining=remaining):
                self.path = write_job(self.root)
                clock, server = Clock(PROCESS), Server()
                simulated = types.SimpleNamespace(time=clock.now, sleep=clock.sleep,
                                                  monotonic=clock.monotonic)
                delay = CUTOFF - PROCESS - remaining

                def slow_check():
                    if server.connections:
                        clock.sleep(delay)
                    return self.verify_time()

                with mock.patch.object(guard, "time", simulated):
                    result = self.run_live(server, clock, time_verifier=slow_check,
                                           now_func=simulated.time, sleeper=simulated.sleep)
                self.assertEqual(result.state, "SUCCEEDED" if remaining else "NO_ACTION")
                self.assertEqual(clock.sleeps, [delay])
                self.assertEqual(len(server.consumed), int(bool(remaining)))

    def test_nothing_retry_keeps_original_slot_across_a_slow_durable_update(self) -> None:
        clock, server = Clock(EXPIRY - 32), Server([{"outcome": "nothingToReset"}, RESET])
        update = guard._update_manifest_state

        def slow_update(path, job, state, **options):
            update(path, job, state, **options)
            if state == "INDETERMINATE" and options.get("failure_code") == guard.FAILURE_POST_DISPATCH_NOTHING:
                clock.sleep(2)

        with mock.patch.object(guard, "_update_manifest_state", side_effect=slow_update):
            self.assertEqual(self.run_live(server, clock).state, "SUCCEEDED")
        self.assertEqual(clock.now(), EXPIRY - 30)
        self.assertEqual(len(server.consumed), 2)
        self.assertEqual(server.consumed[0], server.consumed[1])

    def test_rollback_cannot_extend_the_slot_or_send_before_the_window(self) -> None:
        for start, rollback, expected in (
            (PROCESS, 7200, "NO_ACTION"), (PROCESS, 60, "NO_ACTION"), (PROCESS + 90, 60, "SUCCEEDED"),
        ):
            with self.subTest(start=start, rollback=rollback):
                self.path = write_job(self.root)
                clock, server = Clock(start), Server([{"outcome": "nothingToReset"}, RESET])

                def sleep(seconds):
                    clock.sleep(seconds)
                    if len(clock.sleeps) == 1:
                        clock.value -= rollback

                simulated = types.SimpleNamespace(time=clock.now, sleep=sleep, monotonic=clock.monotonic)
                with mock.patch.object(guard, "time", simulated):
                    result = self.run_live(server, clock, now_func=simulated.time, sleeper=sleep)
                self.assertEqual(result.state, expected)
                self.assertEqual(clock.monotonic(), 15)
                self.assertEqual(len(server.consumed), 2 if expected == "SUCCEEDED" else 1)
                self.assertEqual(server.consumed[0], server.consumed[-1])

    def test_either_clock_can_close_the_window_before_a_retry_write(self) -> None:
        for prior, expected in ((network_down(), "INDETERMINATE"), ({"outcome": "nothingToReset"}, "NO_ACTION")):
            for clock_name in ("monotonic", "wall"):
                with self.subTest(expected=expected, clock=clock_name):
                    self.path = write_job(self.root)
                    clock, server = Clock(CUTOFF - 17), Server([prior, RESET])
                    request = server.request

                    def before_write(method, *args, **kwargs):
                        if method == guard.CONSUME_METHOD and server.consumed:
                            if clock_name == "wall":
                                clock.value = CUTOFF
                            else:
                                clock.sleep(17 - clock.monotonic())
                                clock.value -= 60
                        return request(method, *args, **kwargs)

                    server.request = before_write
                    self.assertEqual(self.run_live(server, clock).state, expected)
                    self.assertEqual(len(server.consumed), 1)
                    self.assertEqual(self.outcome()[1], "postDispatch")

    def test_lost_reply_waits_two_then_four_full_seconds_despite_wall_step(self) -> None:
        clock = Clock(PROCESS + 90.9)
        server = Server([network_down(), network_down(), network_down(), RESET])
        request, times = server.request, []

        def record(method, *args, **kwargs):
            if method == guard.CONSUME_METHOD:
                times.append(clock.monotonic())
            return request(method, *args, **kwargs)

        server.request = record
        clock.on_sleep = lambda n: n == 1 and setattr(clock, "value", clock.value - 60)
        self.assertEqual(self.run_live(server, clock).state, "INDETERMINATE")
        self.assertEqual(times, [0, 2, 6])
        self.assertTrue(all(item == server.consumed[0] for item in server.consumed))

    def test_correction_to_before_the_trigger_waits_for_the_window(self) -> None:
        def step_back(count: int) -> None:
            if count == 1:
                clock.value -= 60

        clock, server = Clock(TRIGGER + 1, step_back), Server()
        self.time_actions = [unsynchronized()]
        self.assertEqual(self.run_live(server, clock).state, "SUCCEEDED")
        self.assertEqual(len(server.consumed), 1)
        self.assertGreaterEqual(clock.now(), PROCESS)

    def test_correction_beyond_the_service_timeout_is_recorded(self) -> None:
        def step_back(count: int) -> None:
            if count == 1:
                clock.value -= 7200

        clock, server = Clock(TRIGGER + 1, step_back), Server()
        self.time_actions = [unsynchronized()]
        with self.assertRaises(guard.GuardError):
            self.run_live(server, clock)
        self.assertLessEqual(sum(clock.sleeps), guard.LINUX_PRE_DISPATCH_WAIT_SECONDS)
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_TIME_SYNC"))
        self.assertEqual(server.consumed, [])

    def test_start_before_the_trigger_is_refused_without_a_wait(self) -> None:
        clock, server = Clock(TRIGGER - 1), Server()
        with self.assertRaisesRegex(guard.GuardError, "before the allowed trigger"):
            self.run_live(server, clock)
        self.assertEqual((clock.sleeps, server.connections), ([], 0))

    def test_step_between_wall_and_monotonic_time_restarts_the_checks(self) -> None:
        clock = Clock(PROCESS)
        fake = types.SimpleNamespace(time=clock.now, sleep=clock.sleep,
                                     monotonic=lambda: sum(clock.sleeps))
        server, calls = Server(), []

        def verify() -> str:
            calls.append(clock.now())
            if len(calls) == 2:
                clock.value += 5
            return "synchronized"

        with mock.patch.object(guard, "time", fake):
            result = self.run_live(server, clock, time_verifier=verify,
                                   now_func=fake.time, sleeper=fake.sleep)
        self.assertEqual(result.state, "SUCCEEDED")
        self.assertEqual((len(server.consumed), len(calls), clock.sleeps), (1, 4, [1.0]))

    def test_only_an_unavailable_or_unsynchronized_clock_is_transient(self) -> None:
        def completed(output: str, code: int = 0):
            return subprocess.CompletedProcess([], code, stdout=output, stderr="")

        timeout = subprocess.TimeoutExpired("fake", 20)
        cases = (([completed("yes\n")], False), ([timeout], True),
                 ([completed("no\n"), completed("no\n")], True),
                 ([completed("no\n"), completed("", 1)], True),
                 ([completed("no\n"), timeout], True))
        for actions, transient in cases:
            with (self.subTest(actions=actions),
                  mock.patch.object(guard, "_assert_supported_linux_host"),
                  mock.patch.object(guard.shutil, "which", side_effect=lambda name: name),
                  mock.patch.object(guard.os, "geteuid", return_value=1000, create=True),
                  mock.patch.object(guard.subprocess, "run", side_effect=actions),
                  self.assertRaises(guard.GuardError) as raised):
                guard._time_status()
            self.assertIs(getattr(raised.exception, "transient", False), transient)


class AfterFirstRequestTests(LinuxRunCase):
    def test_recheck_the_original_pin_immediately_before_each_reconnect(self) -> None:
        for attempt in (1, 2):
            for field, value in (("sha256", "b" * 64), ("version", "codex-cli 0.145.0"),
                                 ("path", str(self.root / "other")), ("unreadable", OSError()),
                                 ("unapproved", guard.GuardError("pin unavailable"))):
                with self.subTest(attempt=attempt, field=field):
                    self.path = write_job(self.root)
                    events = []
                    server = Server([network_down() for _ in range(attempt)] + [RESET])
                    server.restart = lambda: events.append("restart")

                    def change_at_replay(_count):
                        if clock.monotonic() in (2, 6):
                            events.append("changed" if clock.monotonic() == (2, 6)[attempt - 1] else "wait")

                    clock = Clock(PROCESS, change_at_replay)

                    def observe_pin(manifest):
                        events.append("check")
                        pin = observe(manifest)
                        if "changed" in events:
                            if isinstance(value, Exception):
                                raise value
                            pin[field] = value
                        return pin

                    result = self.run_live(server, clock, binary_observer=observe_pin)
                    self.assertEqual(result.state, "INDETERMINATE")
                    self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                                      guard.FAILURE_POST_DISPATCH_TRANSPORT))
                    self.assertFalse(self.manifest()["armed"])
                    self.assertEqual(events, ["check"] + ["wait", "check", "restart"] * (attempt - 1)
                                     + ["changed", "check"])
                    self.assertEqual(len(server.consumed), attempt)
                    self.assertTrue(all(p == server.consumed[0] for p in server.consumed))

    def test_reusing_a_connection_does_not_repeat_cli_checks(self) -> None:
        server = Server([{"outcome": "nothingToReset"}, RESET])
        self.assertEqual(self.run_live(server, Clock(PROCESS)).state, "SUCCEEDED")
        self.assertEqual(self.checks.count("cli"), 1)
        self.assertEqual(server.consumed[0], server.consumed[1])

    def test_only_exact_consume_timeout_replays_with_the_same_key(self) -> None:
        timeout = {"code": -32603, "message": "rate limit reset consume timed out"}
        server = Server([guard.RpcError(guard.CONSUME_METHOD, timeout), RESET])
        self.assertEqual(self.run_live(server, Clock(PROCESS)).state, "SUCCEEDED")
        self.assertEqual(self.checks.count("cli"), 2)
        self.assertEqual(len(server.consumed), 2)
        self.assertEqual(server.consumed[0], server.consumed[1])
        for payload in (dict(timeout, data={"requestId": "future"}), dict(timeout, data=None),
                        dict(timeout, code=-32603.0), dict(timeout, code=-32602),
                        dict(timeout, message=timeout["message"] + " "), [], None):
            with self.subTest(payload=payload):
                self.path = write_job(self.root)
                server = Server([guard.RpcError(guard.CONSUME_METHOD, payload), RESET])
                clock = Clock(PROCESS)
                self.assertEqual(self.run_live(server, clock).state, "INDETERMINATE")
                self.assertEqual((len(server.consumed), clock.sleeps), (1, []))
                self.assertEqual(self.outcome()[:2], ("INDETERMINATE", "postDispatch"))

    def test_malformed_first_or_replayed_result_is_terminal(self) -> None:
        for prior in ([], [network_down()]):
            for response in (dict(RESET, requestId="future"), {"outcome": ["reset"]},
                             {"outcome": {"name": "reset"}}, {"outcome": None},
                             {"outcome": "future"}):
                with self.subTest(response=response, replay=bool(prior)):
                    self.path = write_job(self.root)
                    server = Server([*prior, response, RESET])
                    result = self.run_live(server, Clock(PROCESS))
                    self.assertEqual(result.state, "INDETERMINATE")
                    self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                                      guard.FAILURE_POST_DISPATCH_RESPONSE))
                    self.assertEqual(len(server.consumed), len(prior) + 1)
                    self.assertTrue(all(p == server.consumed[0] for p in server.consumed))

    def test_only_success_resolves_a_lost_response(self) -> None:
        for response in ({"outcome": "nothingToReset"}, {"outcome": "noCredit"},
                         guard.RpcError(guard.CONSUME_METHOD, {"code": -32603,
                             "message": "rate limit reset consume timed out", "data": {}})):
            with self.subTest(response=response):
                self.path = write_job(self.root)
                server = Server([network_down(), response, RESET])
                self.assertEqual(self.run_live(server, Clock(PROCESS)).state, "INDETERMINATE")
                self.assertEqual(self.outcome()[:2], ("INDETERMINATE", "postDispatch"))
                self.assertEqual(len(server.consumed), 2)
                self.assertEqual(server.consumed[0], server.consumed[1])

    def test_no_new_attempt_follows_a_request(self) -> None:
        cases = {
            # The mock has entered the write guard and recorded a request.
            # A contradictory later flag cannot prove a local refusal.
            "false flag after write": Server([network_down(False)]),
            "nothing to reset, then offline": Server(
                [{"outcome": "nothingToReset"}], account=[account(), account(), network_down()]),
            "replay offline": Server([network_down()], start=[{}, network_down(False)]),
            "all replays ambiguous": Server([network_down() for _ in range(3)]),
        }
        for name, server in cases.items():
            with self.subTest(name=name):
                self.path = write_job(self.root)
                expected = len(server.scripts[guard.CONSUME_METHOD])
                # Only the read went offline after an explicit no-action reply.
                # A write without a reply still has an unknown result.
                final = "NO_ACTION" if name == "nothing to reset, then offline" else "INDETERMINATE"
                self.assertEqual(self.run_live(server, Clock(PROCESS)).state, final)
                self.assertEqual(self.outcome()[:2], (final, "postDispatch"))
                self.assertEqual((server.connections, len(server.consumed)), (1, expected))
                self.assertEqual(len({item["idempotencyKey"] for item in server.consumed}), 1)
        self.assertNotIn("pre-dispatch-retry", self.event_names())

    def test_replay_after_a_retry_keeps_one_idempotency_key(self) -> None:
        server = Server([network_down(), {"outcome": "alreadyRedeemed"}], start=[network_down()])
        result = self.run_live(server, Clock(PROCESS))
        self.assertEqual((result.state, result.outcome), ("SUCCEEDED", "alreadyRedeemed"))
        self.assertEqual(len(server.consumed), 2)
        self.assertEqual(server.consumed[0], server.consumed[1])

    def test_failure_to_record_the_dispatch_sends_nothing_and_is_final(self) -> None:
        server, update = Server(), guard._update_manifest_state

        def fail_once(path, manifest, state, **options) -> None:
            if options.get("phase") == "postDispatch":
                raise unsynchronized()
            update(path, manifest, state, **options)

        clock = Clock(PROCESS)
        with (mock.patch.object(guard, "_update_manifest_state", side_effect=fail_once),
              self.assertRaises(guard.GuardError)):
            self.run_live(server, clock)
        self.assertEqual((server.consumed, server.connections, clock.sleeps), ([], 1, []))


class OtherPlatformTests(LinuxRunCase):
    linux = False

    def test_windows_still_fails_at_once(self) -> None:
        clock, server = Clock(PROCESS), Server(start=[network_down()])
        with self.assertRaises(guard.TransportError):
            self.run_live(server, clock)
        self.assertEqual((clock.sleeps, server.connections), ([], 1))
        self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_TRANSPORT_ERROR"))

        self.path = write_job(self.root)
        self.hold_lock()
        with self.assertRaisesRegex(guard.GuardError, "another live guard is already dispatching"):
            self.run_live(server, clock)
        self.assertEqual((clock.sleeps, self.manifest()["state"]), ([], "ARMED"))


def child_run(path: str, record: str) -> None:
    """Run one live guard in this process and append each request to a file."""
    expiry = guard._load_json(Path(path))["target"]["expiresAt"]

    class Recorder(Server):
        def request(self, method, params=None, *, timeout=None, write_guard=None):
            if method == guard.CONSUME_METHOD:
                with write_guard, open(record, "a", encoding="ascii") as stream:
                    stream.write("consume\n")
                time.sleep(1.0)  # Keep the second guard waiting on a real lock.
            return super().request(method, params, timeout=timeout)

    server = Recorder()
    server.defaults["account/rateLimits/read"] = rates(expiry)
    with mock.patch.object(guard, "_disable_task_best_effort"):
        try:
            print(guard.run_guard(Path(path), live=True, transport_factory=server,
                                  binary_observer=observe, time_verifier=lambda: "ok",
                                  task_verifier=lambda *_: None).state)
        except guard.GuardError as error:
            print(f"refused: {error}")


@unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux flock across processes")
class LinuxProcessTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.expiry = int(time.time()) + 200  # The processing window is open now.
        self.path = write_job(self.root, self.expiry)

    def spawn(self, code: str, *arguments: str) -> subprocess.Popen:
        setup = "import sys; sys.path[:0] = sys.argv[1:3]; import test_linux_dispatch_retry as t; "
        process = subprocess.Popen(
            [sys.executable, "-B", "-c", setup + code, str(ROOT), str(ROOT / "tests"), *arguments],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(process.communicate)
        self.addCleanup(lambda: process.poll() is None and process.kill())
        return process

    def test_lock_io_error_is_not_contention(self) -> None:
        with mock.patch("fcntl.flock", side_effect=OSError("I/O error")):
            with self.assertRaisesRegex(guard.GuardError, "could not acquire dispatch lock"):
                with guard.DispatchLock(self.path):
                    self.fail("unexpected lock acquisition")

    def start_holder(self):
        holder = self.spawn(
            "import time; from pathlib import Path; "
            "lock = t.guard.DispatchLock(Path(sys.argv[3])); lock.__enter__(); "
            "print('ready', flush=True); time.sleep(60)", str(self.path))
        self.assertEqual(holder.stdout.readline().strip(), "ready")
        return holder

    def test_separate_holder_at_cutoff_sends_nothing(self) -> None:
        holder = self.start_holder()
        server = Server()
        start = time.monotonic()
        cutoff = self.expiry - guard.CUTOFF_LEAD_SECONDS
        with mock.patch.object(guard, "_disable_task_best_effort"):
            result = guard.run_guard(
                self.path, live=True, transport_factory=server, binary_observer=observe,
                now_func=lambda: cutoff - 1.2 + (time.monotonic() - start),
                time_verifier=lambda: "ok", task_verifier=lambda *_: None)
        self.assertIsNone(holder.poll())
        self.assertEqual((result.state, server.connections, server.consumed), ("NO_ACTION", 0, []))
        manifest = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertEqual(manifest["execution"]["failureCode"], "PRE_DISPATCH_CUTOFF")

    def test_guard_waits_for_a_lock_held_by_another_process(self) -> None:
        holder = self.start_holder()
        timer = threading.Timer(1.2, holder.kill)
        self.addCleanup(timer.cancel)
        server = Server()
        server.defaults["account/rateLimits/read"] = rates(self.expiry)
        started = time.monotonic()
        timer.start()
        with mock.patch.object(guard, "_disable_task_best_effort"):
            result = guard.run_guard(
                self.path, live=True, transport_factory=server, binary_observer=observe,
                time_verifier=lambda: "ok", task_verifier=lambda *_: None)
        elapsed = time.monotonic() - started
        self.assertEqual((result.state, len(server.consumed)), ("SUCCEEDED", 1))
        self.assertGreaterEqual(elapsed, 1.0)
        self.assertLess(elapsed, 30)

    def test_two_guards_for_one_job_send_one_request(self) -> None:
        record = self.root / "requests.txt"
        children = [self.spawn("t.child_run(*sys.argv[3:5])", str(self.path), str(record))
                    for _ in range(2)]
        results = []
        for child in children:
            output, errors = child.communicate(timeout=60)
            self.assertEqual(child.returncode, 0, errors)
            results.append(output.strip())
        self.assertEqual(record.read_text(encoding="ascii"), "consume\n")
        self.assertEqual(results.count("SUCCEEDED"), 1, results)
        self.assertTrue(any(item.startswith("refused: ") for item in results), results)
        manifest = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertEqual(manifest["state"], "SUCCEEDED")


if __name__ == "__main__":
    unittest.main()
