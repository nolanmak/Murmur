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
- [ ] 120-second limit, Quit and process exit release the microphone.
- [ ] No audio, keys or transcript content is left in logs or local files.
- [ ] Ad-hoc developer signing / Keychain access checked after a rebuild.

No signed or notarized public release exists. Keep any failed case linked to its GitHub issue.

## Release candidate installation and dictation

Use the exact archive identified in the [release record](../RELEASE.md#candidate-evidence).
Use the shipped offline backend with an explicitly provisioned model for
these checks. The cloud-specific cases above require separate authorization
and provider setup. Run the matrix on a separate macOS login and record
the outcome of each row. No candidate results are recorded here yet.

| Gate | Action and expected result |
| --- | --- |
| Fresh-machine setup | Extract the release ZIP and copy Murmur.app to Applications. Verify the extracted app with `codesign --verify --deep --strict`, `xcrun stapler validate` and `spctl -a -vvv -t exec`, each with the installed app path. On a fresh login, launch from Finder and check the documented setup flow. The current library bootstrap requires running `/Applications/Murmur.app/Contents/MacOS/fotwd list` in Terminal to complete the Recovery Key confirmation before opening the app again. Record any first-launch guidance gap. Verify the dashboard and menu bar work and the app requests its own grants. |
| Space key and macOS Spaces | In TextEdit, tap and hold Space, type across Space with normal rollover, and try a modified Space shortcut. Verify ordinary input and shortcuts survive without starting dictation. Hold Control to start a session, switch Spaces and repeat in a full-screen editor. Verify the indicator remains visible and the app leaves editor focus alone. |
| Microphone teardown | Watch the macOS recording indicator through normal release, Escape, the capture limit, device loss, sleep/wake, and Quit. Verify capture stops, no stale result appears after cancellation, and a fresh attempt can reacquire a working mic after each recoverable case. Record release timing and any unconfirmed cleanup. |
| Secure input | Enable Secure Keyboard Entry in Terminal and try the shortcut. Verify no unintended capture or insertion. Separately focus a disposable password field, try dictation, and switch into it while an ordinary dictation is finishing. Verify no text is delivered to the secure field. After leaving secure input, verify a fresh attempt in an ordinary field. |
| Text insertion | Dictate synthetic Unicode and punctuation twice in TextEdit and a browser input and textarea. Repeat over a selection and record exact field contents. Switch focus during recording and finishing and verify both fields retain their original contents. In supported terminal and editor targets, verify paste occurs once and never submits a command or form. |

## Local speech release gate on M4

Tracking: nolanmak/murmur-deprecated#58 (implementation PR #59) and
#124. Keep release acceptance open until the outstanding
checks pass or their owners formally scope them into linked follow-ups with
explicit release limits.

### Retained evidence

- [M3 synthetic baseline](local-whisper-qa.md) and [raw report](local-whisper-qa.json).
  Twenty 10-second clean-English fixtures measured 0.60% normalized WER and
  0.138 s raw-engine warm p95 on M3/24 GiB. The proposed limits are 10% WER and
  3 s p95. The fixture set also covers technical phrases, silence, noise and
  duration limits. The accuracy result applies to synthetic voices.
- [M4 offline public-clip run](local-public-qa/README.md) and
  [raw report](local-public-qa/m4-small-en.json). Three direct and three
  simulated mid-utterance cloud-loss requests recovered all 22 reference words
  with external networking denied. The cloud leg was a loopback fixture.
  The report records the executed binaries, model and audio hashes, measured
  source revision, fresh-process readiness, request timings and sampled RSS.
- [M4 cancellation report](local-public-qa/m4-cancellation.json) and
  [busy recovery](local-busy-recovery.md). All three timer-cancelled HTTP
  requests returned zero transcript text. The adapter returned 7.6–8.9 ms
  after the signal. Capacity probes still observed a busy engine before the
  slot became available 289–306 ms after adapter process exit. The next request
  succeeded on the same engine. This verifies capacity recovery and gives
  evidence of continued work after output cancellation. Immediate engine
  interruption remains unverified.

### Offline regression checks

From the workspace root, run the existing fixtures with Cargo's dependencies
already cached. The transport fixtures require permission to bind loopback.

```sh
cargo test --offline --locked -p murmur --test completion --test cleanup_completion \
  --test local_streaming --test fallback --test local_busy --test sleep_shortcut
cargo test --offline --locked -p murmur --example local_transcribe
cargo fmt --all -- --check
cargo clippy --offline --locked -p murmur --all-targets -- -D warnings
```

See the retained [public-fixture test-first notes](local-public-qa/README.md)
and [busy-recovery test-first notes](local-busy-recovery.md#regression-first-evidence)
for the historical failures and fixes. The release checklist adds no runtime
behavior. A sandbox that rejects loopback binds also blocks a fresh run of the
pinned HTTP smoke test. Use the retained reports as historical measurements
and record the tested commit and actual outcomes for each release candidate.

Checklist validation at source `cdb3f09` with documentation edits: the offline
Cargo run of `completion`, `cleanup_completion`, `sleep_shortcut`, and
`repo_references` passed all 14 tests. In `fallback`, the cancellation test
passed and 11 transport cases stopped at loopback bind with
`Operation not permitted`. The synthetic streaming Escape and late-result
regression also passed. Formatting and `git diff --check` passed.

### Outstanding signed-app checks

Use an M4 with 16 GiB under normal desktop load and disposable editor fields.
Speak an invented phrase such as “Amber test invoice forty-two” and give each
field distinct starting text. Record exact field contents before and after
release or cancellation, then inspect again after a fresh attempt. Capture the
build commit/PR, signing type, macOS version, hardware, selected mic, backend,
model version and checksum, and the app/version for each target. Keep only
synthetic field text in the result record.

| Gate | Action | Evidence to record | Status |
| --- | --- | --- | --- |
| Microphone and Control | Grant microphone access, hold Control through the start threshold, speak, then release. Repeat with a quick tap and with access denied. | Capture/start/stop behavior, final field text and whether any audio capture remains active. | Outstanding |
| Supported-app paste | Dictate twice in each supported target and once over a selection. Include the browser input and textarea and the terminal targets listed above. | Exact text and insertion count in each field, selection replacement and absence of unintended submission. | Outstanding |
| Focus switch | Switch fields and switch apps separately during recording and during finishing. | Original and new field contents after completion. Both should remain unchanged. | Outstanding |
| Escape and late output | Cancel during recording and finishing. Repeat while waiting for cloud, local inference and cleanup, and begin a fresh dictation before stale work finishes. | Time from Escape to cancellation indication, both field snapshots and any later mutation. Only the fresh attempt may insert. Record engine availability separately. | Outstanding |
| Sleep/wake | Sleep during recording and during finishing. Wake, inspect the field, and start a fresh hold/release. | Field contents across wake, capture release and fresh-attempt result. | Outstanding |
| Offline and failure recovery (nolanmak/murmur-deprecated#60) | Exercise local-only with external networking denied, then the configured fallback with a mid-utterance cloud failure. Cancel one recovery attempt before it finishes. | Backend selection, outbound attempts, whole-utterance recovery, and field contents after failure/cancel and after the next attempt. | Outstanding |
| Device changes (nolanmak/murmur-deprecated#61) | Switch or unplug real inputs during recording and after release. Retry with an available device. | Device names and formats, status after the change, field contents and fresh-attempt result. | Outstanding |
| Noisy silence | Hold/release with room noise and no speech using the selected mic and backend. | Actual field contents and any hallucinated text. | Outstanding |
| Paired human speech (#118) | Use the same approved human-speech inputs and normalization across backends. Keep the fixed synthetic regression corpus. | Paired WER, cold and warm release-to-field latency under normal desktop load, and sampled app/helper/engine process-tree memory. Record sample counts, timing boundaries, load, cache state and memory sampling interval. | Outstanding |

Record each attempt with its observed result and status (pass, fail or blocked).
For failed or blocked checks, include the stage reached and the linked issue or
dependency. A paste-dispatched status alone does not verify field contents.

## M1 menu bar and first-run acceptance

| Criterion | Repository evidence | Real Mac check pending |
| --- | --- | --- |
| App bundle | [Bundle recipe](../../justfile) and [Info.plist](../../packaging/Info.plist) specify `Murmur.app`, `com.flyonthewall.fotw` and the microphone usage string. | Build with `just bundle`, inspect the packaged plist, then launch using the intended signing identity to verify the prompt identifies Murmur. |
| Indicator and menu | [Indicator model tests](../../crates/murmur/tests/indicator.rs), [cancellation tests](../../crates/murmur/tests/space_hotkey.rs), [late completion tests](../../crates/murmur/tests/completion.rs) and [embedded menu fixture](../../crates/murmur/tests/embedded_menu.rs). Quit is owned by the host menu. | In a full-screen TextEdit window, confirm Recording, Finishing and a microphone error stay visible without changing app or caret focus. Cancel from the menu and with Escape in both phases, including Escape during a pending Control hold after a menu start. Confirm Copy Last copies only on selection and Quit releases capture. |
| Permission setup | [Permission model tests](../../crates/murmur/tests/permissions.rs) and the [native start and delivery gates](../../crates/murmur/src/platform/macos.rs). | On a fresh test account, refuse Microphone and then Accessibility separately. Try Control and menu starts, verify no capture or insertion, and use Set up permissions to open the corresponding pane. Grant access, reopen if prompted for Input Monitoring, then repeat with access revoked before delivery where macOS permits it. |
| Control timing and chords | [Control sequences](../../crates/murmur/tests/control_key.rs) and [hold timer tests](../../crates/murmur/tests/space_hotkey.rs) | In TextEdit, tap Control, then hold either Control for 350 ms and release. Expect one start and one finish only for the hold. Try Shift, Command and Fn in both orders before the threshold, and Control+Option for a dictation that asks for a spoken answer. Confirm shortcuts and Wispr Flow still work. |
| Cancellation and busy sessions | [Startup tests](../../crates/murmur/tests/capture.rs), [timeout and busy sequences](../../crates/murmur/tests/control_key.rs) and [generation checks](../../crates/murmur/tests/completion.rs) | Release during startup, then try Escape during startup, capture and finishing. Check for late text after a fresh attempt. Hold Control again while finishing and verify no restart. Hold for 120 seconds and verify capture stops once and release does nothing. |
| Space shortcuts | [Control key mapping tests](../../crates/murmur/tests/control_key.rs) and [user guidance](../../crates/murmur/README.md#build). | With Spotlight and input source shortcuts enabled, use Command–Space and Control–Space normally. Confirm no dictation starts when the chord is entered before the hold threshold. Check the menu guidance and compare Keyboard Shortcuts settings before and after. |

A Control hold that crosses the threshold can start capture before another key
is pressed. The next key cancels the attempt and the listen-only tap passes the
shortcut through. Ad-hoc builds can require renewed privacy grants after a rebuild.
