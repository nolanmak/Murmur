# macOS release readiness

Murmur assembles a macOS app with the recorder daemon, dictation CLI, app icon
and third-party notices. The default build supports the bundled recorder and
Control dictation. Optional speech backends may require a separately prepared
helper and model. Developer ID signing and notarization have recipes below.
A release candidate needs its own signed-artifact and native QA evidence.

Keep this repository private. Only publish the source if the owner explicitly
requests publication and approves the exact revision and public materials.

## Build from a clean clone

Use a fresh checkout of the candidate commit on supported macOS with the
[build prerequisites](../CONTRIBUTING.md#prerequisites). Confirm the checkout
is clean with `git status --short` and record the revision with
`git rev-parse HEAD`. Run:

```sh
just ci
just bundle
```

The installable app is `packaging/build/Murmur.app`. The bundle recipe builds
against Cargo.lock, starts with a fresh app directory and validates the
unsigned payload against an allowlist. Use the default build for the baseline.
For a candidate that ships the [optional speech helper](../helpers/fotw-speechd/README.md),
keep `FOTW_SPEECHD=1` set for assembly and release signing. Record the helper
source pin and model requirements.

Run `just packaging-check` for the assembly and notarization fixtures on macOS.
Before manifest validation, the assembly fixture failed because the bundle
accepted an injected `.env`. It now checks that assembly rejects extra files,
symlinks, missing or non-executable binaries and incorrect launch metadata.
A signing fixture also checks that a file added after assembly blocks signing.
The notarization fixture checks signature verification before submission and
archive replacement only after verification of the stapled app.

Run `cargo deny check licenses bans sources` and review the shipped
[third-party notices](../THIRD_PARTY_NOTICES.md) against Cargo.lock and the
actual payload, including optional native dependencies. If the lockfile
changed, verify that `just licenses` reproduces the intended notices.
A skipped dependency check leaves this gate open.

Run the repository's [Gitleaks CI check](../.github/workflows/security.yml)
over the candidate's full history. Also scan the source checkout and extracted
distribution with a current local Gitleaks installation:

```sh
gitleaks dir --redact .
gitleaks dir --redact /path/to/extracted-distribution
```

Record tool versions and redacted outcomes. Before any source publication,
review the source and history for private material, including fixtures,
screenshots, logs and documentation. Review any issue or release text selected
for publication separately. Resolve any findings before release.

## Developer ID signing and notarization

The release operator needs a Developer ID Application identity in their
signing keychain and a preconfigured `notarytool` keychain profile. Provision
both outside the checkout. Keep certificates with private keys, exported
keychains, API key files, passwords and tokens in the operator's approved
credential storage. The build and fixture tests require no credentials.

From the clean checkout after building the intended unsigned app, run:

```sh
just release-sign "Developer ID Application: <organization> (<team-id>)"
just notarize "<keychain-profile-name>"
shasum -a 256 packaging/build/Murmur.zip
```

The signing recipe validates the unsigned manifest again before signing. It
signs nested code before the app, verifies the signature, and checks the
bundled CLI's signing identifier. The notarization recipe verifies the
signature before submitting a temporary archive. It then staples and verifies
the app, checks Gatekeeper, and packages the stapled app as
`packaging/build/Murmur.zip`. Rebuild, sign, notarize and rerun artifact QA
after any payload change.

## Candidate evidence

Use a separate macOS login with a fresh library and fresh app grants. Test
the actual distribution ZIP, extracted to a temporary directory and installed
in Applications. Use a fresh Mac or VM for the fresh-machine setup check so
the test also covers machine-wide dependencies. Record the candidate commit,
archive SHA-256, architecture, macOS version, toolchain, backend, and each
gate's result and evidence. Keep reports free of Recovery Keys and real audio
or transcripts.

| Acceptance criterion | Evidence to attach | Status |
| --- | --- | --- |
| Installable app, signing and notarization | Clean build log, [packaging fixtures](../tests/packaging/bundle-manifest.sh), signature verification, notarization result, Gatekeeper assessment, and archive SHA-256. | Fixture coverage available. Signed candidate pending. |
| Fresh setup, Space, microphone teardown, secure input and insertion | Separate-login results for the [native release matrix](dictation/QA.md#release-candidate-installation-and-dictation), including actual editor contents for synthetic text. | Manual QA pending. |
| Clean clone, dependency/license review and secret scan | Clean checkout revision and build log, license and notices review, and redacted scan results for source, history and the extracted artifact. | Candidate review pending. |
| Owner-gated publication and accurate feature status | Confirm private visibility and review candidate README, release notes, and any explicit owner publication approval before changing visibility. | Publication requires a separate owner decision. |

An unsigned build, a mocked notarization run and prior QA reports are
development evidence. Mark the candidate ready after all applicable gates have
passed and link any failed or blocked cases to their tracking issues.
