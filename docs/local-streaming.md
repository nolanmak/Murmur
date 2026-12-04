# Local streaming dictation (#100)

Words appear in the indicator while Control is held, and the final text is
typed about 50 ms after release. Everything runs on the Mac: Nemotron 3.5 ASR
Streaming 0.6B (multilingual, NVIDIA, OpenMDW-1.1) in FlyOnTheWall's
`fotw-speechd` helper, through FluidAudio and Core ML.

## Setup

1. Build Murmur with the helper bundled (`MURMUR_SPEECHD=1 ./scripts/build-app.sh`).
   Without it, streaming reports that it is unavailable and the batch engine
   takes every dictation. Streaming and Local Parakeet share one helper process.
2. Install the model once: `murmur speech install-streaming` (about 1.2 GB,
   the only step that uses the network), or `--from DIR` to import a local
   copy holding `560ms/` and `1120ms/`.
3. Choose it: the Transcription menu, `murmur speech streaming`, or say
   "Murmur, use streaming".
   A running Murmur picks up a model installed from the CLI the next time it
   loads the engine. If you reinstall over a model it already has loaded (a
   repair), restart Murmur so its helper reads the new copy.

## Behaviour

- **While held**, the microphone's 16 kHz PCM streams to the helper. Its
  partial text replaces the listening bars in the pill, showing the newest
  words that fit (`indicator::live_text`). Partials are display only: they
  are never typed, copied or saved.
- **On release** the stream is flushed (the last partial step is padded and
  decoded) and only the final comes back. The final then goes through the same
  voice-command, snippet, vocabulary-correction, cleanup, focus and generation
  checks as every other engine, so "Murmur, use local" is applied, never typed.
- **Esc** drops the stream, which cancels it in the helper. Each attempt has its
  own `Progress`, so a partial that arrives late can't reach a later dictation.
- **Not ready** before the mic opens (still loading, model not installed, no
  helper, or a language the model has no prompt for): the default local engine
  (Local Parakeet on a new install, Local Whisper for older settings) takes the
  utterance, and the completion says "Streaming not ready; used Local Parakeet".
  Streaming requires the exact saved language code in the model's advertised
  prompt list. For example, advertising `de` alone leaves `de-CH` unsupported.
  The batch engine must pass its own preflight with the same saved code before
  the microphone opens.
- **Failure mid-utterance**: every captured sample is kept. On release, the
  default local engine transcribes it in the same attempt, and the completion
  says "Streaming failed; retried on Local Parakeet". If that is unavailable too,
  nothing is typed and the message names both reasons.
- **Memory.** With streaming chosen only its engine is kept warm: about 1.1 GB
  of wired (Neural Engine) memory plus ~90 MB in the helper. The batch fallback
  loads on demand, and is unloaded again after 60 s without use, because both
  together are about 1.85 GB. Choosing another engine unloads streaming's model.
- **Vocabulary.** The final gets the same vocabulary corrections as every local
  engine (#102) before snippets and cleanup.
- **A helper restart** during an utterance means nothing from that stream is
  typed. The helper client replays the load and warmup, and the next
  dictation's preflight waits for it.
- **Warmup** runs at launch and whenever streaming is chosen: one silent step,
  then a reset.
- **Never cloud.** Offline-all keeps streaming selected. After setup nothing
  on the streaming path opens a network connection: the helper reads models
  only from local files, and only `install` downloads. The acceptance runs
  checked this with the helper under `sandbox-exec` with networking denied;
  Murmur itself does not sandbox the helper.

## The engine

The helper runs the model's 560 ms and 1120 ms variants in lockstep on the same
audio. The 560 ms one gives the partials, a new one at most every 0.56 s. The
1120 ms one gives the final, at 3.4% WER where 560 ms alone gets 4.6%.
Measurements, and why the first-partial gate was restated from 1.0 s to
p95 ≤ 1.3 s, are recorded on
[#100](https://github.com/nolanmak/Murmur/issues/100#issuecomment-6475461561).

## Evidence

`examples/streaming_eval.rs` replays the shared corpus
(`speech-bench/corpus-v2`, FlyOnTheWall #247) through Murmur's real capture
pipeline. A fake microphone plays each clip in real time, the real helper runs
under `sandbox-exec` with the network denied, and Local Whisper is replayed
alongside for comparison:

```sh
cargo run --release --example streaming_eval -- --sandbox \
  --helper <fotw-speechd> --models-root <models> \
  --manifest <corpus-v2/manifest.json> [--music-snr 10] [--whisper http://127.0.0.1:PORT]
```

Results on an M3 MacBook Air (24 GB, AC power, 2026-10-28). The machine was
shared with other builds (load average 3.8–10.5), so these are upper bounds.
36 clips each, warm unless stated:

| Gate | Measured | Result |
|---|---|---|
| First partial after speech onset (restated: p95 ≤ 1.3 s, p50 ≤ 0.8 s) | p50 0.77 s, p95 1.22 s (music 10 dB: 0.79 / 1.49 s) | pass (the original 1.0 s: fail) |
| Release → text, clips ≥ 10 s, p95 ≤ 400 ms | p50 51 ms, p95 83 ms. Local Whisper batch: p50 331 ms, p95 523 ms | pass |
| First dictation after launch ≤ 5th + 20 % | 5 fresh launches: 0.70–1.18× (median 32 vs 31 ms) | pass |
| WER ≤ 4 % (clean), ≤ 8 % (music 10 dB) | 3.60 %, 4.27 % (Local Whisper: 4.64 % clean) | pass |
| Offline after setup | helper under `sandbox-exec (deny network*)` for every run | pass |

Release → text ends when the pipeline returns the text to type. The native
paste is not included.

For a manual language check in a signed app, select German (`de`) with a
streaming model that advertises it and dictate into an owned text field.
Then select German (Switzerland), `de-CH`, with the same model and an English-only
batch engine. Verify that the saved language stays selected, the app reports
the preflight failure before recording, and the text field stays unchanged.
The automated fixture exercises the preflight path without a native mic.

The ordinary suite stays model-free:
- `tests/local_streaming.rs` uses a scripted fake engine.
  The regional-language regression initially accepted `de-CH` on the provider
  switch probe and reached microphone preparation with only `de` advertised.
  Both paths now reject the unsupported streaming prompt.
- `tests/streaming_speechd.rs` runs the real client against FlyOnTheWall's
  `fake-dictation` helper engine.
