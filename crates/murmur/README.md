# Dictation (`crates/murmur`)

Murmur's voice dictation and the `murmur` command line. **Hold Control, speak,
release to insert. Esc cancels.** The workflow is inspired by
[Wispr Flow](https://wisprflow.ai/features); there is no affiliation and no
claim of feature parity.

On macOS, dictation runs inside the Murmur app's own process (the `fotwd`
daemon mounts it; see [the merge spec](../../docs/specs/MURMUR_MERGE.md)). Turn
it on from the app's menu-bar icon under **Dictation**. It is off by default
on a Mac that never ran the old standalone Murmur app, and the Accessibility
and Input Monitoring permissions are requested only once it is on. There is no
standalone macOS dictation app any more: `murmur run` on macOS prints
"Dictation runs inside the app. Open it instead."

On Linux, `murmur run` is still the standalone dictation window; see
[Linux desktop controls](#linux-desktop-controls).

## Status

Developer build: hold-Control dictation, Deepgram and local engines with
cloud-to-local fallback, bounded microphone ownership, a nonactivating
indicator, and macOS text insertion. Language selection, vocabulary hints and
spoken snippets have menu controls and editing forms. It is **not
feature-complete or release-validated**; permissions, IME and app/device
compatibility still need the [manual QA checklist](../../docs/dictation/QA.md).

## Build

Dictation is built as part of the app; follow the repository
[README](../../README.md) (`just run`). The `murmur` CLI ships in the bundle
at `Contents/MacOS/murmur`.

1. Turn on **Dictation** in the menu-bar icon's menu. Murmur then requests the
   missing Microphone, Accessibility and Input Monitoring grants one at a
   time. The idle pill and the menu's status line name what is missing, and
   **Set up permissions** opens the pane for the first one.
2. After granting Input Monitoring, choose **Reopen Murmur** if hold-Control
   still does not work.
3. Hold **Control for 350 ms** to begin; a quick tap remains a normal Control
   key, and modified Control shortcuts pass through.
4. Click an editable field, hold Control and speak, then release. Esc or any
   other key cancels.
5. If insertion is blocked, use **Copy Last Transcript (replaces clipboard)**
   and paste manually. After a terminal or browser paste, wait for the text
   to appear, then choose **Restore clipboard from local paste…**.

Space and macOS shortcuts such as Command–Space (Spotlight) and Control–Space
(input source switching, when enabled) keep their system behavior. For
dictation, hold Control alone or choose **Start dictation** in the Dictation
menu. Murmur leaves Keyboard Shortcuts settings as configured.

## Credentials

Inside the app, dictation reads the Deepgram key from one place only: the
app's Keychain item (service `com.flyonthewall.fotw`, account
`apikey:deepgram`), which the recorder writes with `fotwd key set` or its
settings page. Environment variables and `.env` files are ignored there.

The `murmur` CLI and the Linux window resolve it in this order:

1. Nonempty `DEEPGRAM_API_KEY` in the process environment.
2. The first of these files that exists: the one named by `FOTW_ENV_FILE`,
   `.env` beside the app bundle, on Linux `murmur.env` in the
   [settings folder](#linux-settings-and-keys), then `.env` in the working
   directory.
3. The Keychain item above, or on Linux the desktop keyring.

```sh
murmur doctor  # shows the credential source, never the value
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
[QA](../../docs/dictation/QA.md) and [contributing](../../docs/dictation/CONTRIBUTING.md).

Local macOS paste behavior and recovery are documented in [local paste](../../docs/dictation/local-paste.md).

## License

Apache 2.0; see [LICENSE](../../LICENSE), [NOTICE](NOTICE) and
[the provenance record](../../docs/dictation/PROVENANCE.md). Report bugs in
the repository's issues, with synthetic text and no private data in logs or
screenshots; sensitive reports go through [SECURITY.md](../../SECURITY.md).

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

### Switch engines silently

**Option+Shift+M** cycles through the engines that are ready, for when speaking
a command would be heard. The first press shows the next engine; pressing again
while it is on screen moves on, and after about 1.5 seconds without a press the
one shown is checked and saved. It types nothing and needs no permission.

- It makes the same checks as a spoken switch before saving, so an engine whose
  model is still loading is refused and the current engine is kept.
- Pressing it during a dictation does nothing, and starting a dictation drops a
  switch that has not been applied.
- With Offline-all on it offers only local engines.
- To change it, set `"engine_shortcut"` in
  `~/Library/Application Support/Murmur/speech.json` to a letter with two or
  more of `option`, `shift` and `command`, such as `"command+option+e"`, or to
  `"off"`, then reopen Murmur. Control is refused because holding it dictates.

The Transcription menu disables an engine that is not ready and says why, for
example "Local Parakeet — model not installed". It looks at the local engines
every 30 seconds without loading a model. It does not look for the Deepgram key
on a timer, so Deepgram is marked only after the shortcut has looked for one.
While recording, the indicator names the engine: `☁︎ Nova-3`, `⌂ Parakeet`, or
`☁︎→⌂` for Deepgram with a local backup.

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

### Install on Linux

There are no published Linux packages; build from source. The target is Ubuntu
24.04 LTS on amd64. CI builds, installs and drives the window there, and other
distributions and architectures are untested.

```sh
sudo apt-get install build-essential cmake pkg-config libdbus-1-dev libssl-dev \
  python3-gi gir1.2-gtk-3.0 pulseaudio-utils \
  python3-xlib gir1.2-atspi-2.0 at-spi2-core
just linux-install
```

The last line of packages is for typing into X11 fields; without it you copy
each transcript. Rust and `just` are covered in
[CONTRIBUTING](../../CONTRIBUTING.md#prerequisites).

This installs `murmur`, a launcher entry and the license notices under
`~/.local`, or under another folder with `--prefix /absolute/path`. Add
`--autostart` to open Murmur when you log in. Run it again to upgrade.
`just linux-uninstall` removes those files and keeps your settings; add
`--purge` to delete the settings and key file as well.

Murmur needs a graphical session and an audio source on the machine it runs on.
Over SSH or on a server it exits with a message, and in a remote desktop session
it records that computer's microphone, not the one in front of you.

### Linux settings and keys

Settings are in `$XDG_CONFIG_HOME/murmur`, which is `~/.config/murmur` unless
you changed it. If an earlier build left settings in
`~/Library/Application Support/Murmur`, they are used from there until you move
the `.json` files.

To keep a Deepgram key in a file, create it without letting other users read it
and without typing the key into a command:

```sh
mkdir -p ~/.config/murmur
install -m 600 /dev/null ~/.config/murmur/murmur.env
"${EDITOR:-nano}" ~/.config/murmur/murmur.env   # DEEPGRAM_API_KEY=your key
murmur doctor                                    # shows the source, never the key
```

Murmur refuses the file if other users can read it. The process environment and
`FOTW_ENV_FILE` take precedence, as listed under [Credentials](#credentials).

### Linux desktop controls

See the [Linux support matrix](../../docs/dictation/linux-support.md) for capability checks and
native validation status.

On a Linux graphical desktop, install Python 3 with PyGObject and the GTK 3
typelib, plus the PulseAudio utilities (`pactl` and `parec`, version 16 or
later). See [Install on Linux](#install-on-linux). Capture goes through PulseAudio or PipeWire's PulseAudio compatibility
server. It uses the default microphone until you choose another from the list in
the window; the choice is remembered. Open Murmur from the
application launcher, or run `murmur run` from a graphical terminal.

Choose a speech provider with `murmur speech`. Click **Start**, wait for
**Recording**, then click **Stop**. Click **Cancel** or press **Esc** in Murmur
to discard an active recording or processing attempt. Review the result, click
**Copy transcript**, and paste into your destination. The window's status
updates leave focus where you put it.

On X11, hold **Control** in a text field instead, speak and release: the text is
pasted into that field if it still has focus. This also needs `python3-xlib`,
`gir1.2-atspi-2.0` and `at-spi2-core`. Password fields and terminals always go
to review. See [X11 insertion](../../docs/dictation/x11-insertion.md) for what
it checks and how your clipboard is restored. Wayland uses review and copy.

If capture fails, check that the microphone is connected and enabled, and that it
is chosen in the window or is the default input in Sound Settings. If Murmur runs in a sandbox, allow
microphone access and access to the session audio server.
