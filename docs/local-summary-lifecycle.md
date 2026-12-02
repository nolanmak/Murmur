# Local summary setup and lifecycle evidence

The dashboard serves metadata from the bundled catalog on Apple silicon. A
Download action submits the selected model ID and previewed bundle identity to
the authenticated setup route. The daemon owns the job independently of the
dashboard request. The existing setup controller fences cancellation at the
publication boundary and keeps retry unavailable until the worker returns.

The runtime is llama.cpp b11946 for macOS ARM64, from source revision
`8ca4060b7e30e76baaa5670ee1ec1b760b7f8552`, under the MIT license. Its archive,
executable, libraries and notices are pinned in
[`catalog.json`](../crates/fotwd/src/local_summary/catalog.json). The explicit
download retains the upstream license. The shipped adapter boundary requires
an owned PID, a private Unix socket and a macOS network-deny profile. This
boundary does not admit an existing Ollama daemon based on a localhost URL.
No Ollama service or configuration was used in this work.

## Behavioral results

Run these commands with `CARGO_NET_OFFLINE=true` for local Rust builds.

| Behavior | Command or assertion |
| --- | --- |
| Interrupted replacement | `cargo test --locked -p fotwd --lib interrupted_replacement_recovers_verified_backup_when_target_is_corrupt`. RED returned the disk-space error where the assertion expected successful recovery from the verified backup. GREEN recovered on the same full-disk fixture without opening a source and restored the expected model bytes. |
| Transfer integrity, cancellation and disk | `cargo test --locked -p fotwd --lib local_summary::provision`. The synthetic suite covers checksum drift, cancel before publication, truncated and corrupt resume data, exact range validation, falling free space, overlapping owners and offline re-verification. |
| Idle timeout | `cargo test --locked -p fotwd --lib owned_runtime_unloads_after_sixty_seconds_without_work`. The portable owned-child fixture produced RED at “idle runtime must be stopped.” GREEN observed stop after 60 seconds and confirmed exit. An earlier sandboxed fixture could not reach readiness in this environment and was excluded from the RED evidence. |
| Setup UI | `node --test crates/fotw-web/tests/ui/models.cjs`. RED could not find summary-package metadata. GREEN shows the pinned model and runtime, exact bytes, free-space estimate, destination and sources. Selection performs no write. The typed request is issued only on Download and carries the previewed bundle identity. |
| Stale download | `cargo test --locked -p fotwd --lib local_summary_plan_reads_and_stale_downloads_leave_the_cache_untouched`. The controller refuses a stale bundle before starting a worker or creating the cache. |
| Idle expiry during work | `cargo test --locked -p fotwd --lib idle_expiry_waits_for_owned_work_and_restarts_the_idle_window`. Active work holds the same admission lock as idle teardown. Finishing the call starts a fresh idle interval. |

The post-refactor run passed all 19 provisioning tests, both idle regressions,
the stale-download controller test, and all 259 dashboard UI tests. Formatting
and patch checks passed. The Rust route test compiled but the workspace sandbox
denied its loopback bind. The broader local-summary run also could not exercise
Unix-socket and sandboxed-child fixtures here.

## Open acceptance

- [ ] Product inference admission and model selection based on verified package
  identity, including deletion and failed switches during owned work.
- [ ] Four-job durable queue with overflow state, post-capture dispatch,
  cancellation/publication fencing on new capture, and durable chunk checkpoints.
- [ ] Configuration-specific total-job deadlines and retry budgets exercised
  through the product's local summary path.
- [ ] End-to-end measurement of the one-second UI cancellation target, native
  network denial, worker crash/reconnect behavior and offline product restart.
- [ ] Real-model load/generation timing, memory high water mark and private
  footprint below 256 MiB within 30 seconds after unload. Record exact hashes
  and feed the measured results into #236 before enabling inference.
- [ ] Full `just ci` and real-model qualification.
