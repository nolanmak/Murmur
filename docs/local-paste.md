# Local macOS insertion and transcript recovery

Murmur retains the focused Accessibility app and text element when dictation
starts, along with the field’s window when available. At completion it checks
the process and compares the retained objects with current focus. Local writes
require a supported text role with writable `AXSelectedText`. Secure and
password fields, known terminal apps, unsupported fields and missing
Accessibility permission block automatic insertion.

The write replaces the selected text or inserts at the caret using the original
element. Automatic insertion sends no keyboard events and leaves the clipboard
untouched. Blank and control-character output is blocked. When a completed
transcript is available, **Copy Last Transcript (replaces clipboard)** explicitly
copies it for manual paste. A new recording attempt clears the previous
transcript. RustDesk uses its separate remote delivery workflow.

## Evidence

| Acceptance criterion | Automated evidence | Native evidence |
| --- | --- | --- |
| Retain original app and field and recheck before writing | [Insertion adapter tests](../tests/insertion.rs) cover process and element drift and window comparison. [Completion tests](../tests/completion.rs) cover cancellation and stale results. | Pending the focus-change checks below. |
| Block secure, unsupported and inaccessible fields | [Insertion adapter tests](../tests/insertion.rs) cover secure observations, unsupported targets, missing permission and terminal exclusion. | Pending the password, read-only and revoked-permission checks below. |
| Insert Unicode with no keystrokes or clipboard writes and offer explicit copy | [Insertion adapter tests](../tests/insertion.rs) preserve Unicode, reject control text and limit completed attempts to one write. [Recovery tests](../tests/local_delivery.rs) cover copy and failure messages. [The native adapter](../src/platform/macos.rs) writes the AX attribute directly. | Pending the Unicode, form-submit and clipboard checks below. |
| Verify TextEdit, browser fields and an editor in a signed app | Native QA required. | All rows pending. |

The pre-change terminal test failed because the old paste policy accepted Apple
Terminal’s text area. The new adapter tests were also run before implementation
and initially failed to compile because the adapter API was missing. The
existing `local_pasteboard` integration test could not create an isolated
`NSPasteboard` in the validation environment. Run it in a macOS desktop session
alongside the explicit copy check.

## Signed-app matrix

Run a signed debug build with `Murmur.app/Contents/MacOS/murmur run --local-fixture`.
Use disposable documents and fields. **Simulate synthetic dictation result**
uses the real local preflight and completion path with `Murmur fixture Café 👋`
and requires neither microphone capture nor a transcription provider. Record
the app version, macOS version, signing identity, actual result and any related
issue against each row.

| Target | Caret and selection replacement | Unicode appears once and survives further edits | Clipboard and submission unchanged |
| --- | --- | --- | --- |
| TextEdit plain-text document | Pending | Pending | Pending |
| Safari or Chrome plain input and textarea on a local test page | Pending | Pending | Pending |
| Editor of choice in a disposable document | Pending | Pending | Pending |

Seed the clipboard with recognizable plain and rich content. Test both ordinary
and **Simulate duplicate dictation result** completions with the field focused.
Verify the clipboard contents and change count stay the same. In a browser form,
verify the submit handler never fires.

Use **Capture synthetic test target** and **Insert at captured synthetic target**
to change the app, window or field between observation and delivery. Verify
neither the old nor the new field changes. Repeat after moving to a password
field and after revoking Accessibility. Start a new attempt in a read-only field
and verify preflight refuses it. After a completed result is blocked, select
**Copy Last Transcript** and verify it replaces the clipboard with the full
transcript. Verify Escape cancels both capture and processing on a real offline
dictation.

An Accessibility success result means the app accepted the write request. Some
editors can acknowledge it without updating visible text or their internal
document state. Focus checks and the direct write are separate OS calls. A focus
change between them can race the check, but the write still addresses the
retained element. Focus that leaves and returns between observations, or controls
that reuse the same Accessibility identity, can be indistinguishable. Cross-app
support remains pending until the signed-app matrix passes.
