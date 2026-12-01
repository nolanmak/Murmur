#!/usr/bin/env python3
"""Opt-in synthetic whisper.cpp benchmark; requires macOS say and ffmpeg, no downloads.

Run with external networking denied after installing/starting the engine.
This tests the raw engine; application adapter and microphone tests are separate.
"""
import argparse
import json
import math
from pathlib import Path
import re
import subprocess
import tempfile
import time
import urllib.request
from urllib.parse import urlsplit
import wave


def words(text):
    return re.findall(r"[a-z0-9]+", text.lower())


def distance(expected, actual):
    row = list(range(len(actual) + 1))
    for i, left in enumerate(expected, 1):
        current = [i]
        for j, right in enumerate(actual, 1):
            current.append(min(current[-1] + 1, row[j] + 1, row[j - 1] + (left != right)))
        row = current
    return row[-1]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        raise ValueError("Benchmark redirects prohibited")


def summarize(results):
    clean = [row for row in results
             if row["fixture"].startswith("clean") and row["duration_seconds"] == 10]
    warm = sorted(row["elapsed_seconds"] for row in clean[1:])
    wer = sum(row["word_errors"] for row in clean) / sum(row["reference_words"] for row in clean)
    p95 = warm[math.ceil(len(warm) * 0.95) - 1]
    return {
        "description": "Raw engine synthetic TTS fixtures, not human microphone accuracy",
        "clean_wer": wer,
        "clean_wer_within_target": wer <= 0.10,
        "clean_cold_seconds": clean[0]["elapsed_seconds"],
        "clean_warm_p95_seconds": p95,
        "clean_warm_p95_within_target": p95 <= 3.0,
        "results": results,
    }


def fixture_plan(corpus):
    for name, reference in corpus.items():
        yield name, reference, 10
    yield "silence", "", 10
    yield "noise", "", 10
    yield "maximum_duration", " ".join([corpus["technical"]] * 12), 120


def render_fixture(name, reference, duration, directory):
    wav = directory / f"{name}.wav"
    if name == "silence":
        source = ["-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono"]
    elif name == "noise":
        source = ["-f", "lavfi", "-i", "anoisesrc=r=16000:a=0.02:c=white:s=42"]
    elif name == "maximum_duration":
        source = ["-stream_loop", "-1", "-i", str(directory / "technical.wav")]
    else:
        aiff = directory / "fixture.aiff"
        subprocess.run(["/usr/bin/say", "-r", "145", "-o", str(aiff), reference], check=True)
        source = ["-i", str(aiff), "-af", "apad"]
    subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *source,
         "-ar", "16000", "-ac", "1", "-t", str(duration), "-c:a", "pcm_s16le", str(wav)],
        check=True,
    )
    if reference:
        with wave.open(str(wav), "rb") as audio:
            if not any(audio.readframes(audio.getnframes())):
                raise ValueError(f"{name}: speech fixture is silent")
    return wav


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    url = urlsplit(args.url)
    if url.scheme != "http" or url.hostname not in ("127.0.0.1", "::1") or url.username or url.password or url.path not in ("", "/") or url.query or url.fragment:
        parser.error("Use a literal loopback HTTP engine URL")
    corpus = json.loads(Path(__file__).with_name("local-whisper-corpus.json").read_text())
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    results = []
    with tempfile.TemporaryDirectory(prefix="local-speech-benchmark-") as temp:
        directory = Path(temp)
        for name, reference, duration in fixture_plan(corpus):
            wav = render_fixture(name, reference, duration, directory)
            boundary = "local-speech-benchmark-fixture"
            body = (f'--{boundary}\r\nContent-Disposition: form-data; name="response_format"\r\n\r\njson\r\n--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="fixture.wav"\r\nContent-Type: audio/wav\r\n\r\n'.encode() + wav.read_bytes() + f'\r\n--{boundary}--\r\n'.encode())
            request = urllib.request.Request(args.url.rstrip("/") + "/inference", data=body, headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
            start = time.monotonic()
            with opener.open(request, timeout=180) as response:
                transcript = json.load(response)["text"].strip()
            elapsed = time.monotonic() - start
            results.append({
                "fixture": name,
                "duration_seconds": duration,
                "elapsed_seconds": elapsed,
                "reference": reference,
                "text": transcript,
                "word_errors": distance(words(reference), words(transcript)),
                "reference_words": len(words(reference)),
            })
            print(name, round(elapsed, 3), flush=True)
    report = summarize(results)
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({key: value for key, value in report.items() if key != "results"}))


if __name__ == "__main__":
    main()
