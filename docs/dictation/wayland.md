# Wayland capability spike

On a Wayland desktop, open Murmur and click **Enable desktop shortcut** to
request a desktop-managed binding. Press the assigned chord once to start and
again to stop. The default preference is `CTRL+ALT+d`. To request a different
chord, set `MURMUR_WAYLAND_SHORTCUT` before launching Murmur or change the
assigned binding in desktop settings. The desktop can override the preferred
chord. Start and Stop stay available whenever the microphone and dictation
state allow them. If permission is denied or the desktop revokes the session,
use the manual controls or retry **Enable desktop shortcut**. An ongoing
recording can still be stopped or cancelled manually.

Run the synthetic fixture from `crates/murmur` on a Linux Wayland desktop
with GTK 4 and PyGObject. Use it to collect portal signal and clipboard
evidence without opening a microphone or sending audio to a speech provider.
The live window uses the existing GTK 3 runtime and capture controller.

```sh
python3 -m src.platform.wayland_adapter --probe
python3 -m src.platform.wayland_adapter --shortcut CTRL+ALT+d
```

The probe reads interface versions and the RemoteDesktop keyboard capability.
Device advertisement does not establish user authorization or input delivery.
**Enable shortcut** requests a desktop-managed binding. The trigger is a
preference and the desktop can override it. Use the configured chord once to
start and again to stop. The status shows the last activation or deactivation
signal so both can be checked independently. Modifier-only Control is
unsupported in the adapter. Start and Stop in the window work independently of
the portal.

### Target matrix v2

These are frozen acceptance targets. Record the actual desktop, portal frontend
and backend package versions with each native result.

| Desktop baseline | Native status | Shortcut chord and signal check | Modifier-only Control | Authorized RemoteDesktop / Clipboard | Native Wayland target | XWayland target |
| --- | --- | --- | --- | --- | --- | --- |
| KDE Plasma 6.3, Fedora KDE 42 Wayland (primary) | Untested | Untested | Unsupported by adapter; backend untested | Untested | Review/copy only; manual paste untested | Review/copy only; manual paste untested |
| GNOME 48, Fedora Workstation 42 Wayland | Untested | Untested | Unsupported by adapter; backend untested | Untested | Review/copy only; manual paste untested | Review/copy only; manual paste untested |
| Portable fake portal and clipboard | Tested by eight regression cases | Binding acknowledgement, early activation, release policy and live Start/Stop routing | Toggle path exercised | No grants requested | Clipboard rejection preserves review | Clipboard rejection preserves review |

### Delivery and consent

[GlobalShortcuts](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html)
defines activation and deactivation for a registered shortcut. A backend must
still accept the requested binding and emit the signals. A chord provides a
toggle even when release is unavailable.

[RemoteDesktop](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)
can request keyboard control through a user-approved session. It sends input
to the current input destination. Keyboard access supplies no identity or secure
field check for the focused control.
[Clipboard](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Clipboard.html)
extends a compatible session. Request it before starting that session and check
the returned Clipboard grant separately. Ownership and MIME transfer do not
establish that an intended field accepted the text. The fixture only probes
advertised capabilities for these two portals. Authorized behavior remains open.

In the live app, review the transcript and click **Copy transcript**. In the
fixture, click **Copy** to offer the synthetic text to the GTK Wayland
clipboard. A copy replaces the current clipboard selection if accepted.
The user chooses the destination and pastes manually. Keep the fixture open
while testing paste because clipboard ownership can end with the window.
If Copy fails, retry or use the selectable review directly. A successful
selection claim reports manual paste, and only inspecting the destination
confirms delivery. Both native Wayland and XWayland use this same review and
manual-paste policy. The adapter sends no keyboard events, reads no existing
clipboard contents and uses no X11 fallback, elevated permissions, raw input
devices or altered desktop security settings.

### Native acceptance checklist

- [ ] On the primary KDE target and then on GNOME, run the probe and record each
  interface version and advertised keyboard capability. Use an isolated desktop
  session with synthetic data. Where available, separately confirm whether a
  user-approved disposable RemoteDesktop session grants keyboard and Clipboard
  access, then close it. Record denial or absent interfaces. This authorization
  experiment remains open and is outside the fixture's probe.
- [ ] Enable the default chord, then reconfigure it through the desktop or rerun
  with a different preferred chord. Confirm separate activation and deactivation
  signals, and that release leaves the fixture started. Record any backend
  evidence for modifier-only registration separately. The adapter keeps
  modifier-only registration disabled. Launch the live window, enable the
  shortcut and check Start, Stop and manual recovery using synthetic input.
- [ ] Cancel the binding dialog, try an unavailable backend, and revoke an
  enabled shortcut session. Confirm helpful status, no shortcut action after
  revocation, and successful manual Start/Stop in each case.
- [ ] Copy the fixture and manually paste it into a verified native Wayland
  editor. Repeat in a separately verified XWayland editor. Record exact fixture
  equality for each or record review-only if the clipboard is unusable.
- [ ] Confirm finishing the fixture never touches the clipboard or sends input.
  Change focus between Start and Stop, including to a disposable password field,
  and verify both fields remain unchanged. Validate the default path as an
  ordinary desktop user.

### Regression evidence

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p test_wayland_adapter.py
```

The behavioral RED run against an inert adapter reported
`Ran 5 tests` and `FAILED (failures=6)` (the version test has two subcases).
The GREEN run reported `Ran 5 tests` and `OK`. The final run includes a sixth
case for D-Bus response and method-reply ordering and reported `OK`.
[Regression tests](../../crates/murmur/scripts/test_wayland_adapter.py) cover absent and unsupported
versions, cancellation, late activation, revocation, and clipboard rejection
with retained review. Copy is asserted to require an explicit action. These
results leave the native checklist open.

The live integration RED run used
`PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_wayland*.py'`.
It reported six passing fixture cases and one import error for the missing
`LiveShortcut`. After combining the new cases with the existing suite, the
GREEN command above reported
`Ran 8 tests` and `OK`. The new cases check Start/Stop gating against the
controller's view, delayed approval, duplicate activations before the next
view, release handling and manual recovery after revocation. Native KDE and
GNOME behavior, authorized RemoteDesktop/Clipboard and paste into both kinds
of target remain open.

| Acceptance criterion | Evidence or remaining check |
| --- | --- |
| Versioned desktop matrix | Matrix v2 above. Native primary KDE run is open. |
| Modifier hold and configurable shortcut | The adapter accepts a chord and toggles on activation. Fake tests check delayed binding and release behavior. Native modifier-only and chord signal checks are open. |
| Denial, missing backend and revocation | Fake tests exercise manual recovery. Native denial, backend loss and revocation checks are open. |
| Native Wayland and XWayland delivery | Both use review and manual paste. Fixture tests cover clipboard refusal. Actual paste evidence is open for both. |
| Focus and confirmation | Review precedes an explicit Copy click. The user picks the field and pastes. The keyboard portal is never used by the live path. |
| Ordinary desktop permissions | The live path uses the user session portal, GTK and the existing audio backend. Ordinary-user native verification is open. |
