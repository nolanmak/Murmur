# Local macOS insertion and recovery

At dictation start, Murmur retains the focused Accessibility application,
window and field. Before delivery it rechecks those identities and verifies
that Accessibility is authorized, the field is nonsecure and its
`AXSelectedText` attribute is writable. Secure Input also blocks insertion.
Eligible roles are `AXTextField`, `AXTextArea` and `AXComboBox`.

Murmur writes Unicode selected text directly to the retained element. The
write inserts at the current caret or replaces the current selection in that
field. It leaves the clipboard alone and generates no keyboard events or
commands. Multiline and control-character transcripts require manual copying.
The status **Text sent · verify text in target** means the Accessibility write
returned success. Some apps can report success without displaying the text.

Use **Copy Last Transcript (replaces clipboard)** after a blocked or ineffective
write. The copy action explicitly replaces the clipboard. The transcript remains
available until a new recording attempt or quit. Preflight rejection prevents
capture, so that attempt has no transcript to recover. RustDesk keeps its
separate clipboard workflow.

The focus checks compare start and completion observations. Focus can leave and
return between observations, and macOS exposes no atomic focus-check-and-write
operation. A field that reuses its Accessibility identity can be indistinguishable
from the original. Within the same field, a moved selection or caret is used
as it stands at delivery. Editors with read-only or opaque Accessibility trees
require manual copying when a transcript has already been captured.

## Acceptance evidence

| Criterion | Evidence |
| --- | --- |
| Capture and recheck the original target | [Native adapter](../../crates/murmur/src/platform/macos.rs) retains and compares the app, window and element. [Injected tests](../../crates/murmur/tests/insertion.rs) cover process, element and identity drift. |
| Block secure, inaccessible and unsupported targets | [Injected tests](../../crates/murmur/tests/insertion.rs) cover missing focus, secure fields and unsupported fields. Native TCC and password checks are pending below. |
| Insert Unicode once without keys or clipboard writes and offer explicit copy | [Injected tests](../../crates/murmur/tests/insertion.rs) cover Unicode, cancelled/stale completions and duplicate results. [Copy tests](../../crates/murmur/tests/local_delivery.rs) cover explicit overwrite and error handling. Native field contents and clipboard verification are pending below. |
| Verify cross-app compatibility | Signed-app matrix pending. |

The test-first red run of `insertion` filtered to `direct::` failed in
`blocked_targets_never_reach_the_writer` with “blocked target reached writer”
when the adapter forwarded without checking focus. The same test passed after
adding the guard.

## Signed-app compatibility matrix

Use a signed debug build. Launch the standalone bundle with
`Murmur.app/Contents/MacOS/murmur run --local-fixture` to enable synthetic
completion, duplicate completion and capture/send menu actions. These actions
use the same native insertion adapter without microphone or network access.
Use disposable documents and local HTML inputs with synthetic content.

For each supported-field row, run **Simulate synthetic dictation result** on an
empty field and verify the exact text `Murmur fixture Café 👋`. Then select a
synthetic placeholder between a prefix and suffix and verify that only the
selection changes. Use **Simulate duplicate dictation result** and verify one
insertion. Observe clipboard contents and change count before and after each
automatic attempt and check for form submission, newline or command execution.
Record macOS, app and build versions, observed field contents and status.

| App and field | Result |
| --- | --- |
| TextEdit, editable document | Pending |
| Browser, local single-line input and textarea with a submit handler | Pending |
| Editor, disposable editable document | Pending |
| Browser password input and read-only control | Pending |
| Accessibility revoked before capture and between capture and send | Pending |
| Capture in one field, switch field/window/app, then send | Pending |
| Blocked completion followed by explicit Copy Last Transcript | Pending |

Use **Capture synthetic test target** and **Insert at captured synthetic target**
for focus drift and permission-revocation checks. Confirm both fields and the
clipboard stay untouched by automatic delivery. Use two writable fields and
change focus before a transcript finishes to check Copy Last Transcript;
verify that the clipboard changes only when the explicit copy action is chosen.
