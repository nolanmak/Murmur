import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from qualification import load_corpus, score, nearest_rank, private_peak, profile, qualify


def unit(kind, text, segment, **fields):
    return dict(kind=kind, text=text, evidence=[[segment, text]], **fields)


class QualificationTests(unittest.TestCase):
    def setUp(self):
        self.action = unit("action", "Send 12 kits", 0, critical={"number": "12"})
        self.fact = unit("fact", "No refund", 1, critical={"negated": True}, region="end")
        self.fixture = dict(
            id="test", subset="long", segments=["Send 12 kits", "No refund"],
            gold=[self.action, self.fact],
        )

    def test_counts_and_invented_critical_fields(self):
        wrong = dict(self.action, critical={"number": "21"})
        result = score(self.fixture, [self.action, wrong])
        self.assertEqual(result["action"], dict(tp=1, fp=1, fn=0))
        self.assertEqual(result["fact"], dict(tp=0, fp=0, fn=1))
        self.assertEqual(result["critical_errors"], 1)
        self.assertEqual(result["missing_regions"], ["end"])

    def test_alias_requires_support_and_negation(self):
        fixture = dict(self.fixture, gold=[dict(self.fact, aliases=["Refund declined"])])
        claim = dict(self.fact, text="Refund declined")
        self.assertEqual(score(fixture, [claim])["fact"]["tp"], 1)
        result = score(fixture, [dict(claim, critical={"negated": False}),
                                 dict(claim, evidence=[[99, "No refund"]])])
        self.assertEqual(result["critical_errors"], 1)
        self.assertEqual(result["invalid_evidence"], 1)
        self.assertEqual(result["fact"], dict(tp=0, fp=2, fn=1))

    def test_malformed_citation_is_a_scoring_failure(self):
        claim = dict(self.action, evidence=[[0]])
        result = score(self.fixture, [claim])
        self.assertEqual(result["invalid_evidence"], 1)
        self.assertEqual(result["action"], dict(tp=0, fp=1, fn=1))

    def test_abstention_no_action_and_missing_trials(self):
        self.assertEqual(qualify([self.fixture], [])["status"], "UNVERIFIED")
        trials = [dict(id="test", run=i, attempts=[False, True], claims=[])
                  for i in range(1, 4)]
        self.assertEqual(qualify([self.fixture], trials)["status"], "FAIL")
        empty = dict(self.fixture, gold=[], subset="negative")
        self.assertEqual(qualify([empty], trials)["status"], "PASS")
        trials[1]["claims"] = [self.action]
        report = qualify([empty], trials)
        self.assertEqual(report["status"], "FAIL")
        self.assertEqual(report["runs"][1]["no_action_errors"], 1)

    def test_each_generation_must_pass_and_retries_are_bounded(self):
        trials = [
            dict(id="test", run=i, attempts=[True], claims=[self.action, self.fact])
            for i in range(1, 4)
        ]
        report = qualify([self.fixture], trials)
        self.assertEqual(report["status"], "PASS")
        self.assertEqual(report["runs"][0]["decision"].get("precision"), 1.0)
        trials[1]["claims"] = [self.fact]
        report = qualify([self.fixture], trials)
        self.assertEqual(report["status"], "FAIL")
        self.assertEqual(report["runs"][1]["subsets"]["long"]["action"]["recall"], 0.0)
        trials[1]["claims"] = [self.action, self.fact]
        trials[1]["attempts"] = [False, False, True]
        self.assertEqual(qualify([self.fixture], trials)["runs"][1]["schema_failures"], 1)

    def test_incremental_private_accounting_excludes_shared_mappings(self):
        baseline = [{"pid": 1, "private_bytes": 100, "shared_bytes": 4000}]
        samples = [
            [{"pid": 1, "private_bytes": 150, "shared_bytes": 4000},
             {"pid": 2, "private_bytes": 200, "shared_bytes": 4000}],
            [{"pid": 1, "private_bytes": 175, "shared_bytes": 4000}],
        ]
        self.assertEqual(private_peak(baseline, samples), 250)
        with self.assertRaises(ValueError):
            private_peak(baseline, [samples[0] + [samples[0][0]]])

    def test_nearest_rank_and_profile(self):
        self.assertEqual(nearest_rank(range(1, 21)), 19)
        limits = dict(warm_ms={"10": 300, "60": 900}, cold_load_ms=60,
                      completion_ms=1000, private_bytes=2500)
        trials = [
            dict(minutes=minutes, resident=True, elapsed_ms=elapsed,
                 private_bytes=2500, ok=True)
            for minutes, elapsed in [(10, 300), (60, 900)] for _ in range(20)
        ] + [
            dict(minutes=minutes, resident=False, load_ms=60, elapsed_ms=999,
                 private_bytes=2500, ok=True)
            for minutes in (10, 60) for _ in range(5)
        ]
        traces = [dict(background_bytes=background, seconds=1800, baseline_seconds=1800,
                       swap=[30, 34], baseline_swap=[80, 84], pressure_seconds=5,
                       private_bytes=2500)
                  for background in (0, 2**30)]
        self.assertEqual(profile(limits, trials, traces, ram_bytes=8*2**30)["status"], "PASS")
        self.assertEqual(profile(limits, trials[1:], traces, ram_bytes=8*2**30)["status"],
                         "UNVERIFIED")
        relaxed = dict(limits, private_bytes=3*2**30)
        self.assertEqual(profile(relaxed, trials, traces, ram_bytes=8*2**30)["status"], "FAIL")
        large_limits = dict(limits, private_bytes=16 * 2**30, cold_load_ms=100)
        large_trials = [dict(trial, private_bytes=12 * 2**30) for trial in trials]
        large_traces = [traces[0], dict(traces[1], background_bytes=((64 * 2**30) + 19) // 20,
                                       private_bytes=12 * 2**30)]
        self.assertEqual(profile(large_limits, large_trials, large_traces,
                                 ram_bytes=64 * 2**30)["status"], "PASS")
        trials[0]["ok"] = False
        self.assertEqual(profile(limits, trials, traces, ram_bytes=8*2**30)["status"], "FAIL")
        trials[0]["ok"] = True
        trials[-1]["load_ms"] = 61
        self.assertEqual(profile(limits, trials, traces, ram_bytes=8*2**30)["status"], "FAIL")
        trials[-1]["load_ms"] = 60
        traces[0]["swap"] = [30, 35]
        self.assertEqual(profile(limits, trials, traces, ram_bytes=8*2**30)["status"], "FAIL")
        traces[0]["swap"] = [30, 34]
        traces[1]["private_bytes"] += 1
        self.assertEqual(profile(limits, trials, traces, ram_bytes=8*2**30)["status"], "FAIL")

    def test_frozen_corpus(self):
        fixtures = load_corpus()
        self.assertGreaterEqual(sum(f["subset"] == "ordinary" for f in fixtures), 30)
        self.assertGreaterEqual(sum(f["subset"] == "negative" for f in fixtures), 10)
        self.assertEqual({f["minutes"] for f in fixtures if f["subset"] == "ordinary"},
                         {5, 10, 30, 60})
        self.assertEqual(len({f["id"] for f in fixtures}), len(fixtures))
        for fixture in fixtures:
            with self.subTest(fixture=fixture["id"]):
                result = score(fixture, fixture["gold"])
                self.assertEqual(result["invalid_evidence"], 0)
                self.assertEqual(result["critical_errors"], 0)
                self.assertEqual(result["missing_regions"], [])
                for kind in ("action", "decision", "fact"):
                    self.assertEqual(result[kind]["fp"], 0)
                    self.assertEqual(result[kind]["fn"], 0)
        long = [f for f in fixtures if f["subset"] == "long"]
        self.assertGreaterEqual(len(long), 3)
        for fixture in long:
            self.assertEqual(sum(len(s.split()) for s in fixture["segments"]), 60_000)
            self.assertEqual(sum(len(s.split()) for s in fixture["segments"][:1500]), 30_000)


if __name__ == "__main__":
    unittest.main()
