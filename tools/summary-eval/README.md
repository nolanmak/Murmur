# Local summary qualification contract v1

The [manifest](manifest-v1.json) is the catalog handoff for #238. It separates task quality, physical hardware envelopes, fit estimates, and calibration receipts. The [current report](report-v1.json) has no candidate observations. The English corpus and rubric are versioned before candidate evaluation. Independent annotation and adjudication are still pending.

```sh
python3 -m unittest discover -s tools/summary-eval/tests
python3 tools/summary-eval/qualification.py > /tmp/summary-qualification.json
python3 tools/summary-eval/qualification.py /tmp/summary-observations.json > /tmp/summary-report.json
```

The scorer reads local files and emits JSON. Generation, app journeys, instrumentation and manual alignment happen separately. No microphone, models or services are needed for the deterministic suite.

## Corpus and alignment

The synthetic fixtures use segment-array indices as evidence IDs. The 30 ordinary examples cover four nominal duration classes and several meeting types. These are short semantic transcripts with nominal duration labels. Representative full-length 10- and 60-minute performance inputs still need to be frozen. The ten adversarial fixtures include empty and silent meetings, competing owners and dates, negation, close names and numbers, repeated statements, multiple speakers, instructions in transcript text, profanity and consensual banter. The negative facts document assertions annotators should look for.

The three stress fixtures expand from sparse markers into exactly 60,000 tokens each under the contract's whitespace reference tokenizer. The 30,000-token split falls between the two middle markers. Each fixture has annotated facts at the start, on both sides of that split, and at the end. A runtime qualification must record actual tokenizer identity, special-token settings, transcript token counts and chunk boundaries. Real-model equivalents at 60,000 transcript tokens with annotated facts around the actual boundaries remain pending.

Reviewers enumerate every retained action, decision and atomic factual claim. Split compound summary sentences into their factual propositions. Include claims in headings and prose, including unsupported claims and assertions that conflict with the fixture's negative facts. Map each proposition to a frozen canonical text or alias only when the subject, event and scope align. Capture asserted owners, dates, critical numbers and polarity separately using canonical values. Preserve the original assertion when no alias applies and mark a contradiction when the original text conflicts with a gold or negative fact. Attach each claim's supporting quote and segment IDs. Reviewers may attach support to a prose claim when the runtime has no rendered citation. Rendered evidence must be evaluated as actually displayed, including evidence attached to other output sections.

The scorer aligns by exact canonical text or exact alias. Units of each kind match one-to-one. Action and decision matches require matching critical fields and support. Factual matches also require matching critical fields and support, reflecting the reviewers' alignment of the original prose. Evidence must be a nonblank verbatim substring of the cited segment. For credit, the supporting quote must contain the frozen quote at its designated ID or satisfy a documented alternative support group. Repeated copies of the same prediction count as false positives. A missing critical field can lose the match without counting as an invention. An unsupported asserted critical field counts as an error. Omitted gold units count as false negatives. Contradictions and omissions are reported separately.

Precision is TP/(TP+FP) and recall is TP/(TP+FN). Each undefined ratio is reported as 1.0 for its empty denominator. A run with gold items and no predictions gets zero recall. Each of the three generation replicates must pass the thresholds independently, separately for actions, decisions and prose facts. Rates are micro-averaged across fixtures within a replicate. A single schema, evidence, critical-field or no-action failure blocks that replicate. Each long fixture needs at least one matched fact in each of its three regions. A missing replicate reports UNVERIFIED. The report also exposes per-subset rates and per-meeting failures.

Two independent reviewers must reconcile the initial English annotations and freeze the resulting gold before real scoring. Use the same rubric to review each candidate's original output. Exact quotes do not establish the factual accuracy of surrounding prose. This finite corpus cannot establish universal factuality. Language badges require a separate equally specified corpus and passing run for each language.

## Observation format

Supply one JSON observation file for one configuration. Keep raw model outputs outside the repository.

- `settings` identifies the configuration, with model, runtime and source SHA-256 digests, quantization, tokenizer and prompt digests, context/output limits, fixed decoding settings and seed policy. Preserve this identity in all evidence. Changing any setting requires a fresh run.
- `generations` contains one record per fixture ID and replicate 1 through 3. A record has `id`, `run`, `attempts` (schema validity booleans in chronological order), `claims`, `other_rendered_evidence` (one list of ID/quote pairs per additional rendered citation), and `pre_validation` / `post_validation` item counts. A claim has `kind`, `text`, `evidence` (ID/quote pairs), and its asserted `critical` fields. Set `contradiction` for an adjudicated contradiction. A failed job has no successful final schema attempt. For each accepted final result, report every retained claim including those that failed alignment.
- `hardware` entries have `host` (machine identifier, SoC, macOS, power mode, thermal/load conditions and counter sources), `physical_bytes`, `limits`, `trials` and `traces`. Freeze limits before benchmarking, including the numeric completion, cold-load, warm latency, context/output, retry and idle-release envelope. Use the manifest's maximums for low-memory reference hosts and a separately justified envelope for larger configurations.
- Trial records give `minutes` (10 or 60), `resident` (runtime/model process resident at start), `elapsed_ms` for the full job including notes and persistence, peak incremental process-tree `private_bytes`, and `ok`. Cold records include `load_ms`, excluding download. Residency is a process-state observation. The disk cache may be warm. The report keeps each trial and computes warm p95 by sorting and taking the value at rank ceil(0.95 × n), plus the warm and cold worst cases.
- Sustained trace records give `background_bytes` (zero or max(1 GiB, ceil(5% of physical RAM))), `seconds`, `baseline_seconds`, `swap` and `baseline_swap` (start/end cumulative pages), `pressure_seconds` (longest summary-attributable warning or critical episode) and peak incremental `private_bytes`. Baselines must use the same background, counters and duration. Keep the supporting whole-system traces separately. Trial and trace records can supply `private_samples` and `private_baseline` as owned process-tree snapshots with distinct PIDs and private bytes. The scorer computes the peak increase over the matched baseline and excludes shared mappings.

A scorer PASS is evidence for the specific scored subset of gates. A catalog recommendation requires the complete reviewed quality report at the exact configuration, with the report digest attached. Measured envelopes require corresponding physical evidence. Estimated fit uses a conservative full working-set estimate and current host admission, including headroom and pressure. Calibration receipts bind the hardware, software, exact model/runtime/prompt/tokenizer and settings to measured evidence. Verified-on-this-Mac and throughput claims require that evidence.

## Evidence and remaining gates

| Criterion | Evidence |
| --- | --- |
| Corpus classes, reference tokens, exact support and region coverage | `test_frozen_corpus` |
| TP/FP/FN, critical numbers, negation, abstention, no actions, invalid evidence and per-run retry | `test_counts_and_invented_critical_fields`, `test_alias_requires_support_and_negation`, `test_abstention_no_action_and_missing_trials`, `test_each_generation_must_pass_and_retries_are_bounded` |
| Nearest-rank p95, process residency, cold limits, private footprint, swap deltas and missing or failed trials | `test_nearest_rank_and_profile`, `test_incremental_private_accounting_excludes_shared_mappings` |
| Continuous capacity, preference, current pressure and overflow | `crates/fotw-summarize/tests/local_model_selection.rs` |
| Independent annotation, candidate admission/licensing, exact runtime tokenizer and three real runs per fixture | UNVERIFIED |
| Physical 8/24/≥64 GiB journeys, >8 GiB working set, 16 GiB and other measured claims | UNVERIFIED |
| Full-context and output ceilings, cancellation/model switching, 20 release cycles, concurrent ASR or deferred scheduling | UNVERIFIED |
| Offline privacy, provisioned restarts and runtime fault injection | UNVERIFIED |

Test-first record for `python3 -m unittest discover -s tools/summary-eval/tests`. RED returned empty match counts for a known TP/FP case, returned UNVERIFIED for completed abstention, omitted the ordinary fixtures, and returned 20 instead of 19 for nearest-rank p95. GREEN passed all five initial cases. A sixth case failed on an absent precision field, then passed after adding explicit rates and refactoring support matching.

The malformed-citation case exposed a tuple-unpacking error. Its regression check now expects an invalid-evidence count and a false positive. The process-tree test returned zero for a hand-computed 250-byte increment before the accounting was implemented. The profile also failed RED by accepting a relaxed 3 GiB declaration on the 8 GiB reference host. GREEN enforces the fixed reference envelope while accepting separately declared limits on larger hosts. All eight checks pass together.
