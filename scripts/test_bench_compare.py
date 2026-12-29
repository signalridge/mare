"""Behaviour of the reference comparison gate: it fails on a repeated slowdown, not on noise."""

import contextlib
import io
import math
import sys
import unittest
from unittest import mock

if sys.platform != "win32":
    from scripts import bench_compare
else:
    bench_compare = None

LIMIT = (150, 1.5)


@unittest.skipIf(sys.platform == "win32", "scripts/bench.py uses fcntl, pty, and Unix sockets")
class CompareTests(unittest.TestCase):
    def test_requires_both_slowdowns_in_the_same_three_pairs(self):
        slow, large_ratio, large_delta = (150, 400), (10, 40), (1000, 1200)
        result = bench_compare.compare([large_ratio, slow, large_delta, slow], LIMIT)
        self.assertEqual((result["hits"], result["suspect"]), (2, False))
        result = bench_compare.compare([slow, large_delta, slow, slow], LIMIT)
        self.assertEqual((result["hits"], result["suspect"]), (3, True))

    def test_one_stall_is_one_hit_and_the_pair_is_kept(self):
        pairs = [(150, candidate) for candidate in (145, 150, 155, 2000)]
        result = bench_compare.compare(pairs, LIMIT)
        self.assertEqual((result["hits"], result["candidate"], result["suspect"]), (1, 152.5, False))

    def test_incomplete_or_unusable_pairs_raise(self):
        pairs = [(150, 150)] * 4
        for bad in (pairs[1:], [*pairs[1:], (0, 145)], [*pairs[1:], (150, math.nan)], [*pairs[1:], (150, math.inf)]):
            with self.subTest(pairs=bad), self.assertRaises(ValueError):
                bench_compare.compare(bad, LIMIT)

    def test_swapping_the_sides_turns_a_suspect_result_clean(self):
        pairs = [(72, 535), (67, 584), (105, 465), (73, 488)]
        self.assertTrue(bench_compare.compare(pairs, LIMIT)["suspect"])
        self.assertFalse(bench_compare.compare([(c, r) for r, c in pairs], LIMIT)["suspect"])


@unittest.skipIf(sys.platform == "win32", "scripts/bench.py uses fcntl, pty, and Unix sockets")
class RunTests(unittest.TestCase):
    def run_gate(self, probe):
        """Run the gate over the startup probe; `probe(binary, call)` returns a time or raises."""
        bench, calls = bench_compare.bench, {"ref": 0, "cand": 0}

        def run_probe(_name, _home, _cwd):
            calls[bench.BIN] += 1
            return {"input_median_ms": probe(bench.BIN, calls[bench.BIN])}

        output = io.StringIO()
        with mock.patch.object(bench, "run_probe", run_probe), mock.patch.object(
            bench, "isolate_network"
        ), mock.patch.object(bench, "BIN"), mock.patch.object(bench, "RUNS"), mock.patch.object(
            bench_compare, "version", str
        ), contextlib.redirect_stdout(output):
            status = bench_compare.run("ref", "cand", ["startup"])
        return status, output.getvalue()

    def test_a_slowdown_fails_only_when_the_retry_repeats_it(self):
        self.assertEqual(self.run_gate(lambda side, _: 100 if side == "ref" else 300)[0], 1)
        self.assertEqual(self.run_gate(lambda side, call: 300 if side == "cand" and call <= 4 else 100)[0], 0)

    def test_a_probe_only_the_reference_fails_is_incomparable(self):
        def probe(side, _):
            if side == "ref":
                raise RuntimeError("no such probe")
            return 100

        status, output = self.run_gate(probe)
        self.assertEqual(status, 0)
        self.assertIn("incomparable: startup", output)

    def test_a_probe_the_candidate_fails_is_incomplete(self):
        def probe(side, _):
            if side == "cand":
                raise RuntimeError("broken")
            return 100

        self.assertEqual(self.run_gate(probe)[0], 2)


if __name__ == "__main__":
    unittest.main()
