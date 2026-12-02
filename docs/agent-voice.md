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
  `audiobook` (#123).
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

```sh
ln -sf /path/to/Murmur.app/Contents/MacOS/murmur ~/.local/bin/murmur
claude mcp add murmur -s user -- ~/.local/bin/murmur mcp
codex mcp add murmur -- ~/.local/bin/murmur mcp
murmur agent voice status        # deepgram [MODEL] | system | speed N
murmur audiobook paper.md        # → ~/Downloads/paper-audiobook.m4a
```

### Hands-free Codex sessions

With a Codex version that supports `codex queue` and the shared app server,
run these commands from a terminal. The selected session must be available
on that app server.

```sh
murmur agent sessions
murmur agent listen SESSION_UUID
```

The session list shows UUID, status, name and working directory. Both
commands accept `--socket /absolute/path/to/socket` for a custom local
app-server socket. By default Murmur uses
`app-server-control/app-server-control.sock` under `CODEX_HOME` (usually
`~/.codex`).

On macOS, wait for **Listening…**, then speak. Roughly three quarters of a
second of quiet after speech ends the turn. Murmur transcribes with the
configured dictation provider and queues the transcript to the selected
UUID. The microphone closes before sending. As the reply arrives, Murmur
speaks complete sentences in order using the configured agent voice, then
reopens the microphone when playback ends.

Press **Enter** during a reply to stop its speech, drop the remaining audio,
and listen for a follow-up. Codex can finish its work in the session while
Murmur listens. Type **q** then **Enter** to exit. Handle approvals and other
interactive requests in Codex itself. Control and Control+Option dictation
remain available through the menu-bar app.

This mode needs microphone permission and a terminal. Its end-of-turn
detector uses audio level, so background noise or long pauses can affect
turn detection. Offline-all blocks the voice loop because the selected
Codex session may use a hosted model.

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
- Native histories are read only for `session_history`: by UUID, bounded to
  the last 1 MB and 40 messages, never following symlinks.

## History

A first version (#117–#121) ran Codex/Claude in Murmur-owned terminals and
sent dictation to a separate session. It was removed: that session had none
of the user's context and each turn was slow. Voice now goes to the session
the user is in.
