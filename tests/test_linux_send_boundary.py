"""Offline live-guard tests. JSONL replies and EOF are injected in memory."""

import json
from types import SimpleNamespace
from unittest import mock

import codex_reset_guard as guard
from tests import test_linux_dispatch_retry as live


class LinuxSendBoundaryTests(live.LinuxRunCase):
    def test_initial_launch_rejects_replacement_during_task_or_clock_check(self):
        for stage in ("task", "time"):
            with self.subTest(stage=stage):
                self.path = live.write_job(self.root)
                server, clock = live.Server(), live.Clock(live.PROCESS)
                pin = live.observe(self.manifest())

                def upgrade(*args):
                    pin.update(version="codex-cli 0.180.0", sha256="b" * 64)
                    return "synchronized"

                observe = mock.Mock(side_effect=lambda _: pin.copy())
                with self.assertRaises(guard.SafetyCheckError):
                    self.run_live(server, clock, binary_observer=observe, **{stage + "_verifier": upgrade})
                observe.assert_called_once()
                self.assertEqual((server.connections, server.consumed), (0, []))
                self.assertEqual(self.outcome(), ("FAILED", "preDispatch", guard.FAILURE_PRE_DISPATCH_CLI))

    def test_final_read_eof_rechecks_everything_before_the_only_write(self):
        sessions, attempts = [], []
        clock = live.Clock(live.PROCESS)

        def connect(exe, home):
            transport = guard.AppServerTransport(exe, home)
            written = []
            sessions.append(written)

            def write(line):
                message = json.loads(line)
                method = message["method"]
                written.append(method)
                value = {"account/read": live.account(), "account/rateLimits/read": live.rates(),
                         guard.CONSUME_METHOD: live.RESET}[method]
                reply = {"id": message["id"], "result": value}
                if len(sessions) == 1 and len(written) == 4:
                    process.stdout = [json.dumps(reply) + "\n"]
                    transport._stdout_loop(process)
                else:
                    transport._pending[message["id"]].put(reply)
                return len(line)

            process = SimpleNamespace(stdin=SimpleNamespace(write=write, flush=lambda: None))
            transport.process = process
            transport.start = lambda: {}
            transport.close = lambda: self.assertFalse(transport._pending)
            request = transport.request

            def record(method, *args, **kwargs):
                if method == guard.CONSUME_METHOD:
                    self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                                      guard.FAILURE_POST_DISPATCH_UNCONFIRMED))
                    attempts.append(args[0])
                return request(method, *args, **kwargs)

            transport.request = record
            return transport

        self.assertEqual(self.run_live(connect, clock).state, "SUCCEEDED")
        reads = ["account/read", "account/rateLimits/read"] * 2
        self.assertEqual(sessions, [reads, reads + [guard.CONSUME_METHOD]])
        self.assertEqual(self.checks, ["task", "time", "cli", "time"] * 2)
        self.assertEqual(clock.sleeps, [1])
        self.assertEqual(len(attempts), 2)
        self.assertEqual(attempts[0], attempts[1])
        self.assertNotIn(attempts[0]["idempotencyKey"], self.path.read_text(encoding="utf-8"))

    def test_reader_failure_during_final_policy_check_respects_prior_writes(self):
        lost = ("INDETERMINATE", "postDispatch", guard.FAILURE_POST_DISPATCH_TRANSPORT)
        refused = ("FAILED", "preDispatch", guard.FAILURE_PRE_DISPATCH_PROTOCOL)
        for first, frame, step, expected in (
            (None, "bad json", 0, refused),
            (None, '{"id":999,"result":{}}', -0.5, refused),
            (None, "", 0, ("SUCCEEDED", "postDispatch", None)),
            ("short", "", 0, lost),
            (live.network_down(), "bad json", 0, lost),
            ({"outcome": "nothingToReset"}, "bad json", 0,
             ("NO_ACTION", "postDispatch", guard.FAILURE_POST_DISPATCH_NOTHING)),
        ):
            with self.subTest(first=first, frame=frame):
                self.path = live.write_job(self.root)
                clock, server = live.Clock(live.PROCESS), live.Server()
                binding, read = guard._check_manager_binding, server.request
                attempts, writes = [], []

                def write(line):
                    self.assertIsNone(wire._fatal)
                    message = json.loads(line)
                    writes.append(message["params"])
                    if first == "short":
                        return len(line) - 1
                    reply = first if isinstance(first, Exception) else {
                        "id": message["id"], "result": first or live.RESET}
                    wire._pending[message["id"]].put(reply)
                    return len(line)

                def request(method, *args, **kwargs):
                    nonlocal wire
                    if method != guard.CONSUME_METHOD:
                        return read(method, *args, **kwargs)
                    wire = guard.AppServerTransport(self.root / "unused", self.root)
                    wire.process = SimpleNamespace(stdin=SimpleNamespace(write=write, flush=lambda: None))
                    attempts.append(args[0])
                    return wire.request(method, *args, **kwargs)

                def check(*args, **kwargs):
                    binding(*args, **kwargs)
                    if wire and wire._pending and len(attempts) == (1 if first is None else 2):
                        wire.process.stdout = [frame] if frame else []
                        wire._stdout_loop(wire.process)
                        clock.value += step

                wire = None
                server.request = request
                with mock.patch.object(guard, "_check_manager_binding", check):
                    if expected == refused:
                        with self.assertRaises(guard.TransportError):
                            self.run_live(server, clock)
                    else:
                        self.assertEqual(self.run_live(server, clock).state, expected[0])
                self.assertEqual(self.outcome(), expected)
                self.assertEqual(len(writes), 0 if expected == refused else 1)
                self.assertEqual(len(attempts), len(writes) + 1)
                self.assertTrue(all(params == attempts[0] for params in attempts + writes))
                self.assertEqual(server.connections, 2 if expected[0] == "SUCCEEDED" else 1)
                self.assertFalse(wire._pending)

    def test_incomplete_inventory_before_dispatch_and_during_replay(self):
        partial = live.rates()
        partial["rateLimitResetCredits"]["availableCount"] = 2
        missing = {"rateLimitResetCredits": {"availableCount": 1, "credits": None}}
        for reads in ([partial], [live.rates(), partial], [missing], [{}]):
            with self.subTest(reads=reads):
                self.path = live.write_job(self.root)
                clock, server = live.Clock(live.PROCESS), live.Server(rates=reads)
                with self.assertRaises(guard.SafetyCheckError):
                    self.run_live(server, clock)
                self.assertEqual(self.outcome(), ("FAILED", "preDispatch", "PRE_DISPATCH_INVENTORY_INVALID"))
                self.assertEqual((clock.sleeps, server.consumed), ([], []))

        self.path = live.write_job(self.root)
        server = live.Server([live.network_down()], rates=[live.rates(), live.rates(), partial])
        self.assertEqual(self.run_live(server, live.Clock(live.PROCESS)).state, "INDETERMINATE")
        self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                          guard.FAILURE_POST_DISPATCH_INVENTORY))
        self.assertEqual(len(server.consumed), 1)

    def test_revalidation_after_local_disconnect_cannot_bypass_new_failure(self):
        for failure in ("account", "task", "cli", "protocol"):
            with self.subTest(failure=failure):
                self.path = live.write_job(self.root)
                server = live.Server(account=[live.account(), live.account(), live.account("other@invalid")])
                request = server.request
                self.task_error = None

                def refuse(method, *args, **kwargs):
                    if method == guard.CONSUME_METHOD:
                        if failure == "task":
                            self.task_error = guard.GuardError("unit changed")
                        if failure == "protocol":
                            raise live.network_down(False) from guard.ProtocolError("invalid stdout")
                        raise live.network_down(False)
                    return request(method, *args, **kwargs)

                def observe(job):
                    pin = live.observe(job)
                    if failure == "cli" and server.connections:
                        pin["sha256"] = "b" * 64
                    return pin

                server.request = refuse
                clock = live.Clock(live.PROCESS)
                with self.assertRaises(guard.GuardError):
                    self.run_live(server, clock, binary_observer=observe)
                code = {"account": guard.FAILURE_PRE_DISPATCH_ACCOUNT, "task": guard.FAILURE_PRE_DISPATCH_TASK,
                        "cli": guard.FAILURE_PRE_DISPATCH_CLI, "protocol": guard.FAILURE_PRE_DISPATCH_TRANSPORT}
                self.assertEqual(self.outcome(), ("FAILED", "preDispatch", code[failure]))
                self.assertEqual(clock.sleeps, [] if failure == "protocol" else [1])
                self.assertFalse(server.consumed)

    def test_refusal_after_reply_or_loss_never_rearms(self):
        for prior, outcome in (
            ({"outcome": "nothingToReset"}, ("NO_ACTION", guard.FAILURE_POST_DISPATCH_NOTHING)),
            (live.network_down(), ("INDETERMINATE", guard.FAILURE_POST_DISPATCH_TRANSPORT)),
        ):
            with self.subTest(prior=prior):
                self.path = live.write_job(self.root)
                server = live.Server([prior])
                request = server.request

                def refuse_second(method, *args, **kwargs):
                    if method == guard.CONSUME_METHOD and server.consumed:
                        self.assertEqual(args[0], server.consumed[0])
                        raise live.network_down(False)
                    return request(method, *args, **kwargs)

                server.request = refuse_second
                self.run_live(server, live.Clock(live.PROCESS))
                self.assertEqual(self.outcome(), (outcome[0], "postDispatch", outcome[1]))
                self.assertEqual((server.connections, len(server.consumed)), (1, 1))
                self.assertNotIn("pre-dispatch-retry", self.event_names())

    def test_read_failure_between_confirmed_no_actions_is_not_a_lost_consume(self):
        for read in ("account/read", "account/rateLimits/read"):
            for wrote_read in (False, True):
                with self.subTest(read=read, wrote_read=wrote_read):
                    self.path = live.write_job(self.root)
                    server = live.Server([{"outcome": "nothingToReset"}])
                    send = server.request

                    def fail_check(method, *args, **kwargs):
                        if server.consumed and method == read:
                            raise live.network_down(wrote_read)
                        return send(method, *args, **kwargs)

                    server.request = fail_check
                    result = self.run_live(server, live.Clock(live.PROCESS))
                    self.assertEqual(result.state, "NO_ACTION")
                    self.assertEqual(self.outcome(), ("NO_ACTION", "postDispatch",
                                                      guard.FAILURE_POST_DISPATCH_NOTHING))
                    self.assertEqual(len(server.consumed), 1)
                    self.assertIn("retry-check-stopped", self.event_names())

    def test_interruption_before_write_is_not_proof_on_restart(self):
        server = live.Server()
        clock = live.Clock(live.PROCESS)
        with (mock.patch.object(guard, "_consume_exact", side_effect=SystemExit("interrupted")),
              self.assertRaises(SystemExit)):
            self.run_live(server, clock)
        self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch",
                                          guard.FAILURE_POST_DISPATCH_UNCONFIRMED))
        self.assertEqual(self.run_live(server, clock).state, "INDETERMINATE")
        self.assertEqual((server.connections, server.consumed), (1, []))

    def test_restart_preserves_post_dispatch_evidence_and_never_replays(self):
        for prior, expected in ((live.network_down(), guard.FAILURE_POST_DISPATCH_TRANSPORT),
                                ({"outcome": "nothingToReset"}, guard.FAILURE_POST_DISPATCH_NOTHING)):
            with self.subTest(code=expected):
                self.path = live.write_job(self.root)
                server, clock = live.Server([prior]), live.Clock(live.PROCESS)
                if expected == guard.FAILURE_POST_DISPATCH_NOTHING:
                    with self.assertRaises(SystemExit):
                        self.run_live(server, clock, sleeper=mock.Mock(side_effect=SystemExit()))
                else:
                    server.scripts["start"] = [{}, live.network_down(False)]
                    self.assertEqual(self.run_live(server, clock).state, "INDETERMINATE")
                self.assertEqual(self.outcome(), ("INDETERMINATE", "postDispatch", expected))
                stored = self.manifest()
                self.assertEqual(self.run_live(server, clock).state, "INDETERMINATE")
                self.assertEqual(self.manifest(), stored)
                self.assertEqual((server.connections, len(server.consumed)), (1, 1))
