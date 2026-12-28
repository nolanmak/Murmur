# Local-only summaries

The summary setting applies to generated titles, summaries, action items,
meeting documents, and attendee-release preparation. Transcription and export
have their own destinations. A meeting may still use Deepgram transcription
or GitHub export when summaries run on this Mac.

## Setup

Run `fotwd engine download-local` to list the bundled model IDs. Run
`fotwd engine download-local MODEL` to see the download size, source and model
license. Add `--i-acknowledge-download` to install the pinned public artifacts.
Installation does not enable summaries. Select the installed model with
`fotwd engine local --model MODEL`. `fotwd engine` reports the selected model
and whether its package is present. The dashboard can switch between the saved
local selection, Off, and a separately acknowledged hosted destination.

Local generation uses the installed package and works without provisioning
access. A package marked installed still has to pass integrity, memory, launch
and isolation checks. If those checks fail, inspect the local error, repair the
installation or choose a different installed model, then retry. The previous
saved result is preserved. Switching to Off or Local-only invalidates queued
hosted jobs and cancels in-progress client work when the new setting is
observed. Hosted requests already sent cannot be recalled.

## One model at a time

A Mac runs one summary model at a time. Another title, summary or document
that needs it waits, and meetings still to be summarized wait in the library
itself, oldest first, so a restart loses nothing. The dashboard shows what is
running, how many of its steps are done, and a waiting meeting's place in line.

A recording comes first. When one starts, background work on the model stops
within about a second, the model's process ends and its memory is freed. The
parts already finished are kept, and the work continues when the recording
ends. A summary asked for with `fotwd summarize` is not interrupted.

Each model in `catalog.json` has its own limits for loading, for one call and
for a whole summary. Without a `deadlines` entry they are 60 seconds, 120
seconds and 30 minutes. A summary that reaches its limit after finishing some
parts continues from them in a later pass. One that finished none is marked as
failed, because running it again would stop at the same place.

An answer also has a length limit. One that reaches it is thrown away, and the
model is asked about each half of that part instead, at most four times over. If
the parts are too long to merge into one text, the summary keeps them one after
another and says so at the top. If an answer still does not fit, the summary
fails; a cut-off answer is never shown.

The setup screen works out whether a model fits from its size and from the
memory that is free now. That is an estimate and is labelled as one. No bundled
model has passed the quality checks in #236, so none is recommended.

## Inference boundary

The daemon derives the runtime executable, libraries, weights and model ID
from the bundled catalog. It stages only hash-verified runtime files, binds
each weight shard to its verified open file, and starts its worker through
macOS Seatbelt. The worker and descendants inherit the network and Mach
bootstrap lookup denials. One lookup is allowed, Metal's shader compiler
(`com.apple.MTLCompilerService`): without it the runtime aborted on its first GPU
call on an M3 Mac with macOS 26.3. The sole network
exception is inbound traffic to the worker's private Unix socket. The daemon authenticates the native peer PID
before sending bytes and uses a fixed set of IPC operations. There is no URL
resolution, DNS, proxy configuration, or redirect following in inference.
The native process starts with a cleared environment, offline mode, agent
and Web UI disabled, logging disabled, and stdout and stderr discarded.
Startup failure, policy changes, and generation errors cannot select a hosted
engine. Provisioning is a separate HTTPS path for public artifacts.

## Regression checks

- `cargo test --offline -p fotwd --test summary_policy` covers explicit
  destination precedence over fake credentials and CLI settings, legacy
  migration behavior, invalid settings and local model status.
- `cargo test --offline -p fotwd --lib summary_guard` covers stale settings
  and changed meeting inputs before publication.
- `cargo test --offline -p fotwd --lib local_summary` exercises local IPC,
  redirects, native schema checking, cancellation and macOS process-tree
  socket denial using owned fixtures.
- `node --test crates/fotw-web/tests/ui/summary-policy.cjs` checks destination
  and acknowledgement behavior in the dashboard.

Real-model quality, memory and WAN-disconnected restart qualification require
separate runs on supported hardware.

### Validation record

| Acceptance area | Evidence |
| --- | --- |
| Explicit policy, hosted acknowledgement, migration and key precedence | [Policy integration tests](../crates/fotwd/tests/summary_policy.rs). A legacy-library control still resolves the fake key. The checkout already refused that key with explicit Local-only or Off before the runtime was connected. |
| Manual, automatic, batch, retitle, extraction and document dispatch | The policy fixture exercises those routes with a fake hosted key, executable marker and recording transport. Its Local-only case exercises setup-required refusal. [Summary tests](../crates/fotwd/tests/summarize.rs) cover fences around queued and running work and preservation of an earlier result. |
| Exact local package and explicit provisioning | [Selection](../crates/fotwd/src/local_summary/selection.rs) rejects remote IDs and linked model files. [Provisioning fixtures](../crates/fotwd/src/local_summary/provision/mod.rs) cover checksum failure, cancellation and offline reuse of an installed cache. |
| IPC, process-tree egress and output handling | [IPC](../crates/fotwd/src/local_summary/ipc.rs), [process](../crates/fotwd/src/local_summary/process.rs) and [native adapter](../crates/fotwd/src/local_summary/adapter.rs) fixtures. The restricted workspace denied fixture socket binds and nested `sandbox-exec`; real isolation evidence remains pending. |
| Destination, model/setup status and recall disclosure | [Dashboard tests](../crates/fotw-web/tests/ui/summary-policy.cjs) and the model status test in the policy suite. |

The dashboard command above initially failed both recall assertions with
`/already sent cannot be recalled/i`. The fix and subsequent shared status
formatting passed all five tests. Running
`cargo test --offline -p fotwd --test summary_policy local_only_reports_the_selected_model_even_before_its_package_is_installed`
with the status value missing yielded `null` instead of `qwen3-06b-q8-0`.
The policy suite passed after the selected model was included.

- [ ] Observe OS network denial through an installed-runtime run of every
  generation path, including a malicious relay and proxy environment.
- [ ] Qualify cached-model inference after a WAN-disconnected restart.
- [ ] Run the opt-in real-model hardware and quality suite.
