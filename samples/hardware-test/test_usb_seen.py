"""Host tests of usb_seen.py (no device): the port filter, a round's
verdict, the end of a round and the summary."""

import unittest
from types import SimpleNamespace

import usb_seen as u


class Ports(unittest.TestCase):
    def test_only_the_identity_asked_for(self):
        listing = [
            SimpleNamespace(device="COM5", vid=0x303A, pid=0x1001),
            SimpleNamespace(device="COM3", vid=0xC0DE, pid=0xCAFE),
            SimpleNamespace(device="COM7", vid=None, pid=None),
        ]
        self.assertEqual(u.ports_of(listing, 0x303A, 0x1001), ["COM5"])
        self.assertEqual(u.ports_of(listing, 0x303A, 0x0002), [])


class Rounds(unittest.TestCase):
    def test_left_and_back_in_time_passes(self):
        r = u.round_result([(0.0, True), (0.4, False), (3.1, True)])
        self.assertEqual(r, {"left": True, "back": True, "stayed": False, "gone_s": 2.7,
                             "pass": True})

    def test_back_too_late_fails(self):
        r = u.round_result([(0.0, True), (1.0, False), (40.0, True)])
        self.assertFalse(r["pass"])
        self.assertEqual(r["gone_s"], 39.0)

    def test_never_left_or_never_back_fails(self):
        stayed = u.round_result([(0.0, True)])
        self.assertEqual((stayed["left"], stayed["stayed"], stayed["pass"]), (False, True, False))
        r = u.round_result([(0.0, True), (1.0, False)])
        self.assertEqual((r["left"], r["back"], r["pass"]), (True, False, False))

    def test_a_round_ends_when_back_or_past_its_limits(self):
        self.assertTrue(u.done([(0.0, True), (1.0, False), (2.0, True)], 2.0))
        self.assertFalse(u.done([(0.0, True)], 5.0))
        self.assertTrue(u.done([(0.0, True)], u.LEAVE_WITHIN_S + 1))
        self.assertFalse(u.done([(0.0, True), (1.0, False)], 10.0))
        self.assertTrue(u.done([(0.0, True), (1.0, False)], 1.0 + u.BACK_WITHIN_S + 0.1))

    def test_the_watch_records_each_change(self):
        states = iter([True, True, False, False, True])
        clock = iter([0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9])
        events = u.watch(lambda: next(states), u.done, now=lambda: next(clock), sleep=lambda s: None)
        self.assertEqual([p for _, p in events], [True, False, True])

    def test_summary_counts_the_passes(self):
        rounds = [u.round_result([(0, True), (1, False), (3, True)]),
                  u.round_result([(0, True), (1, False), (6.5, True)]),
                  u.round_result([(0, True)])]
        self.assertEqual(u.summary(rounds),
                         "2 of 3 restarts passed (2 came back, 0 stayed present), longest absence 5.5 s")
        rounds.append(u.with_command(u.round_result([(0, True)]), 0))
        self.assertEqual(u.summary(rounds),
                         "3 of 4 restarts passed (2 came back, 1 stayed present), longest absence 5.5 s")


class Command(unittest.TestCase):
    def test_a_round_passes_only_if_its_command_succeeded(self):
        back = u.round_result([(0.0, True), (0.4, False), (3.1, True)])
        self.assertTrue(u.with_command(back, None)["pass"])
        self.assertTrue(u.with_command(back, 0)["pass"])
        self.assertFalse(u.with_command(back, 1)["pass"])
        self.assertFalse(u.with_command(back, "timeout")["pass"])
        # Stayed present: passes after a restart command that succeeded,
        # never by hand or after a failed command, and says so.
        stayed = u.round_result([(0.0, True)])
        self.assertTrue(u.with_command(stayed, 0)["pass"])
        self.assertFalse(u.with_command(stayed, 1)["pass"])
        self.assertFalse(u.with_command(stayed, None)["pass"])
        self.assertEqual(u.round_line(1, u.with_command(stayed, 0)), "restart 1: PASS stayed present")
        self.assertEqual(u.round_line(2, u.with_command(stayed, None)),
                         "restart 2: FAIL stayed present (by hand: no sign of the restart)")
        self.assertEqual(u.round_line(3, u.with_command(back, 0)), "restart 3: PASS 2.7 s away")

    def test_the_next_round_waits_for_the_command(self):
        import sys
        child = u.subprocess.Popen([sys.executable, "-c", "import time; time.sleep(0.3); raise SystemExit(3)"])
        self.assertEqual(u.finish(child, within_s=10), 3)
        self.assertIsNotNone(child.returncode)

    def test_a_command_still_running_is_stopped_and_fails(self):
        import sys
        child = u.subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
        self.assertEqual(u.finish(child, within_s=0.2), "timeout")
        self.assertIsNotNone(child.returncode)
        self.assertIsNone(u.finish(None))


if __name__ == "__main__":
    unittest.main()
