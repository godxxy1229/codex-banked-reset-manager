"""Isolated tests for Linux log retention and CLI output."""

import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager


NOW = 1_800_000_000
JOB = "b5cbda53-5eb8-457a-8e17-1e7fa7306a23"


def row(age: int, text: str = "기록") -> bytes:
    payload = {"atUtc": guard._iso_utc(NOW - age), "event": text}
    return (json.dumps(payload, ensure_ascii=False) + "\n").encode()


class LinuxLogTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.logs = self.root / "logs"
        self.logs.mkdir()
        services = manager.LinuxServices(self.root)
        services._guard = guard
        self.controller = manager.Controller(self.root, services=services, now=lambda: NOW)
        self.manager = self.controller.log_path
        self.job = self.logs / f"{JOB}.jsonl"

    def test_timestamp_fast_path_preserves_other_encodings_and_bad_data_fallback(self) -> None:
        text = row(11).decode()
        for encoding in ("utf-8", "utf-8-sig", "utf-16", "utf-32"):
            self.assertEqual(guard._log_timestamp(text.encode(encoding), NOW), NOW - 11)
        self.assertEqual(guard._log_timestamp(b" " + text.encode(), NOW), NOW - 11)
        for bad in (b'x', b'{"atUtc":"bad"}', b'{"event":"\xff"}'):
            self.assertEqual(guard._log_timestamp(bad, NOW), NOW)

    def test_age_boundary_and_owned_files_only(self) -> None:
        first = row(90 * 86400)
        old = row(90 * 86400 + 1)
        self.job.write_bytes(first + old + row(1))
        other = self.logs / "custom.jsonl"
        other.write_bytes(old)
        self.manager.write_bytes(old)
        self.controller._log("blocked", code="TIME", secret="private")
        self.assertEqual(self.job.read_bytes(), first + row(1))
        self.assertEqual(other.read_bytes(), old)
        self.assertEqual(json.loads(self.manager.read_bytes()), {
            "atUtc": guard._iso_utc(NOW), "event": "blocked", "code": "TIME",
        })

    def test_real_byte_limit_across_writers_and_redaction(self) -> None:
        first = row(5, "가" * 300_000)
        second = row(3, "나" * 300_000)
        newest = row(2, "다" * 100_000)
        self.manager.write_bytes(second + first)
        self.job.write_bytes(newest)
        with (
            mock.patch.object(guard, "_is_linux", return_value=True),
            mock.patch.object(guard.time, "time", return_value=NOW),
        ):
            guard._log_event(
                self.root / "manifests" / "job.json",
                {"jobId": JOB, "idempotencyKey": "private"}, "armed", detail="private",
            )
        self.assertEqual(self.manager.read_bytes(), second)
        self.assertTrue(self.job.read_bytes().startswith(newest))
        self.assertNotIn(b"private", self.job.read_bytes())
        self.assertEqual(json.loads(self.job.read_bytes().splitlines()[-1])["event"], "armed")
        self.assertLessEqual(sum(item.stat().st_size for item in self.logs.iterdir()), 2_000_000)

    def test_complete_rows_exact_limit_oversized_and_unordered(self) -> None:
        first, second = row(1), row(2)
        limit = len(first + second)
        self.manager.write_bytes(first + row(5) + row(3, "x" * 100000) + second)
        guard._trim_linux_logs(self.logs, NOW, limit)
        self.assertEqual(self.manager.read_bytes(), first + second)

    def test_older_short_row_cannot_replace_a_newer_evicted_row(self) -> None:
        newest = row(1, "x" * 100)
        oldest = row(3)
        self.manager.write_bytes(row(2, "x" * 80) + newest + oldest)
        guard._trim_linux_logs(self.logs, NOW, len(newest + oldest))
        self.assertEqual(self.manager.read_bytes(), newest)

    def test_equal_seconds_evict_whole_rows_in_original_scan_order(self) -> None:
        age = guard.LOG_MAX_AGE - 10
        first, second, third = row(age, "first"), row(age, "두 번째"), row(age, "third")
        newest = row(1)
        self.manager.write_bytes(first + newest)
        self.job.write_bytes(second + row(age + 1) + third)
        # Deliberately visit the manager first and expose the directory only once.
        files = [(path, path.lstat()) for path in (self.manager, self.job)]
        with mock.patch.object(guard, "_linux_logs", return_value=iter(files)) as scan:
            deadline = guard._trim_linux_logs(self.logs, NOW, len(newest + second + third) - 1)
            scan.assert_called_once()
        self.assertEqual(deadline, NOW + 11)
        self.assertEqual(self.manager.read_bytes(), newest)
        self.assertEqual(self.job.read_bytes(), third)

    def test_evicted_boundary_does_not_set_the_next_expiry(self) -> None:
        oldest = row(guard.LOG_MAX_AGE)
        newest = row(guard.LOG_MAX_AGE - 50)
        self.manager.write_bytes(oldest + newest)
        deadline = guard._trim_linux_logs(self.logs, NOW, len(oldest + newest) - 1)
        self.assertEqual(self.manager.read_bytes(), newest)
        self.assertEqual(deadline, NOW + 51)

    def test_malformed_rows_keep_each_files_mtime_across_cleanup(self) -> None:
        boundary = NOW - guard.LOG_MAX_AGE
        broken = b'x\n\xff\n{"atUtc":"badZ"}\r\n{"atUtc":"2000-01-01T00:00:00Z"\n'
        self.manager.write_bytes(broken + row(guard.LOG_MAX_AGE + 1))
        self.job.write_bytes(broken + row(1))
        os.utime(self.manager, (boundary, boundary))
        os.utime(self.job, (boundary - 1, boundary - 1))
        self.assertEqual(guard._trim_linux_logs(self.logs, NOW), NOW + 1)
        self.assertEqual(self.manager.read_bytes(), broken)
        self.assertEqual(self.job.read_bytes(), row(1))
        guard._trim_linux_logs(self.logs, NOW + 1)
        self.assertFalse(self.manager.exists())

    def test_short_damaged_rows_share_a_single_timestamp_entry(self) -> None:
        self.manager.write_bytes(b"x\n" * 50_000)
        os.utime(self.manager, (NOW, NOW))
        with mock.patch.object(guard.heapq, "heappush", wraps=guard.heapq.heappush) as push:
            guard._trim_linux_logs(self.logs, NOW, 99_999)
            self.assertLessEqual(push.call_count, 1)
        self.assertEqual(self.manager.read_bytes(), b"x\n" * 49_999)

    def test_mid_read_failure_or_short_read_never_publishes_partial_cleanup(self) -> None:
        original = row(guard.LOG_MAX_AGE + 1) + row(1)
        self.manager.write_bytes(original)
        self.job.write_bytes(original)
        files = [(path, path.lstat()) for path in (self.manager, self.job)]
        for read_number in (1, 2):
            for failure in (OSError("read failed"), b""):
                with self.subTest(read_number=read_number, failure=failure):
                    streams = [io.BytesIO(original) for _ in range(2 * read_number)]
                    streams[-1].readline = mock.Mock(side_effect=[row(guard.LOG_MAX_AGE + 1), failure])
                    with (
                        mock.patch.object(guard, "_linux_logs", return_value=iter(files)),
                        mock.patch.object(Path, "open", side_effect=streams),
                        self.assertRaises(OSError),
                    ):
                        guard._trim_linux_logs(self.logs, NOW)
                    self.assertTrue(all(stream.closed for stream in streams))
                    self.assertEqual(self.manager.read_bytes(), original)
                    self.assertEqual(self.job.read_bytes(), original)
                    self.assertEqual(set(self.logs.iterdir()), {self.job, self.manager})

    def test_same_size_replacement_during_reread_aborts_all_changes(self) -> None:
        original = row(guard.LOG_MAX_AGE + 1) + row(1, "a")
        replacement = row(guard.LOG_MAX_AGE + 1) + row(1, "b")
        self.manager.write_bytes(original)
        self.job.write_bytes(original)
        other = self.root / "replacement"
        other.write_bytes(replacement)
        before = self.job.stat()
        os.utime(other, ns=(before.st_atime_ns, before.st_mtime_ns))
        files = [(path, path.lstat()) for path in (self.manager, self.job)]
        read_rows = guard._linux_log_rows
        reads = 0

        def read_and_replace(path, meta, limit):
            nonlocal reads
            yield from read_rows(path, meta, limit)
            reads += 1
            if reads == 4:
                other.replace(self.job)

        with (
            mock.patch.object(guard, "_linux_logs", return_value=iter(files)),
            mock.patch.object(guard, "_linux_log_rows", side_effect=read_and_replace),
        ):
            self.assertEqual(guard._trim_linux_logs(self.logs, NOW), NOW)
        self.assertEqual(self.manager.read_bytes(), original)
        self.assertEqual(self.job.read_bytes(), replacement)

    def test_external_change_while_syncing_temporary_file_is_preserved(self) -> None:
        self.job.write_bytes(row(guard.LOG_MAX_AGE + 1) + row(1))
        replacement = row(0, "external")
        with mock.patch.object(guard.os, "fsync", side_effect=lambda _: self.job.write_bytes(replacement)):
            self.assertEqual(guard._trim_linux_logs(self.logs, NOW), NOW)
        self.assertEqual(self.job.read_bytes(), replacement)
        self.assertEqual(set(self.logs.iterdir()), {self.job})

    def test_quiet_sync_sweeps_once_per_day_without_rewriting_unchanged_files(self) -> None:
        self.manager.write_bytes(row(90 * 86400 + 1))
        self.job.write_bytes(row(60))
        meta = self.job.stat()
        with (
            mock.patch.object(self.controller, "_mutating_operation", return_value={}),
            mock.patch.object(guard, "_trim_linux_logs", wraps=guard._trim_linux_logs) as trim,
        ):
            self.controller.sync(scheduled=True)
            self.controller.sync(scheduled=True)
            trim.assert_called_once()
            self.controller.now = lambda: NOW + 86400
            self.controller.sync(scheduled=True)
            self.assertEqual(trim.call_count, 2)
        self.assertFalse(self.manager.exists())
        self.assertEqual(meta.st_mtime_ns, self.job.stat().st_mtime_ns)

    def test_linked_files_are_untouched(self) -> None:
        external = self.root / "external"
        external.write_bytes(row(91 * 86400))
        os.link(external, self.manager)
        self.controller._log("scheduled")
        guard._trim_linux_logs(self.logs, NOW)
        self.assertEqual(external.read_bytes(), row(91 * 86400))
        self.assertTrue(self.manager.samefile(external))

    def test_cached_sweep_expires_at_exact_boundary(self) -> None:
        self.job.write_bytes(row(90 * 86400))
        self.controller._log("scheduled")
        self.assertTrue(self.job.exists())
        guard.maintain_linux_logs(self.manager, NOW + 1)
        self.assertFalse(self.job.exists())

    def test_cached_writes_still_enforce_shared_limit(self) -> None:
        self.job.write_bytes(row(100, "a" * 1_500_000))
        self.controller._log("scheduled")
        self.assertTrue(self.job.exists())
        guard.maintain_linux_logs(self.manager, NOW + 1, row(0, "b" * 550_000).decode().strip())
        self.assertFalse(self.job.exists())
        self.assertEqual(len(self.manager.read_bytes().splitlines()), 2)

    def test_broken_marker_forces_a_sweep(self) -> None:
        self.controller._log("scheduled")
        (self.root / "state" / "logs.lock").write_bytes(b"0invalid")
        self.job.write_bytes(row(91 * 86400))
        guard.maintain_linux_logs(self.manager, NOW)
        self.assertFalse(self.job.exists())

    def test_append_after_missing_line_break_and_skip_repeated_scan(self) -> None:
        self.manager.write_bytes(row(30).rstrip())
        self.controller._log("scheduled")
        with mock.patch.object(guard, "_trim_linux_logs") as trim:
            self.controller._log("blocked", code="TIME")
            trim.assert_not_called()
        events = [json.loads(line)["event"] for line in self.manager.read_bytes().splitlines()]
        self.assertEqual(events, ["기록", "scheduled", "blocked"])

    def test_busy_lock_does_not_block_scheduled_cleanup(self) -> None:
        self.manager.write_bytes(row(91 * 86400))
        with guard.ManifestLock(self.root / "state" / "logs"), mock.patch.object(guard.time, "sleep") as sleep:
            guard.maintain_linux_logs(self.manager, NOW)
            sleep.assert_not_called()
            self.assertTrue(self.manager.exists())
        guard.maintain_linux_logs(self.manager, NOW)
        self.assertFalse(self.manager.exists())

    def test_failed_replacement_preserves_original(self) -> None:
        original = row(91 * 86400) + row(2)
        self.job.write_bytes(original)
        with mock.patch.object(guard.os, "replace", side_effect=PermissionError):
            self.controller._log("scheduled")
        self.assertEqual(self.job.read_bytes(), original)
        self.assertEqual(set(self.logs.iterdir()), {self.job, self.manager})


@mock.patch.object(manager.sys, "platform", "linux")
class LinuxOutputTests(unittest.TestCase):
    def test_human_status_and_scheduled_output(self) -> None:
        state = {
            "automation": "on",
            "reservationStatus": "waiting",
            "lastResult": {"state": "NO_ACTION", "private": "hidden"},
        }
        with (
            mock.patch.object(manager, "Controller") as controller,
            mock.patch.object(manager.sys, "stdout", new_callable=io.StringIO) as output,
        ):
            controller.return_value.sync.return_value = state
            controller.return_value.bootstrap_status.return_value = state
            self.assertEqual(manager.main(["sync", "--scheduled"]), 0)
            self.assertEqual(output.getvalue(), "")
            self.assertEqual(manager.main(["status", "--json"]), 0)
            self.assertEqual(json.loads(output.getvalue()), state)
            output.seek(0)
            output.truncate()
            self.assertEqual(manager.main(["status"]), 0)
            self.assertIn("Reservation: Waiting", output.getvalue())
            self.assertIn("Last result: No action taken", output.getvalue())
            self.assertNotIn("hidden", output.getvalue())
            state.update(automation="attention", reservationStatus="attention")
            self.assertEqual(manager.main(["sync", "--scheduled"]), 1)
            self.assertIn("codex-reset-manager doctor", output.getvalue())
