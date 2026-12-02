# Local summary model catalog

The bundled version 1 catalog pins model files and the runtime archive, including their size, immutable source revision, SHA-256 digest and license. Entries without a `qualification` array remain available for explicit provisioning. The shipped catalog has no passing task-quality reports and therefore returns no Recommended configuration.

A qualification row represents one exact language, context, output and thread configuration (or several languages covered by the same report). To publish a row, review the passing frozen #236 report and the verified #237 runtime/model receipts. Record the report digest and revision, the frozen configuration digest, bound package digests, first model shard, minimum runtime macOS version, task score, covered languages, redistribution obligations, measured private and shared high-water bytes, and a conservative whole-runtime memory estimate. Add a matching hardware latency observation when the report supports it. Catalog validation checks the shape, identity and resource bounds of this projection. Review of the complete report and collection provenance remains a release step. The fixture reports are synthetic.

## Admission and ranking

All sizes are integer bytes. One GiB is 2³⁰ bytes. The native available-memory estimate uses free plus inactive pages as reported by Mach. Inactive pages are potentially reclaimable. Reserve the greater of 2 GiB and 10% of installed memory rounded up, and cap the runtime budget at 70% rounded down. Subtract the reserve from currently available memory with a floor of zero, then apply the lower of the physical cap and the optional user cap. An exclusive runtime owner may credit only the same configuration's observed private resident bytes that are already excluded from available memory. The runtime memory estimate must cover weights, GPU/runtime, helper children, KV cache and output buffers. Report private and separate shared mapping measurements, and use a conservative allowance for both in the estimate. No estimate derives from package download size.

The physical reference report limits are 2.5, 5 and 8 GiB of incremental private footprint on 8, 16 and 24 GiB machines respectively. These gates apply to qualification evidence. Host admission uses the continuous budget at all RAM capacities. Elevated or unknown pressure blocks admission.

Disk admission reserves 2 GiB after the full remaining model and runtime download plus bounded unpack staging. For a verified installation, it allows for the loader's private runtime copy. Input budget includes the rendered prompt, the configuration's full output allowance and eight additional framing tokens. The native tokenizer remains authoritative at inference time.

Balanced ranks by three times quality basis points plus a speed score of `floor(10000 × 60000 / (60000 + completion_ms))`. Faster sorts by lower completion time and Higher quality by higher quality score. Remaining ties are resolved by higher quality, lower completion time, lower runtime memory and lexicographic configuration ID. A Mac model, OS version and physical RAM match can use catalog benchmark latency. Otherwise the catalog estimate is used. Live fit remains Estimated in both cases.

## Consumer contract

Use `Catalog::bundled` and `probe` for an offline preview. Reload the bundled catalog explicitly when refreshing catalog metadata. `verify_installed` is a read-only hash check for local installations. Provisioning is a separate explicit action. Run the hash check off the UI thread. Persist the chosen configuration ID and digest, plus user preferences. A report, artifact or configuration revision that changes the selection digest requires a new selection.

Call `Catalog::admit_selected` under the exclusive runtime lease at each load and job boundary after any queue wait. Pass a fresh probe and the current privacy policy. Keep the original selection and transcript on refusal. Show eligible alternatives from the preview if the user wants to change the selection. Runtime launch must still reverify artifacts, handle allocation failure and contain the worker. The low-level runtime smoke path remains an explicit development tool. Product scheduling and settings consume this API in the downstream issues.

## Evidence

| Acceptance area | Reproducible check |
| --- | --- |
| Native metadata, platform, unavailable counters, pressure, disk | `cargo test --locked -p fotwd --lib local_summary::probe` |
| Memory units, rounding, owned residency, preferences, deterministic ties | `cargo test --locked -p fotw-summarize --test local_model_selection` |
| Catalog evidence and provenance, footprint boundaries, disk/context, 8–1024 GiB ranking, saved manual choice, estimated and benchmarked latency | `cargo test --locked -p fotwd --lib local_summary::catalog` |
| Offline installation check and explicit provisioning with fixture transport | `cargo test --locked -p fotwd --lib local_summary::provision` |
| Native preview with no meeting data or transfer | `cargo run --locked -p fotwd --example local_summary_resources -- /private/tmp en 2048 512` |

The initial behavioral RED was the catalog qualification fixture. Running the isolated catalog test binary with `--exact catalog::tests::inventory_accepts_an_identity_bound_qualification_configuration` exited 101 at the assertion “curated qualification must be loadable”. The parser rejected the qualification field. The isolated harness compiled the repository's source modules against Cargo's cached dependencies. GREEN passed 21 catalog and probe tests, then passed the same 21 after extracting the qualification checks and sharing catalog digest encoding. The final isolated catalog, probe and selector run passed 31 tests. The final Cargo run passed all 41 focused catalog, probe and provisioning tests, including read-only verification. The broader local-summary run encountered sandbox denials in existing socket and native worker tests, so the full CI result remains open.

### Open release checks

- [ ] Physically measure passing 8, 16 and 24 GiB reference configurations with the frozen qualification suite.
- [ ] Publish a passing task-quality report and real recommendation on verified model/runtime hashes.
- [ ] Run an explicit local synthetic calibration before offering a Verified on this Mac badge.
