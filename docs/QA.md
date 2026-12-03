# Native release QA — pending unless explicitly marked

Automated tests cannot establish macOS TCC behavior or compatibility with real editors.
Run these through the extracted candidate app on a separate macOS login with no
prior Murmur permissions or configuration. Use synthetic text and a local speech
engine or a separately approved provider credential. Record the archive checksum,
macOS version, hardware, engine and pass/fail result for each case. Use the
[release runbook](release.md) for signature checks and evidence.

- [ ] Copy the app to Applications, launch from Finder, confirm the menu is
      available and verify that credential or local-model setup succeeds.
- [ ] Grant required permissions from a clean login, reopen the app if prompted
      and verify the next dictation reaches the intended field.
- [ ] Space taps, normal typing and held Space repeat in an editable field.
      Space alone never starts dictation.

- [ ] Microphone prompt identifies Murmur; declining it prevents capture.
- [ ] Accessibility/Input Monitoring denied: actionable menu state, no insertion.
- [ ] Control held 350 ms starts one session; repeated flags do not duplicate it.
- [ ] Quick Control taps preserve normal keyboard behavior.
- [ ] Wispr Flow can continue using Fn without starting this app.
- [ ] Modified-Control shortcuts pass through without starting dictation.
- [ ] Escape while recording and while finishing never inserts later.
- [ ] Recording/processing indicator remains visible in full screen and across
      macOS Spaces. It never takes focus. Switching Spaces during a dictation
      blocks insertion if the original target loses focus.
- [ ] Short phrase and trailing last word survive release; silence produces no text.
- [ ] Unicode, punctuation and selection replacement work in TextEdit.
- [ ] Browser input/textarea and editor compatibility recorded individually.
- [ ] Switching app/field during recording or processing blocks insertion.
- [ ] Secure/password fields and unsupported AX targets are blocked.
- [ ] Multiline/control characters never submit a form or terminal command automatically.
- [ ] Local paste preserves supported items for explicit restoration; a newer clipboard
      owner is never overwritten.
- [ ] WhatsApp, Slack, Discord and an unknown app's recognized inputs use native
      paste; verify actual synthetic text, consecutive pastes and selection replacement.
- [ ] With a supported multi-item clipboard, synthetic Unicode text appears exactly
      once in Ghostty and Apple Terminal without Enter; record iTerm2 separately.
- [ ] Delayed terminal paste, clipboard restoration, concurrent copy, and
      unsupported-format manual recovery are verified against disposable inputs.
- [ ] Default mic/Bluetooth changes and unplugging stop or report an error safely.
- [ ] Network disconnect, invalid key and delayed end-of-stream produce bounded errors.
- [ ] Normal release, Escape, the 120-second limit and Quit each release the
      microphone. Check the macOS recording indicator and verify another app
      can capture audio. After release and Escape, repeat dictation in Murmur.
- [ ] No audio, keys or transcript content is left in logs or local files.
- [ ] Ad-hoc developer signing / Keychain access checked after a rebuild.

Candidate results are pending. Link each failed check to its tracking issue.
