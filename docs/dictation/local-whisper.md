# Local Whisper dictation

Murmur can transcribe on this Mac using a loopback whisper.cpp server. The menu's
**Transcription** item switches between Deepgram and Local Whisper. Selection is
saved to `~/Library/Application Support/Murmur/speech.json` and snapshotted when
recording starts. Switching during a recording affects the next recording.
Local mode never resolves a Deepgram key or reads Keychain credentials.

Engines can also be switched by saying a command that starts with "Murmur", or
silently with Option+Shift+M. Both check that the engine is ready first; the
[README](../../crates/murmur/README.md#switch-engines-by-voice) lists the
commands and rules.

## Setup

Install a compatible `whisper-server` executable (tested with 1.9.1), then
explicitly install or import a model. See [runtime setup](local-whisper-runtime.md):

```sh
python3 scripts/local-whisper.py --app murmur setup
python3 scripts/local-whisper.py --app murmur start --binary /opt/homebrew/bin/whisper-server
python3 scripts/local-whisper.py --app murmur status
cargo run -- speech local
```

Restart an already-running app after CLI settings changes, or change the provider
in the menu. The default is `http://127.0.0.1:17863`. To use an existing server:

```sh
cargo run -- speech local http://127.0.0.1:8080
```

Only literal loopback addresses are accepted. HTTP redirects and system proxies
are disabled. This external server is never stopped by Murmur. Managed setup,
import, status, startup and shutdown use the helper; run its `--help` for options.
No model download occurs while recording. Deepgram remains the default for
existing installations; `cargo run -- speech deepgram` restores it.

## Recording and privacy

Hold Control, speak, release. Local mode captures at most 120 seconds, converts
in memory to mono 16 kHz PCM WAV, and posts `/inference` after release. It has a
separate 180-second inference timeout. At the maximum duration, the accumulator
keeps exactly the first 120 seconds; late callback samples and synthetic resampler
drain padding are clipped instead of rejecting the completed recording. Escape, focus validation and generation
checks reuse the existing delivery protections. Digital silence is skipped
before inference; this is a conservative amplitude guard, not a speech detector.
The managed engine runs Silero VAD before Whisper (nolanmak/murmur-deprecated#99), so background noise,
room tone and instrumental music return empty text: Murmur shows "No speech
detected" and inserts nothing. Sung vocals are still transcribed, because Silero
treats singing as speech (nolanmak/murmur-deprecated#104). An external server without VAD can still
hallucinate text from noise.

Murmur writes neither audio nor transcripts to history or logs. A separately
configured external server controls its own logs and temporary files. See the
runtime helper documentation for the managed engine log policy.
Cancellation closes Murmur's HTTP request and discards late output. It does not
guarantee that whisper.cpp stops GPU/CPU inference immediately; a busy engine can
continue until its current request completes. No cloud fallback is attempted.

## Acceptance evidence

Issues: nolanmak/murmur-deprecated#56 (provider/capture), nolanmak/murmur-deprecated#57 (managed runtime), nolanmak/murmur-deprecated#58 (QA).

- TDD red: `cargo test --test local_stt local_selection_never_resolves_cloud_credentials`
  failed with E0599, missing `Settings::capture_provider`; implementation then
  passed the same command. The local transport tests were introduced before the
  transport; initial compilation failed while that module/dependency was absent.
- Green: `cargo test --locked --workspace`; `cargo clippy --locked --all-targets -- -D warnings`;
  `cargo fmt --all -- --check`; `sh scripts/build-app.sh` (signed and verified).
- `tests/local_stt.rs`: endpoint restrictions, WAV contract, silent/pre-cancel
  no-connect behavior, persisted settings and invalid-write preservation,
  credential closure never called locally, malformed/missing text/redirect/HTTP
  errors, timeout/cancel, oversize response/audio bounds.
- `tests/capture.rs`: local release drains/resamples microphone fixture to WAV,
  closes the microphone and returns a transcript without cloud credentials.
  Existing Deepgram and delivery/generation tests remain passing.
- Runtime lifecycle tests: `python3 -m unittest discover -s scripts -p 'test_local_whisper.py'`.
- Synthetic real-engine smoke entry:
  `cargo run --example local_transcribe -- http://127.0.0.1:17863 fixture.wav`
  (mono PCM16 16 kHz WAV). This example prints synthetic fixture output for QA.

Real engine benchmark evidence is recorded separately by the integrating agent.
Native microphone, Control hold/release, focus switch, Escape, sleep/wake and
cross-application insertion remain explicit manual acceptance gates. Automated
fixtures do not establish those checks; keep their GitHub checkboxes open until
performed. Runtime cancellation and noisy-silence quality remain limitations.

Boundary TDD: `cargo test --lib maximum_capture_clips_scheduler_overshoot_and_resampler_padding`
first failed with missing `append_local_pcm` (E0425), then passed after bounded
accumulation was introduced. The test preserves the last 10 ms of permitted
speech while discarding a late callback and 200 ms resampler padding.

## Invalid settings recovery

Malformed, unreadable or non-loopback settings keep the menu-bar app open in a
blocked state. The Transcription menu identifies the error and offers an explicit
Local Whisper selection to repair settings. Recording is blocked before microphone
startup or credential resolution; settings are preserved until the user chooses
repair, and remain blocked if saving fails. There is no automatic cloud fallback.
After selecting local, the user can switch to Deepgram with another explicit menu
selection. For filesystem permission errors, fix access to the settings directory
before retrying.

Recovery TDD: `cargo test --test local_stt invalid_settings_block_capture_until_explicit_saved_choice`
failed with missing `Selection` (E0432), then passed with the recoverable state.
Tests also cover invalid endpoints, unreadable settings, failed repair, preserved
bytes before selection and a credential resolver that panics if called while
blocked. Native menu recovery remains a manual UI acceptance check.

## Explicit cloud-to-local fallback (issue nolanmak/murmur-deprecated#60)

Use `murmur speech fallback [URL]`, or the Transcription menu's cloud-to-local
choice. `local` remains strictly local; `deepgram` remains cloud-only. Missing
cloud credentials in fallback mode select local immediately. The local health
probe is bounded to two seconds and runs before microphone startup. Releasing
or cancelling during that probe requires a new deliberate recording.

The initial cloud connection and any startup retry share a two-second budget.
Eligible transient errors get at most one retry per utterance, with replay from
the beginning. The minimum backoff is 100 ms. A provider's Retry-After is
honored in full when it fits the remaining budget. Auth and quota failures go
straight to local. Finalization has a three-second overall budget from when
capture observes release, including microphone stop and any cloud retry.
When the budget expires, the cloud socket is dropped and local inference waits
for the microphone's final audio before starting its own 180-second deadline.

The retained PCM allocation is capped at 1,920,000 samples (3,840,000 bytes).
A cloud retry replays from the same buffer used for local inference. The
winner supplies the whole transcript. The capture generation and original-field
checks still own insertion. The status names the engine during local readiness
checks and identifies the winning provider on completion.

The library suite passed all 14 tests after the fixes, including paused-clock
coverage for the cloud cutoff, auth, quota and rate limits. The following
filters each failed before the corresponding fix.

| Filter for `cargo test --offline --locked --lib <filter>` | Observed failure |
| --- | --- |
| `stalled_initial_handshake_demotes_within_one_start_budget` | The provider was still retrying at the startup cutoff. |
| `stopping_capture_does_not_extend_the_cloud_final_budget` | Deepgram remained active after the release budget expired. |
| `maximum_capture_clips_scheduler_overshoot_and_resampler_padding` | Capacity reached 3,839,680 samples against a 1,920,000-sample cap. |

Run `cargo test --offline --locked --test fallback --test capture --test
streaming --test local_stt` where loopback fixtures can bind. The native
microphone, keyboard, supported-app insertion and timing checks remain open
in nolanmak/murmur-deprecated#58.

Historical M4 smoke evidence recorded on the source branch (2026-10-24),
not rerun as part of this fallback extraction: isolated whisper.cpp 1.9.1 with pinned base.en
SHA-256 `a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002`,
engine and benchmark both launched under `scripts/local-whisper-offline.sb`.
The existing 20 clean synthetic 10-second fixtures measured 0.599% normalized
WER and 0.189s warm p95 raw-engine latency (first request 2.508s). Rust build work
was also running. This is synthetic speech and raw-engine timing, not human
accuracy, release-to-paste latency, a Nova-3 comparison or a completed nolanmak/murmur-deprecated#118 gate.
