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

After the PCM queue drains, the client sends `CloseStream` and waits for Deepgram's
terminal `Metadata`. One deadline covers both the write and the drain. The
WebSocket handshake has its own connection deadline. Only `is_final` results
enter the normalizer. Terminal metadata lets the normalizer close an utterance
whose last settled chunk arrived with `speech_final=false`. A socket failure
or timeout before completion returns an error without releasing buffered text.
Cancellation continues to invalidate pending delivery through the capture controller.
The recorder's long-meeting transport closes its client socket immediately
on close; the new dictation adapter intentionally waits for the provider to finish.

### Verification

| Criterion | Regression evidence |
| --- | --- |
| Nova-3, smart formatting, privacy opt-out, authorization and PCM | The [loopback WebSocket tests](../../crates/murmur/tests/streaming.rs) assert the handshake query, token header and little-endian PCM bytes. |
| Final-only text, repeated IDs and trailing speech | The [transcript tests](../../crates/murmur/tests/transcript.rs) cover repeated normalized IDs. The [in-memory WebSocket tests](../../crates/murmur/src/streaming.rs) cover replay and trailing settled chunks. The loopback script sends an interim and delays the trailing finals until after `CloseStream`. |
| Empty speech, completion metadata and socket failure | The loopback script covers interim-only completion and disconnection after finals have been buffered. |
| Connection and finalization deadlines | The loopback tests stall the handshake and separately withhold metadata. The in-memory WebSocket blocks the `CloseStream` write itself. |

The in-memory regressions initially returned a third copy of a repeated chunk
and exceeded the outer timeout on a blocked write. Both passed after the
transport change. Loopback and capture tests require permission to bind a
local TCP listener.

Replay suppression uses matching start, positive duration, text and
`speech_final` within a connection. Chunks without usable timing, or with changed
text or endpoint flags, cannot be identified as replays by that rule.
A live check remains open. With a configured test account, explicitly start a
dictation, speak through release, and confirm the final words appear once.
Repeat with silence and confirm the target stays untouched.

## References

- Product workflow: https://wisprflow.ai/features
- Hold/release and Escape: https://docs.wisprflow.ai/articles/6409258247-starting-your-first-dictation
- Finalization: https://developers.deepgram.com/docs/close-stream
- Optional Finalize acknowledgement: https://developers.deepgram.com/docs/finalize

## Control shortcut

The macOS event tap listens without suppressing or replaying keyboard events.
Holding Control alone for 350 ms starts one attempt. A quick tap, a shortcut
or a hold begun while busy cannot start one. Shift, Command and Fn in either
order disqualify the hold. Control+Option (held without another key) is the
same dictation with a note asking the agent to answer aloud with the speak
tool; see [agent voice](agent-voice.md). Fn remains available to Wispr Flow.

Release or the 120-second limit requests finalization once. Escape cancels
even during startup or finalization. The shell handles queued input before
worker results and only delivers a transcript for the processing generation.
