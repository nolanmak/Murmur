//! Experimental echo cancellation off means recording is byte-for-byte unchanged.
//!
//! Runs in both builds. Without the `experimental-aec` feature it records the
//! default session. With it, it records through the same admission the app and
//! CLI use, with the flag absent or `off` and junk asset paths set. Every
//! deterministic artifact must hash to the same pinned digests in both builds:
//! the original archives and the canonical 16 kHz audio and coverage each
//! speech leg consumed.
use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
use fotw_audio::wav::WavData;
use fotw_audio::{AudioTap, SampleFormat, StreamFormat, TapId};
use fotw_pipeline::replay::{ReplayReader, ReplaySource};
use fotw_stt::{Recognized, Recognizer, RecognizerFactory, SttError};
use fotwd::session::{self, LocalLegs, SessionControl, Transcription};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

fn fixture(seed: u32, seconds: usize) -> WavData {
    let format = StreamFormat::new(48_000, 2, SampleFormat::I16);
    let mut state = seed;
    let samples = (0..48_000 * seconds)
        .flat_map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let v = (state as f32 / u32::MAX as f32 - 0.5) * 0.4;
            [v, v]
        })
        .collect();
    WavData { format, samples }
}

fn source(data: WavData, id: TapId, speed: ReplaySpeed) -> Box<dyn AudioTap> {
    Box::new(FileAudioSource::from_wav(id, data, speed))
}

/// A local engine that hears nothing; recording, not recognition, is compared.
struct Factory;
struct Model;
impl RecognizerFactory for Factory {
    fn model(&self) -> &str {
        "fixture-silent"
    }
    fn language(&self) -> Option<&str> {
        None
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(Model))
    }
}
impl Recognizer for Model {
    fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
        Ok(Vec::new())
    }
}

fn canonical(name: &str) -> Option<ReplaySource> {
    match name {
        "system.stt16" => Some(ReplaySource::System),
        "mic.stt16" => Some(ReplaySource::Mic),
        _ => None,
    }
}

fn hex(hash: impl AsRef<[u8]>) -> String {
    hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Record two seconds of generated system and microphone audio.
async fn record(control: SessionControl) -> BTreeMap<String, String> {
    record_anchored(control, Duration::ZERO).await.0
}

/// Content digests, plus each canonical leg's anchor (first absolute 16 kHz
/// sample). Anchors are host-clock measurements of when each leg's first
/// buffer arrived (#86), so they are checked against that rule rather than
/// compared byte-for-byte.
async fn record_anchored(
    control: SessionControl,
    system_start_delay: Duration,
) -> (BTreeMap<String, String>, BTreeMap<String, u64>) {
    let mut digests = record_with(control, true, system_start_delay).await;
    let anchors: BTreeMap<String, u64> = digests
        .iter()
        .filter_map(|(name, value)| {
            let leg = name.strip_prefix("anchor:")?;
            Some((leg.to_owned(), value.parse().unwrap()))
        })
        .collect();
    digests.retain(|name, _| !name.starts_with("anchor:"));
    assert_eq!(anchors.len(), 2, "both legs are transcribed: {anchors:?}");
    // Session t0 is the earlier leg's first buffer, so one anchor is zero.
    assert_eq!(anchors.values().min(), Some(&0), "{anchors:?}");
    (digests, anchors)
}

/// Starts its inner tap late, as a descheduled capture thread does on a loaded
/// machine. The session measures each leg's first buffer on the host clock.
struct LateStart(Box<dyn AudioTap>, Duration);
impl AudioTap for LateStart {
    fn id(&self) -> &TapId {
        self.0.id()
    }
    fn format(&self) -> StreamFormat {
        self.0.format()
    }
    fn format_is_authoritative(&self) -> bool {
        self.0.format_is_authoritative()
    }
    fn start(
        &mut self,
        sink: Box<dyn fotw_audio::FrameSink>,
    ) -> Result<StreamFormat, fotw_audio::TapError> {
        std::thread::sleep(self.1);
        self.0.start(sink)
    }
    fn stop(&mut self) -> Result<(), fotw_audio::TapError> {
        self.0.stop()
    }
}

async fn record_with(
    control: SessionControl,
    expect_raw: bool,
    system_start_delay: Duration,
) -> BTreeMap<String, String> {
    // Unpaced for the byte comparison; real-time when the backend must run,
    // so capture timestamps follow the host clock processing is timed on.
    let (speed, seconds) = if expect_raw {
        (ReplaySpeed::Unpaced, 2)
    } else {
        (ReplaySpeed::Realtime, 8)
    };
    let root = tempfile::tempdir().unwrap();
    let outcome = session::run_with_control(
        root.path(),
        Box::new(LateStart(
            source(fixture(7, seconds), TapId::system_default(), speed),
            system_start_delay,
        )),
        Some(source(
            fixture(11, seconds),
            TapId::mic("fixture-mic"),
            speed,
        )),
        Transcription::Local(LocalLegs::for_session(
            Arc::new(Factory),
            "fixture",
            true,
            true,
        )),
        Duration::from_secs(seconds as u64 + 1),
        control,
    )
    .await
    .unwrap();
    if !expect_raw {
        eprintln!("capture warnings: {:?}", outcome.capture_warnings);
    }
    let mut digests = BTreeMap::new();
    for path in files(&outcome.dir) {
        let name = path
            .strip_prefix(&outcome.dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if name.contains("processing") {
            assert!(
                !expect_raw,
                "no processing evidence with the flag off: {name}"
            );
            digests.insert(name, "present".into());
            continue;
        }
        // Session identity, wall-clock times, lock files and coverage
        // timing legitimately differ between any two recordings.
        if name.ends_with(".json") || name.ends_with(".jsonl") || name.ends_with(".lock") {
            continue;
        }
        let digest = if let Some(source) = canonical(&name) {
            // Canonical speech audio: compare the PCM, not the identity header.
            let session = outcome.dir.file_name().unwrap().to_str().unwrap();
            let mut reader = ReplayReader::open(&outcome.dir, session, source).unwrap();
            if expect_raw {
                assert_eq!(reader.processing_id(), None, "{name} was processed");
            } else if source == ReplaySource::Mic {
                let snapshot = fotwd::failover::processing::validate(
                    &outcome.dir,
                    session,
                    source,
                    &mut reader,
                )
                .unwrap()
                .expect("processed microphone audio has evidence");
                eprintln!(
                    "processed {:?}: cleaned {} raw {}",
                    snapshot.descriptor, snapshot.cleaned_samples, snapshot.raw_samples
                );
                digests.insert("descriptor".into(), snapshot.descriptor.backend.clone());
            }
            let mut hash = Sha256::new();
            let first = reader.first_sample();
            let mut at = first;
            loop {
                let pcm = reader.read_from(at, 16_000).unwrap();
                if pcm.is_empty() {
                    break;
                }
                at += pcm.len() as u64;
                for sample in pcm {
                    hash.update(sample.to_le_bytes());
                }
            }
            digests.insert(format!("anchor:{name}"), first.to_string());
            format!("{}:{}", at - first, hex(hash.finalize()))
        } else {
            hex(Sha256::digest(std::fs::read(&path).unwrap()))
        };
        digests.insert(name, digest);
    }
    digests
}

/// Original archives of the default recording. These are integer conversions
/// of the generated input, so they are identical on every platform and pin a
/// build with the feature compiled in to what a build without it records.
/// (Canonical 16 kHz audio is resampled in floating point, so it is compared
/// within one build instead.)
const PINNED_ARCHIVES: &[(&str, &str)] = &[
    (
        "mic.pcm",
        "ed36b8dc70b8c41ac13af6035eb8704d8f54078e04607a1f749cb65ba74f7e1e",
    ),
    (
        "system.pcm",
        "8a1833f9df54af424aed89b81e020004c9dea4fed33e461890c1506525f8b706",
    ),
];

fn archives(recording: &BTreeMap<String, String>) -> Vec<(&str, &str)> {
    recording
        .iter()
        .filter(|(name, _)| name.ends_with(".pcm"))
        .map(|(name, digest)| (name.as_str(), digest.as_str()))
        .collect()
}

/// CI on a loaded macOS runner saw `system.stt16` anchored at 16 instead of 0
/// with identical PCM. The anchor is the host-clock gap between the legs' first
/// buffers (#86), so scheduling moves it in every build, flag or no flag. A
/// late system leg reproduces that deterministically; the recordings must
/// still compare equal, and the anchor must show the measured lateness.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_leg_moves_only_its_measured_anchor() {
    let (on_time, _) = record_anchored(SessionControl::new(), Duration::ZERO).await;
    let (late, anchors) = record_anchored(SessionControl::new(), Duration::from_millis(100)).await;
    assert_eq!(late, on_time);
    // The delay is on the system leg alone, and the anchor is the gap between
    // the legs, so whatever the microphone takes to start comes off it. 100 ms
    // leaves 70 for that before 30 ms (480 samples) is no longer certain.
    // Generous upper bound for scheduling.
    let system = anchors["system.stt16"];
    assert!((480..16_000).contains(&system), "{anchors:?}");
    assert_eq!(anchors["mic.stt16"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_recording_matches_the_pinned_archives() {
    let recording = record(SessionControl::new()).await;
    assert_eq!(archives(&recording), PINNED_ARCHIVES);
    assert!(recording.contains_key("mic.stt16") && recording.contains_key("system.stt16"));
}

#[cfg(feature = "experimental-aec")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flag_off_admission_records_exactly_the_default_bytes() {
    use fotwd::live_aec::experimental::{FLAG, LIBRARY, MODEL, admit};
    let baseline = record(SessionControl::new()).await;
    assert_eq!(archives(&baseline), PINNED_ARCHIVES);
    for flag in [None, Some("off"), Some("")] {
        let admission = admit(|key| match key {
            k if k == FLAG => flag.map(Into::into),
            // Never read: off must not touch these.
            k if k == LIBRARY => Some("/no/such/liblocalvqe.dylib".into()),
            k if k == MODEL => Some("/no/such/model.gguf".into()),
            _ => None,
        });
        assert!(admission.notice.is_none(), "{flag:?}");
        let mut control = SessionControl::new();
        control.processing = admission.processing;
        assert!(control.processing.is_none(), "{flag:?}");
        assert_eq!(record(control).await, baseline, "{flag:?}");
    }
}

/// With the flag on and the pinned assets supplied, the same recording admits
/// the backend and declares it in the canonical microphone audio. This proves
/// wiring only. File replay does not reproduce live reference alignment: on an
/// Apple M5 every interval here published raw (missing reference, reset,
/// worker busy), and so does a trivial identity backend in this fixture.
/// Cleaning quality is measured by `tools/aec-eval` instead.
#[cfg(feature = "experimental-aec")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicitly supplied trusted runtime and pinned model"]
async fn flag_on_with_supplied_assets_declares_processed_microphone_audio() {
    use fotwd::live_aec::experimental::{FLAG, LABEL, LIBRARY, LOCALVQE_V1_4, MODEL, admit};
    let library = std::env::var_os("FOTW_LOCALVQE_LIBRARY").expect("FOTW_LOCALVQE_LIBRARY");
    let model = std::env::var_os("FOTW_LOCALVQE_MODEL").expect("FOTW_LOCALVQE_MODEL");
    let admission = admit(|key| match key {
        k if k == FLAG => Some(LOCALVQE_V1_4.into()),
        k if k == LIBRARY => Some(library.clone()),
        k if k == MODEL => Some(model.clone()),
        _ => None,
    });
    assert_eq!(admission.notice.as_deref(), Some(LABEL));
    let mut control = SessionControl::new();
    control.processing = admission.processing;
    let recording = record_with(control, false, Duration::ZERO).await;
    assert!(
        recording.keys().any(|name| name.contains("processing")),
        "processing evidence: {recording:?}"
    );
    assert_eq!(
        recording.get("descriptor").map(String::as_str),
        Some("localvqe")
    );
}
