# Linux desktop release acceptance

The [Linux desktop epic](issues/15.md) remains open.
`murmur run` has experimental GTK manual controls and review/copy on Linux.
The [Wayland fixture](wayland.md) exercises a separate portal shortcut and
review path. Native release sign-off remains open.

## Support matrix

Each row describes the intended release classification for the stated scope
at the current evidence level. **Verified** requires linked native passes
on the exact combination and applies only to the features exercised.
**Experimental** means there is an implementation or planned validation
target with open native evidence. **Unsupported** means the environment or
mode is outside the current desktop path. There are no verified Linux
release rows yet.

| Distro | Architecture | Desktop | Session / target | Audio | Status and scope |
| --- | --- | --- | --- | --- | --- |
| Distro/version to be selected in #16 | x86_64 | X11 desktop/version to be selected in #16 | X11 | PulseAudio, or PipeWire with PulseAudio compatibility (test separately) | Experimental. Manual review/copy is available. Hold-to-insert gates are open. |
| Fedora KDE 42 | x86_64 | KDE Plasma 6.3 | Wayland; native and XWayland targets tested separately | PipeWire with PulseAudio compatibility | Experimental. Validate manual controls and review/copy, and record portal chord availability. |
| Fedora Workstation 42 | x86_64 | GNOME 48 | Wayland; native and XWayland targets tested separately | PipeWire with PulseAudio compatibility | Experimental. Validate manual controls and review/copy, and record portal chord availability. |
| Any | Any | None or inaccessible | Headless / no usable graphical session | Any | Unsupported. Use a graphical desktop session with an intended input target. |
| Any | Any | Any | X11 or Wayland | No usable microphone or no accessible PulseAudio-compatible server | Unsupported. Connect and select a microphone and restore access to the session audio server. |

Other distro, architecture, desktop and audio combinations have no release
claim. On Wayland, the current adapter fixture uses a desktop-managed
toggle chord where accepted, with manual Start/Stop and explicit review,
copy and paste as the fallback. Modifier-only Control and automatic
insertion are unsupported in that fixture. Record native Wayland and
XWayland outcomes separately.

## Evidence ledger

| Acceptance criterion | Evidence and status |
| --- | --- |
| Linux and macOS formatting, Clippy, workspace tests and repository checks | Configured in [CI](../.github/workflows/ci.yml). The Linux synthetic capture step runs in a fresh home and loopback-only network namespace. A graphical-session integration job is open. |
| Manual and shortcut capture through finalization and insertion | [Shared capture tests](../tests/capture.rs) exercise both controller triggers with generated PCM and a fake provider that sends the final result after `CloseStream`. Native controls and target insertion are open. |
| X11 and Wayland release evidence | All scenarios below are open. |
| Headless and missing audio | Native negative scenarios are open. |
| macOS parity | Native hold-Control and focused insertion smoke test is open for release sign-off. |
| Exact versions and native Wayland plus XWayland results | Open. Record one result per row and target configuration using the fields below. |
| Real microphone and Deepgram checks | Opt-in manual gates below, both open. |
| Pre-existing failing tests | Reproduce against the base revision and link a tracking issue for each reproduced failure. Preserve the test, assertions and CI invocation. |

## Native scenarios

Use a disposable desktop account and synthetic text such as `Fixture café 42.`.
Inject synthetic audio through the supported input adapter and use a local fake
provider that sends interim and final responses. Use a local browser fixture and
a disposable terminal with an empty prompt. Verify visible **Recording** feedback before stopping or releasing the shortcut.
Inspect the actual field contents
and record the result for each launch mode and application. Repeat the matrix
for each configuration declared supported in the release.

| Scenario | Expected observation | X11 | Wayland native | Wayland with XWayland target |
| --- | --- | --- | --- | --- |
| Browser search field and contenteditable, manual and shortcut | Each field contains the exact final text once. Interim text never appears. | Open | Open (review/copy) | Open (review/copy) |
| Editor, manual and shortcut | Exact final text appears once at the intended caret. | Open | Open (review/copy) | Open (review/copy) |
| Terminal, manual and shortcut | Exact final text appears once at the prompt. The command stays unsubmitted. | Open | Open (review/copy) | Open (review/copy) |
| Cancel during capture or finalization | Fields remain unchanged, including after a late final response. The next capture works. | Open | Open | Open |
| Switch focus before completion | Both fields remain unchanged until explicit paste. Automatic delivery reports that it was skipped. | Open | Open (review retained) | Open (review retained) |
| Deny required permissions | Capture or delivery is blocked with a clear reason. No text is inserted. | Open | Open | Open |
| Lose the audio source mid-capture | Capture ends with an error, no partial text appears, and a new attempt works after input is restored. | Open | Open | Open |

For Wayland review/copy rows, assert that completion leaves the destination
unchanged, then explicitly copy and manually paste before checking field
contents. Test manual controls independently; exercise the portal toggle
only where the backend accepts a binding and record unavailable shortcuts.

| Negative scenario | Expected observation | Status |
| --- | --- | --- |
| No microphone before Start | Recording never starts. The diagnostic tells the user how to select or restore a usable input. After restoring input, manual capture works. | Open |
| Launch from a headless or inaccessible graphical session | Startup exits with an actionable graphical-session diagnostic. Capture and insertion never start. | Open |

For each result record the tested commit, distro/version, architecture and kernel, display server,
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
