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
| Global shortcut | Unsupported | Unsupported | Unsupported |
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

Murmur enumerates PulseAudio sources with `pactl list sources` and resolves
the current default with `pactl get-default-source`. Select the desired
microphone as the default in GNOME Sound Settings. The source must be present
in the inventory and identified by the server as a non-monitor input. Each
query has a one-second deadline. Reopen the app after fixing a failed startup
audio probe.

Each attempt opens a new libpulse stream pinned to the verified source, with
automatic stream moves disabled. PipeWire's PulseAudio-compatible server
remixes the source to mono and resamples it to signed 16-bit little-endian
PCM at 16 kHz. Native PulseAudio uses the same protocol and remains unverified.
Changing the default during capture invalidates the attempt when the route
check observes it. Unplugging, capture denial, an audio gap or buffer overflow
also fails the attempt visibly. After restoring input, start a new dictation.
The shared capture controller retains its bounded PCM and provider queues,
three-second audio watchdog and two-minute duration limit.

GTK clipboard readiness is an adapter preflight. Native acceptance
includes copying into a destination window. Available transcripts stay visible
when the clipboard capability fails.

## Runtime dependencies

Murmur uses distribution-supplied components. Its Linux desktop code embeds
the Python frontend and starts the interpreter and `pactl` as
separate processes. It loads the system `libpulse.so.0` at capture time. On the target distribution the runtime packages include
`python3`, `python3-gi`, `gir1.2-gtk-3.0`, `pulseaudio-utils` and
`libpulse0` and `pipewire-pulse`.

| Component | Role | Upstream licensing |
| --- | --- | --- |
| CPython 3 | Frontend interpreter | Python Software Foundation License |
| PyGObject | Python bindings for GTK and GIO | LGPL-2.1-or-later |
| GTK 3 and GLib/GIO | Display, indicator, clipboard and session bus client | LGPL-2.1-or-later |
| PulseAudio utilities (`pactl`) and libpulse | Source discovery and pinned capture | LGPL-2.1-or-later |
| PipeWire (with `pipewire-pulse`) | Target audio server | MIT for the PipeWire core |

## Acceptance evidence

| Criterion | Automated evidence | Native evidence still open |
| --- | --- | --- |
| Target inventory | Target above | Record distro/version, architecture, desktop/version, session backend, audio service and whether a microphone is available |
| Display and bus detection | [Capability tables](../../crates/murmur/src/platform/linux/capabilities.rs) and `startup_handshake_gates_audio_and_reports_partial_support` in [Linux desktop tests](../../crates/murmur/src/platform/linux.rs) | Open X11 and Wayland sessions. Exercise absent and invalid displays, and absent and disconnected buses |
| Independent capabilities | Capability tables and `unavailable_controls_do_not_prevent_window_feedback` | Check audio preflight and stream startup, copy into a destination and verify window status |
| Startup and dictation lifecycle | `headless_frontend_is_reaped_even_if_it_waits_for_input` verifies failed startup cleanup. `manual_stop_review_and_copy_then_cancel_late_completion` uses the shared [dictation controller](../../crates/murmur/src/core.rs) and exercises cancellation | Verify bounded headless exit, plus repeated manual start, stop, cancel and close with fixture input |
| Native dependencies and macOS contracts | Dependency table above, [hotkey contract](../../crates/murmur/tests/hotkey.rs), [completion contract](../../crates/murmur/tests/completion.rs) and [macOS clipboard test](../../crates/murmur/tests/macos_clipboard.rs) | Run macOS native checks and [GTK indicator layout checks](../../crates/murmur/tests/linux_indicator_layout.py) at both scales |

Before implementation, `rustc --edition 2024 --test src/platform/linux/capabilities.rs -o /tmp/murmur-capability-tests`
failed with `E0433` for the missing `DisplayProbe` and `E0425` for `detect`.
After implementation, the same command built successfully and running the
test binary reported `2 passed; 0 failed`. The offline run of
`cargo test --locked --lib platform::linux` reported `6 passed; 0 failed`.
Those tests use synthetic inputs and a stub frontend.

Keep native evidence to product and version labels, availability results and
synthetic fixture outcomes. Omit display addresses, bus addresses, device
identifiers, hostnames, paths, personal audio and transcript text.


## Microphone and Deepgram checks

| Criterion | Automated coverage | Target evidence |
| --- | --- | --- |
| Source selection, permission and device loss | Source inventory tests in [the Linux microphone tests](../../crates/murmur/src/platform/linux/microphone.rs) reject absent, incomplete and monitor entries. [Capture tests](../../crates/murmur/tests/capture.rs) exercise route changes. | Open. Select a USB input in Sound Settings. Test no input, denied access, unplug during capture, and a default input switch during capture. Confirm a visible error and retry after restoring the input. |
| Bounded mono 16 kHz PCM | [PulseAudio PCM fixture](../../crates/murmur/src/platform/linux/microphone/pulse.rs), [resampling tests](../../crates/murmur/tests/resample.rs), and the overflow, no-frame and stall cases in the capture tests. | Open. Verify actual server-side remix and resampling with a stereo or non-16 kHz input. Set a monitor as the default and confirm capture is refused. |
| Finalization, socket failure and cancellation | [Streaming tests](../../crates/murmur/tests/streaming.rs) cover trailing finals and socket failure. The capture tests cover cancel after `CloseStream`. | Open. Verify manual Stop yields the complete phrase once, and Cancel leaves the window without a result. |
| Real microphone and Nova-3 | Native opt-in test below verifies delivery of frames without a provider. | Open. Run `cargo run --locked -p murmur -- run` on the declared target with Deepgram selected and a locally supplied key. Start, speak a disposable phrase, Stop and check the review window. |
| Evidence privacy | The tests use fixtures or report a frame-count threshold. The native gate sends no audio outside the audio server. | Record only sanitized pass/fail outcomes and target versions. Exclude keys, audio and transcripts. |

The opt-in test requires consent and a physical microphone selected in Sound
Settings. It checks the live tap's format and frame delivery, then closes the
tap. Run it on Ubuntu with:

```sh
cargo test --locked -p murmur --lib native_default_microphone_delivers_frames -- --ignored
```

The source-inventory regression was written before its parser. Running its
isolated Rust test build failed with `E0425` for the missing
`is_microphone` function. After implementation,
`cargo test --locked -p murmur --lib platform::linux` passed eight host tests.
An isolated `rustc --edition 2024 --test` run of the source parser and its
fixture then failed the assertion that `synthetic.monitor` must be rejected
even when the inventory identifies it as a non-monitor. With the name
check in place, the same fixture reported `1 passed; 0 failed`.
The pre-implementation command
`cargo test --locked -p murmur --test capture release_without_microphone_frames_does_not_accept_provider_text`
stopped at fixture setup with `Operation not permitted (1)` on loopback bind.
The same restriction blocked the post-change no-frame, trailing-final and
cancellation tests at fixture setup. All eight synthetic resampling tests
passed. The WebSocket assertions still require a runner that allows loopback.
