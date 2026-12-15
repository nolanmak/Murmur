# Validation record

## Test-driven development

- Fn controller: three behavioral tests failed against the initial no-op controller;
  hold/release, repeated events and Escape now pass, with stale-generation and chord regressions added.
- Configuration: process-key and dotenv/keychain cases failed against the initial resolver;
  precedence, literal parsing, missing files and secret-free diagnostics now pass.
- Provider stream: the trailing-final integration test failed before transport implementation;
  real localhost WebSocket tests now cover final speech, premature disconnect,
  empty/interim-only input, completion timeout and rejecting remote plaintext endpoints.
- Capture: a release-to-provider fixture test was added before its injectable endpoint API;
  the final integration drives a fake mic through the real resampler and socket adapter.
- The recorder's existing anti-aliasing and broader vendored regression tests are retained.

## Checks

- `cargo fmt --all -- --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked --workspace`
- `python3 scripts/check-repo.py`
- `scripts/build-app.sh`: developer .app built and ad-hoc signature verified.
- Native app launched; first-run indicator text inspected through macOS Accessibility
  and a screenshot. The app was restarted after the user reported accepting permissions.
- Existing app Deepgram Keychain entry presence confirmed without reading its value.

Real microphone transcription, Fn event delivery and editor compatibility remain
user smoke tests; automated success does not establish those native behaviors.
No live provider request was made by the automated suite.

## Revised shortcut: hold Control

The earlier Space tests were renamed for Control and passed; the Control changes
were not developed test-first and those tests did not exercise native event delivery. Fn is no
longer registered by the native adapter. The rebuilt test app uses an ad-hoc signature. Stable certificate signing remains
a release task; TTS_SIGN_IDENTITY supports an existing development identity.

## Live diagnosis, September 17

- macOS TCC logs explicitly reported a code-requirement mismatch for Input Monitoring
  after ad-hoc rebuilds. Enabled Settings switches did not establish access for the current binary.
- The live manual smoke entry (`run --smoke`) reached the microphone permission guard;
  transcription could not start because this app had no microphone grant.
- Added Start/Stop dictation menu actions, animated listening status, permission diagnostics,
  and a listen-only keyboard tap. Unsupported editors can record for manual copying.
- Added the manual restart regression before `start_manual`: compilation failed on the
  missing API, then passed after implementation. Existing mock transport tests do not prove
  real OS permissions or live provider connectivity.
- After microphone authorization, the manual smoke run showed the Listening overlay;
  two UI observations captured different animation frames. The worker then blocked in
  `config::load` → `OsKeyStore::get` → macOS `SecKeychainFindGenericPassword`.
  The key was not retrieved and no live Deepgram transcription was verified. The app
  was restarted without smoke mode to stop the pending Keychain request.
- Keyboard permission refresh reached a macOS Touch ID/password authorization sheet.
  Keyboard delivery and automatic text insertion remain unverified pending that grant.
- The current Listening animation indicates the requested session state; it does not yet
  prove the microphone has opened while credential loading is pending. Treat this as a
  known UX limitation, not a passed end-to-end capture test.

## Open-source readiness review — 2026-10-08

- GitHub recognizes the Apache-2.0 license. LICENSE, NOTICE, and vendored-source
  provenance are present; no license change was needed.
- README now includes cloning, first-run Deepgram configuration, Ship Systems
  attribution, contribution links, and source-preview limitations.
- SECURITY.md documents private reporting and sensitive-data handling. GitHub
  private vulnerability reporting is enabled.
- Gitleaks scanned all 64 previously published commits, the current source, and
  published issue/comment text with no credential findings. Scanner results are
  not proof that every possible secret or private detail is detectable.
- `cargo audit` reported no known dependency vulnerabilities. Formatting, repository
  boundary checks, and relative links in updated documentation passed.
- The public main code commit's [macOS/Linux CI](https://github.com/nolanmak/murmur-deprecated/actions/runs/35417506513)
  passed. This review changes documentation only and does not certify new native
  microphone, editor, or device behavior.

## macOS permission onboarding and recording gate

| Acceptance criterion | Evidence |
| --- | --- |
| Pure grant model and priority | [Permission model](../src/permissions.rs) and [tests](../tests/permissions.rs) cover the three microphone states, missing-grant order, and signature flags. |
| Automatic requests once per launch | [Native snapshot and prompt dispatch](../src/platform/macos.rs) use microphone authorization, AX trust, and Core Graphics access. [Onboarding tests](../tests/permissions.rs) cover grants, dismissal, slow microphone prompts, and repeat suppression. |
| Idle pill and Control menu name missing grants | [Warning text tests](../tests/permissions.rs) cover individual and combined grants, including their names after shortening. [Indicator tests](../tests/indicator.rs) cover space for the warning label. |
| Local and RustDesk recording gate | Both start controls call `Shell::start` in the [macOS shell](../src/platform/macos.rs). It checks permission before focus preflight and capture. [Gate tests](../tests/permissions.rs) exercise local, automatic RustDesk, and remote review. |
| Ad-hoc rebuild recovery | [Message tests](../tests/permissions.rs) check the remove-and-add-again instructions. The [macOS shell](../src/platform/macos.rs) reads the current executable's signing flags. |
| Setup action and Settings destinations | The [macOS shell](../src/platform/macos.rs) opens the first missing grant's pane or shows “All permissions granted”. [Tests](../tests/permissions.rs) cover the order, pane URLs, and blocked-start message. |
| Live refresh and Input Monitoring relaunch guidance | The [macOS shell](../src/platform/macos.rs) polls every three seconds and retries the listener after an Input Monitoring grant. [Tests](../tests/permissions.rs) cover grant transitions and reopen text. |
| Startup diagnostic | [Report tests](../tests/permissions.rs) verify that the log contains every grant and only permission, listener, and signature fields. |

Before implementation, the remote review gate and undetermined-microphone Settings
message assertions failed against the original permission model.

Formatting, Clippy, and 70 focused tests across permissions, indicator,
hotkey, insertion, and remote review passed. The workspace test run stopped in
[`agent_speech`](../tests/agent_speech.rs) because the sandbox denied binding
four localhost test fixtures.

### Native acceptance pending

Use a disposable macOS test account and a packaged build configured for offline
transcription. Reset one permission at a time with
`tccutil reset <service> com.shipsystems.texttospeech`. Use `Microphone`,
`Accessibility`, or `ListenEvent` as the service.

1. Launch Murmur and observe one automatic request for the reset permission.
   With several grants missing, confirm the order is Microphone, Accessibility,
   then Input Monitoring. macOS shows the microphone prompt only while the
   decision is undetermined. A prior denial is handled in System Settings.
2. Compare the idle pill and Control menu. Both should name each missing grant.
   Select **Set up permissions** and verify the pane for the highest-priority
   missing grant opens.
3. With Microphone or Accessibility missing, attempt hold-Control and **Start
   dictation** in a local editor. Repeat with a focused RustDesk window and with
   remote review mode enabled. Verify Murmur opens the relevant pane without
   starting microphone capture or transcription.
4. Grant access while Murmur is open. Verify the warning updates on the next
   three-second poll once macOS reports the grant. For Input Monitoring, use
   **Reopen Murmur** if macOS requires a fresh process to deliver shortcut events.
   With every grant present, select **Set up permissions** and verify the
   “All permissions granted” status.
5. Compare startup diagnostics from an ad-hoc and a certificate-signed build.
   Rebuild the ad-hoc app and check the recovery text if macOS rejects an earlier
   grant while its Settings switch still appears enabled.

The automated suite does not exercise native prompts, System Settings, or live
TCC changes.

See [Linux desktop release acceptance](linux-acceptance.md) for the native
Linux evidence matrix and opt-in gates.
