# Linux desktop release acceptance

Linux desktop support remains open under [#15](https://github.com/nolanmak/Murmur/issues/15).
The desktop `run` command still requires macOS. Linux has an opt-in terminal
capture entry point for the microphone and Deepgram lifecycle under #17.
The desktop scenarios below depend on #17–#22.

| Acceptance criterion | Evidence and status |
| --- | --- |
| Linux and macOS formatting, Clippy, workspace tests and repository checks | Configured in [CI](../.github/workflows/ci.yml). The Linux synthetic capture step runs in a fresh home and loopback-only network namespace. A graphical-session integration job is open. |
| Manual and shortcut capture through finalization and insertion | [Shared capture tests](../tests/capture.rs) exercise both controller triggers with generated PCM and a fake provider that sends the final result after `CloseStream`. Native controls and target insertion are open. |
| X11 and Wayland release evidence | All scenarios below are open. |
| Exact versions and native Wayland plus XWayland results | Open. Record one result per row and target configuration using the fields below. |
| Real microphone and Deepgram checks | Opt-in manual gates below, both open. |
| Pre-existing failing tests | Reproduce against the base revision and link a tracking issue for each reproduced failure. Preserve the test, assertions and CI invocation. |

## Linux terminal microphone preview

The pinned shared audio crate has a Linux placeholder, and the repository has
an Ubuntu CI runner but no native audio session evidence for Linux. The
proposed validation target is Ubuntu 24.04 x86-64 with a native PipeWire
session and WirePlumber 0.5, using a built-in or USB ALSA microphone. Set up
that audio stack explicitly when the distro image ships an earlier
WirePlumber. The adapter uses the installed `pw-dump` and `pw-record`
tools and GNU `timeout`. It talks directly to PipeWire. A PipeWire
`pipewire-pulse` compatibility server can coexist, and a PulseAudio-only
session requires a separate adapter.

- Run `murmur microphones` to list supported node names and the effective
  default. Only PipeWire ALSA source nodes are eligible. Desktop monitors,
  sinks, and virtual sources are excluded.
- Supply `DEEPGRAM_API_KEY` through the local environment and run
  `murmur dictate` for the default microphone or
  `murmur dictate --source NAME` for an explicit listed input. The command
  honors the existing offline-all policy and transmits speech to Deepgram
  Nova-3. Wait for **Recording**, speak a synthetic phrase, and press Enter
  to stop. Type `cancel` and press Enter, or press Ctrl-C, to discard the
  attempt, including during finalization. The final transcript appears once
  on terminal stdout. Keep stdout local and out of evidence or logs.
- The adapter pins the selected node serial and disables fallback and moving
  through WirePlumber's stream properties. It verifies the recorder links
  before streaming and checks the source graph during capture and on stop.
  Persistent default changes invalidate a capture that follows the default.
  An explicitly selected input remains pinned across
  default changes. Losing the selected source or losing access to the audio
  graph aborts the attempt. Start again after restoring the input.
- PipeWire delivers mono 48 kHz PCM. The shared controller resamples to mono
  16 kHz, bounds PCM queues, rejects overflows, applies its startup and
  no-frame watchdogs, and caps capture at 120 seconds. Release closes the
  microphone before sending the end-of-stream frame. Cancellation or provider
  failure drops the socket and discards any partial text.

| #17 acceptance | Regression coverage and native evidence |
| --- | --- |
| Enumerate/select microphone, handle denial, unplug and default changes | [PipeWire graph and PCM tests](../src/platform/linux.rs) exercise source allowlisting, default selection and unexpected PCM EOF. Actual enumeration, access denial, unplug and route changes remain open on the declared target. |
| Bounded PCM, conversion, no frames, no output capture | [Shared buffer and conversion tests](../src/capture.rs), [resampler fixtures](../tests/resample.rs), and [capture controller tests](../tests/capture.rs) use synthetic PCM. [PipeWire tests](../src/platform/linux.rs) check recorder links against a synthetic graph. Native physical-source and monitor exclusion checks remain open. |
| Release finalizes once, cancel discards late results and frees resources | [Capture release and cancel-race fixtures](../tests/capture.rs) and [provider finalization and disconnect fixtures](../tests/streaming.rs). Loopback execution requires a runner that permits local sockets. Native resource cleanup remains open. |
| Manual transcript with a locally supplied key | Open. Run the terminal procedure on the declared target and record pass/fail with the stack and tool versions. |
| No real credentials, audio, or transcripts in test evidence | The default suite uses synthetic fixtures. The real-microphone check is ignored by default and the live Deepgram procedure requires a separate manual run. |

To verify the microphone without starting Deepgram, select a physical source,
set `MURMUR_TEST_MIC_SOURCE` to its node name, and run
`cargo test --locked --lib native_pipewire_microphone -- --ignored` on the
target. Speak synthetic words for the two-second sample window. The test checks
that real nonzero PCM reached the adapter and capture stopped. It writes no
audio or transcript. The native mic test and the manual Deepgram check are open.

### Local regression evidence for #17

`cargo test --offline --locked --lib pcm_reader_drains_the_last_complete_sample_on_stop`
failed before the PCM drain fix with `left: 480` and `right: 481`. After the
fix, `cargo test --offline --locked --lib` passed all 20 tests on macOS,
including the tail assertion. The resampler suite passed all 8 tests, and
`release_without_frames_does_not_finalize_silence` passed. The cancel-race
fixture and four existing workspace tests in `agent_speech` stopped at the
loopback bind with `Operation not permitted (1)`. The real-mic and live
Deepgram checks require the declared Linux audio session.

## Native scenarios

Use a disposable desktop account and synthetic text such as `Fixture café 42.`.
Inject synthetic audio through the supported input adapter and use a local fake
provider that sends interim and final responses. Use a local browser fixture and
a disposable terminal with an empty prompt. Inspect the actual field contents
and record the result for each launch mode and application. Repeat the matrix
for each configuration declared supported in the release.

| Scenario | Expected observation | X11 | Wayland native | Wayland with XWayland target |
| --- | --- | --- | --- | --- |
| Browser search field and contenteditable, manual and shortcut | Each field contains the exact final text once. Interim text never appears. | Open | Open | Open |
| Editor, manual and shortcut | Exact final text appears once at the original caret. | Open | Open | Open |
| Terminal, manual and shortcut | Exact final text appears once at the prompt. The command stays unsubmitted. | Open | Open | Open |
| Cancel during capture or finalization | Fields remain unchanged, including after a late final response. The next capture works. | Open | Open | Open |
| Switch focus before completion | Both fields remain unchanged. The user is told delivery was skipped. | Open | Open | Open |
| Deny required permissions | Capture or delivery is blocked with a clear reason. No text is inserted. | Open | Open | Open |
| Lose the audio source mid-capture | Capture ends with an error, no partial text appears, and a new attempt works after input is restored. | Open | Open | Open |

For each result record the tested commit, distro and kernel, display server,
desktop/compositor, portal and backend when used, audio server, toolchain,
target app and version, whether the target runs natively or under XWayland,
trigger, expected and actual field contents, and Pass/Fail/Incomplete. Keep
sanitized command output and red/green results with the release evidence.
Exclude credentials, personal paths, hostnames, user audio and transcripts.

## Opt-in gates

- **Real microphone.** With permission granted in an available native session,
  explicitly select a physical input, speak synthetic text and verify capture,
  finalization and insertion. Record the audio stack and device class.
- **Deepgram.** Explicitly configure Deepgram in the test session and consent to
  sending synthetic speech. Verify that release returns a final transcript and
  it appears once in the intended target. Record provider/model settings and
  the result with sensitive information removed.

Leave a gate incomplete if the necessary hardware, session or permission is
unavailable. Release support requires measured native results for every
configuration it declares.

## Local verification limits

Run the two synthetic controller cases with
`cargo test --locked --test capture drains_microphone_through_resampler_and_completes`.

The implementation environment was macOS 26.4 with Rust 1.95.0. The workspace
test run stopped in the unchanged `agent_speech` suite (9 passed, 4 failed).
Running the two new capture tests also stopped at fixture setup (0 passed,
2 failed). In both suites the bind to `127.0.0.1` returned
`Operation not permitted (1)`, matching the [previous validation record](VALIDATION.md#macos-permission-onboarding-and-recording-gate).
Synthetic socket runtime results still need a runner that permits loopback
binds. The native red/green record remains open.
