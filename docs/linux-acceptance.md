# Linux desktop release acceptance

Linux desktop support remains open under [#15](https://github.com/nolanmak/Murmur/issues/15).
The executable's `run` command opens the manual dictation window on Linux
when its graphical prerequisites are available. Global shortcuts and
automatic insertion remain outside that window's supported capabilities.
The native scenarios depend on #17–#22.

| Acceptance criterion | Evidence and status |
| --- | --- |
| Linux and macOS formatting, Clippy, workspace tests and repository checks | Configured in [CI](../.github/workflows/ci.yml). The Linux synthetic capture step runs in a fresh home and loopback-only network namespace. A graphical-session integration job is open. |
| Manual and shortcut capture through finalization and insertion | [Shared capture tests](../tests/capture.rs) exercise both controller triggers with generated PCM and a fake provider that sends the final result after `CloseStream`. Native controls and target insertion are open. |
| X11 and Wayland release evidence | All scenarios below are open. |
| Exact versions and native Wayland plus XWayland results | Open. Record one result per row and target configuration using the fields below. |
| Real microphone and Deepgram checks | Opt-in manual gates below, both open. |
| Pre-existing failing tests | Reproduce against the base revision and link a tracking issue for each reproduced failure. Preserve the test, assertions and CI invocation. |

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
