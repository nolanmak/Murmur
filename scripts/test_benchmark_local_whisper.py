"""Offline regression tests for the synthetic benchmark report."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import wave

spec = importlib.util.spec_from_file_location(
    "benchmark", Path(__file__).with_name("benchmark-local-whisper.py")
)
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


class BenchmarkReportTests(unittest.TestCase):
    def test_fixture_plan_runs_clean_clips_before_diagnostics(self):
        fixtures = list(benchmark.fixture_plan({"clean1": "Clean", "technical": "Rust"}))
        self.assertEqual(fixtures, [
            ("clean1", "Clean", 10),
            ("technical", "Rust", 10),
            ("silence", "", 10),
            ("noise", "", 10),
            ("maximum_duration", " ".join(["Rust"] * 12), 120),
        ])

    def test_silent_synthesis_cannot_be_reported_as_a_speech_fixture(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            with wave.open(str(directory / "clean1.wav"), "wb") as wav:
                wav.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
                wav.writeframes(bytes(320000))
            with patch.object(benchmark.subprocess, "run"):
                with self.assertRaisesRegex(ValueError, "clean1.*silent"):
                    benchmark.render_fixture("clean1", "Clean", 10, directory)

    def test_quality_and_latency_thresholds_use_only_clean_ten_second_clips(self):
        rows = [
            {"fixture": "clean1", "duration_seconds": 10, "elapsed_seconds": 8.0, "word_errors": 1, "reference_words": 3},
            {"fixture": "clean2", "duration_seconds": 10, "elapsed_seconds": 3.0004, "word_errors": 0, "reference_words": 17},
            {"fixture": "noise", "duration_seconds": 10, "elapsed_seconds": 15.0, "word_errors": 5, "reference_words": 0},
        ]
        report = benchmark.summarize(rows)
        self.assertEqual(report["clean_wer"], 0.05)
        self.assertEqual(report["clean_cold_seconds"], 8.0)
        self.assertEqual(report["clean_warm_p95_seconds"], 3.0004)
        self.assertTrue(report["clean_wer_within_target"])
        self.assertFalse(report["clean_warm_p95_within_target"])
        self.assertEqual(report["results"], rows)
