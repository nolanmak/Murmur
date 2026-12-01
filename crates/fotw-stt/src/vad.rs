//! The neural speech gate in front of the local model (#242).
//!
//! The [`Endpointer`](crate::local::Endpointer) cuts a leg wherever the level
//! moves like a voice, and music, a cafe or a keyboard move like that too.
//! Whisper fed any of them writes its training-set filler ("Thank you."). So
//! every chunk the endpointer cuts is shown to a speech detector first —
//! Silero VAD in production, a scripted one in tests — and only the stretches
//! it hears as speech reach the model:
//!
//! - a chunk with no speech region is dropped and the model never runs;
//! - inside a chunk that has speech, everything outside the (padded) speech
//!   regions is replaced with digital silence. The chunk keeps its length and
//!   its start sample, so a segment's recording-time offsets are exactly what
//!   they would be without the gate.
//!
//! An optional music classifier examines the original PCM when Silero finds
//! speech. Music-only ranges are excluded after speech padding, so padding
//! cannot restore audio that the classifier removed.
//!
//! The idea is Muesli's (`native/MuesliNative/Sources/MuesliNativeApp/
//! TranscriptionRuntime.swift`, `transcribeMeetingChunk`, at commit
//! `97e455794112126a896cae17f5c829e8ffa820c8`, MIT, © 2026 Pranav Hari): skip a
//! chunk when no Silero frame is above 0.5. The region rules below are Silero's
//! own `get_speech_timestamps` hysteresis, which whisper.cpp also uses.

use crate::SttError;
use crate::local::{Recognized, Recognizer, RecognizerFactory, SAMPLE_RATE};

/// Silero's analysis window at 16 kHz: one probability per 32 ms.
pub const WINDOW_SAMPLES: usize = 512;

const SAMPLES_PER_MS: usize = SAMPLE_RATE as usize / 1_000;

/// A model that says, window by window, how likely it is that someone is
/// talking.
pub trait SpeechDetector: Send {
    /// One speech probability in `[0, 1]` for each consecutive
    /// [`WINDOW_SAMPLES`]-sample window of 16 kHz mono `pcm`; a final partial
    /// window counts as a window.
    ///
    /// # Errors
    ///
    /// When the detector fails on this audio.
    fn probabilities(&mut self, pcm: &[f32]) -> Result<Vec<f32>, SttError>;
}

/// Where the gate draws the line between speech and everything else.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GateConfig {
    /// A window above this starts a speech region. Silero's and Muesli's 0.5.
    pub threshold: f32,
    /// A region continues while windows stay at or above this, so a soft
    /// syllable inside a word does not split it. Silero uses threshold − 0.15.
    pub neg_threshold: f32,
    /// A region ends after this much audio below `neg_threshold`.
    pub min_silence_ms: u64,
    /// A region shorter than this is a click or a breath, not speech.
    pub min_speech_ms: u64,
    /// Audio kept either side of a region, so word edges the detector scored
    /// late or early still reach the model.
    pub pad_ms: u64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            neg_threshold: 0.35,
            min_silence_ms: 100,
            min_speech_ms: 250,
            pad_ms: 300,
        }
    }
}

/// The sample ranges of `len` samples that the gate keeps, given one
/// probability per [`WINDOW_SAMPLES`] window. Empty when nothing is speech.
#[must_use]
pub fn speech_regions(
    probabilities: &[f32],
    len: usize,
    config: &GateConfig,
) -> Vec<std::ops::Range<usize>> {
    let window_ms = WINDOW_SAMPLES as u64 / SAMPLES_PER_MS as u64;
    let min_silence = config.min_silence_ms.div_ceil(window_ms) as usize;
    let min_speech = (config.min_speech_ms as usize * SAMPLES_PER_MS).max(1);
    let pad = config.pad_ms as usize * SAMPLES_PER_MS;

    // Speech runs in windows, by Silero's rule: start above `threshold`; a
    // window back above it cancels a pending end; the run ends where audio
    // first fell under `neg_threshold`, once that has lasted `min_silence`.
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    let mut quiet_since: Option<usize> = None;
    for (i, &p) in probabilities.iter().enumerate() {
        let Some(begin) = start else {
            if p > config.threshold {
                start = Some(i);
                quiet_since = None;
            }
            continue;
        };
        if p > config.threshold {
            quiet_since = None;
        } else if p < config.neg_threshold && quiet_since.is_none() {
            quiet_since = Some(i);
        }
        if let Some(end) = quiet_since
            && i + 1 - end >= min_silence
        {
            runs.push(begin..end);
            start = None;
            quiet_since = None;
        }
    }
    if let Some(begin) = start {
        runs.push(begin..quiet_since.unwrap_or(probabilities.len()));
    }

    let mut regions: Vec<std::ops::Range<usize>> = Vec::new();
    for run in runs {
        let from = (run.start * WINDOW_SAMPLES).min(len);
        let to = (run.end * WINDOW_SAMPLES).min(len);
        if to - from < min_speech {
            continue;
        }
        let padded = from.saturating_sub(pad)..(to + pad).min(len);
        match regions.last_mut() {
            Some(last) if padded.start <= last.end => last.end = last.end.max(padded.end),
            _ => regions.push(padded),
        }
    }
    regions
}

/// Whether `start_ms..end_ms` of a chunk overlaps any of the gate's speech
/// `regions` (sample ranges in the same chunk).
#[must_use]
pub fn overlaps_speech(start_ms: u64, end_ms: u64, regions: &[std::ops::Range<usize>]) -> bool {
    let from = start_ms as usize * SAMPLES_PER_MS;
    // A zero-length segment still sits somewhere: count its first sample.
    let to = (end_ms as usize * SAMPLES_PER_MS).max(from + 1);
    regions.iter().any(|r| from < r.end && to > r.start)
}

/// Classifies the original PCM and returns sample ranges confidently identified
/// as music or singing without spoken speech.
pub trait MusicClassifier: Send {
    /// # Errors
    ///
    /// When the classifier fails on this audio.
    fn music_only(&mut self, pcm: &[f32]) -> Result<Vec<std::ops::Range<usize>>, SttError>;
}

/// A [`Recognizer`] that only lets speech through to the one it wraps.
pub struct GatedRecognizer {
    detector: Box<dyn SpeechDetector>,
    music: Option<Box<dyn MusicClassifier>>,
    inner: Box<dyn Recognizer>,
    config: GateConfig,
}

impl GatedRecognizer {
    /// Gate `inner` behind `detector`.
    #[must_use]
    pub fn new(
        detector: Box<dyn SpeechDetector>,
        inner: Box<dyn Recognizer>,
        config: GateConfig,
    ) -> Self {
        Self {
            detector,
            music: None,
            inner,
            config,
        }
    }

    /// Also exclude music-only ranges from the speech regions.
    #[must_use]
    pub fn with_music_classifier(mut self, music: Box<dyn MusicClassifier>) -> Self {
        self.music = Some(music);
        self
    }
}

impl Recognizer for GatedRecognizer {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
        let probabilities = self.detector.probabilities(pcm)?;
        let mut regions = speech_regions(&probabilities, pcm.len(), &self.config);
        if !regions.is_empty()
            && let Some(music) = &mut self.music
        {
            let mut excluded = music.music_only(pcm)?;
            excluded.retain(|range| !range.is_empty());
            excluded.sort_unstable_by_key(|range| range.start);
            let mut kept = Vec::new();
            for mut speech in regions {
                for music in &excluded {
                    if music.start >= speech.end {
                        break;
                    }
                    if music.end <= speech.start {
                        continue;
                    }
                    if music.start > speech.start {
                        kept.push(speech.start..music.start);
                    }
                    speech.start = music.end.min(speech.end);
                }
                if !speech.is_empty() {
                    kept.push(speech);
                }
            }
            regions = kept;
        }
        let recognized = match regions.as_slice() {
            [] => return Ok(Vec::new()),
            [all] if *all == (0..pcm.len()) => self.inner.transcribe_speech(pcm, &regions)?,
            _ => {
                // Silence in place rather than cut out: the chunk keeps its
                // length, so the model's times inside it stay recording times.
                let mut masked = vec![0.0; pcm.len()];
                for region in &regions {
                    masked[region.clone()].copy_from_slice(&pcm[region.clone()]);
                }
                self.inner.transcribe_speech(&masked, &regions)?
            }
        };
        // A batch engine that times its text as the whole chunk (Parakeet in
        // the helper) says nothing about where in it the words are; the gate
        // knows where the speech was.
        let chunk_ms = (pcm.len() / SAMPLES_PER_MS) as u64;
        let first = (regions[0].start / SAMPLES_PER_MS) as u64;
        let last = (regions[regions.len() - 1].end / SAMPLES_PER_MS) as u64;
        Ok(recognized
            .into_iter()
            .map(|mut r| {
                if r.start_ms == 0 && r.end_ms + 1 >= chunk_ms {
                    r.start_ms = first;
                    r.end_ms = last;
                }
                r
            })
            .collect())
    }
}

type MakeMusicClassifier = fn() -> Result<Box<dyn MusicClassifier>, SttError>;

/// A [`RecognizerFactory`] whose every recognizer is behind the gate.
///
/// For an engine that does not gate itself, such as Parakeet Unified in the
/// speech helper (#244): each leg gets a detector of its own from `detector`
/// and the engine's recognizer behind it, so the engine only ever sees
/// utterances the detector heard as speech. Provenance is the engine's.
pub struct GatedFactory<F> {
    inner: std::sync::Arc<dyn RecognizerFactory>,
    detector: F,
    music: Option<MakeMusicClassifier>,
    config: GateConfig,
}

impl<F> GatedFactory<F>
where
    F: Fn() -> Result<Box<dyn SpeechDetector>, SttError> + Send + Sync,
{
    /// Gate `inner` behind a fresh `detector()` per leg, with
    /// [`GateConfig::default`].
    pub fn new(inner: std::sync::Arc<dyn RecognizerFactory>, detector: F) -> Self {
        Self {
            inner,
            detector,
            music: None,
            config: GateConfig::default(),
        }
    }

    /// Build a fresh music classifier for each leg when configured.
    #[must_use]
    pub fn with_music_classifier(mut self, classifier: MakeMusicClassifier) -> Self {
        self.music = Some(classifier);
        self
    }

    /// Where the gate draws the line.
    #[must_use]
    pub fn with_config(mut self, config: GateConfig) -> Self {
        self.config = config;
        self
    }
}

impl<F> RecognizerFactory for GatedFactory<F>
where
    F: Fn() -> Result<Box<dyn SpeechDetector>, SttError> + Send + Sync,
{
    fn model(&self) -> &str {
        self.inner.model()
    }

    fn language(&self) -> Option<&str> {
        self.inner.language()
    }

    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        let detector = (self.detector)()?;
        let mut gated = GatedRecognizer::new(detector, self.inner.create()?, self.config);
        if let Some(classifier) = self.music {
            gated = gated.with_music_classifier(classifier()?);
        }
        Ok(Box::new(gated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Constant(f32);
    impl SpeechDetector for Constant {
        fn probabilities(&mut self, pcm: &[f32]) -> Result<Vec<f32>, SttError> {
            Ok(vec![self.0; pcm.len().div_ceil(WINDOW_SAMPLES)])
        }
    }

    struct Engine(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl RecognizerFactory for Engine {
        fn model(&self) -> &str {
            "engine-model"
        }
        fn language(&self) -> Option<&str> {
            Some("en")
        }
        fn provider(&self) -> &str {
            "engine-runtime"
        }
        fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
            Ok(Box::new(Counting(self.0.clone())))
        }
    }
    struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Recognizer for Counting {
        fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![Recognized {
                start_ms: 0,
                end_ms: 1,
                text: "heard".into(),
            }])
        }
    }

    struct MusicOnly(Vec<std::ops::Range<usize>>);
    impl MusicClassifier for MusicOnly {
        fn music_only(&mut self, _: &[f32]) -> Result<Vec<std::ops::Range<usize>>, SttError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn singing_that_silero_hears_as_speech_never_reaches_asr() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pcm = vec![0.1; 16_000];
        let mut gate = GatedRecognizer::new(
            Box::new(Constant(0.99)),
            Box::new(Counting(calls.clone())),
            GateConfig::default(),
        )
        .with_music_classifier(Box::new(MusicOnly(std::iter::once(0..pcm.len()).collect())));

        assert!(gate.transcribe(&pcm).unwrap().is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn music_exclusion_preserves_spoken_audio_and_chunk_timing() {
        struct Inspect;
        impl Recognizer for Inspect {
            fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
                assert_eq!(pcm.len(), 32_000);
                assert!(pcm[..16_000].iter().all(|&sample| sample == 0.0));
                assert!(pcm[16_000..].iter().all(|&sample| sample == 0.1));
                Ok(vec![Recognized {
                    start_ms: 0,
                    end_ms: 2_000,
                    text: "Thank you.".into(),
                }])
            }
        }

        let mut gate = GatedRecognizer::new(
            Box::new(Constant(0.99)),
            Box::new(Inspect),
            GateConfig::default(),
        )
        .with_music_classifier(Box::new(MusicOnly(std::iter::once(0..16_000).collect())));

        let heard = gate.transcribe(&vec![0.1; 32_000]).unwrap();
        assert_eq!((heard[0].start_ms, heard[0].end_ms), (1_000, 2_000));
        assert_eq!(heard[0].text, "Thank you.");
    }

    struct Scripted(Vec<f32>);
    impl SpeechDetector for Scripted {
        fn probabilities(&mut self, _: &[f32]) -> Result<Vec<f32>, SttError> {
            Ok(self.0.clone())
        }
    }
    struct Fixed(Recognized);
    impl Recognizer for Fixed {
        fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
            Ok(vec![self.0.clone()])
        }
    }

    #[test]
    fn a_result_with_no_timing_of_its_own_is_narrowed_to_the_speech_the_gate_kept() {
        // Speech in windows 40..70 of 100 (1280..2240 ms of 3200 ms).
        let probs = windows(&[(0.1, 40), (0.9, 30), (0.1, 30)]);
        let pcm = vec![0.1; probs.len() * WINDOW_SAMPLES];
        let chunk_ms = (pcm.len() / SAMPLES_PER_MS) as u64;
        let pad = GateConfig::default().pad_ms;
        let line = |start_ms, end_ms| Recognized {
            start_ms,
            end_ms,
            text: "words".into(),
        };
        let gated = |inner: Recognized| {
            GatedRecognizer::new(
                Box::new(Scripted(probs.clone())),
                Box::new(Fixed(inner)),
                GateConfig::default(),
            )
            .transcribe(&pcm)
            .unwrap()
        };
        // A batch engine that times its text as the whole chunk.
        assert_eq!(gated(line(0, chunk_ms)), vec![line(1280 - pad, 2240 + pad)]);
        // An engine that times its own text is left alone.
        assert_eq!(gated(line(1500, 1900)), vec![line(1500, 1900)]);
    }

    #[test]
    fn a_gated_factory_keeps_the_engines_provenance_and_shows_it_only_speech() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let engine: std::sync::Arc<dyn RecognizerFactory> =
            std::sync::Arc::new(Engine(calls.clone()));
        let chunk = vec![0.1; 16_000];
        for (p, reached) in [(0.1, 0), (0.9, 1)] {
            let gated = GatedFactory::new(engine.clone(), move || {
                Ok(Box::new(Constant(p)) as Box<dyn SpeechDetector>)
            });
            assert_eq!(
                (gated.provider(), gated.model(), gated.language()),
                ("engine-runtime", "engine-model", Some("en"))
            );
            calls.store(0, std::sync::atomic::Ordering::SeqCst);
            let heard = gated.create().unwrap().transcribe(&chunk).unwrap();
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                reached,
                "p = {p}"
            );
            assert_eq!(heard.len(), reached, "p = {p}");
        }
    }

    fn windows(probabilities: &[(f32, usize)]) -> Vec<f32> {
        probabilities
            .iter()
            .flat_map(|&(p, n)| std::iter::repeat_n(p, n))
            .collect()
    }

    const MS_PER_WINDOW: usize = WINDOW_SAMPLES / SAMPLES_PER_MS;

    #[test]
    fn segment_overlap_with_speech_is_measured_in_chunk_time() {
        let ms = SAMPLES_PER_MS;
        let regions = [1_000 * ms..2_000 * ms, 5_000 * ms..6_000 * ms];
        assert!(overlaps_speech(1_500, 1_600, &regions));
        assert!(overlaps_speech(500, 1_001, &regions));
        assert!(overlaps_speech(1_999, 5_500, &regions));
        assert!(!overlaps_speech(2_000, 5_000, &regions));
        assert!(!overlaps_speech(0, 1_000, &regions));
        assert!(!overlaps_speech(6_000, 9_000, &regions));
        // A zero-length segment inside speech still counts.
        assert!(overlaps_speech(1_500, 1_500, &regions));
    }

    #[test]
    fn nothing_above_the_threshold_is_no_speech() {
        let config = GateConfig::default();
        for p in [0.0, 0.2, 0.49, 0.5] {
            let probs = windows(&[(p, 100)]);
            assert!(
                speech_regions(&probs, 100 * WINDOW_SAMPLES, &config).is_empty(),
                "p = {p}"
            );
        }
    }

    #[test]
    fn a_blip_shorter_than_min_speech_is_not_a_region() {
        let config = GateConfig::default();
        // 4 windows = 128 ms above threshold, inside 3 s of nothing.
        let probs = windows(&[(0.1, 40), (0.95, 4), (0.1, 50)]);
        assert!(speech_regions(&probs, probs.len() * WINDOW_SAMPLES, &config).is_empty());
    }

    #[test]
    fn a_region_is_padded_and_clamped_to_the_audio() {
        let config = GateConfig::default();
        // Speech from window 40 to 70 (1280 ms .. 2240 ms) of 100 windows.
        let probs = windows(&[(0.1, 40), (0.9, 30), (0.1, 30)]);
        let len = probs.len() * WINDOW_SAMPLES;
        let regions = speech_regions(&probs, len, &config);
        let pad = config.pad_ms as usize * SAMPLES_PER_MS;
        assert_eq!(
            regions,
            vec![40 * WINDOW_SAMPLES - pad..70 * WINDOW_SAMPLES + pad]
        );

        // Speech to the very edges: padding never leaves the chunk.
        let probs = windows(&[(0.9, 100)]);
        assert_eq!(speech_regions(&probs, len - 7, &config), vec![0..len - 7]);
    }

    #[test]
    fn a_soft_dip_inside_speech_does_not_split_it_but_a_pause_does() {
        let config = GateConfig::default();
        // A dip to 0.4 (above neg_threshold) for 10 windows stays one region.
        let probs = windows(&[(0.9, 20), (0.4, 10), (0.9, 20)]);
        assert_eq!(
            speech_regions(&probs, probs.len() * WINDOW_SAMPLES, &config).len(),
            1
        );
        // A real pause, well past min_silence plus both pads, makes two.
        let gap = (2 * config.pad_ms as usize + 400) / MS_PER_WINDOW;
        let probs = windows(&[(0.9, 20), (0.05, gap), (0.9, 20)]);
        assert_eq!(
            speech_regions(&probs, probs.len() * WINDOW_SAMPLES, &config).len(),
            2
        );
    }
}
