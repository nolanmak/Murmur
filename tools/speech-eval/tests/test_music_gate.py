from array import array
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import music_gate  # noqa: E402


class MusicGate(unittest.TestCase):
    def test_clips_are_chosen_by_position_only(self):
        self.assertEqual(music_gate.spaced(list(range(100)), 4), [0, 25, 50, 75])
        self.assertEqual(music_gate.spaced([1, 2], 2), [1, 2])
        self.assertEqual(music_gate.spaced(list(range(100)), 4, 3), [3, 28, 53, 78])
        for items, count, skip in ([1], 2, 0), ([1, 2, 3, 4], 2, 2):
            with self.assertRaises(ValueError):
                music_gate.spaced(items, count, skip)

    def test_music_is_mixed_at_the_stated_level_and_looped(self):
        speech = array("h", [8000, -8000] * 500)
        music = array("h", [100, -100])
        mixed = music_gate.mix(speech, music, 10)
        rest = array("h", (m - s for m, s in zip(mixed, speech)))
        self.assertAlmostEqual(music_gate.level(speech) / music_gate.level(rest), 10 ** 0.5, places=2)
        self.assertEqual(max(music_gate.mix(array("h", [32767] * 4), music, 0)), 32767)

    def test_errors_are_split_by_kind(self):
        words = "one two three four".split()
        self.assertEqual(music_gate.errors(words, words), (0, 0, 0))
        self.assertEqual(music_gate.errors(words, "one too four now".split()), (1, 1, 1))
        self.assertEqual(music_gate.errors(words, []), (0, 4, 0))
        self.assertEqual(music_gate.errors([], words), (0, 0, 4))

    def test_a_failed_clip_is_not_scored_as_silence(self):
        clip = {"id": "vocal-00", "kind": "vocal", "seconds": 60, "text": ""}
        result = {"words": 3, "text": "la la la", "errors": [], "wall_seconds": 1}
        summary = music_gate.summarize([clip], {"vocal-00": result})
        self.assertEqual(summary["vocal"]["per_10_min"], 30)
        with self.assertRaises(ValueError):
            music_gate.summarize([clip], {"vocal-00": {**result, "words": 0, "errors": ["model failed"]}})


if __name__ == "__main__":
    unittest.main()
