# Linux desktop support

The implementation target for native acceptance is Ubuntu 24.04 LTS (amd64)
with GNOME 46 in both GNOME on Wayland and GNOME on Xorg. The target
audio service is PipeWire with its PulseAudio-compatible server and a USB
Audio Class microphone selected as the default input. This is the proposed
test environment. Native runs on this target and microphone availability
remain open.

## Support matrix

| Capability | X11 | Wayland | Headless |
| --- | --- | --- | --- |
| Desktop startup | Working GTK display required | Working GTK display required | Startup exits with an error |
| Window indicator | Requires a mapped GTK status label | Same | Unsupported |
| Session bus | Reports missing, failed or ready independently | Reports missing, failed or ready independently | Desktop probes skipped |
| Manual dictation audio | Requires successful PulseAudio input preflight | Same | Unavailable through desktop entry point |
| Global shortcut | Unsupported | Optional portal-managed chord. Native acceptance open. | Unsupported |
| Automatic insertion | Unsupported | Unsupported | Unsupported |
| Clipboard copy | Requires GTK clipboard and selection notification support | Same | Unsupported |

GTK initializes the display and reports the backend it actually opened.
A failed display initialization with a display hint reports an unavailable
display. A failed initialization without a hint reports a missing graphical
session. Rust bounds the startup handshake to five seconds and reaps a failed
frontend. On shutdown, Rust cancels active dictation, closes the frontend
input and gives the frontend one second to exit before terminating it. The
adapter checks an advertised local D-Bus address with a request to the bus
itself and a one-second deadline. Missing, disconnected and unresponsive
buses leave manual controls available.
On Wayland, the shortcut control requests a GlobalShortcuts session only
after an explicit click. Denial and revocation return the user to manual
controls. The target matrix and recovery checks are in the
[Wayland acceptance notes](wayland.md).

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
| Display and bus detection | [Capability tables](../../crates/murmur/src/platform/linux/capabilities.rs) and `startup_handshake_gates_audio_and_reports_partial_support` in [Linux desktop tests](../../crates/murmur/src/platform/linux.rs) | Open X11 and Wayland sessions. Exercise absent and invalid displays, and absent and disconnected buses |
| Independent capabilities | Capability tables, `indicator_failure_leaves_manual_controls_available`, and `unavailable_controls_do_not_prevent_window_feedback` | Check audio preflight and stream startup, copy into a destination and verify window status |
| Startup and dictation lifecycle | `headless_frontend_is_reaped_even_if_it_waits_for_input` verifies failed startup cleanup. `frontend_that_disconnects_without_exiting_is_reaped` exercises shutdown of an unresponsive frontend. `manual_stop_review_and_copy_then_cancel_late_completion` uses the shared [dictation controller](../../crates/murmur/src/core.rs) and exercises cancellation | Verify bounded headless exit, plus repeated manual start, stop, cancel and close with fixture input |
| Native dependencies and macOS contracts | Dependency table above, [hotkey contract](../../crates/murmur/tests/hotkey.rs), [completion contract](../../crates/murmur/tests/completion.rs) and [macOS clipboard test](../../crates/murmur/tests/macos_clipboard.rs) | Run macOS native checks and [GTK indicator layout checks](../../crates/murmur/tests/linux_indicator_layout.py) at both scales |

Before implementation, `rustc --edition 2024 --test src/platform/linux/capabilities.rs -o /tmp/murmur-capability-tests`
failed with `E0433` for the missing `DisplayProbe` and `E0425` for `detect`.
After implementation, the same command built successfully and running the
test binary reported `2 passed; 0 failed`. The offline run of
`cargo test --locked --lib platform::linux` reported `6 passed; 0 failed`.
Those tests use synthetic inputs and a stub frontend.

For the indicator regression, a standalone `rustc --edition 2024 --test`
build of the startup handshake and its tests failed at
`indicator_failure_leaves_manual_controls_available` because the old
handshake rejected the independent indicator status. Repeating the same
build and test after the change reported `3 passed; 0 failed`.
The offline run of `cargo test --locked -p murmur --lib platform::linux`
then reported `8 passed; 0 failed` on macOS using the synthetic Linux adapter
fixtures. The offline run of `cargo test --locked -p murmur --test hotkey --test completion`
reported 17 passing shared lifecycle tests.

Keep native evidence to product and version labels, availability results and
synthetic fixture outcomes. Omit display addresses, bus addresses, device
identifiers, hostnames, paths, personal audio and transcript text.
