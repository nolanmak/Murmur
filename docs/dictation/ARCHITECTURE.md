# Architecture and scope

## M1: first macOS dictation slice

Native Control flagsChanged events with a 350 ms hold threshold → pure Dictation state machine → microphone worker →
lock-free bounded ring → shared resampler → Deepgram WebSocket → final
transcript → original Accessibility target check → guarded clipboard and native paste shortcut.

AppKit and retained AX objects stay on the main thread. Audio and credential
resolution run off-thread. The callback performs no allocation or network work.
Session generations prevent cancelled or stale work from reaching another target.
A recording is never launched automatically. Escape and Control chords cancel pending
work; a 120-second limit bounds missing-release events. The indicator cannot take focus.

## M2: writing features

Vocabulary, snippets and language controls are available. Optional text cleanup
is explicitly configured and off by default; it validates source-token edit plans
after confirmed microphone shutdown, before the existing generation/target
delivery guards. Its separate Offline-all policy forces local speech and bypasses
cleanup. See [cleanup protocol, privacy and validation](text-cleanup.md). General
semantic quality and native release-to-paste checks remain open. The macOS
dictation menu offers [transcript recovery and opt-in local history](recovery.md).

## M3: distribution and portability

Signing/notarization, native compatibility QA and eventual public-source readiness.
Additional STT providers and Windows/Linux adapters follow the same tested boundaries.
No public repository or release is authorized by the current private-development setup.

## Protocol decision

Deepgram CloseStream requests final audio processing and then emits Metadata.
Only is_final results enter the normalizer; its committed chunks are drained after
Metadata. An unexpected socket close, timeout or cancellation fails without insertion.
The recorder's long-meeting transport closes its client socket immediately
on close; the new dictation adapter intentionally waits for the provider to finish.

## References

- Product workflow: https://wisprflow.ai/features
- Hold/release and Escape: https://docs.wisprflow.ai/articles/6409258247-starting-your-first-dictation
- Finalization: https://developers.deepgram.com/docs/close-stream
- Optional Finalize acknowledgement: https://developers.deepgram.com/docs/finalize

## Control shortcut

A quick Control tap replays its original native keydown before keyup. If another
modifier arrives first, that deferred Control is replayed before the shortcut.
Long holds suppress repeated spaces and start dictation once; release finishes.
Command/Shift/Fn-modified Control is passed through. Control+Option (held
without another key) is the same dictation with a note asking the agent to
answer aloud with the speak tool; see [agent voice](agent-voice.md). Fn
itself is not registered, so Wispr Flow can keep using it.
