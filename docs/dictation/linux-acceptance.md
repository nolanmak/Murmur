# Linux desktop release acceptance

Linux desktop support remains open under #473. `murmur run` opens the
dictation window on X11 and Wayland; what it can do in each is in the
[support matrix](linux-support.md#support-matrix). What is missing is a
measured result on a real desktop.

| Acceptance criterion | Evidence and status |
| --- | --- |
| Linux and macOS formatting, Clippy, workspace tests and repository checks | Configured in [CI](../../.github/workflows/ci.yml). The Linux synthetic capture step runs in a fresh home and loopback-only network namespace. A second step runs the built `murmur run` window in an X11 session (Xvfb with a window manager and session bus), described below. A Wayland session job is open. |
| Manual and shortcut capture through finalization and insertion | [Shared capture tests](../../crates/murmur/tests/capture.rs) exercise both controller triggers with generated PCM and a fake provider that sends the final result after `CloseStream`. The [X11 session test](../../crates/murmur/tests/linux_desktop_session.py) drives the real window by button and by holding Control, from a synthetic microphone to the reviewed transcript, and into the fields of a separate GTK application. Browsers, editors and terminals are open. |
| X11 and Wayland release evidence | All scenarios below are open. |
| Exact versions and native Wayland plus XWayland results | Open. Record one result per row and target configuration using the fields below. |
| Real microphone and Deepgram checks | Opt-in manual gates below, both open. |
| Pre-existing failing tests | Reproduce against the base revision and link a tracking issue for each reproduced failure. Preserve the test, assertions and CI invocation. |

## What CI runs in an X11 session

CI installs a disposable X11 desktop on Ubuntu and runs three checks against
it. The microphone is a stub `parec` that writes a generated tone, and the
engine is a loopback server with a fixed reply. No audio device, key or
provider is involved.

| Check | What it shows |
| --- | --- |
| [Window layout](../../crates/murmur/tests/linux_indicator_layout.py) | Every window state fits at 1x and 2x, and a long error scrolls. The screenshots are kept with the run as `linux-window`. |
| [Control shortcut](../../crates/murmur/tests/linux_x11_shortcut.py) | XI2 reports holds, overlaps, chords and Escape, and a focus change discards a held key. |
| [Desktop session](../../crates/murmur/tests/linux_desktop_session.py) | Ten dictations in a row and a clean exit, hold and release, a quick tap, a cancelled late result, a microphone lost mid-capture, choosing a microphone and finding it again after a restart, and the default changing. In another application's window: the exact text once in an entry and a multi-line editor, the clipboard given back, and nothing typed into a password field, a field focus has moved to, or after leaving the window. |

Xvfb is a real X server without a screen or a physical keyboard. These checks
do not replace the native rows below: they use no real desktop environment,
no monitor scaling or multi-monitor layout, no audio server and no Wayland.

To run them, see the step in the workflow, or use a disposable X11 desktop
with the packages it installs.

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
