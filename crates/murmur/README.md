# Murmur dictation and CLI

On macOS, build and launch Murmur from the repository root using [the app setup
instructions](../../README.md#install). Enable dictation in the app.
**Hold Control, speak, release to insert. Esc cancels.** Use
`cargo run -p murmur -- --help` for the CLI. On Linux, see the desktop controls
below.

## Credentials

For CLI commands that need a Deepgram key, the resolution order is:

1. Nonempty `DEEPGRAM_API_KEY` in the process environment.
2. The file explicitly named by `FOTW_ENV_FILE`, otherwise `.env` beside the app
   bundle, then `.env` in the working directory.
3. Murmur's Keychain entry: service `com.flyonthewall.fotw`, account `apikey:deepgram`.

Use `.env.example` as the schema for your local `.env`. If your file is elsewhere,
specify its path with `FOTW_ENV_FILE`; contents are parsed as data, never executed.
Secrets are never bundled or committed. Keychain may request permission for the app's signing identity.

```sh
cargo run -p murmur -- doctor  # shows credential source, never the value
```

## Behavior and limits

- Microphone capture starts through Control or the Start dictation menu. No
  system-audio or screen recording. Clipboard insertion temporarily retains the
  previous clipboard in memory for restoration.
- Deepgram nova-3, mono 16 kHz PCM, smart formatting and model-improvement opt-out.
  Audio goes directly to Deepgram under your key while dictating; its API charges apply.
- 120-second session limit; bounded audio queue, capture watchdog and network deadlines.
- Audio/transcripts stay in memory. Nothing is written to a history database or log.
  Manual Copy Last Transcript changes the clipboard only when selected. Local
  insertion also uses a temporary clipboard item until explicit restore.
- Focus, field identity, secure-field status and editability are checked before local insertion.
  Local insertion uses a native paste shortcut for recognized text inputs in any app.
  Multiline/control-character output requires manual copying; no Enter key is synthesized.
- Changing apps or fields blocks automatic insertion. Cancelling invalidates late results.
- Optional Deepgram-to-local fallback is explicit; Local Whisper never falls back to cloud. LLM cleanup is separately opt-in; Offline-all selects local speech and disables cleanup. No screen context, analytics or vendor relay.
- The microphone adapter uses the default device. Device faults cancel the current
  dictation; bounded background checks can report when input metadata is stable
  again. Start a new dictation deliberately. See [microphone recovery](../../docs/dictation/microphone-startup.md)
  for ownership limits and the physical-device checks still pending.
- Experimental [RustDesk review mode](../../docs/dictation/rustdesk.md) keeps the transcript for
  explicit review and manual clipboard paste. Automatic remote insertion and the
  macOS/Linux acceptance matrix are not yet verified.

See [architecture](../../docs/dictation/ARCHITECTURE.md), [provenance](../../docs/dictation/PROVENANCE.md),
[QA](../../docs/dictation/QA.md) and [contributing](CONTRIBUTING.md).

Local macOS paste behavior and recovery are documented in [local paste](../../docs/dictation/local-paste.md).

## Contributing and support

Bug reports, documentation improvements, and pull requests are welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md) for the development workflow, or
[open an issue](https://github.com/nolanmak/FlyOnTheWall/issues) with your macOS version,
reproduction steps, and expected behavior. Use synthetic text and remove private
data from logs and screenshots. See [SECURITY.md](SECURITY.md) for sensitive reports.

## License and credits

Murmur is licensed under [Apache 2.0](LICENSE). Component credits are in [NOTICE](NOTICE) and [the provenance record](../../docs/dictation/PROVENANCE.md).
Murmur's dictation workflow was inspired by Wispr Flow.

## Local transcription

Two local engines work offline after an explicit model install:

- **Local Parakeet** (default for new installs): Parakeet Unified 0.6B, English
  only, run by the bundled `fotw-speechd` helper with Silero VAD in front. Install
  its model with **Transcription → Install Parakeet model…** or
  `murmur speech install-parakeet`, then choose **Local Parakeet** or run
  `murmur speech parakeet`. See [Local Parakeet](../../docs/dictation/local-parakeet.md).
- **Local Whisper**: the managed whisper.cpp engine, for languages other than
  English. Choose **Local Whisper** or run `murmur speech whisper`. See
  [setup, privacy and acceptance evidence](../../docs/dictation/local-whisper.md).

A settings file from before Parakeet keeps Whisper as its local engine until you
choose Parakeet.

**Local streaming** (Nemotron 3.5 through the bundled `fotw-speechd` helper)
shows words in the indicator while Control is held and types the final text
about 50 ms after release. Run `murmur speech install-streaming` once, then
choose it in the Transcription menu, run `murmur speech streaming`, or say
"Murmur, use streaming". It falls back to the default local engine (Local Parakeet on a new install)
when it isn't ready, and never uses the cloud. See [local streaming](../../docs/dictation/local-streaming.md).

### Wi-Fi resilience

`murmur speech fallback [parakeet|whisper]` selects Deepgram with a local backup
(the default local engine unless named). The Transcription menu lists every
choice: Deepgram, Local Parakeet, Local Whisper, and Deepgram with either as
backup. Existing saved choices are unchanged. Install the local engine first:
local and fallback modes check it is ready before opening the microphone and
never download a model while recording.

Fallback retains the complete utterance (at most 120 seconds) in memory. A
transient cloud failure gets at most one bounded retry; an unavailable cloud or
stalled finalization sends the whole utterance to the local engine after release.
Only one final transcript is returned. Auth/quota errors demote directly; invalid
requests are surfaced instead of hidden. Rate-limit waits beyond the retry budget
use local rather than retrying early. Escape and original-field validation remain
in force. This is not persistent recording/history and never switches local-only
speech to cloud. See `docs/local-whisper.md` for deadlines and test evidence.

### Switch engines by voice

Hold Control and say only a command, starting with "Murmur":

| Say | Next dictation uses |
|---|---|
| "Murmur, use local" | The default local engine (Local Parakeet on a new install) |
| "Murmur, use Parakeet" | Local Parakeet |
| "Murmur, use Whisper" | Local Whisper |
| "Murmur, use streaming" | Local streaming |
| "Murmur, use Deepgram" (or "use cloud") | Deepgram only |
| "Murmur, use backup" | Deepgram with the default local engine as backup |
| "Murmur, undo" | The engine before the last switch |
| "Murmur, which engine" | Nothing changes; shows the current engine |

The status bubble shows the result for a moment, and a command is never typed.
Rules:
- Only the whole utterance counts. "Tell him to use local" or "Murmur, use local and send it" is dictated normally.
- Naming Parakeet or Whisper, by voice or in the menu, also makes it the default local engine.
- Switching to local, or to backup, first checks that the local engine is ready. If it isn't, Murmur says why and keeps the current engine.
- With Offline-all on, voice can't switch to a cloud engine; use the menu.
- A switch applies from the next dictation.
- Commands are checked before snippets, so a snippet whose cue starts with "Murmur" can't shadow a command.

### Vocabulary and deliberate snippets

Use `murmur vocabulary example vocabulary.json` to create an editable profile,
then `murmur vocabulary import vocabulary.json` to apply it to the next utterance.
Recognition hints are sent to Deepgram; local Whisper explicitly reports that
those hints are unavailable. Exact whole-utterance cues such as “insert snippet
sign off” expand locally with either provider. See [the versioned schema,
limits and import/export commands](../../docs/dictation/vocabulary.md). Native vocabulary editing is available; real-model accuracy evaluation remains in progress.

Choose **Language** in the menu bar, or save it with `murmur language es`
(English is `en`). It shares the per-utterance vocabulary snapshot and profile import/export.
Cloud support and local model capabilities are checked before recording. The
managed runtime supports languages advertised by its loaded model. Default
base.en is English-only; other languages require an explicitly imported
multilingual model. Plain external whisper.cpp servers without capabilities
remain English-only from Murmur's point of view. See [language behavior](../../docs/dictation/vocabulary.md#explicit-language-selection).

### Linux desktop controls

See the [Linux support matrix](../../docs/dictation/linux-support.md) for capability checks and
native validation status.

On a Linux graphical desktop, install Python 3 with PyGObject and the GTK 3
typelib, plus the PulseAudio utilities (`pactl` and `parec`). Capture uses the
default microphone through PulseAudio or PipeWire's PulseAudio compatibility
server. Run `murmur run` from a graphical terminal. For application-menu access,
install `packaging/murmur.desktop` into `~/.local/share/applications/` with
`murmur` on the desktop session's `PATH`.

Choose a speech provider with `murmur speech`. Click **Start**, wait for
**Recording**, then click **Stop**. Click **Cancel** or press **Esc** in Murmur
to discard an active recording or processing attempt. Review the result, click
**Copy transcript**, and paste into your destination. Linux uses manual copy
and paste. The window's status updates leave focus where you put it.

If capture fails, check that the microphone is connected, enabled, and selected
as the default input in Sound Settings. If Murmur runs in a sandbox, allow
microphone access and access to the session audio server.
