# Linux desktop release acceptance

Linux desktop support remains open under [#15](https://github.com/nolanmak/Murmur/issues/15).
The executable's `run` command currently returns
`Desktop dictation currently requires macOS 14.4+` on Linux. The native
scenarios depend on #17–#22.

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

## X11 hold-Control adapter

The adapter observes RECORD device key events on native X11. It leaves key
delivery to X11 and uses the same 350 ms hold policy as macOS. It needs the
server's RECORD extension and the `libxcb-record.so.0` runtime library. The
desktop host can drive the listener on a worker and keep its manual controls
available when registration or polling reports an error. The host calls
`Adapter::suspend` on session lock or sleep and `Adapter::resume` when the
session is active again. After a connection failure, it creates a new listener.
Presses already held across recovery must be released before a fresh hold can
start. If the controller ends or replaces the shortcut recording through a
manual action, it calls `Adapter::disarm` so an old release cannot stop the
next recording.

| Shortcut criterion | Local evidence | Native status |
| --- | --- | --- |
| Left, right and overlapping Control | [Threshold, repeats and overlap](../tests/x11_shortcut.rs) with a fake clock | Open in terminal, editor and browser |
| Quick taps and Control chords before and after the threshold | [Chord and quick-tap sequences](../tests/x11_shortcut.rs). The RECORD listener observes input without grabbing it. | Open in terminal, editor and browser |
| Escape cancels without insertion | [Cancellation and late completion](../tests/x11_shortcut.rs) through the shared recording controller | Open through Linux capture and insertion |
| Focus/session loss, missing release and shutdown | [Reset and rearming sequences](../tests/x11_shortcut.rs) cover policy recovery | Open for native focus/session transitions, lost release and disconnect |
| Registration failure and manual Start/Stop | The [native probe](../examples/x11_shortcut_qa.rs) shows errors and keeps accepting manual commands | Open in the desktop host. RECORD is non-exclusive, so it cannot report another listener observing the same standalone hold. |
| macOS hotkey regression | `cargo test --locked --test control_key --test hotkey --test space_hotkey --test sleep_shortcut` | 21 passed on macOS |

Before implementation, `rustc --edition=2024 --test` on the standalone test
harness reported `E0432: unresolved import murmur::platform::x11_shortcut`.
After implementation, `cargo test --locked --test x11_shortcut` passed the
six fake-clock and controller cases. Formatting, Clippy and repository checks
passed. The workspace test run stopped in `agent_speech` (9 passed, 4 failed)
when the sandbox denied the synthetic fixture's loopback bind.

Run `cargo run --locked --example x11_shortcut_qa` in an interactive Linux
X11 session as an ordinary desktop user. The probe logs only state transitions
and uses the shared controller without opening a microphone or inserting text.

1. In each disposable terminal, editor and browser field, tap either Control
   and use a regular Control shortcut. Confirm the target gets its normal
   behavior and the probe emits no transition.
2. Hold each Control for longer than 350 ms. Repeat with both overlapped and
   release them in both orders. Expect one `shortcut Start` followed by one
   `shortcut Finish` on the last release.
3. After `shortcut Start`, press Escape or a Control chord, or switch focus
   with the mouse. Expect one `shortcut Cancel` and no Finish. Release both
   controls and verify a new hold works.
4. With a disposable X11 display, disconnect the display while holding Control.
   Verify cancellation and a visible error. Use a keyboard-event fixture with
   a dropped release to check that physical keymap reconciliation cancels.
   Repeat a normal hold after reconnection. In a separate run, send `quit`
   to the probe during a hold and verify cancellation on shutdown.
5. Run the probe with `DISPLAY=` to exercise registration failure. Enter
   `start` and `stop` and expect `manual Start` and `manual Finish`.

The probe validates X11 events and the controller boundary. Linux session
hooks, recording and insertion through the desktop entry point still need
native integration evidence.
