# Provider and desktop conformance

| Acceptance criterion | Evidence | Remaining work |
| --- | --- | --- |
| Offline provider fixtures | [Shared dependency contracts](../tests/shared_speech.rs) check normalization, audio and local lifecycle. [Capture fixtures](../tests/capture.rs) feed synthetic PCM through the production capture entry point into local fake transports. [Streaming fixtures](../tests/local_streaming.rs) use an in-process fake engine and verify final text, cancellation and failures. | Run the same capture and finalization scenarios for each new provider before enabling it. |
| User-selected fallback | [Routing regressions](../tests/backend_conformance.rs) cover streaming with either privacy mode and distinguish cloud-only from an explicit Deepgram-to-local backup. [Fallback fixtures](../tests/fallback.rs) check runtime behavior. | New providers need their own failure fixture. Keep alternate destinations out of single-provider choices. |
| Platform boundaries | Capture takes an audio tap through [input preparation](../src/capture.rs). [Dictation state](../src/core.rs), [permission checks](../src/permissions.rs) and [insertion policy](../src/insertion.rs) are testable separately from native APIs. [Desktop entry tests](../tests/backend_conformance.rs) cover help and the explicit error on unsupported targets. | Linux native delivery is tracked in [#15](https://github.com/nolanmak/Murmur/issues/15). Windows adapter work remains open. |
| Per-platform shortcut and release QA | [macOS Control contract](../tests/control_key.rs) and [hotkey lifecycle](../tests/hotkey.rs). [Linux desktop fixtures](../src/platform/linux.rs) cover manual controls and unavailable capabilities. | Complete the [Linux release matrix](linux-acceptance.md) and add Windows shortcut and native release tests with its adapter. |

The existing scripted fixtures require no live API keys or model downloads.
Tests that use fake HTTP or WebSocket servers require loopback binds. Linux
currently offers manual Start, Stop, Cancel and Copy controls. Windows desktop
capture is unsupported. Additional providers remain future work, and RustDesk
delivery is tracked separately in [#13](issues/13.md).

The streaming routing regression failed on the baseline because the route
included the default batch engine. After the fix, the routing suite passed in
both privacy modes without credentials, a running helper or an HTTP server.
The desktop harness and Windows error path cross-checked with
`cargo check --offline --locked --target x86_64-pc-windows-msvc --test backend_conformance`.
That check compiled the Windows tests. Runtime results require a Windows host.

## Manual release checks

On macOS, use a signed build and a disposable text field. Hold Control, dictate
a synthetic phrase, and release. Verify one final insertion and that the
microphone stops. Repeat with Escape, changed focus and a denied permission.
Those attempts must leave the field unchanged. Select Local streaming with its
model unavailable and verify that the app reports the error before recording.
Select a batch provider explicitly for a subsequent attempt.

Record native Linux results using the release matrix. For a future Windows
adapter, verify the platform shortcut, key release, cancellation, denied
permission and target changes in a native session before claiming support.
No native release checks were performed for this change.
