# Local Whisper QA — 2026-10-15

This evidence covers the new local STT adapters and managed runtime. No personal
recordings or native agent sessions were used. Detailed synthetic references,
transcripts, timings and limitations are in [the JSON report](local-whisper-qa.json).

## Environment and results

- Apple M3, 24 GiB unified memory; whisper.cpp 1.9.1 with Metal; pinned base.en
  SHA-256 `a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002`.
- Both server and test clients ran under the included macOS sandbox profile,
  which denies external networking and permits loopback. External hostname and
  numeric-IP probes failed; local inference succeeded.
- Twenty synthetic clean-English utterances, each padded to exactly 10 seconds:
  normalized WER **0.60%**; raw-engine warm p95 **0.138 seconds** across 19 calls
  after the first request. These meet the proposed 10%/3-second gates for this
  narrow corpus only. Audio generation/conversion is outside raw inference timing.
- Technical fixture: one error, “Rust” → “REST”. This is not a guarantee of
  human microphone, accent, vocabulary, or noisy-room accuracy.
- Murmur's compiled adapter transcribed clean WAV and varied 120-second speech;
  digital silence returned empty. Its capture tests separately verify draining,
  resampling and completion through the local adapter.
- Agentflow's compiled adapter transcribed WAV, WebM, MP4 and noisy WAV locally;
  silence returned empty. Observed short-input adapter times were 0.128–0.407s,
  including local format conversion. After the direct-HTTP transport hardening,
  repeated speech checks passed in 0.124–0.161s and silence in 0.027s.
  A 90-second fixture transcribed in 1.099s;
  120 seconds failed with the documented 90-second limit.
- Two independently managed engines ran simultaneously. Repeated start was
  idempotent. Stopping either preserved the other; offline restart passed.
  State directories contained spaces. Startup ranged 0.335–7.837s in these runs.
- Server RSS snapshot: 311,136 KiB. This is not a peak or full Metal memory metric.

## Reproduce the raw-engine benchmark

Install runtime/model explicitly using the runtime guide first. Start an engine
with networking restricted (use a free port and your model path):

```sh
sandbox-exec -f scripts/local-whisper-offline.sb whisper-server \
  --host 127.0.0.1 --port 17865 -m /absolute/path/to/model.bin
```

In another terminal:

```sh
sandbox-exec -f scripts/local-whisper-offline.sb python3 \
  scripts/benchmark-local-whisper.py --url http://127.0.0.1:17865 \
  --output /tmp/local-whisper-benchmark.json
```

The script uses macOS `say` and `ffmpeg`, reads committed synthetic reference
text, generates temporary audio, and deletes that audio when it finishes. It
never downloads a model or submits anything to a native agent. This benchmark
tests the raw engine; the app-specific adapter tests remain necessary.

## Remaining gates and limits

Physical microphone/permission checks, real Control hold/release and focused
app insertion, sleep/wake, and browser hardware acceptance have **not** been
performed. Keep those QA issue checkboxes open. Automated capture, browser and
session fixtures do not prove physical-device behavior.

Raw Whisper produced “you” on digital silence. Both adapters prevent this for
their silence thresholds; noisy silence can still hallucinate. Aborting an HTTP
request prevents insertion/submission but does not promise immediate engine
compute interruption. Local STT does not make separately configured TTS or
native Codex/Claude reasoning local.

## M4 release acceptance

The [M4 synthetic report](local-whisper-m4-qa.json) records whisper.cpp 1.9.1
and the same pinned base.en model on an Apple M4 with 16 GiB. With a Rust build
running concurrently, the first request took 2.508 s, warm p95 was 0.189 s, and
normalized WER was 0.599% for the clean synthetic corpus. The report covers
raw-engine requests and has no process-tree memory measurement. The
[real adapter busy-recovery report](local-busy-recovery.md) separately records
three successful next requests after cancellation on the same hardware class.
Those trials observed busy capacity after cancellation and recovery without an
engine restart. They provide no immediate compute-interruption measurement.

Record the source commit or PR, signed app and engine binary SHA-256, engine
version, model SHA-256, hardware, macOS version, desktop load, and input device
for each new run. Keep the raw-engine result separate from native timing.
For the raw-engine first-request measurement, start a fresh engine and run the
benchmark before sending any inference to it. The warm p95 uses the remaining
clean 10-second clips. The benchmark now also reports the text and word counts
for digital silence, seeded white noise, and a 120-second repetition of the
technical fixture. Diagnostic clips are excluded from clean WER and warm p95.
For native timing, measure Control release to observed insertion and sample
resident memory for the app and its runtime process tree during cold and warm
runs. Preserve the original M3 and M4 reports when adding new evidence.

| Gate | Evidence to record | Status |
| --- | --- | --- |
| Signed app and real microphone | Input device, permission outcome, Control hold/release, supported app, expected synthetic phrase and actual field contents | Outstanding |
| Focus switch | Contents of the original and newly focused fields after switching focus during an attempt | Outstanding |
| Escape and stale completion | Field contents immediately after Escape and after delayed cloud, local, and cleanup results, plus the next attempt's contents | Outstanding |
| Engine interruption and recovery | Time from cancellation until inference stops, how work termination was observed, and whether a fresh request succeeds on the same engine or needs a restart | Immediate interruption outstanding |
| Sleep/wake and device transitions (#61) | Field contents and next-attempt result after sleep/wake and after available input devices are changed or disconnected | Outstanding |
| Offline and mid-utterance failure (#60) | Selected route, network denial and observed failure, actual field contents after late completions, and next-attempt result | Native run outstanding |
| Paired human speech (FlyOnTheWall #118) | Paired WER and cold/warm end-to-end timings with process-tree memory under normal desktop load | Outstanding |
| Noisy silence | Room/device conditions, observed output and field contents for background noise without speech | Outstanding |

Use disposable fields and scripted phrases for native insertion checks. Record
the actual field text, including an empty field where applicable. A paste
dispatch indication alone cannot verify field contents. Keep physical audio and
personal sessions out of regression fixtures.

## Benchmark regression run

- Red: `python3 -m unittest discover -s scripts -p test_benchmark_local_whisper.py`
  first failed because the fixture plan and threshold summary were missing.
  A later red run showed silent synthesis was accepted as a speech fixture.
- Green: the same command passed all three tests. Local `ffmpeg` renders
  confirmed 16 kHz mono PCM16 and exact sample counts for silence, seeded
  noise, and the 120-second loop using a synthetic PCM source. In this
  workspace `say` produced no samples, and the benchmark rejected the
  padded silence instead of submitting it as speech.
- `CARGO_TARGET_DIR="$PWD/target" cargo test --offline --test completion
  --test cleanup_completion --test local_busy --test fallback` passed all
  nine completion and cleanup tests and the fallback cancellation test.
  Eleven fallback tests stopped at denied loopback binds. Cargo stopped
  before running the local busy tests. `cargo fmt --all -- --check` passed.
- `python3 -m unittest discover -s scripts -p test_local_whisper.py -k busy_refuses`
  stopped at the fixture's loopback bind with `PermissionError` in this
  workspace. No new real engine/model result or native-device acceptance was
  measured here.
