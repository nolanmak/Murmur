//! Recording the microphone while system audio cannot start. Fake devices, a
//! manual clock and synthetic PCM only.
//!
//! The question and the first test for it came from heyoub's report on #121.
use fotw_audio::{
    AppInfo, AppRef, AudioPlatform, AudioTap, BoxFuture, CaptureTimestamp, CleanupState, DeviceId,
    DeviceInfo, FormatRequest, FrameFlags, FrameSink, Permission, PermissionState, PlatformCaps,
    PlatformEvent, SampleFormat, StreamFormat, SystemScope, TapError, TapId,
    testing::{ManualClock, MockPlatform},
};
use fotw_web::recorder::{CaptureDelivery, CaptureHealth};
use fotwd::{
    disclosure::Preflight,
    session::{self, SessionControl, SessionOutcome, Transcription},
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

type Sink = Arc<Mutex<Option<Box<dyn FrameSink>>>>;
type Failure = fn() -> TapError;

struct Tap {
    id: TapId,
    format: StreamFormat,
    sink: Sink,
    /// Delivered inside `start`, as a real device can.
    first: f32,
    fails: Option<Failure>,
}

impl AudioTap for Tap {
    fn id(&self) -> &TapId {
        &self.id
    }
    fn format(&self) -> StreamFormat {
        self.format
    }
    fn format_is_authoritative(&self) -> bool {
        true
    }
    fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        if self.first != 0.0 {
            sink.on_frames(
                &[self.first; 960],
                CaptureTimestamp::new(0, 0),
                FrameFlags::empty(),
            );
        }
        if let Some(fails) = self.fails {
            return Err(fails());
        }
        *self.sink.lock().unwrap() = Some(sink);
        Ok(self.format)
    }
    fn stop(&mut self) -> Result<(), TapError> {
        self.sink.lock().unwrap().take();
        Ok(())
    }
}

struct Devices {
    base: MockPlatform,
    clock: Arc<ManualClock>,
    mic: Sink,
    system: Sink,
    has_mic: bool,
    /// System audio works from this attempt on.
    works_from: usize,
    failure: Failure,
    /// Fail in `start`, after some samples, and not in `open_system`.
    in_start: bool,
    attempts: Mutex<Vec<(u64, SystemScope)>>,
}

impl Devices {
    fn new(works_from: usize, failure: Failure) -> Self {
        Self {
            base: MockPlatform::macos_taps(),
            clock: ManualClock::new(),
            mic: Sink::default(),
            system: Sink::default(),
            has_mic: true,
            works_from,
            failure,
            in_start: false,
            attempts: Mutex::default(),
        }
    }
    fn attempts(&self) -> usize {
        self.attempts.lock().unwrap().len()
    }
}

impl AudioPlatform for Devices {
    fn caps(&self) -> PlatformCaps {
        self.base.caps()
    }
    fn permission(&self, p: Permission) -> PermissionState {
        self.base.permission(p)
    }
    fn request_permission(&self, p: Permission) -> BoxFuture<'static, PermissionState> {
        self.base.request_permission(p)
    }
    fn mics(&self) -> Vec<DeviceInfo> {
        self.base.mics()
    }
    fn capturable_apps(&self) -> Vec<AppInfo> {
        self.base.capturable_apps()
    }
    fn events(&self) -> std::sync::mpsc::Receiver<PlatformEvent> {
        self.base.events()
    }
    fn open_mic(&self, _: &DeviceId, _: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        if !self.has_mic {
            return Err(TapError::platform("fixture has no microphone"));
        }
        Ok(Box::new(Tap {
            id: TapId::mic("default"),
            format: StreamFormat::new(16_000, 1, SampleFormat::F32),
            sink: self.mic.clone(),
            first: 0.0,
            fails: None,
        }))
    }
    fn open_system(
        &self,
        scope: SystemScope,
        _: FormatRequest,
    ) -> Result<Box<dyn AudioTap>, TapError> {
        let attempt = {
            let mut attempts = self.attempts.lock().unwrap();
            attempts.push((self.clock.now_ns(), scope));
            attempts.len()
        };
        let fails = (attempt < self.works_from).then_some(self.failure);
        if let Some(fails) = fails.filter(|_| !self.in_start) {
            return Err(fails());
        }
        Ok(Box::new(Tap {
            id: TapId::system_default(),
            format: StreamFormat::new(48_000, 1, SampleFormat::F32),
            sink: self.system.clone(),
            first: if fails.is_some() { -0.9 } else { 0.75 },
            fails,
        }))
    }
}

fn passing() -> TapError {
    TapError::platform("fixture system audio is not ready")
}

async fn until(what: &str, check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// Record for `ticks` tenths of a second, watching the health after each one.
async fn record(
    root: &Path,
    devices: &Arc<Devices>,
    control: SessionControl,
    ticks: usize,
    transcription: Transcription,
) -> (SessionOutcome, Vec<CaptureHealth>) {
    let driver = async {
        until("recording never started", || control.ready.is_ready()).await;
        let mut seen = vec![control.capture_health.snapshot().unwrap()];
        for _ in 0..ticks {
            devices.clock.advance(Duration::from_millis(100));
            devices.mic.lock().unwrap().as_mut().unwrap().on_frames(
                &[0.25; 1600],
                CaptureTimestamp::new(devices.clock.now_ns(), 0),
                FrameFlags::empty(),
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
            seen.push(control.capture_health.snapshot().unwrap());
        }
        if devices.works_from != usize::MAX {
            until("the warning stayed", || {
                !control.capture_health.snapshot().unwrap().microphone_only
            })
            .await;
            seen.push(control.capture_health.snapshot().unwrap());
        }
        control.stop.stop();
        seen
    };
    let (outcome, seen) = tokio::time::timeout(Duration::from_secs(120), async {
        tokio::join!(
            session::run_supervised(
                root,
                devices.clone(),
                devices.clock.clone(),
                transcription,
                Duration::from_secs(600),
                control.clone(),
            ),
            driver
        )
    })
    .await
    .expect("the recording must finish");
    (outcome.expect("the microphone records on its own"), seen)
}

fn samples(path: &Path) -> Vec<i16> {
    std::fs::read(path)
        .unwrap()
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// The one startup gap of the system track, in milliseconds.
fn system_gap(dir: &Path) -> (u64, u64) {
    let manifest = fotw_pipeline::wal::read_manifest(dir).unwrap();
    let [gap] = manifest.gaps.as_slice() else {
        panic!("{:?}", manifest.gaps);
    };
    assert_eq!(gap.reason, "system: initially-unavailable");
    (gap.start_ms, gap.end_ms)
}

#[tokio::test]
async fn the_microphone_records_alone_until_system_audio_starts() {
    for in_start in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let devices = Arc::new(Devices {
            in_start,
            ..Devices::new(2, passing)
        });
        let control = SessionControl {
            preflight: Some(Preflight {
                acknowledged_at_ms: Some(1234),
                meeting_days: Some(30),
            }),
            system_scope: SystemScope::AllExcept(vec![AppRef::BundleId("com.example.app".into())]),
            ..SessionControl::new()
        };
        let scope = control.system_scope.clone();
        let (outcome, seen) =
            record(root.path(), &devices, control, 200, Transcription::Disabled).await;

        // The warning is there from the first moment to the last, then goes.
        assert!(seen[0].microphone_only);
        assert_eq!(seen[0].system.state, CaptureDelivery::Recovering);
        let first_without = seen.iter().position(|h| !h.microphone_only).unwrap();
        assert!(
            first_without > 145,
            "warned until it worked: {first_without}"
        );
        assert!(seen[first_without..].iter().all(|h| !h.microphone_only));

        // Every microphone sample is there, and the system track lines up.
        assert_eq!(outcome.mic_samples, 200 * 1600);
        assert!(
            samples(&outcome.dir.join("mic.pcm"))
                .iter()
                .all(|s| *s > 7000)
        );
        let (from, to) = system_gap(&outcome.dir);
        assert_eq!(from, 0);
        assert!((15_000..=20_000).contains(&to), "{to}");
        let format = fotw_pipeline::wal::read_manifest(&outcome.dir)
            .unwrap()
            .system_format
            .unwrap();
        let system = samples(&outcome.dir.join("system.pcm"));
        let padded =
            (to * u64::from(format.sample_rate_hz) / 1000) as usize * usize::from(format.channels);
        assert!(system[..padded].iter().all(|s| *s == 0));
        assert!(system[padded..].iter().any(|s| *s > 20_000));
        assert!(
            system.iter().all(|s| *s > -20_000),
            "samples of the failed start must not be kept"
        );
        assert_eq!(outcome.system_buffers.total, 1);

        // The saved meeting says which part has only the microphone.
        let warnings = outcome.capture_warnings.unwrap().join("\n");
        assert!(
            warnings.contains("Only your microphone was recorded from 00:00 to 00:"),
            "{warnings}"
        );
        assert!(warnings.contains("Other people may be missing"));

        // Nothing that was agreed before the recording changes on a retry.
        let attempts = devices.attempts.lock().unwrap();
        assert!(attempts.iter().all(|(_, used)| *used == scope));
        let preflight = std::fs::read(outcome.dir.join("disclosure-preflight.json")).unwrap();
        let preflight: Preflight = serde_json::from_slice(&preflight).unwrap();
        assert_eq!(preflight.acknowledged_at_ms, Some(1234));
        assert_eq!(preflight.meeting_days, Some(30));
    }
}

#[tokio::test]
async fn system_audio_is_retried_for_the_whole_recording_and_the_warning_stays() {
    let root = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::new(usize::MAX, passing));
    let (outcome, seen) = record(
        root.path(),
        &devices,
        SessionControl::new(),
        2000,
        Transcription::Disabled,
    )
    .await;

    let times: Vec<_> = devices
        .attempts
        .lock()
        .unwrap()
        .iter()
        .map(|(at, _)| at / 1_000_000)
        .collect();
    assert!(times.len() >= 7, "200 seconds of trying: {times:?}");
    assert!(
        times.windows(2).all(|w| w[1] - w[0] >= 15_000),
        "a struggling device is not hammered: {times:?}"
    );
    assert!(seen.iter().all(|health| health.microphone_only));
    assert!(
        seen.iter()
            .all(|health| health.system.state == CaptureDelivery::Recovering),
        "it never says that it gave up"
    );

    assert_eq!(outcome.mic_samples, 2000 * 1600);
    assert_eq!(outcome.system_buffers.total, 0);
    assert_eq!(system_gap(&outcome.dir), (0, 200_000));
    let warnings = outcome.capture_warnings.unwrap().join("\n");
    assert!(
        warnings.contains("Only your microphone was recorded from 00:00 to 03:20"),
        "{warnings}"
    );
}

struct Quiet;
impl fotw_stt::RecognizerFactory for Quiet {
    fn model(&self) -> &str {
        "fixture"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn fotw_stt::Recognizer>, fotw_stt::SttError> {
        Ok(Box::new(Self))
    }
}
impl fotw_stt::Recognizer for Quiet {
    fn transcribe(&mut self, _: &[f32]) -> Result<Vec<fotw_stt::Recognized>, fotw_stt::SttError> {
        Ok(vec![])
    }
}

/// Transcription hears the same timeline on both sides, so words from system
/// audio that starts late are not stamped as if it had been there all along.
#[tokio::test(flavor = "multi_thread")]
async fn transcription_keeps_both_sources_on_one_timeline() {
    use fotw_pipeline::replay::{ReplayReader, ReplaySource};
    let root = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::new(2, passing));
    let legs = session::LocalLegs::for_session(Arc::new(Quiet), "fixture", true, true);
    let local = Transcription::Local(legs);
    let (outcome, _) = record(root.path(), &devices, SessionControl::new(), 200, local).await;
    assert!(
        outcome
            .stt_errors
            .iter()
            .all(|e| e.starts_with("Only your microphone")),
        "{:?}",
        outcome.stt_errors
    );
    let session = outcome.dir.file_name().unwrap().to_str().unwrap();
    let heard = |source| {
        let mut reader = ReplayReader::open(&outcome.dir, session, source).unwrap();
        let (first, end) = (reader.first_sample(), reader.saved_end().unwrap());
        assert_eq!(first, 0);
        let mut pcm = Vec::new();
        while (pcm.len() as u64) < end {
            pcm.extend(reader.read_from(pcm.len() as u64, 16_000).unwrap());
        }
        pcm
    };
    let mic = heard(ReplaySource::Mic);
    assert_eq!(mic.len(), 200 * 1600);
    let system = heard(ReplaySource::System);
    let starts = system.iter().position(|s| *s > 10_000).unwrap() as u64 / 16;
    let (_, gap_end) = system_gap(&outcome.dir);
    assert!(starts.abs_diff(gap_end) <= 5, "{starts} and {gap_end}");
}

#[tokio::test]
async fn start_still_fails_when_waiting_cannot_help() {
    let denied: Failure = || TapError::PermissionDenied("fixture".into());
    let cases: [(Failure, &str); 4] = [
        (denied, "System Settings"),
        (|| TapError::unsupported("fixture exclusion"), "exclusion"),
        (
            || TapError::Cleanup {
                state: CleanupState::Unconfirmed,
                message: "fixture".into(),
            },
            "Restart the app",
        ),
        (|| TapError::InvalidArgument("fixture".into()), "fixture"),
    ];
    for (failure, says) in cases {
        for in_start in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let devices = Arc::new(Devices {
                in_start,
                ..Devices::new(usize::MAX, failure)
            });
            let error = start(root.path(), &devices).await;
            assert!(error.contains(says), "{error}");
            assert_eq!(devices.attempts(), 1);
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }
}

#[tokio::test]
async fn start_fails_when_neither_source_works() {
    let root = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices {
        has_mic: false,
        ..Devices::new(usize::MAX, passing)
    });
    let error = start(root.path(), &devices).await;
    assert!(error.contains("Could not start the system tap"), "{error}");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

/// Start a recording that must be refused, and say why it was.
async fn start(root: &Path, devices: &Arc<Devices>) -> String {
    tokio::time::timeout(
        Duration::from_secs(5),
        session::run_supervised(
            root,
            devices.clone(),
            devices.clock.clone(),
            Transcription::Disabled,
            Duration::from_millis(200),
            SessionControl::new(),
        ),
    )
    .await
    .expect("Start must answer")
    .expect_err("Start must be refused")
}
