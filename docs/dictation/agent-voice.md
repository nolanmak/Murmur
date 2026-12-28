# Agent voice: Agentflow inside Murmur

Murmur absorbs [Agentflow](https://github.com/nolanmak/Agentflow): talking to
the Codex or Claude Code session you are working in, and hearing it answer.
Agentflow's Node service, browser recorder and its own speech-to-text stack
are not ported. Murmur's capture, hotkey, transcription engines, vocabulary,
Keychain credentials and Offline-all policy do that work.

## How it works

- **Control** is Murmur's dictation key, unchanged: hold, speak, release,
  and the text is typed into the focused field.
- **Control+Option** is the same dictation into the same focused field (your
  agent's terminal), with a short note appended:
  `(Answer aloud with the speak tool.)`. The agent then answers by calling
  the `speak` tool, so you hear the reply in the session you are in, with all
  of its context. Hold the two keys together, or press Option while holding
  Control. Control+Option with another key stays a shortcut.
- **`murmur mcp`** gives agents the tools Agentflow published: `speak`,
  `current_time` and `session_history`, plus `stop_speaking` and
  `audiobook` (nolanmak/murmur-deprecated#123).
- **`speak` takes text of any length and returns at once.** Replies queue
  and play in order without overlapping; `stop_speaking` ends the current
  one and drops the rest. Speech stops when the agent client disconnects.
- **`murmur speak`** reads text aloud from a shell (any length; piped text
  is read in full).
- **`murmur audiobook DOC [-o PATH]`** (and the `audiobook` tool) renders a
  `.txt`, `.md`, `.html`, `.rtf` or `.docx` document to one `.m4a` in the
  agent voice, default `~/Downloads/<doc>-audiobook.m4a`. The file appears
  only when complete and never overwrites another. PDFs are refused: extract
  the text first. The tool renders in a detached process, so the book still
  finishes if the agent session ends.

The CLI ships inside the app bundle, at `Contents/MacOS/murmur`, signed as
the app itself so reading the Deepgram key raises no keychain prompt. If
`~/.local/bin/murmur` is a symlink into the old standalone Murmur app, the
app repoints it to its own CLI at start; anything else at that path is left
alone. `murmur run` from inside the bundle only prints "Dictation runs
inside the app. Open it instead.", because dictation runs in the app's own
process.

```sh
ln -sf /path/to/Murmur.app/Contents/MacOS/murmur ~/.local/bin/murmur
claude mcp add murmur -s user -- ~/.local/bin/murmur mcp
codex mcp add murmur -- ~/.local/bin/murmur mcp
murmur agent voice status        # deepgram [MODEL] | system | speed N
murmur audiobook paper.md        # → ~/Downloads/paper-audiobook.m4a
```

## Hands-free conversation with an existing Codex session

Run these commands in a terminal. Pick a UUID from the dashboard and keep
that Codex session open to process queued messages.

```sh
murmur agent sessions
murmur agent send UUID "What changed?"
murmur agent talk UUID
```

The dashboard shows the 40 most recently modified native Codex and Claude
histories, including inactive sessions. Claude entries are read-only.
Both send and talk require a known Codex UUID and a CLI supporting
`codex queue --thread UUID --message TEXT`. A successful send confirms
queueing only. The message is a literal process argument and may be visible
in local process listings. Offline-all blocks both commands.

On macOS, `talk` uses the default microphone and Murmur's selected transcription
engine and vocabulary corrections. After 120 ms of sustained voice energy,
800 ms of quiet ends the turn. This detector can miss quiet speech or trigger
on sustained noise. Each nonempty transcript is sent automatically. A capture
that hits the two-minute safety limit without an end of turn is discarded.
The microphone stays closed while waiting for Codex and playing the reply.
It also stays closed while any other Murmur process speaks, such as the
`speak` tool of the agent you are talking to, and a turn that such speech
overlapped is discarded. Sound from other apps is not recognized as such: a
video playing aloud can be transcribed and sent.

Nothing listens until you run `talk`. From then on the microphone is open
between replies, and with Deepgram selected all of that audio goes to Deepgram,
speech or not, and is billed. Choose a local engine to keep it on the Mac.

Press **Enter** while waiting or speaking to stop local playback, discard
the remaining reply and listen again. Codex can keep working on the queued
request. Type **q** and press **Enter** to quit. Closing stdin, Ctrl-C and
closing the terminal also quit and release the microphone.

Murmur follows new JSONL records starting at the end of the selected rollout,
waits for the matching user message and speaks assistant sentences as text
arrives. Files that only record complete messages provide message-level
timing. The final fragment plays at message or turn completion. Records over
1 MiB are skipped. A missing turn completion times out after ten minutes.
The next capture starts after playback drains.

For a separate process that streams UTF-8 text, pipe it to
`murmur speak --stream`. A newline or whitespace after `.`, `!` or `?`
releases a sentence for playback. EOF releases the last fragment.

### How long text is handled

Text is split at sentence ends: 1900 characters per Deepgram request, 4000
per `say` call, so no single player process approaches its 10-minute
deadline. Audiobooks synthesize each chunk to 24 kHz mono 16-bit PCM
(Deepgram `linear16`, or `say` writing a WAV), join the chunks into one temp
WAV beside the output, and encode it with `afconvert` (AAC in `.m4a`). A WAV
holds about 24 hours of audio; longer documents must be split.

| Agentflow | Murmur |
|---|---|
| Browser microphone + turn detection | Hold Control (or Control+Option) |
| `speech.ts` transcribe (Deepgram/OpenAI/ElevenLabs/9router) | Murmur's engines: Parakeet, streaming, Whisper, Deepgram, fallback |
| `speech.ts` synthesize + `afplay` | `agent::speech`: Deepgram Aura or the offline macOS voice |
| Keychain key store | Murmur's Deepgram credential (`config.rs`) |
| `agentflow mcp` (speak, current_time, session_history) | `murmur mcp` |
| `agentflow speak` | `murmur speak` |

## Boundaries

- Control dictation is never redirected; the note is added only when Option
  is part of the hold.
- Speech keys stay where Murmur keeps them; no key is printed, logged or sent
  to an agent. Offline-all forces the macOS voice: no text leaves the Mac.
- Native history access is read-only. The dashboard uses file metadata,
  `session_history` reads the last 1 MB and 40 messages by UUID, and
  `talk` follows only new records. Symlinked histories are skipped.

## History

A first version (nolanmak/murmur-deprecated#117–nolanmak/murmur-deprecated#121) ran Codex/Claude in Murmur-owned terminals and
sent dictation to a separate session. It was removed: that session had none
of the user's context and each turn was slow. Voice now goes to the session
the user is in.
