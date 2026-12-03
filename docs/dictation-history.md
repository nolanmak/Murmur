# Dictation history and retry

On macOS, choose **Copy Last Transcript (replaces clipboard)**, review the text,
then choose **Copy for manual paste**. On Linux, choose **Copy transcript** in
the transcript review. Focus the intended field and paste yourself. Recovery
copies text only. Mac clipboard restoration remains a separate control. A new
dictation attempt clears the previous in-memory review.

Persistent dictation history is off by default. Use the Murmur binary (inside
`Murmur.app/Contents/MacOS/` on macOS) to manage it.

| Command | Effect |
| --- | --- |
| `murmur history on --allow-plaintext` | Enable saving finalized dictation text locally. |
| `murmur history list` | List entry IDs, newest first. |
| `murmur history retry ID` | Display the selected transcript for manual copy and paste. The command writes exact UTF-8 to redirected stdout and escapes terminal control characters in interactive output. |
| `murmur history delete ID` | Remove one entry. |
| `murmur history clear` | Remove all entries while keeping history enabled. |
| `murmur history off` | Remove history and disable future saves. |

History changes take effect in the running desktop app. Accepted text is saved
even if delivery is blocked. Cancelled, empty and failed dictations, macOS
engine-switch commands and synthetic UI fixtures are excluded. History carries
no audio, target identity or clipboard snapshot. Retry uses the entry ID alone
and sends no paste shortcut or provider request.

## Storage and retention

The feature keeps up to 100 entries for 24 hours under
`~/Library/Application Support/Murmur/dictation-history/` on both desktops,
following the existing settings location. Entries expire at the 24-hour
boundary. Expiry is checked on desktop launch and when history is read or
updated, so expired bytes may remain on disk while the app is idle or closed.
Entries with timestamps ahead of the current wall clock are discarded on the
next check.

The directory and files are private to the current OS account (mode 0700 and
0600). Murmur stores the snapshot as plaintext JSON. Device encryption such as
FileVault or Linux volume encryption depends on the operating system setup.
There is no upload, telemetry or analytics associated with history. Copying,
displaying or redirecting a selected entry can create copies outside the history
store, including in terminal scrollback or clipboard managers. Deletion removes
entries from Murmur's active files. Backups, filesystem snapshots and previously
exported text can retain copies.

Murmur writes updates to a private pending file and atomically replaces the
committed snapshot. After an interrupted write, the next history operation
discards the pending file and recovers the committed snapshot. If history
cannot be read or written, the desktop can still deliver or copy current
dictation. Use `history off` to remove an unreadable snapshot before enabling
history again.

## Manual verification

Use synthetic phrases and disposable text fields. These native checks are
pending.

1. With history off, dictate a phrase, cancel a second dictation during
   processing and confirm the history list reports off. Enable history, repeat
   and confirm only the completed phrase gets an ID and survives restart.
2. On macOS, change focus before completion. Verify the new field stays empty.
   Review the retained transcript and cancel the copy dialog, then reopen it
   and confirm copy. Verify the clipboard changes only on confirmation and
   the field receives text only after you paste manually.
3. On Linux, copy the visible transcript and paste manually. Retry a specific
   ID from the CLI with another app focused and verify no text appears there.
4. Check the distinct missing-key, microphone permission, network, empty-speech
   and blocked-insertion messages. Inspect local logs for the synthetic phrase.
