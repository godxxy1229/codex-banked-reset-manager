"""Process-level tests for the JSONL app-server transport.

Only ``tests/fake_app_server.py`` is launched.  These tests never execute the
real Codex binary and never contact an account or consume a reset credit.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import unittest
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
from codex_reset_guard import (
    AppServerTransport,
    CONSUME_METHOD,
    ProtocolError,
    RpcError,
    TransportError,
    build_consume_params,
)


FAKE_SERVER = Path(__file__).with_name("fake_app_server.py")
FAKE_CODEX_HOME = (Path(__file__).resolve().parent / ".fake-codex-home").resolve()
IDEMPOTENCY_KEY = "4a77335a-4da5-4d0e-a5f6-930d92bc276f"


class AppServerTransportTests(unittest.TestCase):
    def transport(
        self,
        *,
        # Includes starting Python under CPU emulation. The dropped-response
        # test sets its own short deadline on the individual request.
        timeout: float = 5.0,
        env: dict[str, str] | None = None,
    ) -> AppServerTransport:
        instance = AppServerTransport(
            exe=Path(sys.executable),
            codex_home=FAKE_CODEX_HOME,
            request_timeout=timeout,
            command=[sys.executable, str(FAKE_SERVER)],
            extra_env=env,
        )
        self.addCleanup(instance.close)
        return instance

    def test_pinned_launch_passes_the_inspected_file_to_exec(self) -> None:
        # Exercise descriptor selection only. Never run the fixture as a CLI.
        transport = AppServerTransport(FAKE_SERVER, FAKE_CODEX_HOME)
        stamp = guard._linux_binary_stamp(FAKE_SERVER)
        transport.linux_launch_stamp = stamp

        def inspect(command, *, executable, pass_fds, **kwargs):
            fd, = pass_fds
            self.assertEqual(command, [str(FAKE_SERVER), "app-server", "--stdio"])
            self.assertEqual(executable, f"/proc/self/fd/{fd}")
            self.assertTrue(os.path.samestat(os.fstat(fd), FAKE_SERVER.stat()))
            return mock.Mock()

        with (mock.patch.object(guard.subprocess, "Popen", side_effect=inspect) as launch,
              mock.patch.object(transport, "_initialize", return_value={})):
            transport.start()
            transport.close()
            launch.assert_called_once()
            transport.linux_launch_stamp = (*stamp[:-1], stamp[-1] + 1)
            with self.assertRaises(guard.SafetyCheckError) as raised:
                transport.start()
            self.assertEqual(raised.exception.check, "cli")
            launch.assert_called_once()

    def test_eof_waiting_for_writer_is_proven_before_write(self) -> None:
        transport = self.transport()
        process = transport.process = mock.Mock(stdout=io.StringIO(""))

        @contextlib.contextmanager
        def writer():
            transport._stdout_loop(process)
            yield

        transport._write_lock = writer()
        with self.assertRaises(TransportError) as raised:
            transport.request(CONSUME_METHOD)
        self.assertIs(raised.exception.after_write, False)
        process.stdin.write.assert_not_called()
        self.assertFalse(transport._pending)

    def test_reader_failure_or_replacement_during_write_guard_refuses_stdin(self) -> None:
        for frame, transient in (("not json\n", False), ('{"id":999,"result":{}}\n', False),
                                 ("", True), (None, True)):
            with self.subTest(frame=frame):
                transport = self.transport()
                process = transport.process = mock.Mock()

                @contextlib.contextmanager
                def final_check():
                    if frame is None:
                        transport.process = mock.Mock()
                    else:
                        process.stdout = io.StringIO(frame)
                        transport._stdout_loop(process)
                    yield

                with self.assertRaises(TransportError) as raised:
                    transport.request(CONSUME_METHOD, write_guard=final_check(), timeout=0.1)
                self.assertIs(raised.exception.after_write, False)
                self.assertIs(guard._is_transient_pre_dispatch_failure(raised.exception), transient)
                process.stdin.write.assert_not_called()
                transport.process.stdin.write.assert_not_called()
                self.assertFalse(transport._pending)

    def test_short_write_and_flush_failure_are_ambiguous(self) -> None:
        for stage in ("write", "short", "flush"):
            with self.subTest(stage=stage):
                transport = self.transport()
                process = transport.process = mock.Mock()
                if stage == "short":
                    process.stdin.write.return_value = 1
                else:
                    getattr(process.stdin, stage).side_effect = BrokenPipeError()
                with self.assertRaises(TransportError) as raised:
                    transport.request(CONSUME_METHOD)
                self.assertIs(raised.exception.after_write, True)
                process.stdin.write.assert_called_once()
                self.assertFalse(transport._pending)

    def test_start_and_reads_demultiplex_interleaved_notifications(self) -> None:
        transport = self.transport(env={"FAKE_INTERLEAVE_NOTIFICATION": "1"})

        initialized = transport.start()
        account = transport.request("account/read", {"refreshToken": False})
        rate_limits = transport.request("account/rateLimits/read")

        self.assertEqual(initialized["codexHome"], str(FAKE_CODEX_HOME))
        self.assertEqual(account["account"]["email"], "guard.test@example.com")
        self.assertEqual(
            rate_limits["rateLimitResetCredits"]["credits"][0]["id"],
            "fake-credit-id",
        )
        self.assertGreaterEqual(transport.notifications_seen, 3)

    def test_non_json_stdout_is_a_protocol_error(self) -> None:
        transport = self.transport(env={"FAKE_NON_JSON_STDOUT": "1"})

        with self.assertRaises(ProtocolError):
            transport.start()

    def test_only_the_exact_timeout_reply_is_replayable(self) -> None:
        timeout = {"code": -32603, "message": "rate limit reset consume timed out"}
        for method, reply, expected in (
            (CONSUME_METHOD, {"id": 1, "error": timeout}, True),
            (CONSUME_METHOD, {"id": 1, "error": dict(timeout, data={})}, False),
            ("initialize", {"id": 1, "error": timeout}, False),
            ("account/read", {"id": 1, "error": dict(timeout, data={})}, None),
            (CONSUME_METHOD, {"id": 1, "error": timeout, "result": None}, None),
            (CONSUME_METHOD, {"id": 1, "error": timeout, "requestId": "future"}, None),
            (CONSUME_METHOD, {"id": 1, "result": {"outcome": "reset"}, "extra": 1}, None),
            (CONSUME_METHOD, {"method": "notice", "error": timeout}, None),
        ):
            with self.subTest(method=method, reply=reply):
                # Deliver one JSONL frame synchronously at flush, without a child process.
                transport = self.transport()
                process = mock.Mock(stdout=io.StringIO(json.dumps(reply) + "\n"))
                transport.process = process
                process.stdin.flush.side_effect = lambda: transport._stdout_loop(process)
                if expected is None:
                    with self.assertRaises(ProtocolError):
                        transport.request(method)
                else:
                    with self.assertRaises(RpcError) as raised:
                        transport.request(method)
                    self.assertIs(guard._is_ambiguous_consume_timeout(raised.exception), expected)

    def test_unsolicited_or_invalid_response_id_is_a_protocol_error(self) -> None:
        transport = self.transport(env={"FAKE_UNSOLICITED_ID": "999"})

        with self.assertRaises(ProtocolError):
            transport.start()

    def test_dropped_consume_times_out_then_replays_with_new_rpc_id(self) -> None:
        transport = self.transport(
            env={
                "FAKE_DROP_CONSUME_RESPONSES": "1",
                "FAKE_REQUIRE_STABLE_REPLAY": "1",
                "FAKE_EXPECTED_CREDIT_ID": "fake-credit-id",
                "FAKE_EXPECTED_IDEMPOTENCY_KEY": IDEMPOTENCY_KEY,
            },
        )
        transport.start()
        params = build_consume_params("fake-credit-id", IDEMPOTENCY_KEY)

        with self.assertRaises(TransportError) as raised:
            transport.request(CONSUME_METHOD, params, timeout=0.25)
        self.assertTrue(raised.exception.after_write)

        # The fake rejects changed replay parameters.  A successful second
        # response therefore proves the new RPC request ID reused the same
        # creditId and idempotency key.
        result = transport.request(CONSUME_METHOD, params)
        self.assertEqual(result, {"outcome": "reset"})

    def test_eof_during_consume_is_an_after_write_transport_error(self) -> None:
        transport = self.transport(env={"FAKE_EOF_ON_CONSUME": "1"})
        transport.start()
        params = build_consume_params("fake-credit-id", IDEMPOTENCY_KEY)

        with self.assertRaisesRegex(TransportError, "stdout closed") as raised:
            transport.request(CONSUME_METHOD, params)

        self.assertTrue(raised.exception.after_write)

    def test_fake_rpc_error_is_not_misclassified_as_transport_success(self) -> None:
        transport = self.transport()
        transport.start()

        # Bypass the guard payload builder solely to make the fake return an
        # RPC error object.  No real app-server is involved.
        with self.assertRaises(RpcError) as raised:
            transport.request(
                CONSUME_METHOD,
                {"creditId": "", "idempotencyKey": IDEMPOTENCY_KEY},
            )

        self.assertTrue(raised.exception.after_write)
        self.assertEqual(raised.exception.method, CONSUME_METHOD)

    def test_large_stderr_is_drained_without_deadlock(self) -> None:
        transport = self.transport(
            env={"FAKE_STDERR_BYTES": str(2 * 1024 * 1024)},
        )

        transport.start()
        account = transport.request("account/read", {"refreshToken": False})

        self.assertEqual(account["account"]["type"], "chatgpt")

    def test_restart_drains_previous_readers_and_uses_fresh_pipes(self) -> None:
        transport = self.transport(env={"FAKE_STDERR_BYTES": "32768"})
        transport.start()
        readers = tuple(transport._readers)
        self.assertEqual(len(readers), 2)
        transport.restart()
        self.assertFalse(any(reader.is_alive() for reader in readers))
        self.assertEqual(transport.request("account/read")["account"]["type"], "chatgpt")
        readers = tuple(transport._readers)
        transport.close()
        self.assertFalse(any(reader.is_alive() for reader in readers))


if __name__ == "__main__":
    unittest.main()
