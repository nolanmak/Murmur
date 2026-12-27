# X11 focused insertion

The Linux delivery entry point is `murmur x11-insert gui|terminal`. It accepts
one utterance over stdin as newline-delimited JSON. It requires Python 3.10+,
python-xlib and an X11 desktop with XFIXES. Automatic delivery also needs
XTEST, an EWMH window manager, PyGObject with the Atspi 2.0 typelib, and
application accessibility support. Wayland sessions are refused.

## In the dictation window

`murmur run` uses the same adapter for every dictation on X11. Hold Control in
a text field, speak and release: the text is pasted into that field if it is
still focused. The window then says **Paste sent**, not that the text arrived,
because X11 gives no confirmation. It keeps the transcript to copy, and
**Restore clipboard** puts back what was copied before. Starting another
dictation does that too.

The transcript is only shown for review when the field changed, is a password
field or a terminal, or cannot be identified, and when the text has more than
one line. The Start button always leads to review, since pressing it moves
focus to Murmur. Moving to another window before the result arrives cancels a
held dictation, as it does without insertion. If the adapter stops answering
after it was given the text, the window says that delivery is not confirmed.
If the adapter cannot start, dictation works as before with review and copy.

One adapter process serves one dictation, and the next one is started ahead of
time. X11 clipboard contents last only as long as the process that owns them,
so an adapter that gave the clipboard back stays until a later paste has taken
the contents over, or until Murmur closes.

## Protocol

Before `start`, `{"command":"probe"}` replies `available`, or `review-only` when
the display cannot paste.

1. Send `{"command":"start"}` **before** capture while the intended field is
   focused. The adapter replies with `ready` or `review-only`.
2. Send `{"command":"finish","text":"Café — 東京!"}` once with the finalized
   transcript. The adapter replies `paste-attempted` if it dispatched the
   shortcut. Verify the field contents before treating delivery as successful.
   A `review` response means the caller should keep the transcript available
   for review and offer explicit copy. `review-restored` and
   `review-clipboard-changed` also describe what happened to the clipboard
   after a rejected dispatch.
3. After inspecting the destination, send `{"command":"restore"}` to recover
   the previous clipboard if the adapter still owns it. Send
   `{"command":"copy"}` only in response to explicit user action. Copy replaces
   the clipboard and is blocked while a restore is pending. Send
   `{"command":"cancel"}` to discard the adapter's retained transcript and
   release any pending restoration. A cancelled or finalized operation
   cannot dispatch another paste.

Use `gui` for Ctrl+V into an identifiable, editable AT-SPI text field.
Use `terminal` to review and explicitly copy, then paste manually with
Ctrl+Shift+V. A terminal accessible does not establish whether the foreground
program is reading a password with echo disabled, so native terminal paste is
review-only. Unsupported and ambiguous accessibility trees, password roles,
and profile mismatches also fall back to review. Blank text, control characters
and multiline text, including Unicode line and paragraph separators, require
review. Transcript bytes go through the
X11 selection. The adapter sends only the chosen shortcut and never sends
Return. X11 and AT-SPI cannot atomically validate intra-window field focus
and deliver a shortcut. The adapter rechecks the accessible before dispatch
and checks X focus under the server grab used for dispatch. An observed
X focus loss or active-window property change invalidates automatic delivery
even if the original window regains focus before finalization.

## Clipboard lifetime

The adapter snapshots bounded, directly transferable CLIPBOARD targets and
preserves the returned type, width and data. It leaves PRIMARY alone.
INCR transfers, conversions that fail, and oversized snapshots block automatic
paste. Selection protocol targets such as MULTIPLE and SAVE_TARGETS are excluded
from restoration. The original owner and its dynamic behavior cannot be
reinstated. Ownership changes observed through XFIXES invalidate restoration,
including when the newer owner publishes identical text.

Keep the adapter running to serve the pasted, copied or restored selection.
Restore only after checking the receiving app, since it can request the data
asynchronously. Restored or explicitly copied contents can disappear when the
adapter exits, unless an independent clipboard manager has retained them.
Clipboard managers and other selection readers can retain the temporary
transcript. The adapter does not control their histories.

## Acceptance evidence

From the repository root, run
`python3 -m unittest discover -s crates/murmur/tests -p test_x11_insertion.py`.
Before the fixes, the 13-test suite exited 1 with three assertion failures.
Both Unicode separator cases returned `paste-attempted` instead of `review`,
and dispatch returned `True` after a simulated active-window change.
After the fixes, all 13 tests passed.
The table links policy coverage to the [X11 regression suite](../../crates/murmur/tests/test_x11_insertion.py).

| Criterion | Policy evidence | Native acceptance |
| --- | --- | --- |
| Same field and password checks | Original field mismatch, vanished field, password, focus change during clipboard claim and active-window change followed by focus returning | Open |
| Unknown destination and explicit copy | Unknown or password originals and the terminal profile remain review-only | Open |
| Unicode, punctuation and shortcuts | Exact UTF-8 fixture checked with a simulated backend | Chromium/Chrome, Firefox, native editor and terminal all open |
| No submission, multiline policy and cancellation | Multiline text (including Unicode separators) and cancelled utterances do not claim the clipboard. Duplicate finalization dispatches once. The adapter test checks every generated key event. | Open |
| Clipboard formats and ownership | Multi-format snapshot restoration and ownership races before dispatch and restore | Open |
| Honest outcome | Successful dispatch reports `paste-attempted` | Open |

For each native row, start the adapter from a separate controller, focus a
disposable field, send `start`, then send a synthetic fixture such as
`Café — 東京! '$(example)'`. Inspect the complete resulting field contents and
check that the fixture was inserted once, with no navigation, form submission
or terminal execution. Use a blank terminal command line and clear it without
pressing Enter. In the terminal, check that automatic delivery leaves the prompt
unchanged, then explicitly copy and paste manually to verify the fixture. Repeat with a changed field in the same window, a different
window, a closed window and a password field. Confirm those fields retain
their original contents. Seed the clipboard with synthetic text plus a second
format, restore after the field check and inspect both formats. For the
ownership race, copy a different fixture before requesting restore and check
that it remains on the clipboard. Record versions, outcome and exact synthetic
field contents for each case. CI runs the GTK entry, editor, password, changed-field
and clipboard cases in a real X11 session under Xvfb
([desktop session test](../../crates/murmur/tests/linux_desktop_session.py)). The
rows above need the named applications on a real desktop.
