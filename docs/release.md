# macOS release runbook

Murmur is under private development. Keep the source repository, CI artifacts and
release candidates private until the owner explicitly authorizes publication.
The Apache-2.0 license is in the repository. Developer builds and ad-hoc CI
previews are available to authorized users. Developer ID distribution and native
release validation are pending.

## Build and inspect the app

From a fresh checkout of the candidate revision, use the pinned Rust toolchain
and the [macOS prerequisites](../README.md#build-and-run). Run these checks before
setting up any provider credentials.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --workspace
python3 scripts/check-repo.py
python3 -m unittest discover -s scripts -p test_release_packaging.py
MURMUR_SIGN_IDENTITY=- ./scripts/build-app.sh --release
plutil -lint Murmur.app/Contents/Info.plist
codesign --verify --deep --strict --verbose=2 Murmur.app
```

The default script build uses the debug profile. The release profile is used by
the private macOS CI preview. The app can be copied to Applications. The native
architecture follows the build host. Qualify each architecture and macOS version
listed for the candidate. If distributing the optional speech helper, build with
`MURMUR_SPEECHD=1`, record that variant and repeat the relevant QA, including
model setup and local dictation. See [Local Parakeet](local-parakeet.md).

## Developer ID signing and notarization

Run distribution signing on an owner-authorized Mac. Provision the Developer ID
Application identity through the local Keychain and store notarization
authentication in a local `notarytool` Keychain profile. Keep private keys,
certificate exports, Keychain databases and provider credentials outside the
checkout and CI. The default ad-hoc and development signatures are for local QA.

Work on a copy of the candidate app. If included, sign the speech helper first
with the same Developer ID, hardened runtime and a secure timestamp. Preserve
its identifier and empty entitlements. Then sign the outer app with the
hardened runtime, a secure timestamp and an audio-input entitlement for native
microphone capture. Review the entitlements and final signature before submitting.

```sh
# Set RELEASE_IDENTITY to the local Developer ID Application identity name.
# Set NOTARY_PROFILE to the name of the local notarytool Keychain profile.
# Set APP_ENTITLEMENTS to a reviewed plist enabling com.apple.security.device.audio-input.
# Run in a directory containing the candidate copy of Murmur.app.
helper=Murmur.app/Contents/Helpers/fotw-speechd
if [ -f "$helper" ]; then
    codesign --force --options runtime --timestamp --sign "$RELEASE_IDENTITY" \
        --identifier com.shipsystems.texttospeech.speechd "$helper"
fi
codesign --force --options runtime --timestamp --sign "$RELEASE_IDENTITY" \
    --identifier com.shipsystems.texttospeech --entitlements "$APP_ENTITLEMENTS" Murmur.app
codesign --verify --deep --strict --verbose=2 Murmur.app
ditto -c -k --sequesterRsrc --keepParent Murmur.app Murmur-notary.zip
xcrun notarytool submit Murmur-notary.zip --keychain-profile "$NOTARY_PROFILE" --wait
```

After Apple reports **Accepted**, save the submission ID and run:

```sh
xcrun stapler staple Murmur.app
xcrun stapler validate Murmur.app
spctl --assess --type execute --verbose=2 Murmur.app
ditto -c -k --sequesterRsrc --keepParent Murmur.app Murmur-macOS.zip
shasum -a 256 Murmur-macOS.zip > Murmur-macOS.zip.sha256
```

Verify and test the final ZIP on a separate macOS login with no prior Murmur
grants. Repeat signature and Gatekeeper checks after extracting the archive.
Record the supported hardware, macOS version, build revision, variant, checksum,
and sanitized results. Keep the upload ZIP internal.

## Release gates and evidence

| Acceptance criterion | Evidence to attach to the candidate |
| --- | --- |
| Installable app and separate signing procedure | Link the CI packaging run and archive checksum. For distribution, attach the notarization submission ID, stapler validation and Gatekeeper results for the extracted app. The [packaging fixture](../scripts/test_release_packaging.py) checks the staged manifest and file exclusions with fake tools. |
| Fresh setup and native behavior | Complete the [native QA matrix](QA.md) on a separate macOS login. Record results per configuration and link failed checks to issues. |
| Clean clone, dependency/license review and secret scan | Record the fresh-checkout command results above, the CI advisory result and the redacted full-history secret scan on the candidate revision. Scan the exact candidate source and bundle files for untracked sensitive material before distributing either. Record dependency and license review, including the pinned FlyOnTheWall revision, bundled helper and its transitive dependencies when enabled, and any distributed models. Check license compatibility and required attribution against [NOTICE](../NOTICE) and [third-party notices](../THIRD_PARTY_NOTICES.md). |
| Private source and accurate status | Link the [README status](../README.md#status) and record the owner's explicit publication authorization before changing visibility. Verify that the pinned Git dependencies resolve for the intended audience without private access before any public source release. |

Release readiness stays pending until the candidate evidence exists for all
applicable gates. The tracked-file extension check covers common formats. Full
history and artifact scans cover contents regardless of filename.

## Packaging regression evidence

The test-first run found that `--release` still installed the debug fixture and
that the tracked-file policy accepted `.P12`, `.pfx`, `.p8` and
`.keychain-db` fixtures. Both regression tests pass with the updated packaging
and exclusions. Rust formatting, shell syntax and bundle plist lint passed.
Clippy and the workspace suite could not resolve the pinned FlyOnTheWall
dependency in the isolated offline run. No candidate has been qualified by
these fixture results.
