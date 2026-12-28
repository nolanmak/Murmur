# Local summary qualification contract v1

The [manifest](manifest-v1.json) is the catalog handoff for #238. It separates task quality, physical hardware envelopes, fit estimates, and calibration receipts. The [current report](report-v1.json) has no reviewed candidate observations; [first runs on an M3 MacBook Air](#first-runs-on-an-m3-macbook-air) are scored automatically, and none passes. The English corpus and rubric are versioned before candidate evaluation. Independent annotation and adjudication are still pending.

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

## Running a model over the corpus

`local_summary_eval` runs the app's own summary pipeline, isolated runtime included, over the corpus and writes what the model produced. `observe.py` turns that into an observation file. `CONFIG.json` is a `RuntimeConfig` naming installed, hash-checked files. Nothing is downloaded.

```sh
python3 tools/summary-eval/observe.py --export /tmp/corpus.json   # --subset ordinary, negative or long
cargo run --release -p fotwd --example local_summary_eval -- CONFIG.json /tmp/corpus.json /tmp/out.jsonl 1 3
python3 tools/summary-eval/observe.py /tmp/out.jsonl SETTINGS.json > /tmp/observations.json
python3 tools/summary-eval/qualification.py /tmp/observations.json
```

`observe.py` aligns claims with the gold by fixed rules, in place of the two reviewers the contract asks for: a claim must cite the gold's segment and contain two thirds of the content words of one of its wordings. **It can show that a model fails. It cannot qualify one.** Its known errors:

- A true sentence that nobody annotated counts against fact precision, so that figure is a lower bound.
- A paraphrase with other words is missed. One that keeps the words and changes the meaning can be accepted, unless a number, owner, date or negation gives it away.
- Prose about an action or decision is not scored, and a fact said twice counts once. A reviewer could be stricter.
- The gold quotes each action with its speaker's name, and the scorer wants the claim's quote to contain that. A right action quoted without the name therefore scores as wrong. `--diagnose-quotes` shows the result without this rule. It is not a score to qualify on.

## First runs on an M3 MacBook Air

27 December 2026: MacBook Air, M3, 24 GB, macOS 26.3, on mains power, with runtime `b11946`, a 16,384-token context, 4 threads, temperature 0 and seed 42. All six models are openly licensed; sources and digests are in the [results file](results/m3-air-2026-12-27.json).

**No model passes, and nothing here changes the catalog or any threshold.** Each model ran the 40 short meetings once. The contract asks for three runs and every one has to pass, so a model that fails the first has failed; the other two were not made. Alignment was automatic, not by two reviewers.

Precision / recall, where 95% / 85% is needed:

| Model | Actions | Actions, any quote length¹ | Decisions | Facts² | Wrong owner, date or number | Actions in meetings with none | Missing or invalid citation | Median per meeting | Memory: resident / private³ |
|---|---|---|---|---|---|---|---|---|---|
| Qwen3 8B Q4 | 0 / 0 | 87 / 87 | 91 / 100 | 28 / 88 | 1 | 0 | 48 | 72 s | 7.1 / 2.4 GiB |
| Qwen3 4B Q4 | 0 / 0 | 46 / 61 | 100 / 45 | 24 / 94 | 8 | 7 | 70 | 47 s | 4.7 / 2.4 GiB |
| Qwen3 1.7B Q8 | 28 / 29 | 75 / 77 | 100 / 58 | 6 / 29 | 2 | 3 | 131 | 24 s | 3.6 / 1.9 GiB |
| Qwen3 0.6B Q8 | 0 / 0 | 0 / 0 | 100 / 6 | 0 / 0 | 1 | 1 | 105 | 8 s | 2.5 / 1.9 GiB |
| Granite 4.0 H Tiny Q4 | 0 / 0 | 0 / 0 | 71 / 48 | 10 / 62 | 1 | 7 | 162 | 21 s | 4.4 / 0.5 GiB |
| Phi-4 mini Q4 | none found | none found | 67 / 26 | 5 / 12 | 0 | 0 | 50 | 24 s | 4.5 / 2.2 GiB |

1. `--diagnose-quotes`. The first actions column is the score. This one shows what the speaker's-name rule above costs.
2. Precision is a lower bound, because true sentences that nobody annotated count against it.
3. Peak over the run, sampled every second. Private is the process footprint, which leaves out the memory-mapped weights; resident includes them. No job failed, and the system wrote no swap during any run.

What the output shows, beyond the numbers:

- **Qwen3 8B is the only one worth a reviewer's time.** It found every decision and invented no action. Its clear mistake: told "Rowan can mail it Thursday" and then "No, Devi will mail it", it listed both, and gave the task to "Speaker 2". It also opens every summary with a sentence that cites nothing.
- **Qwen3 4B copied the instructions into the summary** of 6 of the 40 meetings, all of them only a line or two long.
- **Granite never gave a due date**, though each one was spoken as a full date.
- **Every model leaves claims without a citation**, which the contract does not allow. That is partly the prompt, not only the models.

**Long meetings.** The 60,000-word fixture `long-studio`, once each:

| Model | Result |
|---|---|
| Granite 4.0 H Tiny Q4 | Failed after 18 minutes: an answer reached its length limit |
| Qwen3 8B Q4 | Failed after 13 minutes: the same |

The 0.6B model had failed the same way on another two-hour test meeting (#552). Three models stopping at the same limit suggests that the app's limit for one answer, an eighth of the context, is part of the cause. The other models were not tried on it.

These runs predate a change to the app: an answer that reaches the limit is now thrown away, and the part it was about is halved and asked about again. A merge that is too long is asked for once more in fewer words, and if that fails the finished parts are kept one after another with a note above them. That is tested with a fake model only. No real model has been run on the long fixture since.

**Not a performance qualification.** Another build ran on the same Mac during parts of the runs, so times can be too long. These are not the 20 warm and 5 cold trials on frozen 10- and 60-minute inputs, and there was no 30-minute sustained run. One Mac was used. Loading took 17 to 24 s, including the hash check.

## Evidence and remaining gates

| Criterion | Evidence |
| --- | --- |
| Corpus classes, reference tokens, exact support and region coverage | `test_frozen_corpus` |
| TP/FP/FN, critical numbers, negation, abstention, no actions, invalid evidence and per-run retry | `test_counts_and_invented_critical_fields`, `test_alias_requires_support_and_negation`, `test_abstention_no_action_and_missing_trials`, `test_each_generation_must_pass_and_retries_are_bounded` |
| Nearest-rank p95, process residency, cold limits, private footprint, swap deltas and missing or failed trials | `test_nearest_rank_and_profile`, `test_incremental_private_accounting_excludes_shared_mappings` |
| Continuous capacity, preference, current pressure and overflow | `crates/fotw-summarize/tests/local_model_selection.rs` |
| Automatic alignment and its known errors | `tests/test_observe.py` |
| Independent annotation, candidate admission/licensing, exact runtime tokenizer and three real runs per fixture | UNVERIFIED |
| Physical 8/24/≥64 GiB journeys, >8 GiB working set, 16 GiB and other measured claims | UNVERIFIED |
| Full-context and output ceilings, cancellation/model switching, 20 release cycles, concurrent ASR or deferred scheduling | UNVERIFIED |
| Offline privacy, provisioned restarts and runtime fault injection | UNVERIFIED |

Test-first record for `python3 -m unittest discover -s tools/summary-eval/tests`. RED returned empty match counts for a known TP/FP case, returned UNVERIFIED for completed abstention, omitted the ordinary fixtures, and returned 20 instead of 19 for nearest-rank p95. GREEN passed all five initial cases. A sixth case failed on an absent precision field, then passed after adding explicit rates and refactoring support matching.

The malformed-citation case exposed a tuple-unpacking error. Its regression check now expects an invalid-evidence count and a false positive. The process-tree test returned zero for a hand-computed 250-byte increment before the accounting was implemented. The profile also failed RED by accepting a relaxed 3 GiB declaration on the 8 GiB reference host. GREEN enforces the fixed reference envelope while accepting separately declared limits on larger hosts. All eight checks pass together.
