# Native release QA — pending unless explicitly marked

Automated tests cannot establish macOS TCC behavior or compatibility with real editors.
Run these through the built .app, with harmless text and an approved provider key.

- [ ] Microphone prompt identifies Murmur; declining it prevents capture.
- [ ] Accessibility/Input Monitoring denied: actionable menu state, no insertion.
- [ ] Control held 350 ms starts one session; repeated flags do not duplicate it.
- [ ] Quick Control taps preserve normal keyboard behavior.
- [ ] Wispr Flow can continue using Fn without starting this app.
- [ ] Modified-Control shortcuts pass through without starting dictation.
- [ ] Escape while recording and while finishing never inserts later.
- [ ] Recording/processing indicator remains visible in full screen and never takes focus.
- [ ] Short phrase and trailing last word survive release; silence produces no text.
- [ ] Complete the [signed-app local insertion matrix](local-paste.md) for TextEdit,
      browser fields and an editor. Verify Unicode, selection replacement, focus drift,
      secure fields, permissions, clipboard preservation and explicit copy.
- [ ] Default mic/Bluetooth changes and unplugging stop or report an error safely.
- [ ] Network disconnect, invalid key and delayed end-of-stream produce bounded errors.
- [ ] 120-second limit, Quit and process exit release the microphone.
- [ ] No audio, keys or transcript content is left in logs or local files.
- [ ] Ad-hoc developer signing / Keychain access checked after a rebuild.

No signed or notarized public release exists. Keep any failed case linked to its GitHub issue.
