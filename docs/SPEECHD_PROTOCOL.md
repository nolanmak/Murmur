# fotw-speechd protocol, version 1 (#243)

`fotw-speechd` is the one helper process that runs FluidAudio's Core ML models
(Parakeet, Silero VAD, and later the streaming and diarization engines) for
Murmur and Murmur. Both apps are Rust and stay Swift-free: they spawn the
helper, talk to it over this protocol, and send it PCM. The helper never opens
the microphone or any capture device.

The Rust side is `crates/fotw-speechd-client`. It contains the frame codec and
message types, the client that owns the helper process, and
`fotw-speechd-fake`, a model-free helper used by the ordinary test suite.

## Transport

The parent starts the helper as a child process and owns its lifetime:

```
fotw-speechd serve --models-root <absolute dir> [--fake-engines]
```

- **stdin** carries frames from the parent to the helper.
- **stdout** carries frames from the helper to the parent. The helper moves its
  own stdout to stderr before loading any framework, so a library that prints
  cannot corrupt the stream.
- **stderr** is diagnostics only. It never carries transcript text.
- EOF on stdin means shut down: the helper finishes nothing, cancels every
  stream and exits 0.

**The helper must never block reading or writing frames on inference.** It
keeps reading stdin and answering `health`, `cancel`, `open_stream` and other
streams' audio while any engine is busy, however long that takes (a
10-minute batch at a real-time factor of 0.1 is a minute of inference). It
queues a stream's audio for that stream's engine, bounded (the Swift helper
fails a stream with `busy` past 2 minutes of backlog). The client kills a
helper that leaves its stdin unread for 2 s or a heartbeat unanswered for
5 s, so a helper that blocked would be killed mid-meeting. `fake-batch` takes
2.5 s to finish to hold both helpers to this (its test tightens both
deadlines to 500 ms).

## Frames

Every message is one frame:

```
u32 big-endian  L        length of everything after this field, 1 ≤ L ≤ 1 MiB
u8              kind     0x01 control, 0x02 audio
L-1 bytes       payload
```

| kind | payload | limit |
|---|---|---|
| `0x01` control | one UTF-8 JSON object with a string `type` | 64 KiB |
| `0x02` audio | `u32` big-endian stream id, then signed 16-bit little-endian mono PCM | 1 MiB frame; ≥ 1 sample; even byte count |

A frame that breaks any of these rules is a **protocol error**, and so is a
control message that is not an object or is missing a required field, and a
*request* of an unknown `type`. A protocol error is fatal to the connection,
in both directions:

- the helper writes `error {code: "protocol", fatal: true}` and exits with
  status 65;
- the client kills the helper, fails every open stream and pending request with
  a protocol error, and restarts it under the restart policy below.

A length is checked before its payload is read, so an oversized frame is
refused without allocating it.

**Forward compatibility.** Additions within version 1 are new optional fields,
new reply or event types, and new engine kinds. Both sides ignore fields they
do not know. The client skips a reply of an unknown `type` that has no `id`,
fails just that request if it has one, and leaves engines of an unknown
`kind` out of the capabilities it reports. Requests cannot grow new types
within a version: a helper refuses one as a protocol error.

## Handshake

The parent speaks first. Nothing else is accepted before it.

```json
→ {"type":"hello","id":0,"protocol":1,"client":"fotwd/0.1.0"}
← {"type":"hello","id":0,"protocol":1,"helper":"fotw-speechd/0.1.0","capabilities":{…}}
```

If the helper does not speak the parent's version it answers
`error {id, code: "version_mismatch", supported: [1]}` and exits 0. If the
helper answers with a different `protocol`, the client refuses it. Either way
the client reports `VersionMismatch` and does **not** retry: a restart cannot
fix a mismatched install.

`capabilities`:

```json
{
  "max_frame_bytes": 1048576,
  "max_streams": 8,
  "engines": [
    {
      "id": "parakeet-unified",
      "kind": "batch",            // batch | streaming | vad | diarization
      "partials": false,
      "languages": ["en"],
      "sample_rates": [16000],
      "max_audio_ms": 600000,     // per stream; absent means unbounded
      "model": {
        "id": "parakeet-unified",
        "repository": "FluidInference/parakeet-unified-en-0.6b-coreml",
        "revision": "d32e972dd4315f1dc3f6be28fb2aab0ab3e80358",
        "license": "CC-BY-4.0",
        "installed": true
      }
    }
  ]
}
```

## Requests and responses

Every request except `audio`, `finish` and `cancel` carries a client-chosen
`id` (u64). Its response carries the same `id`; a failed request is answered
with `error {id, code, message}` instead.

| request | response | notes |
|---|---|---|
| `hello {protocol, client}` | `hello {protocol, helper, capabilities}` | first frame only |
| `load {engine}` | `progress {phase: "load"}`…, then `loaded {engine, model, revision, elapsed_ms}` | local files only; refuses `model_missing` / `model_invalid`. A first load on a machine includes Core ML's compile, tens of seconds |
| `warmup {engine}` | `progress {phase: "warmup"}`…, then `warmed {engine, elapsed_ms}` | runs one silent chunk so the first real request pays no Core ML compile |
| `unload {engine}` | `unloaded {engine}` | refused with `busy` while a stream of that engine is open |
| `open_stream {stream, engine, sample_rate, format, channels, options}` | `stream_opened {stream}` | `format` is `"s16le"`, `channels` 1 |
| `health {}` | `health {uptime_ms, streams, loaded, rss_bytes}` | |
| `install {model, from?}` | `progress {phase: "download" \| "verify", model, bytes, total}`…, then `installed {model, revision}` | **explicit setup only**; see Models |
| `shutdown {}` | `bye {}` | the helper then exits 0 |

Stream messages carry the stream id instead of a request id:

| parent → helper | meaning |
|---|---|
| audio frame | more PCM for that stream, in order |
| `finish {stream}` | no more audio; flush and close |
| `cancel {stream}` | drop the stream now; no further events for it |

| helper → parent | meaning |
|---|---|
| `partial {stream, text, start_ms, end_ms, utterance?}` | provisional text; display only, never persisted. A diarization stream sends it with empty `text` as a progress acknowledgement (see Engines) |
| `final {stream, text, start_ms, end_ms, segments, model, utterance?}` | committed text. A streaming engine sends one per utterance; a batch engine one per `finish`. `segments` is `[{start_ms, end_ms, text?, speaker?}]`, which is also how diarization reports speakers |
| `vad {stream, event, sample, probability}` | `event` is `speech_start`, `speech_end` or (with `options.probabilities`) `probability` |
| `error {stream, code, message}` | terminal for that stream only |
| `closed {stream, reason}` | terminal; `reason` is `finished` or `cancelled` |

`open_stream.options` are all optional: `probabilities` (VAD: report every
chunk's probability), `language` (a BCP 47 hint for multilingual engines) and
`timings` (batch recognizers, #246: the `final` also carries one segment
`{start_ms, end_ms, text}` per word, from the stream's first sample, in
order). Without `timings` a batch `final` is unchanged and its `segments` are
empty. `parakeet-unified` builds the words from FluidAudio's
`transcribeWithTimings` token timings: a SentencePiece piece that starts with
a space or `▁` starts a word, the others continue it, and a word runs from its
first piece's start to its last piece's end. These are emission times, so a
word's start can sit slightly after its true onset. `speaker_threshold`
(diarization, #246) is the cosine distance under which a window's voice joins
a speaker the stream already knows; a smaller value separates similar voices
more readily. Absent, `diarizer` uses FluidAudio's default (0.84, 1.2 × its
0.7 clustering threshold); outside (0, 2) the stream is refused with
`bad_request`. The fakes ignore it.

`utterance` numbers a streaming engine's utterances from 1 within a stream. A
later `partial` with the same `utterance` replaces the earlier one in place,
and the `final` with it commits it (live captions, #245). `progress
{id, phase, model?, bytes?, total?}` reports a slow request's phase:
`download`, `verify`, `load` or `warmup`; unknown phases are allowed.

Times are milliseconds and samples are counted from the stream's first sample.
After `closed` or a stream `error` the helper sends nothing more for that
stream, and the client drops anything that arrives for a stream it has
cancelled. Cancelling one stream never touches another.

Error codes: `version_mismatch`, `protocol`, `bad_request`, `unknown_engine`,
`model_missing`, `model_invalid`, `not_loaded`, `stream_exists`,
`unknown_stream`, `unsupported_format`, `too_long`, `busy`, `engine`,
`install_failed`. The client adds `helper_crashed`, `helper_unresponsive`,
`helper_failed` (restart budget spent) and `timeout`.

## Engines

| id | kind | model | license |
|---|---|---|---|
| `parakeet-unified` | batch | `FluidInference/parakeet-unified-en-0.6b-coreml` | CC-BY-4.0 |
| `silero-vad` | vad | `FluidInference/silero-vad-coreml` | MIT |
| `parakeet-eou-320ms` | streaming, pooled (#245) | `FluidInference/parakeet-realtime-eou-120m-coreml` | NVIDIA Open Model License |
| `parakeet-eou-160ms` | streaming, pooled (#245, not the default) | same repository, its `160ms/` variant | NVIDIA Open Model License |
| `nemotron-3.5` | streaming, one dictation at a time (Murmur #100) | `FluidInference/Nemotron-3.5-ASR-Streaming-Multilingual-0.6b-CoreML` | OpenMDW-1.1 |
| `diarizer` | diarization | `FluidInference/speaker-diarization-coreml` (`pyannote_segmentation`, `wespeaker_v2`) | MIT (pyannote segmentation); CC-BY-4.0 (WeSpeaker embeddings). See [Third-party notices](../THIRD_PARTY_NOTICES.md). |

Each engine states its per-stream bound as `max_audio_ms` in the
capabilities, and a stream past it fails with `too_long`.

- A **batch** stream buffers its audio, at most 10 minutes for
  `parakeet-unified`, and transcribes it on `finish`. Feed it VAD-bounded
  utterances (#244) or post-meeting windows (#246: 30 s with 2 s overlap).
- A **vad** stream answers as audio arrives, in 256 ms steps. Unbounded.
- A **streaming** stream sends `partial`s as audio arrives and a `final` per
  utterance, with `utterance` ids. Unbounded; state is the engine's cache.
  `parakeet-eou-320ms` (live captions, #245) keeps one stream's state per
  model instance, so it loads a pool of two, one per capture leg, each warmed
  at load. A third concurrent stream waits up to 1 s for a slot, then is
  refused with `busy`; a stream that ends in any way returns its slot. Its
  first partial needs about 630 ms of audio (one 320 ms-shift chunk). An
  utterance ends at the model's end-of-utterance signal, held for 640 ms;
  the instance is then reset for the next utterance, so up to one chunk at
  the boundary is not captioned. Captions are display-only. `parakeet-eou-160ms` is the
  same model's 160 ms variant: about half the latency for about three times
  the CPU (see #245 for both measured).
  `nemotron-3.5` (streaming dictation, Murmur #100) treats the whole stream
  as utterance 1. It runs the model's 560 ms and 1120 ms variants in lockstep
  on the same audio: a `partial` with the 560 ms variant's running text
  whenever a step changes it, and on `finish` the 1120 ms variant's last
  partial step padded with silence and decoded into the one `final`. Its
  `options.language` is a language code the model has a prompt for (`en`,
  `de`, `en-GB`…); absent or unknown, the model detects the language. It
  holds one stream's state, so it serves one stream at a time: a second
  waits up to 1 s for the first to end, then is refused with `busy`. Each
  stream starts from a reset state, and `warmup` runs one step of silence
  and resets.
- A **diarization** stream (#246) takes a whole channel of a meeting, up to
  `max_audio_ms` (4 hours for `diarizer`). It processes audio as it arrives
  in 10 s windows, as Muesli's `diarizeRecordedAudio` does: it holds at most
  one window of audio, and its speaker tracker (per stream, reset when it
  opens) keeps embeddings rather than audio, so memory does not grow with the
  meeting. The 10-minute batch bound does not apply to it.
  - After each window it sends `partial {stream, text: "", start_ms: 0,
    end_ms: <ms processed so far>}`. This is progress, not text: the client
    keeps its unacknowledged audio well under the 2-minute backlog by waiting
    on these (`SpeechStream::await_progress`, at most
    `DIARIZATION_MAX_UNACKED_MS` = 60 s ahead). So after `finish` at most that
    much audio and one partial window are left to process, well inside the
    client's 120 s deadline.
  - On `finish` it processes the partial window, if any, and sends one
    `final {text: "", start_ms: 0, end_ms: <total ms>, segments, model:
    "<model>@<revision>"}`. `segments` are `[{start_ms, end_ms, speaker}]`,
    each clipped to its window, sorted by start, with a segment that touches
    or overlaps the same speaker's previous one merged into it. Speakers are
    labelled `"S1"`, `"S2"`, … in order of first appearance, stable within
    that stream only. Silence has no segments.
  - More than 128 speakers fails the stream with `engine`, as Muesli does,
    rather than merging unrelated voices.

With `--fake-engines` the helper serves only model-free engines, which the
ordinary test suites use:

| id | behaviour |
|---|---|
| `fake-batch` | on `finish`, after 2.5 s, `final {text: "samples=<n>"}`, while still serving everything else |
| `fake-stream` | a `partial {text: "samples=<n so far>", utterance: 1}` per audio frame; `final {utterance: 1}` on `finish` |
| `fake-vad` | `speech_start` at the first sample with \|x\| ≥ 16384, `speech_end` at the next all-zero frame |
| `fake-crash` | the process exits with status 70 on its first audio frame |
| `fake-hang` | the process stops reading and answering on its first audio frame |
| `fake-stall` | never answers `finish`, but keeps serving everything else |
| `fake-exit-after-final` | on `finish`, `final` and `closed`, then the process exits with status 70 |
| `fake-captions` | pooled like `parakeet-eou-320ms` (two streams). An utterance runs until an all-zero frame: a `partial {text: "utterance=<u> samples=<n>", utterance: u}` per frame within it, then `final {utterance: u}` with the same text, and the next utterance is `u + 1`. `finish` commits the last one |
| `fake-dictation` | `nemotron-3.5` without a model, in 250 ms (4000-sample) steps: a `partial {text: "steps=<n> lang=<language or auto>", utterance: 1}` when a step completes; on `finish` the last partial step counts as one more, `final {utterance: 1}` with the same text. A frame holding a sample of −32768 fails the stream with `engine`. Like `nemotron-3.5` it has one recognizer, shared by its streams and reset when a stream ends; a second open stream is refused with `busy` |
| `fake-diarizer` | kind `diarization`, 4 h bound, the real diarizer's windows and segment rules with a model-free speaker per 100 ms block (1600 samples): peak \|x\| < 328 is silence, 328 ≤ peak < 16384 one speaker, ≥ 16384 another. Its speaker tracker lives for the stream, like the real one's: a speaker keeps its label across windows. A `partial` per full 10 s window; on `finish`, at once, the `final` (`model: "fake-diarizer@fake"`). A trailing partial block is ignored |
| `fake-words` | kind batch, 10-minute bound. On `finish`, at once, a `final` whose words come from 100 ms blocks: a block whose samples all equal one nonzero v is the word `w<v>`, a run of such blocks with the same v is one word spanning them, anything else is silence, and a trailing partial block is ignored. `text` is the words joined by spaces; `segments` are `[{start_ms, end_ms, text}]` per word with `options.timings`, and empty without, as for `parakeet-unified`; `model: "fake-words@fake"` |

`load` and `warmup` of a fake engine send one `progress` each.

## Models

Each model is pinned to a repository, a full revision and the size and SHA-256
of every file (`helpers/fotw-speechd/Sources/SpeechdCore/PinnedModels.swift`).
Weights are never committed. They live under
`<models-root>/<model id>/<revision>/`, next to a completion marker.

- **Only `install` touches the network**, and only the parent sends it, from an
  explicit setup action (settings, `fotwd stt models install …`), never during
  capture. `install {model, from: "<dir>"}` imports from a local directory
  instead and opens no socket.
- An install downloads into a staging directory, checks every file's size and
  hash, and only then moves the revision into place and selects it. A file that
  fails validation fails the install and leaves the previous selection as it
  was.
- `load` reads only local files and checks every file's size against the pin.
  It never downloads or repairs.

## Lifecycle owned by the client

- **Spawn and restart.** The client spawns the helper, and after a crash
  restarts it with bounded backoff: at most 3 attempts in a row, each at least
  2 s after the previous spawn. A stream that completes resets the count. When
  the budget is spent the client reports `helper_failed` until the app resets
  it. After a restart it replays every `load` and `warmup` the app asked for.
- **Shut down.** `shutdown` returns promptly even mid-restart: the restart
  stops at whatever step it is on (spacing, spawn and handshake, or replayed
  loads) and the helper it started is killed.
- **Crash.** When the helper exits, the client reads what it wrote before
  dying (a last `final`, its own fatal `error`) to the end of its output,
  for at most 250 ms, then fails every open stream with `helper_crashed` and
  every pending request. A crash reaches open streams within 1 s; nothing
  waits on a dead helper.
- **Hang.** While any stream is open the client sends `health` every 1 s,
  one at a time, with a 5 s deadline, so a hung helper is found within 6 s by
  default, even after `finish` when no audio flows. The deadline was 2 s; at
  a load average around 40 a working helper answered late enough to be
  killed mid-caption, so it allows for a starved CPU. Crashes do not wait on
  it: they are found from the process exit, within 1 s. A queue to the helper that stays full for 2 s
  means the same. Either way the client kills it and handles it as a crash, so
  a recording never blocks on transcription. A stream with no result 120 s
  after `finish` means a wedged engine in a helper that still answers, and is
  handled the same way.
- **Sending audio.** `send_audio` waits at most 2 s for room in the queue to
  the helper (then the helper is treated as hung). Call it from a task, never
  a real-time capture callback; there, `try_send_audio` queues one frame
  without waiting and returns `Backpressure` when full, leaving the choice to
  drop or buffer to the caller.
