# Murmur

Formerly FlyOnTheWall. The app's identity (bundle identifier, keychain service, data folder) is unchanged, so an existing library and its permissions carry over; see the [release note](docs/RENAME_TO_MURMUR.md).

An open-source, local-first meeting recorder for macOS, with hold-Control voice dictation built in ([dictation](crates/murmur/README.md), off until you turn it on). It captures system audio and your microphone as two separate streams with **no bot joining the call**, transcribes them live through **Deepgram with your own API key** or **on your Mac with whisper.cpp**, and turns each finished meeting into a title, a summary that cites the transcript, and action items whose evidence is checked, using a summary engine you choose. The meeting library is a SQLCipher-encrypted database on your own disk. New archived recordings are encrypted with age — see [Privacy](#privacy).

> **Status: pre-release.** macOS only (14.4 or later), built from source. There are no signed or prebuilt releases. Capture, live Deepgram transcription, the encrypted library, summaries, exports and the web dashboard are implemented and wired together; the largest gaps are listed under [Known gaps](#known-gaps). **[docs/REQUIREMENTS.md](docs/REQUIREMENTS.md)** is the 2026-08 design record, not a description of the current code; work is tracked in [issues](https://github.com/nolanmak/Murmur/issues).

### Known gaps

- **A recording in progress is not encrypted until it is archived, nor are session files an older build kept. Neither are recordings archived by an older build until you run `fotwd encrypt-recordings`.**
- **Two speech-to-text engines: Deepgram, or whisper.cpp on your Mac.** Choose local Whisper, Deepgram, or Deepgram with offline backup in the dashboard’s Transcription panel. Model setup is explicit and checksum-verified ([#33](https://github.com/nolanmak/Murmur/issues/33)); Apple’s SpeechAnalyzer is not used. Recovery work remains tracked in [#12](https://github.com/nolanmak/Murmur/issues/12). `fotwd key set` already accepts `elevenlabs` and `openai` keys, but nothing uses them yet.
- **Native controls require signed-app laptop acceptance.** App-bundle serving launches and `fotwd shell` connect the menu bar, consent prompt and nonactivating recording indicator to the same recorder as the dashboard. Owned AppKit controls and device-free regressions pass; actual LaunchServices/TCC, global hotkey/focus, fullscreen and device acceptance remain open in [#58](https://github.com/nolanmak/Murmur/issues/58). See [native behavior and evidence](docs/native-connected-shell-progress.md).
- **Notes are editable during and after recording.** Autosave, explicit retry, revision conflicts and recording-time block anchors are implemented. Acknowledged recording drafts are recoverable from the encrypted library; unacknowledged keystrokes can still be lost in a crash. Physical keyboard/IME and the remaining editor acceptance are tracked in [#122](https://github.com/nolanmak/Murmur/issues/122) and [#13](https://github.com/nolanmak/Murmur/issues/13); see [notes behavior and limits](docs/notes-editor.md).
- **Echo cancellation is still being qualified.** The recording runtime has explicit processing hooks, but an acoustic backend has not passed the remaining quality/physical acceptance gates. See [#72](https://github.com/nolanmak/Murmur/issues/72) and [processing status](docs/DURABLE_SPEECH.md#explicit-recording-pump-audio-processing).
- **Windows and Linux** capture backends are empty placeholders (milestone M4).

For an existing installation, see the [upgrade checkpoint](docs/UPGRADE_CHECKPOINT.md)
for what is available to try, what remains unverified, and how to keep a rollback.

## The three commitments

1. **No open-core.** No paid tier, no reserved features, ever. (`anarlog` gates hosted models behind Pro; `meetily` gates speaker diarization behind PRO.)
2. **BYO cloud STT as the first-class path** — keys in the OS keychain, audio going only to the endpoint you configured, no vendor relay. Not local Whisper with cloud as an upsell.
3. **Consent as a product feature** — a non-dismissable recording indicator, a disclosure kit, and a jurisdiction warning engine. Not a paragraph in a ToS.

## Features

- **Two-stream capture.** Core Audio process taps record system audio and the default microphone into a crash-safe session on disk as the audio arrives, so a crash, a network stall or a provider outage does not lose the recording. Nothing records until you press **Start** in the dashboard, and Start is enabled only once you tick *everyone consented*.
- **Live transcription.** Both streams are transcribed while you record and the transcript appears in the dashboard as it arrives: by Deepgram with your key, or on this Mac with whisper.cpp after `fotwd stt local`, in which case no audio leaves the machine. With neither, the meeting is still recorded, just not transcribed.
- **An encrypted, searchable library.** SQLCipher, with full-text search over titles, transcripts, notes and summaries. Its key lives in the macOS keychain, behind a mandatory [Recovery Key](#your-recovery-key).
- **Summaries.** Each finished meeting gets a title, a summary that cites transcript segments, and action items whose evidence is checked before they are kept. Templates are Markdown files; `fotwd templates install` copies the built-in ones to `~/.flyonthewall/templates` for you to edit.
- **Exports.** `fotwd export <id>` writes one meeting as Markdown, text or JSON. `fotwd export-all <dest> --yes-plaintext` writes a lossless archive of the whole library that `fotwd import` reads back. If an export is interrupted or fails, rerun it with `--resume`. Treat the archive as incomplete until export succeeds, even if `library.json` is present. `fotwd export-okf <dest>` writes a folder of Markdown an agent can index. All of them are plain text. Markdown and text exports include the primary transcript's recorded engine history on the original recording clock, with explicit unknown history for older transcripts.
- **An MCP server.** `fotwd mcp` gives a local agent (Claude Desktop, Cursor and others) three read-only tools over the library, on stdio. Started with `--client claude-code` or `--client codex`, it also offers `save_summary`, which appends a new current summary version (older versions are kept).
- **GitHub export**, off by default: commits meetings as Markdown to a repository you choose, using your own `gh` login.
- **Attendee release**, off by default: emails a reviewed copy of a meeting (summary, decisions, action items and a cleaned transcript) to its invitees in domains you allow, through your own `gws` login. A model review of the exact email runs first, and in the default approval mode you approve each one. See [docs/ATTENDEE_RELEASE.md](docs/ATTENDEE_RELEASE.md).
- **Audio retention.** The daemon deletes a meeting's audio 30 days after its transcript is ready, and the oldest audio first once the total passes 20 GiB. Transcripts are kept. `fotwd retention` shows what a sweep would delete without deleting anything; `--days` and `--budget-gib` change the two limits.
- **Consent tools.** `fotwd disclose` prints a notice for the meeting chat, a blurb for the calendar invite and a script to say out loud. See [docs/CONSENT.md](docs/CONSENT.md).

### Shareable meeting documents

Finished meetings can prepare an editable document shaped by the conversation's
purpose: a video brief, client recap, project plan, or another suitable format.
Click **Create & download .md** to generate and automatically download a document.
Use **Customize** for purpose and audience, **Review or edit** for changes, or
**Print / PDF** to save a PDF. Automatic
drafts use your configured summary engine and can be turned off in that panel.
Original recordings stay intact. Downloads are explicit; configured GitHub auto-export also syncs saved briefs and summaries. See
[Sharing documents](docs/SHARING_DOCUMENTS.md) for behavior and limits.

### Transcript timing and browsing while recording

Transcript timestamps start at the first recognized speech, with one shared zero
for your microphone and the call audio. Lines are shown chronologically, even
when one speaker's transcription arrives later. Live timestamps can adjust when
an earlier utterance finishes transcribing. The recording-duration indicator
still measures time since capture started.

You can open older meetings while recording; their transcripts stay separate.
Use **Return to recording** to resume the live view without losing its history.
After a connection interruption, the dashboard recovers available live history
and warns if its bounded replay cannot recover everything. The saved transcript
remains authoritative after Stop.

Original recording offsets and audio are unchanged. Structured exports preserve
those offsets plus `speech_origin_ms`; human-readable transcripts show time since
first speech. Trimmed sharing documents keep the full transcript's origin, and
actual clock times still come from recording start plus the original offset.

### Recording guardrails

UI recordings automatically stop after two hours, with a visible countdown
and a warning in the final five minutes. The deadline is enforced by the
daemon even when the browser is closed, and checked again after laptop sleep.
See [recording guardrails](docs/RECORDING_GUARDRAILS.md) for behavior and the
proposed end-of-call detection policy.

## Privacy

### What is encrypted, and what is not

| Location | Contents | Encrypted at rest |
|---|---|---|
| `db.sqlite3` | meetings, transcripts, notes, summaries, meeting documents, settings | **yes** — SQLCipher, with the key in the macOS keychain |
| `sessions/<id>/` | a meeting not yet archived: raw audio (`system.pcm`, `mic.pcm`) and its transcript (`stt.jsonl`) | **no** |
| `sessions/<id>/` holding `sealed.json` | an archived meeting whose speech is not all transcribed or cannot be read, or a recording that was cut off | **yes** — age, except while a retry runs. Not if an older build recorded it. `fotwd decrypt-session <id> <dest>` writes the files out |
| `media/<yyyy>/<mm>/<id>/` | new archived audio (`system.opus.age`, `mic.opus.age`) | **yes** — age. Older `.opus` files remain plaintext |
| `audit.jsonl`, `fotwd.log` | the recording audit trail and the daemon's diagnostics | no |
| anything `export`, `export-all` or `export-okf` writes | the meetings you exported | no, by design; the commands that write files say so |

Nothing marked no needs a key to read: the transcript text in `sessions/<id>/stt.jsonl` and in every export is plain text, `audit.jsonl` and `fotwd.log` are plain-text logs that identify meetings by id (`audit.jsonl` also records export paths, which include meeting titles), and `export-all --audio` writes the audio decrypted, so any player opens it. Paths are relative to the data folder under [Where your data lives](#where-your-data-lives). FileVault encrypts the whole disk while the Mac is off. It does not cover a backup or sync copy of that folder, or another app running as you. These copies can expose unfinished sessions and older plaintext recordings. `fotwd import` encrypts imported recordings again for the library they go into.

### What leaves your machine

There is no Murmur server. Data leaves only for services you configure, under your own accounts:

- **Audio, to Deepgram** — only while recording, only when a Deepgram key is configured, and never once you switch to on-device transcription with `fotwd stt local`. Both streams go straight to `api.deepgram.com`, and every request carries `mip_opt_out=true`, Deepgram's opt-out from model training.
- **Transcripts and notes, to your selected summary engine** — hosted choices are the Anthropic API or the acknowledged `claude`/`codex` CLI. Those CLIs send text to their hosted provider; running the CLI locally does not make inference local. Off and Local-only override stored hosted keys and CLI settings. Local-only currently reports that model setup is required; on-device summary generation is not available yet ([#234](https://github.com/nolanmak/Murmur/issues/234)). Titles, notes augmentation and meeting documents obey the same destination. Transcription and GitHub export have separate settings.
- **Transcripts, to GitHub** — only if you turn GitHub export on; it is off by default. It uses your `gh` login to commit each meeting's full transcript and notes, its summary and its saved document brief as Markdown to the repository you choose. In auto mode the daemon syncs each meeting once it has finished and been summarised, and syncs it again when its summary or saved brief changes; every meeting shows its own sync state in the dashboard, and a meeting whose push failed is retried on a bounded schedule without being asked. Meetings recorded before auto was switched on are left alone unless you also turn on *sync every meeting in the library*. A meeting no automatic pass covers — any meeting while the mode is manual, and anything from before the cutoff — says so and offers *Sync now*, which is the only way one of those reaches the repository. It refuses any repository GitHub does not confirm is private, unless the export settings store your acknowledgement that it may be public; see [GitHub sync](docs/SHARING_DOCUMENTS.md#github-sync).
- **Meeting notes, to invitees by email.** This happens only if you turn attendee release on; it is off by default. It uses your `gws` login to email a reviewed summary and cleaned transcript of each meeting recorded after you turned it on, sent only to that meeting's invitees in your allowed domains. Nothing goes out until a model review has run and, in approval mode, you have approved it. See [attendee release](docs/ATTENDEE_RELEASE.md).
- **Library contents, to an agent** — only if you point an agent at `fotwd mcp`. The reading is local; what that agent then sends to its own model is up to the agent.

## Install

There are no prebuilt or signed releases yet. The only way to run Murmur is to build it from source on a Mac and sign it with a local development identity, as below.

### Prerequisites

- macOS 14.4 or later.
- Xcode Command Line Tools: `xcode-select --install`. Xcode.app is not required.
- [rustup](https://rustup.rs). The toolchain version is pinned by `rust-toolchain.toml`.
- [just](https://github.com/casey/just), for example `brew install just`.
- cmake, for example `brew install cmake`.
- Node 18 or newer for the dashboard UI tests.
- Python 3.9 or later for the speech-evaluation tests.
- Swift 6.0 or later for the macOS model-free speech protocol and helper checks.
- Optional: [cargo-deny](https://github.com/EmbarkStudios/cargo-deny), to run CI's license, ban and source checks locally with `cargo deny check licenses bans sources`.

### Build and check

```sh
git clone https://github.com/nolanmak/Murmur.git
cd Murmur
rustup toolchain install 1.95.0   # the version pinned in rust-toolchain.toml
just ci                           # core checks for your platform and the standalone lockfile
```

See [Building and testing](CONTRIBUTING.md#building-and-testing) for the local recipes and additional hosted checks.
For an unsigned installable app, run `just bundle`. See the
[release guide](docs/RELEASE.md) for Developer ID signing, notarization and
candidate QA.
For the optional bundled WebRTC comparison, see [native AEC build prerequisites](tools/aec-eval/README.md#optional-native-webrtc-comparison).

## First run

```sh
just dev-sign   # once: a persisted self-signed identity, stable across rebuilds
just run        # build, sign and launch Murmur.app
```

`just dev-sign` builds `packaging/build/Murmur.app` and signs it with a self-signed code-signing identity. The first time, it creates that identity in its own keychain under `~/.fotw-dev-cert`, trusts it for code signing and adds that keychain to your keychain search list. `just dev-unsign` undoes what it changed.

The first `just run` on a machine with no meeting library shows your **Recovery Key** in the terminal and asks you to type two of its groups back, before the app opens (see [Your Recovery Key](#your-recovery-key)). No library is created until you do. `just run` then launches the app through LaunchServices with `open -a … --args serve`, and the dashboard opens in your default browser at `http://127.0.0.1:8737`.

The browser is opened with a one-time link that expires after 30 seconds. To get back to the dashboard later, launch the app again, for example with `open packaging/build/Murmur.app`; a running app opens a new authorized tab rather than starting a second daemon. macOS asks for microphone and system-audio permission the first time you press **Start**.

**Record through the app, never from a shell.** macOS attributes the capture grant to the *responsible process*, so a `fotwd` started from a terminal records under Ghostty/iTerm/Terminal's identity, not Murmur's — and an unsigned binary can silently inherit the terminal's existing grant and appear to work while producing nothing for your users. See [CONTRIBUTING.md](CONTRIBUTING.md).

### Running `fotwd` commands

Configuration, recovery and export commands do not capture audio, so they are fine to run from a terminal (`fotwd record` is the exception). Use the signed binary inside the bundle, so the keychain sees the same code identity as the app. From the repository root:

```sh
alias fotwd="$PWD/packaging/build/Murmur.app/Contents/MacOS/fotwd"
```

### Add a Deepgram key

```sh
fotwd key set deepgram   # paste the key and press return; it is read from stdin, never from argv
fotwd key list           # which providers have a key stored, never the key itself
```

The key goes into the macOS keychain. It is looked up each time you press **Start**, so a running app uses it from the next recording.

### Or transcribe on this Mac

New libraries default to **Parakeet Unified 0.6B** (English, int8 Core ML, CC BY 4.0) for on-device speech. It runs in the `fotw-speechd` helper in the app bundle (`Contents/Helpers`), which the app starts when you press **Start** and stops after the meeting (a build without the helper refuses Start and says so); every utterance passes the same speech detector first, and every segment records `parakeet-unified` and its pinned revision. Installing it is the only step that touches the network:

```sh
fotwd stt models install parakeet-unified          # explicit download, every file pinned by size and SHA-256
fotwd stt models import parakeet-unified /path/to/parakeet-unified-en-0.6b-coreml   # offline copy
fotwd stt local --model parakeet-unified
```

Start refuses Parakeet, with the command that fixes it, while it or its speech detector is missing. A choice you saved before Parakeet existed is left as it was.

Whisper stays available. whisper.cpp runs inside the app, with Metal on Apple silicon. Choose a model by language and file size; the catalog lists pinned source revision, SHA-256 and MIT license. Setup is an explicit command and never starts from a recording:

```sh
fotwd stt models list
fotwd stt models install small.en       # explicit HTTPS download; byte progress in the terminal
# Or import the exact catalog file without networking:
fotwd stt models import small.en /path/to/ggml-small.en.bin
fotwd stt models import silero-v5.1.2 /path/to/ggml-silero-v5.1.2.bin   # offline only; install adds it
fotwd stt local --model small.en --language en
fotwd stt                             # the next recording's selected policy
```

Every chunk of audio passes a speech detector, Silero VAD v5.1.2 (MIT, under 1 MB), before Whisper sees it, so music, noise and silence produce no text; Whisper's stock phrases ("Thank you.") are also dropped when the model itself doubted it heard speech. `install` downloads the detector with any Whisper model. An offline `import` brings only the file you name, so import `silero-v5.1.2` as well. Start refuses local or backup transcription, with the command that fixes it, while the detector is missing or not its pinned file.

Install/import checks free space (including 64 MiB of headroom), size and SHA-256 before atomically replacing the model. Failures or cancellation before publication preserve the previous file. Ctrl-C during transfer leaves a reserved partial that a later explicit retry reclaims. Once Installing begins, publication has won the cancellation boundary; a directory-sync failure reports that verified weights were replaced and should be checked again after restart. An already verified installation works without source access or networking. Models are stored beside the library; `--data-root <directory>` selects an explicit alternative for setup. Choose that installed path in Transcription settings afterward.

Setup and capture use an OS file lease shared across CLI and daemon processes. Actual tap owners and supervised replacements retain it through native Stop and destruction, including detached work after a UI timeout. Unconfirmed Stop keeps setup blocked until the process exits. An OS call already in progress cannot be forcibly cancelled. A downloaded/verified file is separate from native model/language readiness, which is checked before capture. No speech, summary, key or export settings are changed by installation.

`--model` also accepts an installed custom model path. Known catalog filenames must match their pinned bytes; custom paths remain explicitly user-supplied. `--language en` requests English; English-only models reject other languages. `fotwd stt deepgram` switches the configured speech policy back. The choice is read on each Start. The dashboard’s Transcription panel also lists pinned model metadata and offers explicit Download and offline Import actions, byte progress, Cancel and Refresh. Closing the panel does not cancel an owned job. Setup never selects a speech mode or overwrites its draft; choose the installed model name/path and save transcription separately.

The dashboard’s **Transcription** panel lets you select **Fully offline speech**, **Deepgram**, or **Deepgram with offline backup**, choose an installed model, and set its language. Saves apply to the next recording. Local selections validate the model before saving; a rejected save keeps the previous choice and your draft. Model file availability is shown separately from native readiness, which Start checks again. Summary and export settings are separate from speech privacy.

During recording, source cards show the actual engine and pending audio for each track, independently of the saved policy. They explain fallback changes and unavailable speaker labels; expandable details preserve focus during updates. Older streams explicitly report unmeasured coverage. If a local worker remains alive after transcription drain ends, audio finishing proceeds but another recording waits for native inference and resource cleanup to finish. This applies to local-only and durable fallback modes.

Saved meetings retain their primary transcript's recorded engine history under **Transcription sources**. It shows original recording-clock boundaries, confirmed processed audio, provider changes and capability limits. These intervals do not prove complete or accurate recognition. Older transcripts explicitly say when engine history was not recorded. Summarization receives these recorded facts separately from spoken evidence, including explicit unknown history and speaker-label limits.

For unstable Wi-Fi, select `fotwd stt fallback --model small.en --language en` after installing the model, or pass its absolute path. This mode initially sends audio to Deepgram, then finishes pending speech locally after a bounded provider outage and stays local for that meeting. Start prepares the backup before opening capture; a missing/unusable backup or missing Deepgram key refuses recording. The dashboard shows **Preparing** and offers **Cancel** until capture starts. Preparation may take several seconds. `fotwd stt local` remains the choice for keeping all audio on this Mac. See [the durable speech contract](docs/DURABLE_SPEECH.md) for recovery behavior and remaining app limitations.

On-device transcription is a different trade-off from Deepgram's. Text appears once each speaker pauses, a second or two after they stop, rather than word by word. The far end of the call is not split into speakers: everything from the call audio is one voice, and your microphone is always `me`. If the selected model is missing or cannot load, Start refuses capture and does not silently send audio to Deepgram.

Local inference queues are bounded to 60 seconds of PCM and 8,192 commands per
track. If inference cannot keep up, transcription stops with an incomplete
status while original audio remains recorded; automatic backfill is still
tracked in #12/#33. Stop waits at most 30 seconds per local stream for pending
inference, then reports incomplete output and fences late results. A native
model call may continue computing after that deadline; this is not a promise
of immediate compute interruption.

### Choose a summary engine

Pick one:

```sh
fotwd key set anthropic                         # store your own Anthropic API key
fotwd engine anthropic --i-acknowledge-egress   # explicitly select the hosted API
fotwd engine claude-cli --i-acknowledge-egress   # the claude CLI you are logged in to
fotwd engine codex-cli --i-acknowledge-egress    # the codex CLI you are logged in to
fotwd engine off                               # disable all summary model calls
fotwd engine local                             # local-only policy; model setup still required
```

Run a hosted engine command without the acknowledgement flag first to see its disclosure without enabling it. Add `--binary /full/path/to/claude` if the daemon cannot find the CLI. `fotwd engine` reports the selected destination; the dashboard's **Summaries** panel selects the same policy. New libraries start with summaries **Off**; storing an API key does not enable them. Existing libraries without an explicit policy keep their previous API-key/CLI precedence until you choose a destination. Malformed settings fail closed until explicitly resaved.

Editing a meeting’s transcript, notes or title while generation is running prevents the older response from being saved. Retry generation to use the updated meeting.

Use `fotwd summarize <meeting-id>` to retry summary generation only. To upgrade eligible legacy titles, preview them with `fotwd retitle-legacy` and apply with `fotwd retitle-legacy --apply`.

Changing destination fences queued jobs and future calls from an active job, cancels waiting for a response, and prevents old results from being published. A request already dispatched to a hosted service cannot be recalled. Off and Local-only do not inspect hosted keys. Local-only does not silently provision a model or fall back to cloud; it is a privacy gate pending the runtime/setup work, not a working local summary engine yet. For fully private meeting processing, transcription and export destinations must also be configured appropriately.

## Your Recovery Key

The meeting library is SQLCipher-encrypted with a 32-byte key that lives in the OS keychain. On first run Murmur shows you a **Recovery Key** — `fotw1-` followed by eight groups of four — and will not create the library until you have typed two of those groups back and then the phrase `i have written it down`. It is not a formality:

**If the keychain entry is lost and you do not have that string, nobody can open your library. Not you, not us.** A wiped machine, a restore onto new hardware, or a keychain that no longer recognises the app all produce that state.

The recovered library key also opens encrypted recordings. See [Privacy](#privacy) for the limits.

Write it on paper. Then:

```sh
fotwd recover --check   # confirm the card in the drawer still works, changes nothing
fotwd recover           # the day the keychain is gone
```

A sealed copy of the library key sits beside the database in `db.sqlite3.recovery`. That file **cannot open anything on its own** — it is the lock, not the key — but it must be backed up together with `db.sqlite3`, because the Recovery Key alone cannot open anything either. The Recovery Key unwraps the sealed file; it is not the database key, so adding or replacing one never re-encrypts your library.

Automation with no terminal refuses to create a library rather than mint one whose key nobody has seen; set `FOTW_RECOVERY_UNATTENDED=print-the-key-to-stdout` if you accept that the key ends up in whatever captures that output.

## Where your data lives

The library and the audio live in `~/Library/Application Support/com.flyonthewall.fotw/`:

| Path | What it is |
|---|---|
| `db.sqlite3`, with its `-wal` and `-shm` files | the encrypted library |
| `db.sqlite3.recovery` | the library key, sealed under your Recovery Key |
| `media/` | encrypted recordings, and any older plaintext ones not yet converted |
| `models/` | On-device speech models, which you install yourself: Whisper files, and Parakeet under `models/speechd/` |
| `sessions/` | meetings not yet archived, raw audio and transcript, **unencrypted**; and encrypted ones waiting for transcription or cut off before they could be archived |
| `audit.jsonl` | who started each recording and the consent warning shown |
| `fotwd.log` | daemon diagnostics |
| `daemon.json` | the running daemon's port and bearer token (mode 0600), rewritten at every start |

Summary templates, once installed, live in `~/.murmur/templates` (or `$FOTW_TEMPLATES_DIR`; an existing `~/.flyonthewall/templates` from before the rename is kept). Provider keys and the library key are in the macOS keychain, not in either folder.

### What to back up

- **The whole `com.flyonthewall.fotw` folder.** At minimum `db.sqlite3` and `db.sqlite3.recovery` together: on a new machine the Recovery Key needs the sealed file to open the database. A backup tool that works from a disk snapshot, as Time Machine does, captures `db.sqlite3` and its `-wal` file at the same moment; a plain copy made while the daemon is writing may not.
- **`~/.murmur/templates`** (or `~/.flyonthewall/templates` on an older install), if you have edited templates.
- **Your Recovery Key**, on paper, somewhere other than this Mac and its backups.

Backups can contain plaintext session files and older recordings. A backup may also hold audio that retention has since removed from `media/`.

## Development

`just --list` shows the recipes. The whole pipeline is testable with **no audio device and no GUI** — `FileAudioSource` replays a WAV fixture through the real seam at a speed multiplier, so a 90-minute meeting runs inside a CI step. [CONTRIBUTING.md](CONTRIBUTING.md) covers signing, permissions and what CI cannot test.

## Stack

The default app uses Rust and compiles whisper.cpp from source for on-device transcription. A daemon (`fotwd`) owns capture, STT and storage, serves the dashboard on `127.0.0.1` to your own browser, and is also the command line for everything the dashboard does not cover. A separate `fotw` binary has two capture diagnostics, `doctor` and `record`. A thin AppKit shell in Rust (`fotw-shell`) supplies the menu-bar item, consent prompt and recording indicator through the app-bundle serving doorway or `fotwd shell`. The native and dashboard controls share one recorder and canonical-library owner; the remaining physical acceptance is tracked in [#58](https://github.com/nolanmak/Murmur/issues/58). It all runs from one `.app` bundle, because the capture grant belongs to a signed bundle — a macOS TCC requirement, not a UI framework choice. The opt-in speech helper uses Swift. Developer ID signing and notarization recipes are available, and signed release-candidate QA is pending.

## Scope

macOS 14.4+ first (Core Audio process taps, Developer ID, no Mac App Store). The platform seam compiles for other targets in CI, but the Windows and Linux capture backends are empty placeholders until M4.

## License

Murmur is licensed under the Apache License 2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE). No GPL/AGPL code enters the tree, and `cargo deny check licenses` enforces the dependency license allowlist in CI.

Notices and license texts for the third-party Rust crates and the C libraries compiled into the app (SQLCipher, SQLite, OpenSSL and libopus) are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), which `just licenses` regenerates.
