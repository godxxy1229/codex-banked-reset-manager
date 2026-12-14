"""Deterministic clock measurements. No external time servers."""
import subprocess
import unittest
from unittest import mock

import codex_reset_guard as guard


class ClockTests(unittest.TestCase):
    def test_windows_samples_have_strict_bounds(self):
        for a, b, accepted in [
            ((1, 180), (1, 179), 179.5), ((0, -180), (0, -180), -180),
            ((0, 181), (0, 180), None), ((0, -181), (0, -180), None),
            ((0, 3), (0, 1.99), None), ((1.01, 0), (0, 0), None),
            ((0, float("nan")), (0, 0), None),
        ]:
            with self.subTest(a=a, b=b), mock.patch.object(guard, "_windows_sample", side_effect=[a, b]):
                if accepted is None:
                    with self.assertRaises(guard.GuardError):
                        guard._windows_offset()
                else:
                    self.assertEqual(guard._windows_offset(), accepted)

    def test_one_unreachable_peer_fails_closed(self):
        with mock.patch.object(guard, "_windows_sample", side_effect=[
            (0.01, 0.1), subprocess.TimeoutExpired("w32tm", 6)
        ]), self.assertRaises(guard.GuardError):
            guard._windows_offset()

    def test_localized_output_has_one_numeric_measurement(self):
        result = subprocess.CompletedProcess([], 0, "Headers\n1, 2, 3, +00.010, -01.500\n")
        with mock.patch.object(guard.subprocess, "run", return_value=result):
            self.assertEqual(guard._windows_sample("test"), (0.01, -1.5))
            result.stdout *= 2
            with self.assertRaises(guard.GuardError):
                guard._windows_sample("test")

    def test_only_missing_sample_is_retried(self):
        timeout = subprocess.CompletedProcess([], 0, "1, 2, 3, Error: 0x800705B4")
        reply = subprocess.CompletedProcess([], 0, "1, 2, 3, +00.010, +00.500")
        with (mock.patch.object(guard.subprocess, "run", side_effect=[timeout, reply]) as run,
              mock.patch.object(guard.time, "sleep")):
            self.assertEqual(guard._windows_sample("test"), (0.01, 0.5))
            self.assertEqual(run.call_count, 2)
        with (mock.patch.object(guard.subprocess, "run", return_value=timeout) as run,
              mock.patch.object(guard.time, "sleep"), self.assertRaises(guard.GuardError)):
            guard._windows_sample("test")
        self.assertEqual(run.call_count, 3)

    def test_expiry_jump_resume_and_forced_refresh(self):
        wall = [1000]
        tick = [0]
        clock = guard.VerifiedClock(lambda: wall[0], lambda: tick[0])
        with mock.patch.object(guard, "_os_time_status") as probe:
            for elapsed, adjustment, checks in [(0, 0, 1), (30, 0, 1), (30, 0, 2),
                                                (2, -30, 3), (40, 0, 4)]:
                wall[0] += elapsed + adjustment
                tick[0] += elapsed
                self.assertEqual(clock.now(), wall[0])
                self.assertEqual(probe.call_count, checks)
            clock.verify(force=True)
            self.assertEqual(probe.call_count, 5)


if __name__ == "__main__":
    unittest.main()
