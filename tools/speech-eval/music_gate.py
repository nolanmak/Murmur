"""Build the music-gate corpus (#258) from public audio, and score a run of it.

    python3 -I music_gate.py build --musan DIR --librispeech DIR --output DIR
    python3 -I music_gate.py score --corpus DIR --run RUN.jsonl [--run ...]

``build`` picks clips by rule, never by listening, so the result cannot be
tuned by choosing them: evenly spaced through the sorted names.

- ``vocal`` / ``instrumental``: 12 MUSAN music clips each, by MUSAN's own
  ANNOTATIONS, 60 s from 30 s in.
- ``noise``: 60 MUSAN noise clips of at least 3 s, up to 10 s each.
- ``speech``: one LibriSpeech dev-clean utterance of 5-20 s from each of 36
  speakers.
- ``speech_music``: the same 36 with vocal music 10 dB below the speech.
- ``two_track``: vocal music on the system leg with speech on the microphone.

``--skip N`` builds a disjoint set the same way. Choose thresholds on one set and
report them on another.

It writes WAVs, ``clips.tsv`` for ``vad_gate_eval``, and ``manifest.json`` with
the source of every clip. No audio is written to Git.

MUSAN (openslr.org/17) and LibriSpeech (openslr.org/12, CC BY 4.0) carry their
own licenses. Standard library only.
"""
import argparse
from array import array
import json
import math
from pathlib import Path
import subprocess
import sys
import wave

sys.path.insert(0, str(Path(__file__).resolve().parent))
from speech_eval import tokenize  # noqa: E402

RATE = 16_000
MUSIC_SNR_DB = 10


def spaced(items, count, skip=0):
    """``count`` items evenly spaced through ``items``, ``skip`` places on."""
    if len(items) < count:
        raise ValueError(f"need {count} items, have {len(items)}")
    if skip >= len(items) // count:
        raise ValueError(f"skip {skip} would repeat a clip")
    return [items[index * len(items) // count + skip] for index in range(count)]


def read(path):
    if path.suffix == ".flac":
        raw = subprocess.run(
            ["ffmpeg", "-v", "error", "-i", str(path), "-ac", "1", "-ar", str(RATE), "-f", "s16le", "-"],
            check=True, capture_output=True).stdout
    else:
        with wave.open(str(path), "rb") as source:
            if (source.getnchannels(), source.getsampwidth(), source.getframerate()) != (1, 2, RATE):
                raise ValueError(f"{path}: expected mono PCM16 16 kHz")
            raw = source.readframes(source.getnframes())
    return array("h", raw)


def write(path, pcm):
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as out:
        out.setnchannels(1)
        out.setsampwidth(2)
        out.setframerate(RATE)
        out.writeframes(pcm.tobytes())


def level(pcm):
    return math.sqrt(sum(s * s for s in pcm) / max(1, len(pcm)))


def mix(speech, music, snr_db):
    """Speech at its own level with ``music`` looped ``snr_db`` below it."""
    gain = level(speech) / max(1.0, level(music)) / 10 ** (snr_db / 20)
    return array("h", (max(-32768, min(32767, round(s + gain * music[i % len(music)])))
                       for i, s in enumerate(speech)))


def annotated(musan, vocals):
    found = []
    for notes in sorted(musan.glob("music/*/ANNOTATIONS")):
        for line in notes.read_text(encoding="utf-8").splitlines():
            fields = line.split()
            if len(fields) >= 3 and fields[2] == vocals:
                path = notes.parent / f"{fields[0]}.wav"
                if path.is_file():
                    found.append(path)
    return sorted(found)


def utterances(librispeech, skip=0):
    """One 5-20 s utterance of each speaker, with its text, after ``skip``."""
    for speaker in sorted(p for p in librispeech.iterdir() if p.is_dir()):
        left = skip
        for path in sorted(speaker.glob("*/*.flac")):
            pcm = read(path)
            if not 5 * RATE <= len(pcm) <= 20 * RATE:
                continue
            if left == 0:
                notes = path.with_name(path.stem.rsplit("-", 1)[0] + ".trans.txt")
                text = dict(line.split(" ", 1) for line in notes.read_text().splitlines())
                yield path.stem, text[path.stem], pcm
                break
            left -= 1


def build(args):
    out = args.output.resolve()
    clips = []

    def add(kind, source, pcm, text="", mic=None):
        name = f"{kind}-{sum(c['kind'] == kind for c in clips):02}"
        path = out / kind / f"{name}.wav"
        write(path, pcm)
        clip = {"id": name, "kind": kind, "source": source, "seconds": len(pcm) / RATE,
                "text": text, "path": str(path)}
        if mic is not None:
            write(path.with_suffix(".mic.wav"), mic)
            clip["mic"] = str(path.with_suffix(".mic.wav"))
        clips.append(clip)

    music = {}
    for kind, vocals in (("vocal", "Y"), ("instrumental", "N")):
        music[kind] = []
        for path in spaced(annotated(args.musan, vocals), 12, args.skip):
            pcm = read(path)[30 * RATE:90 * RATE]
            music[kind].append(pcm)
            add(kind, path.name, pcm)
    noise = [p for p in sorted(args.musan.glob("noise/*/*.wav")) if p.stat().st_size > 44 + 3 * RATE * 2]
    for path in spaced(noise, 60, args.skip):
        add("noise", path.name, read(path)[:10 * RATE])
    speech = [u for _, u in zip(range(36), utterances(args.librispeech, args.skip))]
    if len(speech) != 36:
        raise ValueError("need 36 LibriSpeech speakers")
    for name, text, pcm in speech:
        add("speech", name, pcm, text)
    for index, (name, text, pcm) in enumerate(speech):
        vocal = music["vocal"][index % 12]
        add("speech_music", f"{name} + vocal-{index % 12:02}", mix(pcm, vocal, MUSIC_SNR_DB), text)
    for index, pcm in enumerate(music["vocal"]):
        talk = array("h")
        for offset in range(36):
            talk.extend(speech[(index * 3 + offset) % 36][2])
            if len(talk) >= len(pcm):
                break
        add("two_track", f"vocal-{index:02} + speech", pcm, mic=talk[:len(pcm)])
    (out / "clips.tsv").write_text("".join(
        "\t".join([c["id"], c["path"], *([c["mic"]] if "mic" in c else [])]) + "\n" for c in clips))
    (out / "manifest.json").write_text(json.dumps(clips, indent=1))
    print(f"{len(clips)} clips in {out}")


def errors(reference, hypothesis):
    """(substitutions, deletions, insertions) of the best alignment."""
    row = [(j, 0, 0, j) for j in range(len(hypothesis) + 1)]
    for i, wanted in enumerate(reference, 1):
        above, row = row, [(i, 0, i, 0)]
        for j, got in enumerate(hypothesis, 1):
            miss = wanted != got
            cost, sub, dele, ins = above[j - 1]
            best = (cost + miss, sub + miss, dele, ins)
            cost, sub, dele, ins = above[j]
            best = min(best, (cost + 1, sub, dele + 1, ins))
            cost, sub, dele, ins = row[j - 1]
            row.append(min(best, (cost + 1, sub, dele, ins + 1)))
    return row[-1][1:]


def summarize(clips, results):
    """Per kind: words per ten minutes without speech, WER with it, and speed."""
    summary = {}
    for kind in dict.fromkeys(c["kind"] for c in clips):
        group = [(c, results[c["id"]]) for c in clips if c["kind"] == kind]
        failed = [r["errors"] for _, r in group if r["errors"]]
        if failed:
            raise ValueError(f"{kind}: {failed[0]}")
        seconds = sum(c["seconds"] for c, _ in group)
        row = {"clips": len(group), "minutes": round(seconds / 60, 2)}
        if kind == "two_track":
            row["rtf"] = round(sum(r["wall_seconds"] for _, r in group) / seconds, 4)
        elif group[0][0]["text"]:
            totals = [0, 0, 0]
            words = 0
            for clip, result in group:
                reference = tokenize(clip["text"].lower())
                words += len(reference)
                counts = errors(reference, tokenize(result["text"].lower()))
                totals = [a + b for a, b in zip(totals, counts)]
            row.update(words=words, wer=round(100 * sum(totals) / words, 2),
                       deleted=round(100 * totals[1] / words, 2),
                       inserted=round(100 * totals[2] / words, 2))
        else:
            words = sum(r["words"] for _, r in group)
            row.update(words=words, per_10_min=round(words / seconds * 600, 2),
                       clips_with_words=sum(r["words"] > 0 for _, r in group))
        summary[kind] = row
    return summary


def score(args):
    clips = json.loads((args.corpus / "manifest.json").read_text())
    for run in args.run:
        results = {r["id"]: r for r in map(json.loads, run.read_text().splitlines())}
        print(json.dumps({"run": run.stem, **summarize(clips, results)}, indent=1))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    builder = commands.add_parser("build")
    builder.add_argument("--musan", type=Path, required=True)
    builder.add_argument("--librispeech", type=Path, required=True, help="the dev-clean directory")
    builder.add_argument("--output", type=Path, required=True)
    builder.add_argument("--skip", type=int, default=0,
                         help="take the clips this many places on: a disjoint set of the same kind")
    builder.set_defaults(run_command=build)
    scorer = commands.add_parser("score")
    scorer.add_argument("--corpus", type=Path, required=True)
    scorer.add_argument("--run", type=Path, action="append", required=True)
    scorer.set_defaults(run_command=score)
    args = parser.parse_args()
    args.run_command(args)


if __name__ == "__main__":
    main()
