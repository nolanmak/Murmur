# Native release QA — pending unless explicitly marked

Automated tests cannot establish macOS TCC behavior or compatibility with real editors.
Run these through the signed app with a preinstalled local speech model and harmless text.

- [ ] Microphone prompt identifies Murmur; declining it prevents capture.
- [ ] Accessibility/Input Monitoring denied: actionable menu state, no insertion.
- [ ] Space held 350 ms starts one session. Key repeats do not duplicate it.
- [ ] Quick Space taps and typing rollover preserve normal keyboard behavior.
- [ ] Wispr Flow can continue using Fn without starting this app.
- [ ] Command-Space and Control-Space pass through without starting dictation.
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

## Microphone pipeline evidence

| Acceptance criterion | Coverage |
| --- | --- |
| Default microphone and explicit Space hold | [macOS event tap and default-input preparation](../../crates/murmur/src/platform/macos.rs), [shortcut state tests](../../crates/murmur/tests/space_hotkey.rs), and `system_taps_are_rejected_before_start` in the [capture fixtures](../../crates/murmur/tests/capture.rs). |
| Actual format and mono 16 kHz PCM | `sine_fixture_produces_one_second_of_mono_pcm_at_each_device_rate` in the [capture converter tests](../../crates/murmur/src/capture.rs) and the [anti-alias regression](../../crates/murmur/tests/resample.rs). |
| Bounded callback and fault teardown | The [capture handoff](../../crates/murmur/src/capture.rs) copies into a fixed-size ring and publishes faults atomically. `capture_overflow_and_device_failure_close_without_starting_transcription` exercises both failures. |
| Release, Escape, duration limit, shutdown and in-memory capture | [Release and stop fixtures](../../crates/murmur/tests/capture.rs), plus `escape_mid_stream_inserts_nothing_and_nothing_arrives_after` and `duration_limit_and_attempt_shutdown_close_the_microphone` in the [in-process streaming fixtures](../../crates/murmur/tests/local_streaming.rs). |

The first run failed on system-tap admission, unmatched Space key-up events,
and excess PCM at 16 kHz (19,200 samples for one second of input). Those
regressions passed after the fixes. The fake-device failure and in-process
streaming lifecycle checks passed without a microphone or provider. This
sandbox denied loopback binds for the transport integration fixtures.

**Signed-app smoke test pending.** With an offline local model selected, open a
disposable editor and select a default input. Confirm launch, idle, a quick
Space tap, and system playback leave the mic inactive. Hold Space for at least
350 ms, speak a phrase with a distinctive last word, then release. Confirm the
last word is inserted and the microphone indicator goes out. Repeat with
Escape, a default-input switch, a 120-second hold, and app quit while capturing.
Inspect app data and temporary files for retained recordings. Record the app
signature, macOS version, input UID and format, and each outcome. Confirm
quick Space taps and rollover in editors, and Space hold/release in the focused
Linux window on both X11 and Wayland.

Native stop and teardown can be delayed by the OS driver. The owner retains
its lease while cleanup is pending, and unconfirmed cleanup blocks another
attempt. The fixtures verify the application behavior. Physical input,
permissions, global Space replay, and driver teardown require the signed-app
check.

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
| Microphone and Space | Grant microphone access, hold Space through the start threshold, speak, then release. Repeat with a quick tap and with access denied. | Capture/start/stop behavior, final field text and whether any audio capture remains active. | Outstanding |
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
