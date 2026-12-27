# Music gate on an M3 MacBook Air

Measured on 2026-12-27 for #258. **The gate stays off by default.** It now
removes most sung lyrics, but not enough to meet the acceptance limits.

## Result

`large-v3-turbo-q5_0` through the live local pipeline (`vad_gate_eval`), Silero
VAD on in every run. Each row is the same clips with the gate off and on.

| | Limit | Gate off | Gate on | |
| --- | ---: | ---: | ---: | --- |
| Vocal music, words per 10 min | 2 | 218.5 | **51.0** | Fails |
| Instrumental music, words per 10 min | 2 | 6.1 | 0 | Meets |
| Noise, words per 10 min | 2 | 10.5 | 0 | Meets |
| Speech, WER | +0.5 pt | 3.21% | 3.21% | Meets |
| Speech over vocal music at 10 dB, WER | no higher | 4.18% | **5.67%** | Fails |
| Speech over vocal music at 10 dB, words lost | 5% | 1.07% | 2.57% | Meets |
| Two tracks, real-time factor | 0.10 | 0.249 | 0.223 | Not measured fairly |

- The words that remain are all from 3 of the 12 vocal clips.
- The Mac was compiling other work throughout, so the speed figures only show
  that the gate does not cost more than it saves. The limit needs an idle Mac.
- "Thank you." clips and Parakeet were not run. Neither was dictation, which
  does not use this gate yet.
- "Gate off" here is this corpus, not the #242 figures; the clips differ.

## What changed

The first version of the gate dropped a one-second window when speech scored
under 0.20 and music or singing at least 0.80. On a first set of clips it
barely helped: 233 words per 10 minutes fell to 194.

In one second, a pause in speech over music scores like a sung line. Over three
seconds they separate: on the tuning set, windows where speech scored under
0.70 and music at least 0.30 covered 93% of vocal music and under 1% of speech
over music. The gate now uses that. It also judges the end of a chunk together
with the audio before it. Padding the end with silence, as before, lowers the
speech score and can cost the last words.

## Method

Three disjoint sets, built by `tools/speech-eval/music_gate.py` from MUSAN and
LibriSpeech dev-clean. Clips are picked by position in the sorted file names,
not by listening.

| Set | Use |
| --- | --- |
| `--skip 0` | Measured the first version, and suggested the longer window |
| `--skip 1` | Chose the window and the two scores |
| `--skip 2` | Measured the result above, once |

Each set has 12 vocal and 12 instrumental clips of up to 60 s, 60 noise clips
of up to 10 s, 36 LibriSpeech utterances from different speakers, the same 36
with vocal music 10 dB lower, and 12 two-track clips.

```sh
python3 -I tools/speech-eval/music_gate.py build --skip 2 \
  --musan /abs/musan --librispeech /abs/LibriSpeech/dev-clean --output /abs/corpus
FOTW_MUSIC_GATE=1 cargo run --release -p fotw-stt --features local-whisper \
  --example vad_gate_eval -- MODEL --vad SILERO /abs/corpus/clips.tsv > gate-on.jsonl
python3 -I tools/speech-eval/music_gate.py score --corpus /abs/corpus --run gate-on.jsonl
```

## Next

The same score separates most singing from speech, but not singing that is
close to talking. Getting to 2 words needs a different signal, such as
comparing the microphone with the system-audio track for music this Mac is
playing, or a classifier trained on sung against spoken words.
