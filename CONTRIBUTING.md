# Contributing

Murmur is a macOS meeting recorder written in Rust. This file covers what
to install, how to build and test, what the dev-signing setup changes on your
Mac, how to run the app from source, and what a pull request needs.

**Found a security problem?** Do not open an issue or a pull request. Report it
privately, as [SECURITY.md](SECURITY.md) describes, through
<https://github.com/nolanmak/Murmur/security/advisories/new>.

## Provenance of code you submit

By opening a pull request you confirm that you wrote the code, or that you have
stated its origin and license in the PR description.

**Do not copy code from these projects.** They are the most visible references in
this space and every one of them is unusable here:

| Project | Why |
|---|---|
| `screenpipe` | relicensed to a proprietary commercial license |
| `natively` | source-available, non-commercial only |
| `cheating-daddy`, `pluely` | GPL-3.0 |
| `amurex` | AGPL-3.0, abandoned since 2025-05 |
| `audiotee` | **no LICENSE file at all** — all rights reserved |

`cargo deny check licenses` runs in CI and will fail the build on a
non-allowlisted dependency. It cannot catch a copy-pasted snippet — that part is
on you.

## Prerequisites

| Tool | Why | Install |
|---|---|---|
| rustup | `rust-toolchain.toml` pins the toolchain (1.95.0, with rustfmt and clippy), and rustup applies it inside this repository | <https://rustup.rs>, then `rustup toolchain install 1.95.0` |
| Xcode Command Line Tools | The C compiler and macOS SDK that the native dependencies (SQLCipher, OpenSSL, Opus) build with. Xcode.app is not needed | `xcode-select --install` |
| just | Runs the recipes in `justfile` | `brew install just` or `cargo install just` |
| cmake | Builds the Opus library that `opusic-sys` bundles. The Command Line Tools do not include it | `brew install cmake` |
| Node 18 or newer | The web UI tests only (`node --test`). There is nothing to `npm install` | `brew install node`, or any Node installer |
| Python 3.9 or later | Runs the speech evaluation unit tests in `just test` and `just ci` | Use a `python3` on PATH |
| Swift 6.0 or later (macOS tests) | Runs the model-free speech protocol and helper checks in `just test` and `just ci` | Use Command Line Tools with `swift --version` reporting 6.0 or later |
| cargo-deny (optional) | The dependency license check CI runs. `just ci` skips it, and says so, when it is missing | `cargo install --locked cargo-deny` |
| Windows target (optional) | The Windows cross-check CI runs. `just ci` skips it, and says so, when it is missing | `rustup target add x86_64-pc-windows-msvc` |

`just dev-sign` also calls `openssl`. The one macOS ships at `/usr/bin/openssl`
(LibreSSL) works, and so does OpenSSL 3; Homebrew's OpenSSL is not required.

The app itself needs macOS 14.4 or later. The test suite also runs on Linux (CI
runs it on Ubuntu); there you need a C compiler, `make` and `perl` for the
vendored OpenSSL that SQLCipher is built against, plus cmake, just, Node and Python 3.9 or later.
Linux also needs `pkg-config` and the system libdbus development package
(`sudo apt-get install libdbus-1-dev pkg-config` on Debian/Ubuntu). Secret
Service uses system libdbus; we do not bundle its C sources.

## Building and testing

```sh
just ci
```

This runs the core workspace checks on your machine, in the order below.

| Recipe | What it runs |
|---|---|
| `just lint` | Format check, workspace Clippy on all targets, then daemon Clippy with experimental echo-cancellation hooks enabled. Both lint passes deny warnings. |
| `just test` | Workspace Rust tests, targeted experimental echo-cancellation tests, Node UI tests, Python speech-evaluation tests, and the model-free smoke-example tests. macOS also runs the Swift protocol, fake-helper, and packaging fixture checks. |
| `just deny` | Dependency license, ban and source checks. Prints a skip message if cargo-deny is missing. |
| `just seam` | Windows cross-check for `fotw-audio` when the Rust target is installed, plus a check that macOS audio types stay inside the macOS platform module. |
| `just lockfiles` | Resolves the standalone `tools/aec-eval` workspace using its checked-in lockfile, without compiling it. |

The macOS Swift checks use a fake helper with no models or external runtime
checkout. The [optional runtime-backed helper build](helpers/fotw-speechd/README.md)
requires Swift 6.2 or later and a verified runtime source checkout.

[Hosted CI](.github/workflows/ci.yml) runs the Rust and UI test suites on
`ubuntu-latest` and `macos-15`, lints on Ubuntu, and sets
`RUSTFLAGS=-D warnings` across jobs. It also runs the Windows target check,
standalone echo-cancellation evaluations and dependency checks, Linux keyring
interop, and a help check for the resource QA script. Separate advisory jobs
run on pushes to main, pull requests and the weekly schedule.
The `test` job also runs dictation's checks (`crates/murmur`): its Rust tests
as part of the workspace, plus its loopback-only capture test, Python adapter
tests and native dialog examples.

The recipes build with 3 parallel cargo jobs so the machine stays usable; set
`CARGO_BUILD_JOBS` to change that.

While iterating on the `fotwd` CLI runner, run just the integration test target
in `crates/fotwd/tests/cli_runner.rs` from the repository root.

```sh
cargo test -p fotwd --test cli_runner
```

### Experimental echo cancellation

Normal builds omit the live AEC coordinator and recording-pump adapter.
`cargo test -p fotwd --features experimental-aec` explicitly enables their
synthetic integration tests. `just ci` runs both default and explicitly enabled checks. The feature alone
selects no backend, downloads no weights and does not qualify a canceller for release. Durable processing journals
and replay remain readable without it. Acceptance in #72 remains open.

An `experimental-aec` build can opt one recording into the **experimental, unqualified** LocalVQE v1.4
backend. It is off unless all three variables are set:

```sh
FOTW_EXPERIMENTAL_AEC=localvqe-v1.4 \
FOTW_EXPERIMENTAL_AEC_LIBRARY=/abs/path/liblocalvqe.dylib \
FOTW_EXPERIMENTAL_AEC_MODEL=/abs/path/localvqe-v1.4-aec-200K-f32.gguf \
  cargo run -p fotwd --features experimental-aec -- record 60
```

Nothing is downloaded. Build the runtime and fetch the pinned weights yourself, as described in
`tools/aec-eval/README.md`. The model must be exactly 2,924,224 bytes with SHA256
`b6e43138588a83bfe903ab5e143b4020b91c1e1629f5a575ac5855ff0003c731`, and it is checked before the runtime is
opened. The v1.2 model is refused. When the backend is active, the CLI prints an `echo cancel: EXPERIMENTAL ...`
line, and canonical microphone audio carries a `localvqe` processing declaration. A refused opt-in records without
it and says why. With the flag unset or `off`, recording is byte-for-byte the default
(`crates/fotwd/tests/experimental_aec_off.rs`). The backend does not meet the unchanged qualification gates: it
fails the timing-fault fixture (5.56 dB against 6 dB), and physical-room acceptance has not been run.

### Local summary runtime development

The low-level `fotwd::local_summary::LocalAdapter` runs an explicitly supplied
llama.cpp package on macOS using an app-owned Unix socket and an OS network
sandbox. It is not yet registered as a product engine: Local-only still shows
setup required while catalog admission, downloads, capture scheduling and
qualification are completed in #234.

For a development smoke test, supply a JSON `RuntimeConfig` (see
`crates/fotwd/src/local_summary/process.rs`) containing trusted SHA-256 digests
for the installed GGUF, `llama-server` and every required adjacent dylib. Use
regular files rather than symlinks. Set `ownership_directory` to an existing,
absolute, user-owned mode-0700 directory shared by every app instance and summary
model for this development owner. Keep it separate from per-model caches and
per-load staging. Loading acquires its persistent mode-0600 `runtime.lock` before
verification; another owner receives Busy without starting native work. Never
unlink or replace that lock file to clear Busy. An inherited descriptor retains
admission through app/guardian/native exec and crash cleanup. Only confirmed
native exit plus guardian reaping permits explicit release; unconfirmed shutdown
retains admission until the remaining holders exit.

The caller authenticates this manifest;
matching a caller-provided hash alone does not establish publisher trust.

```sh
cargo run -p fotwd --example local_summary_smoke -- /path/to/config.json
```

This example uses a fixed synthetic meeting, reads no meeting library or
credentials, downloads nothing, prints timing/token counts and the synthetic
answer, and confirms owned-process exit. It tests real inference, not model
quality or hardware-tier qualification. Context and deadlines are explicit
configuration values; larger Macs are not limited to a small-model tier.

Add `--extraction` to exercise the application's extraction schema with a
synthetic no-action meeting:

```sh
cargo run -p fotwd --example local_summary_smoke -- /path/to/config.json --extraction
```

The owned adapter includes field definitions in the rendered prompt and sends
the pinned runtime's native `json_schema` sampling constraint
([protocol reference](https://github.com/ggml-org/llama.cpp/blob/8ca4060b7e30e76baaa5670ee1ec1b760b7f8552/tools/server/README.md)).
Only the built-in extraction shape is supported. The client independently
rejects missing/unknown fields, wrong types and invalid enums/source-index
shapes, including omitted nullable fields. Unknown schema dialects are refused
before IPC. Evidence validation and model-quality qualification remain separate
gates; a syntactically valid extraction can still contain unsupported claims.

The app and smoke binary dispatch private worker modes before normal startup.
Other binaries embedding `LocalAdapter` must call
`local_summary::run_worker_if_requested` at entry and return its worker result
before starting app services. A guardian observes app exit, and the app observes
guardian/native exit. Native execution waits until its original PID is registered
for kernel exit events. All workers inherit the same network sandbox. Retain and
await `shutdown` to confirm native exit and guardian reaping; requesting Stop is
separate from confirming resource release.

New loads durably record metadata-only staging ownership before copying runtime
bytes. After the previous lease holders release admission, the next load can
remove that staging only when the receipt's owner/directory identity and random
marker agree. Damaged or mismatched proof refuses admission; recovery never scans
for directory prefixes or signals recorded PIDs. Model-cache symlink targets are
preserved. A crash before the receipt is published can leave a private directory
and tiny ownership metadata; older unrecorded staging is not removed automatically.
No meeting text is written to these files.

This recovery guarantee covers app/process crashes. Power-loss persistence is
not certified by these tests: filesystem sync alone is not evidence that the
drive's volatile cache survived a power cut. Lost metadata can leave public
staging behind; damaged or inconsistent ownership proof refuses admission.
Power-loss flushing and physical fault testing remain separate validation work.

The adapter requests owned worker exit after 60 seconds without inference. Its
idle timer and inference share the same admission lock. A failed exit check
retains the runtime ownership lease and can be retried with `shutdown`.
The app-wide durable queue and capture priority remain acceptance work in #237.

For a split GGUF, set `model` to its first shard and `model_shards` to the
remaining pinned artifacts. Each shard keeps its verified read-only descriptor
and original filename in a private binding directory; cache pathname changes
cannot substitute another inode. `LocalAdapter::launch_with_cancellation` lets
the service request cancellation during verification/loading. The service must
retain and await that future before replacing the model; acknowledging a cancel
request does not prove that native work or file I/O has finished.

To inspect the native resource inputs without loading a model or reading a
meeting library, run `cargo run -p fotwd --example local_summary_resources --
/path/to/installation-directory`. It reports physical RAM, estimated current
headroom, OS pressure, CPU counts, OS compatibility and free space on that
volume. Missing observations remain unknown. This metadata does not qualify a
model or prove that a particular model fits; admission must refresh it before
loading rather than cache a decision from installed RAM alone.

The bundled local-summary catalog pins public model revisions, every GGUF shard,
and the optional runtime archive/file digests. Catalog entries describe downloadable
artifacts; they do not assert that a model fits this Mac or passes meeting-summary
quality requirements. On Apple silicon, Summary settings show the package
details and start provisioning only when you click Download. The development
command provides the same plan and package verification:

```sh
cargo run -p fotwd --example local_summary_install -- plan qwen3-06b-q8-0 /path/to/owned-development-cache
cargo run -p fotwd --example local_summary_install -- download qwen3-06b-q8-0 /path/to/owned-development-cache
```

The plan shows the exact model, quantization, licenses, source URLs, download
bytes, fresh free-space requirement and destination. The download command shows
the same plan and waits for a typed confirmation. It downloads public artifacts
into `local-summary-models` under the supplied
cache, verifies exact sizes/digests, retains the runtime license and atomically
publishes the complete package. It does not enable the product's Local-only engine.
Repeating the command revalidates installed bytes and needs no network when the
package is intact. Recovery can also restore a verified backup after an
interrupted replacement. Interrupted downloads retain a checksummed prefix; a retry
rehashes it before issuing a range request. Source errors never select a hosted
summary provider. Use a development cache, separate from your meeting library.

The provisioning API returns an owned `Job`: request cancellation with `cancel`,
then retain and await `wait` to establish that its worker has finished. Cancellation
and native model readiness are separate from download progress. Product setup,
resource admission, ownership across capture and inference, and quality qualification
remain separate acceptance work in #234.

The development runtime is the upstream macOS ARM64 llama.cpp b11946 archive
under the MIT license, pinned to source commit
`8ca4060b7e30e76baaa5670ee1ec1b760b7f8552` and distributed through explicit
download with its notices. The adapter requires an owned child, a
PID-authenticated Unix socket and the OS network deny policy. An existing
Ollama daemon endpoint provides no such ownership or sandbox evidence, so the
adapter uses the pinned llama.cpp worker. Native footprint and real-model
qualification remain open.

### Dependency changes and third-party notices

`THIRD_PARTY_NOTICES.md` carries the license texts for everything compiled into
the app, and `just bundle` copies it into the `.app`. If your change touches
`Cargo.lock`, including a Dependabot update, run `just licenses` and commit the
regenerated file. The recipe installs cargo-about 0.9.2 if it is missing and
fails if a different cargo-about version is installed. It also fails when a
libsqlite3-sys, openssl-src or opusic-sys bump, or fotwd no longer depending on
one of them, means the C library section in `packaging/licenses/about.hbs` needs
re-checking.

The whole pipeline is testable with no Mac-specific hardware and no audio device
via `FileAudioSource` and the mock STT server. If your change is in
`fotw-audio/src/platform/macos`, it is not covered by CI — say so in the PR and
note what you tested manually.

## Running the app on macOS

### ⚠️ Your dev machine will lie to you about permissions

This is the single most confusing thing about working on this project.

Capturing system audio requires a TCC grant, and **TCC keys that grant to the
code's Designated Requirement**. An ad-hoc signature (`codesign -s -`) produces a
cdhash-based DR that changes on *every rebuild*, so macOS treats each build as a
brand-new app.

Worse: an unsigned binary run from a terminal can **inherit the terminal's own
grant** and capture real audio with no prompt at all. You will conclude that
capture works. It does not work for your users.

So:

- Build and run through the `.app` bundle with `just run`, never
  `./target/debug/fotwd` directly, and never document the bare binary as a way
  to run it. The one exception is the first-run step [below](#first-run), which
  records nothing.
- `just dev-sign`, which `just run` calls, creates or reuses a *persisted*
  self-signed identity outside the build tree and prints the resulting DR.
  [What it changes on your machine](#what-just-dev-sign-changes-on-your-machine)
  is listed below.
- To reset permission state: `tccutil reset AudioCapture com.flyonthewall.fotw`
  (the service is `AudioCapture` — `SystemAudioCaptureRequests`, which appears in
  several 2026 blog posts, does not exist).
- `fotw doctor` reports the macOS version, default output device UID, daemon
  process status, and tap creation result. It plays a test tone during a
  one-second system tap. Non-zero samples confirm working capture. Silence
  during the tone suggests permission denial or an output problem.
- `fotwd onboard` does the same for both legs *and reads the environment it ran
  in*: it plays a test tone, counts what came back, and then tells you whether
  the result means anything. Run from a shell it will say **"THIS RESULT IS NOT
  EVIDENCE"** even when audio arrived, because the grant it used may be your
  terminal's. That is the intended output of a development build, not a bug.
- `fotwd detect [seconds]` prints what meeting detection can see and what it
  decides. It cannot start a recording — it holds the state machine and asserts
  that nothing it does produces a `StartCapture`.

### What `just dev-sign` changes on your machine

> **Read this before your first `just dev-sign`.** It makes four changes outside
> this repository, and they stay until you run
> [`just dev-unsign`](#just-dev-unsign).

1. **A folder**: `~/.fotw-dev-cert`, or the path in `FOTW_DEV_CERT_DIR`. Give
   that variable a folder of its own, because dev-sign makes it owner-only
   (mode 700), and dev-unsign removes the files dev-sign put there and then the
   folder itself if nothing else is in it. It holds:
   - `fotw-dev.keychain-db`, a keychain containing a self-signed code-signing
     certificate named "Murmur Dev" (RSA 2048, valid for 10 years) and
     its private key. A keychain made before the rename holds
     "FlyOnTheWall Dev" instead and keeps using it, so the Mac's permissions
     stay granted. It locks after six hours and when the Mac sleeps;
     dev-sign unlocks it on every run.
   - `cert.pem`, the public certificate.
   - possibly a zero-length `.fl` lock file, which the Security framework
     leaves beside a keychain.

   Folders made by earlier versions of dev-sign also hold `key.pem` (the same
   private key, unencrypted) and `dev.p12`. dev-sign no longer writes those, and
   dev-unsign removes them.
2. **A keychain search list entry.** The keychain is added to your user search
   list (`security list-keychains -d user`), keeping the existing entries,
   because `codesign` finds identities only through that list.
3. **A trust setting.** The certificate is trusted for code signing, and for
   nothing else, in your user trust settings (`security add-trusted-cert -r
   trustRoot -p codeSign`); `codesign` ignores an untrusted identity. No
   administrator trust settings are changed and nothing runs under `sudo`.
4. **Signatures.** `packaging/build/Murmur.app`, `target/debug/fotwd`,
   `target/debug/fotw` and the built examples are signed with that identity,
   all under the identifier `com.flyonthewall.fotw`.

The keychain password is `fotw`, and it is in the justfile on purpose: the
recipe has to unlock the keychain without asking you, so any password would be
published there. The owner-only folder protects the private key, not the
password. Anyone who can read that folder can sign binaries that match your dev
build's designated requirement, and that requirement is what the dev build's
TCC grants and its access to the library key in your login keychain are tied
to. Do not copy the folder anywhere other people or other accounts can read it,
and keep it out of shared backups. The identity is made on your machine and is
never used to sign a release.

### `just dev-unsign`

Reverses those changes, in this order:

1. Removes the code-signing trust setting. macOS asks you to authenticate in a
   dialog for this, so run it in a terminal on the Mac itself. Over SSH nobody
   can answer the dialog, so the recipe stops there before changing anything.
2. Removes the dev keychain from your search list, keeping every other entry in
   order.
3. Deletes the dev keychain, and the private key with it.
4. Deletes `cert.pem`, `key.pem`, `dev.p12`, the lock file and any scratch
   folder an interrupted dev-sign left, then the folder itself if nothing else
   is in it.

It leaves alone:

- the bundle and binaries already signed with the identity (`just clean`
  removes them);
- the TCC grants for `com.flyonthewall.fotw` (`tccutil reset AudioCapture
  com.flyonthewall.fotw` and `tccutil reset Microphone com.flyonthewall.fotw`);
- your meeting library and its `db:masterkey` item in the login keychain. Do
  not delete that item unless you have the Recovery Key, or the library can
  never be opened again.

Running `just dev-sign` again afterwards creates a new identity, and so a new
designated requirement: macOS asks for audio permission again, and asks you to
approve the app's access to its library key.

### First run

```sh
just run
```

1. Runs `just dev-sign`, which builds a debug bundle and signs it.
2. If there is no meeting library yet, meaning no
   `~/Library/Application Support/com.flyonthewall.fotw/db.sqlite3`, it runs
   the bundle's own `fotwd list` in your terminal. The library database is
   encrypted with a key kept in your login keychain (recorded audio is not; see
   [README.md](README.md#privacy)), and Murmur will not create it until
   you have seen its Recovery Key: the key is printed, you type two of its
   groups back, and then you type the phrase `i have written it down`. Write
   the key on paper. If you stop partway, nothing is created and `just run`
   stops there too.
3. Launches the app with `open -a "$(pwd)/packaging/build/Murmur.app"
   --args serve`. The daemon serves the UI on `127.0.0.1` and opens it in your
   browser.

Step 2 happens in the terminal because a LaunchServices launch has no terminal
to show the Recovery Key in: launched that way on a first run, the daemon
refuses to create a library and records why only in its log. It is the one
place a recipe runs the bundled binary from a shell, and it does not break the
rule above, because that rule is about audio permissions being attributed to
whoever launched the process. `list` records nothing and asks for no permission.
It is also the same signed binary the app runs, so the app reads the library
key it stores without an approval dialog. Every launch after that goes through
`open -a`.

If `just run` finishes and no browser tab opens, read
`~/Library/Application Support/com.flyonthewall.fotw/fotwd.log`. For example, a
library whose key is no longer in the keychain is refused there, with
instructions for `fotwd recover` (run it as
`packaging/build/Murmur.app/Contents/MacOS/fotwd recover`; it records
nothing either). [README.md](README.md) explains the Recovery Key and what to
back up.

### Device-free CLI and crash recovery

Use a PCM16 or float32 WAV fixture to run capture, batch transcription, and
summarization through the CLI. The mock provider uses deterministic fixture
responses, so this workflow needs no audio device, model, or credentials.
Substitute your fixture path in the examples below.

```sh
cargo run -p fotw -- record --backend file --input fixtures/meeting.wav --duration 90m --speed 50x --provider mock
cargo run -p fotw -- transcribe fixtures/meeting.wav --provider mock
cargo run -p fotw -- recover /path/to/session --provider mock
```

File recording stops at the requested duration or the end of the WAV and
prints the session directory. Recovery reads complete records from
`stt.jsonl`, batch-transcribes uncovered intervals with retained PCM, and
writes `transcript.jsonl` and `summary.md` beside the original files. Recovery
leaves the capture files and journal intact. One-shot transcription emits
timestamped JSON lines to stdout.

For real speech on macOS, use `--provider whisper` (the default) with the
installed default Whisper model or pass `--model /path/to/ggml-model.bin`.
The default summary uses timestamped transcript excerpts. To run inference
with an installed local summary runtime, pass `--summary-config <json>`
with a configuration matching `fotwd::local_summary::RuntimeConfig`.

## Tests

New behavior comes with a test. Bug fixes come with a test that fails before the
fix. Where a requirement in `docs/REQUIREMENTS.md` has an explicit acceptance
criterion, the test should assert that criterion.

### Tests CI does not run

Some tests need things CI does not have: the real OS keychain, an AI CLI signed
in to your subscription, or a GitHub repository. Unless you switch them on they
print "skipped" and pass, so a green `cargo test --workspace` says nothing about
them. If your change touches the code one of them covers, run it and say so in
the pull request.

#### `FOTW_KEYCHAIN_TESTS=1`: the real OS keychain

```sh
FOTW_KEYCHAIN_TESTS=1 cargo test -p fotw-secrets
```

Runs `os_store_round_trips_against_the_real_keychain` (in
`crates/fotw-secrets/src/store.rs`) and the KEY-01 test
`no_key_material_reaches_disk_with_the_os_keychain` (in
`crates/fotw-secrets/tests/no_plaintext_on_disk.rs`) against the OS keychain.
Run it when you change the key store in `crates/fotw-secrets`.

> **Warning: this can lock you out of a real library.** Both tests write under
> Murmur's real keychain service, `com.flyonthewall.fotw`. The KEY-01 test
> writes a test value to every account the app uses, `db:masterkey` and the
> four `apikey:*` entries, and deletes them all at the end. On a user account
> where Murmur already has a library, that replaces the library's master
> key and then deletes it. Run these tests only in a user account that has no
> Murmur library and no stored API keys.

On macOS, cargo's test binaries are not signed with the dev identity, and the
code notes that such a binary writing to the login keychain can raise an
interactive prompt. Run the tests from a desktop session where you can answer
it, not over SSH.

#### Keychain access across a release update

Before 1.0, test the login Keychain ACL with two distinct Murmur builds
signed with the release Developer ID and notarized and stapled by the release
pipeline. Use the same macOS architecture for both builds. Run this check on
the bundled `fotwd`, which is the executable that opens the library:

```sh
bash scripts/check-keychain-update.sh /path/to/old.app /path/to/new.app
```

The check requires different CDHashes and verifies that the new executable
satisfies the old executable's designated requirement. To test the ACL itself:

1. In a disposable macOS user account or VM with an unlocked login Keychain
   and no Murmur data, install the old app. Use its bundled `fotwd list`
   in a Terminal to complete the Recovery Key ceremony and create the test
   library. Run it again and confirm the old build opens the library without a
   Keychain prompt. Quit the old app and any running `fotwd` processes.
2. Replace the app at the same install path, keeping the existing data directory
   and Keychain item. Run the updated app's bundled `fotwd list` in a fresh
   process against the same library. Require a successful exit without a
   Keychain prompt or another Recovery Key ceremony. If a prompt appears,
   record a failure without granting access, since granting access can change
   the ACL that the test is measuring.
3. Repeat the old-to-new test from a clean fixture with the update read running
   in the intended unattended context, such as a per-user launchd job. Confirm
   the old build can read the test library in that context before replacing it.
   A timeout or a failed database open is a failure. Record the macOS version,
   architecture, build versions, CDHashes, and result for each context.

Run a clean fixture for each test so that earlier approvals cannot mask a
failure. Self-signed development builds and same-build round trips cannot
establish the release result. If the signature check passes but the live read
requires approval, investigate the data-protection Keychain with a provisioned
access group. Any change of backend must also preserve access to existing
libraries whose keys are in the login Keychain.

#### `FOTW_ENGINE_LIVE=1`: let a test reach your real `claude` or `codex`

This is not a test of its own. In the test build (the `test-guards` feature),
`crates/fotwd/src/engine.rs` panics when a test configures an engine whose file
name is a real CLI's, such as `claude`, at a path with no executable file. The
engine lookup falls back to searching this machine by file name, so without the
guard it would find your installed CLI and run it with the fixture's transcript
on its stdin (issue #83). This variable lifts the guard for a test you mean to
run against a real engine, which spends your subscription. The tests that exist
to check the guard stop with a "skipped" panic instead. Set it for the one test
you mean:

```sh
FOTW_ENGINE_LIVE=1 cargo test -p fotwd --test <file> -- <test name>
```

#### `FOTW_CODEX_LIVE=1`: the real Codex CLI

```sh
FOTW_CODEX_LIVE=1 cargo test -p fotwd --test codex_live -- --nocapture
```

Sends a tiny fixture transcript through the production Codex adapter and CLI
runner, and asserts that an answer comes back. It needs `codex` installed and
signed in, and it uses your Codex subscription. The binary defaults to
`/Applications/Codex.app/Contents/Resources/codex`; set `FOTW_CODEX_BIN` to use
another. Run it when you change `crates/fotw-summarize/src/codex_cli.rs` or the
CLI runner in `crates/fotwd/src/engine.rs`.

#### `FOTW_GH_LIVE=owner/repo`: a real GitHub push

```sh
FOTW_GH_LIVE=owner/scratch-repo cargo test -p fotwd --test github_live -- --nocapture
```

Commits a fixture transcript to that repository with the real `gh`, then
commits it again, which checks the create and the update paths against GitHub
itself. It also commits `fotw-qa/index.md` and `fotw-qa/log.md`. Use a private
scratch repository you own, with `gh` signed in to an account that can push to
it: export refuses a repository GitHub does not report as private. Run it when you change `crates/fotwd/src/github.rs`.

## Real meeting data never goes in the repository

Fixtures, tests, docs, screenshots, issues and pull requests use invented
meetings, invented people and fake keys, the way
`fotw_summarize::testing::sample_meeting()` does. Never commit or paste:

- recordings, transcripts, summaries or notes from a real meeting, or the names
  of the people in one;
- a real API key or Recovery Key;
- a `db.sqlite3`, its `.recovery` file, session audio, or a `fotwd.log` from a
  real library.

If a bug only reproduces with real data, describe its shape (length, languages,
number of speakers) or build a fake that reproduces it.

## Pull requests

1. For anything bigger than a small fix, open an issue first so the approach is
   agreed before you write the code.
2. Fork the repository and branch from `main`. Keep each pull request to one
   change.
3. Run `just ci` before you push. CI has to be green on the pull request.
4. In the description, say what you tested by hand (platform code under
   `fotw-audio/src/platform/macos`, anything you checked through `just run`)
   and which of the [tests CI does not run](#tests-ci-does-not-run) you ran.
5. The maintainer reviews and merges. Push changes from review to the same
   branch.

### Commit messages

Write a short subject in the imperative mood, in sentence case, with no trailing
period and no prefix, such as "Show a spinner while a meeting document is
generated". Add a body when the diff does not explain itself, and use it to say
why the change is needed, not only what it does.

## Design record

`docs/REQUIREMENTS.md` is the design record: the requirements, the decisions
behind them and the alternatives that were rejected. Where it and the code
differ, the code is authoritative. If you find a difference, correct the
document in your pull request or point it out in an issue.
