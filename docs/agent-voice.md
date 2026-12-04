# Agent voice: Agentflow inside Murmur

Murmur absorbs [Agentflow](https://github.com/nolanmak/Agentflow): talking to
the Codex or Claude Code session you are working in, and hearing it answer.
Agentflow's Node service, browser recorder and its own speech-to-text stack
are not ported. Murmur's capture, hotkey, transcription engines, vocabulary,
Keychain credentials and Offline-all policy do that work.

## How it works

- **Control** is Murmur's dictation key. Hold it alone, speak, and release
  to type into the focused field.
- Ask the agent to answer with the `speak` tool when you want an audible reply.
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

### How long text is handled

Text is split at sentence ends: 1900 characters per Deepgram request, 4000
per `say` call, so no single player process approaches its 10-minute
deadline. Audiobooks synthesize each chunk to 24 kHz mono 16-bit PCM
(Deepgram `linear16`, or `say` writing a WAV), join the chunks into one temp
WAV beside the output, and encode it with `afconvert` (AAC in `.m4a`). A WAV
holds about 24 hours of audio; longer documents must be split.

| Agentflow | Murmur |
|---|---|
| Browser microphone + turn detection | Hold Control |
| `speech.ts` transcribe (Deepgram/OpenAI/ElevenLabs/9router) | Murmur's engines: Parakeet, streaming, Whisper, Deepgram, fallback |
| `speech.ts` synthesize + `afplay` | `agent::speech`: Deepgram Aura or the offline macOS voice |
| Keychain key store | Murmur's Deepgram credential (`config.rs`) |
| `agentflow mcp` (speak, current_time, session_history) | `murmur mcp` |
| `agentflow speak` | `murmur speak` |

## Boundaries

- Control dictation goes to the focused field.
- Speech keys stay where Murmur keeps them; no key is printed, logged or sent
  to an agent. Offline-all forces the macOS voice: no text leaves the Mac.
- Native histories are read only for `session_history`: by UUID, bounded to
  the last 1 MB and 40 messages, never following symlinks.

## History

A first version (#117–#121) ran Codex/Claude in Murmur-owned terminals and
sent dictation to a separate session. It was removed: that session had none
of the user's context and each turn was slow. Voice now goes to the session
the user is in.
