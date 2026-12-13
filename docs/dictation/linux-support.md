# Linux desktop support

The implementation target for native acceptance is Ubuntu 24.04 LTS (amd64)
with GNOME 46, tested in both GNOME on Wayland and GNOME on Xorg. The target
audio service is PipeWire with its PulseAudio-compatible server and a USB
Audio Class microphone selected as the default input. This is the proposed
test environment. Native runs on this target and microphone availability
remain open.

## Support matrix

| Capability | X11 | Wayland | Headless |
| --- | --- | --- | --- |
| Desktop startup and window indicator | GTK window startup required | GTK window startup required | Startup exits with an error |
| Session bus | Reports missing, failed or ready independently | Reports missing, failed or ready independently | Desktop probes skipped |
| Manual dictation audio | Requires successful PulseAudio input preflight | Same | Unavailable through desktop entry point |
| Global shortcut | Hold Control on XI2 2.1+ | Unsupported | Unsupported |
| Automatic insertion | Unsupported | Unsupported | Unsupported |
| Clipboard copy | Requires GTK clipboard and selection notification support | Same | Unsupported |

GTK initializes the display and reports the backend it actually opened.
A failed display initialization with a display hint reports an unavailable
display. A failed initialization without a hint reports a missing graphical
session. Rust bounds the startup handshake to five seconds and reaps a failed
frontend. An advertised local D-Bus address is checked with a request to the
bus itself with a one-second deadline. Missing, disconnected and unresponsive
buses leave manual controls available.
The Linux adapter has no portal integration. A portal denial is covered as a
synthetic failed capability and there are no live portal requests.

The audio preflight verifies that the recorder is executable and that the
audio server recognizes a default input other than a monitor. Recording access
is checked when the capture worker opens the stream. Each audio-server query
has a one-second deadline. Reopen the app after fixing a failed startup audio
probe. GTK clipboard readiness is an adapter preflight. Native acceptance
includes copying into a destination window. Available transcripts stay visible
when the clipboard capability fails.

## Runtime dependencies

Murmur uses distribution-supplied components. Its Linux desktop code embeds
the Python frontend and starts the interpreter and PulseAudio utilities as
separate processes. On the target distribution the runtime packages include
`python3`, `python3-gi`, `gir1.2-gtk-3.0`, `pulseaudio-utils` and
`pipewire-pulse`.

| Component | Role | Upstream licensing |
| --- | --- | --- |
| CPython 3 | Frontend interpreter | Python Software Foundation License |
| PyGObject | Python bindings for GTK and GIO | LGPL-2.1-or-later |
| GTK 3 and GLib/GIO | Display, indicator, clipboard and session bus client | LGPL-2.1-or-later |
| PulseAudio utilities (`pactl`, `parec`) | Query input and record audio | LGPL-2.1-or-later |
| PipeWire (with `pipewire-pulse`) | Target audio server | MIT for the PipeWire core |

## Acceptance evidence

| Criterion | Automated evidence | Native evidence still open |
| --- | --- | --- |
| Target inventory | Target above | Record distro/version, architecture, desktop/version, session backend, audio service and whether a microphone is available |
| Display and bus detection | [Capability tables](../src/platform/linux/capabilities.rs) and `startup_handshake_gates_audio_and_reports_partial_support` in [Linux desktop tests](../src/platform/linux.rs) | Open X11 and Wayland sessions. Exercise absent and invalid displays, and absent and disconnected buses |
| Independent capabilities | Capability tables and `unavailable_controls_do_not_prevent_window_feedback` | Check audio preflight and stream startup, copy into a destination and verify window status |
| Startup and dictation lifecycle | `headless_frontend_is_reaped_even_if_it_waits_for_input` verifies failed startup cleanup. `manual_stop_review_and_copy_then_cancel_late_completion` uses the shared [dictation controller](../src/core.rs) and exercises cancellation | Verify bounded headless exit, plus repeated manual start, stop, cancel and close with fixture input |
| Native dependencies and macOS contracts | Dependency table above, [hotkey contract](../tests/hotkey.rs), [completion contract](../tests/completion.rs) and [macOS clipboard test](../tests/macos_clipboard.rs) | Run macOS native checks and [GTK indicator layout checks](../tests/linux_indicator_layout.py) at both scales |

Before implementation, `rustc --edition 2024 --test src/platform/linux/capabilities.rs -o /tmp/murmur-capability-tests`
failed with `E0433` for the missing `DisplayProbe` and `E0425` for `detect`.
After implementation, the same command built successfully and running the
test binary reported `2 passed; 0 failed`. The offline run of
`cargo test --locked --lib platform::linux` reported `6 passed; 0 failed`.
Those tests use synthetic inputs and a stub frontend.

Keep native evidence to product and version labels, availability results and
synthetic fixture outcomes. Omit display addresses, bus addresses, device
identifiers, hostnames, paths, personal audio and transcript text.

### X11 Control shortcut validation

The X11 frontend uses XI2 2.1 or later and the distribution's `libX11.so.6`
and `libXi.so.6` (`libx11-6` and `libxi6` on Ubuntu). A hold starts after
350 ms. Releasing both Control keys stops capture and opens transcript review.
Escape or another key pressed during the hold cancels the shortcut capture.
The observer takes no keyboard grab, so the same keystrokes reach the focused
application. It cannot detect another application independently observing
the same hold. When registration fails, the window reports the failure and
offers manual Start and Stop. Native Wayland windows are outside the X11
observer's scope.

The frontend checks focus and the server keymap on each poll. A focus change,
a discrepancy with the event stream, or a polling gap discards the shortcut
attempt and requires a fresh Control press after both keys are up. The Rust
controller disables the shortcut for the current run if the frontend stops
reporting keyboard state for 500 ms. Reopen Murmur to retry registration.

| Shortcut criterion | Regression coverage | Native status |
| --- | --- | --- |
| Hold threshold, left/right Control, overlap, repeat and one stop | [Fake-clock sequences](../../crates/murmur/tests/x11_shortcut.rs) and [XI2 smoke test](../../crates/murmur/tests/linux_x11_shortcut.py) | Open |
| Quick taps and chords pass through. Escape discards the result | Fake-clock sequences and XI2 smoke test | Terminal, editor and browser checks open |
| Focus/session loss, missing release and shutdown | Fake-clock sequences, XI2 focus case and [desktop lifecycle tests](../../crates/murmur/src/platform/linux.rs) | Open |
| Registration failure remains visible and manual capture remains available | Desktop capability and lifecycle tests | Open |
| macOS hotkey behavior | Existing `control_key`, `space_hotkey`, `hotkey` and `sleep_shortcut` tests | Native macOS input checks open |

Before the adapter existed, a temporary harness imported the shared hold
module and included the fake-clock tests.
`rustc --edition 2024 --test /tmp/murmur-x11-policy.rs -o /tmp/murmur-x11-policy`
reported `error[E0432]: unresolved import murmur::x11_shortcut`.
After implementation, `cargo test --offline --locked -p murmur --test x11_shortcut`
reported five passed and zero failed.

On a disposable Xorg desktop, run
`python3 crates/murmur/tests/linux_x11_shortcut.py` with `xdotool` installed.
This sends synthetic X11 press and release events and checks observer output
and delivery to a focused GTK window. It requires neither root nor access to
input devices. Repeat the tap, chord, left/right hold, overlap, Escape and
focus-switch cases with a disposable terminal, editor and local browser field.
Use synthetic capture input and verify one review result on release and none
on cancellation. The existing Linux transcript review and Copy flow applies.
