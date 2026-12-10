# Dictation recovery and local history

The macOS standalone and embedded Dictation menus offer **Copy Last
Transcript…**. Review the transcript, then choose **Copy for manual paste**.
If the clipboard write fails, **Retry Copy** retries that same transcript.
When clipboard restoration is pending, restore it before returning to the copy
dialog. A new dictation attempt clears the current in-memory transcript.
The existing explicit RustDesk review uses its own window and clipboard guards.

**Local Transcript History → Enable Local History…** opts in for both macOS
menus under the same user account. **Review Saved Transcripts…** displays
newest first, with **Older** and **Newer** to choose an entry. Copy and retry
only write the selected text to the clipboard. The user chooses where to
paste it. Normal delivery still checks the original target.

- History starts off. Only finalized, accepted text can enter it. Cancelled,
  superseded, empty and failed attempts, spoken engine commands, and development
  fixtures are excluded. Audio persistence is unavailable.
- The journal holds up to 20 entries. Entries at least seven days old are
  deleted on the next successful review or history update. A closed or idle
  app performs no scheduled cleanup. Entries larger than 8 KiB remain
  available in the current session and are skipped by history.
- The standalone and embedded macOS app share
  `~/Library/Application Support/Murmur/dictation-history.enc`. The journal
  encrypts both timestamps and text with XChaCha20-Poly1305 and a fresh random
  nonce on each write. The independent random encryption key is stored in
  macOS Keychain as `dictation:history`. A missing or inaccessible key or a
  damaged journal makes review fail closed. A separate file lock serializes
  changes from concurrent app instances. The worker commits by atomic rename
  and discards interrupted staging data on the next history operation.
- **Turn Off and Delete History…** removes the journal and its staging file
  even if Keychain is unavailable. It retains the Keychain key and the empty
  lock file. Deletion covers the live journal, with no secure-erasure promise
  for filesystem snapshots or backups. A user can remove the retained key
  separately in Keychain Access.
- History adds no telemetry or network requests. Clipboard content is subject
  to system and third-party clipboard syncing. Linux continues to offer
  in-session transcript review and clipboard copy.

A crash can discard text that has not yet been committed by the history worker.
Text in a committed journal can be reviewed after relaunch. Recovery never
resumes recording, transcription, or delivery. Keychain approval and native
clipboard behavior depend on the signed app and the user's macOS session.
An outstanding Keychain approval can delay history commands while dictation
delivery continues.

## Acceptance evidence

| Criterion | Evidence |
| --- | --- |
| Cancellation and default-off storage | [Recovery contract tests](../../crates/murmur/tests/recovery.rs) drive a cancelled generation and a completed generation through the same history admission rule and verify disabled storage stays absent. |
| Explicit selection and stale targets | [Recovery contract tests](../../crates/murmur/tests/recovery.rs) exercise a stale target, a later transcript and blocked clipboard writes. [Insertion tests](../../crates/murmur/tests/insertion.rs) verify original-target validation. |
| Retention, deletion, encryption and crash recovery | [Fake storage and time tests](../../crates/murmur/tests/recovery.rs) cover the exact retention boundary, wrong keys, deletion and interrupted commits. [macOS storage tests](../../crates/murmur/src/platform/macos_history.rs) exercise the lock and restart cleanup without accessing Keychain. The worker has only a filesystem and Keychain backend. |
| Distinct content-free errors | [Config tests](../../crates/murmur/tests/config.rs), [permission tests](../../crates/murmur/tests/permissions.rs), [completion tests](../../crates/murmur/tests/completion.rs), [delivery tests](../../crates/murmur/tests/local_delivery.rs) and the [provider error test](../../crates/murmur/src/streaming.rs) cover the status paths. |

The pre-implementation recovery harness failed on wrong-key recovery and
blocked clipboard retry with the test-first scaffold. The Cargo provider error
test first failed to compile because the sanitization function did not exist.

## Manual checks pending

1. On a clean macOS profile, verify history is empty after a completed attempt.
   Enable it, approve the dedicated Keychain item, and complete two synthetic
   dictations. Cancel a third during processing. Relaunch after the history
   writes settle and verify that only the two completed entries are shown.
2. Change focus after releasing dictation and confirm the blocked-insertion
   status. Open the earlier transcript, select Copy, and verify that the new
   field changes only when you manually paste. Repeat with a pending
   clipboard restoration.
3. Turn off history and verify that the saved entries stay gone after relaunch.
   Repeat with Keychain locked. Check that denied microphone or Accessibility
   access, missing provider key, network loss, and silence have distinct notices.
   Use synthetic audio and inspect the app log for the absence of its text.
