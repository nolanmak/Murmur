"""Model-free tests of the versioned AMI quality corpus recipe."""
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).parents[1]))
import ami_replay
import benchmark
from test_ami_replay import read_wav, write_wav


class QualityCorpusTests(unittest.TestCase):
    def test_recipe_crops_references_by_channel_and_separates_augmentation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            mic, system = root / "mic.wav", root / "system.wav"
            write_wav(mic, [1000] * 32000)
            write_wav(system, [2000] * 32000)
            words = [
                {"channel": "mic", "start_ms": 100, "end_ms": 200, "text": "Bluetooth"},
                {"channel": "system", "start_ms": 150, "end_ms": 250, "text": "20"},
                {"channel": "mic", "start_ms": 900, "end_ms": 1100, "text": "remote"},
            ]
            sources = {"mic": mic, "system": system}
            provenance = {track: "https://example.invalid/" + track for track in sources}
            for name in ("first", "second"):
                output = root / name
                output.mkdir()
                fixtures = ami_replay.quality_fixtures(
                    output, "ami-test", sources, words, provenance, durations=(1, 1))
                ami_replay.write_json(output / "corpus.json", {"schema_version": 1, "fixtures": fixtures})
            first = benchmark.load_corpus(root / "first" / "corpus.json")["fixtures"]
            second = benchmark.load_corpus(root / "second" / "corpus.json")["fixtures"]
            self.assertEqual([f["sha256"] for f in first], [f["sha256"] for f in second])
            by_role = {(f["kind"], f["track"]): f for f in first}
            self.assertEqual(by_role["human", "mic"]["reference"], "Bluetooth remote")
            self.assertEqual(by_role["human", "system"]["reference"], "20")
            self.assertIn("overlap", by_role["human", "mic"]["tags"])
            self.assertIn("numbers", by_role["human", "system"]["tags"])
            self.assertEqual(by_role["silence", "utterance"]["reference"], "")
            short = [f for f in first if f["kind"] == "human" and f["track"] == "utterance"]
            self.assertEqual([f["reference"] for f in short], ["Bluetooth", "remote"])
            self.assertEqual(short[0]["terms"], ["Bluetooth"])
            self.assertTrue(all(f["duration_ms"] == 1000 for f in short))
            self.assertEqual(read_wav(short[0]["audio_path"])[:4], [1000] * 4)
            noise = by_role["synthetic", "utterance"]
            self.assertIn("noise", noise["tags"])
            self.assertNotEqual(noise["sha256"], short[-1]["sha256"])
            self.assertEqual(noise["reference"], short[-1]["reference"])

    def test_recipe_refuses_to_count_speechless_windows(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            audio = root / "silence.wav"
            write_wav(audio, [0] * 16000)
            sources = {"mic": audio, "system": audio}
            provenance = dict.fromkeys(sources, "https://example.invalid/fixture")
            with self.assertRaisesRegex(ValueError, "spoken windows"):
                ami_replay.quality_fixtures(root, "ami-test", sources, [], provenance, durations=(1,))

    def test_fixture_schedule_covers_requested_duration_buckets(self):
        durations = ami_replay.QUALITY_DURATIONS
        self.assertEqual(len(durations) * len(ami_replay.DEFAULT_MEETINGS), 30)
        self.assertEqual(set(durations), {5, 10, 30, 120})
        self.assertLess(sum(durations), 600)
