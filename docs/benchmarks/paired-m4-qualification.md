# M4 shared ASR qualification (#118)

Keep the current defaults. The paired quality comparison and release gates
have no qualified measurements yet. The [small.en smoke check](small-en-m4-smoke.md)
and [independent-runtime contention check](../local-runtime-qa/README.md) give
short-clip integration and resource observations for their recorded configurations.
The [machine-readable qualification record](paired-m4-qualification.json) leaves
the paired observations empty.

## Paired quality run

Build `ami-paired-quality-v1` from locally provisioned, redistributable AMI
headsets and manual annotations v1.6.2. Retain the replay manifest with the
input and output fingerprints. Use one corpus snapshot and the same scorer for
all candidates. Read the utterance subsets independently of meeting-track
diagnostics, and use the all-speaker reference for combined meeting WER.
[Corpus recipe and runner instructions](../../tools/speech-eval/README.md)

| Candidate | Pin to record | Status |
| --- | --- | --- |
| Nova-3 English | Configured dated version, matching provider receipt, adapter and runtime hashes | Pending approved opt-in run |
| Murmur Whisper base.en | Murmur #59 model artifact hash, runtime revision and decoding settings | Pending matching baseline run |
| Parakeet Unified English int8 | FluidAudio 0.17.3 source revision and Unified CoreML bundle fingerprint from the documented upstream revision | Pending offline run |

The repository records a previously checked base.en SHA-256
`a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002`.
Verify the artifact and runtime against the Murmur #59 pin before recording a
Murmur baseline. The generic Whisper smoke helper measures FOTW inference.
[Existing model metadata check](../shared-speech-core.md)

Candidate scope is English. Record paired absolute scores and deltas from Nova-3
for human speech, technical terms, numbers, overlap, noise and silence. Document
accent coverage from verified corpus annotations before using an accent subset
in the decision. Set tolerable regression per subset before a qualification run
and record the rationale. Quality thresholds, any allowed language expansion
and candidate dispositions are still pending. Keep results and reasons for any
rejected candidate in the decision record.

## M4 / 16 GiB gates

- [ ] Warm dictation p95 is at most 3,000 ms for 10 seconds of audio. Measure
  both cold and warm release-to-final-result p50 and p95 for 5, 10, 30 and 120
  seconds, with repetitions and sample counts. Cold starts include model
  readiness. Warm starts use an already initialized runtime. Start the clock
  at release, stop at the corresponding final result and report failures.
- [ ] Combined two-track meeting processing is faster than real time. Time
  both tracks concurrently against one meeting clock. Record per-track queue
  depth in audio seconds over the full 30-minute replay, max backlog and drain
  time. Set a finite backlog budget before qualification and verify that the
  queue stays within it under sustained load.
- [ ] No sustained memory-pressure warning or increasing swap-outs attributable
  to inference over the 30-minute workload. Record peak sampled RSS summed over
  the owned process tree and its sampling interval, pressure history, swap usage
  and swap-out counter deltas, and an idle comparison with the same desktop load.
  Record these measurements for each app independently and both apps concurrently.
- [ ] Each local candidate completes with external networking denied after
  setup. Record the guard and actual model-backed result. Cloud opt-in and
  missing-key skips have separate outcomes.
- [ ] The paired quality scores and subset tolerances support the selected
  backend. Retain exact artifact hashes, runtime revisions, OS version, hardware,
  desktop workload, and initial and sustained thermal conditions with the results.
  Record any revised gate and rationale before enabling a default.

Fresh-process batch timing and its real-time factor are available from the paired
runner. Release timing, concurrent streaming and sustained system measurements
require a separate native run. The injected DNS, reset, stalled response and
rate-limit cases validate handling of transport faults without a provider.

## Test evidence

- Red: `python3 -m unittest discover -s tools/speech-eval/tests -p test_quality_corpus.py`
  rejected the empty corpus scaffold, counted only three scheduled clips, and
  accepted a speechless input. The same command passed all three tests with the
  recipe implemented.
- Red: `python3 -m unittest discover -s tools/speech-eval/tests -p test_paired.py -k all_speaker`
  showed the runner accepted an all-speaker reference for an isolated track.
  The preflight regression passes with the channel-reference check.
- Full Python discovery exercised 74 tests. The workspace denied socket binding
  in nine pre-existing loopback tests. The 65 socket-free tests passed.
