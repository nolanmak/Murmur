use super::*;
use fotw_audio::testing::{FakeTap, ManualClock, MockPlatform};
use fotw_audio::{
    AppInfo, BoxFuture, DeviceInfo, Permission, PermissionState, PlatformCaps, PlatformEvent,
    SampleFormat,
};
use std::sync::{Mutex, mpsc};
use tokio::sync::oneshot;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Stop,
    Open,
    Start,
}

struct Gate {
    phase: Phase,
    entered: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
    cleaned: oneshot::Sender<()>,
}

impl Gate {
    fn hold(self) -> oneshot::Sender<()> {
        let _ = self.entered.send(());
        let _ = self.release.recv();
        self.cleaned
    }
}

struct TestPlatform {
    base: MockPlatform,
    gate: Mutex<Option<Gate>>,
    opens: AtomicU64,
    replacement_starts: Arc<AtomicU64>,
}

impl AudioPlatform for TestPlatform {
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
    fn events(&self) -> mpsc::Receiver<PlatformEvent> {
        self.base.events()
    }
    fn open_system(&self, _: SystemScope, _: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        let initial = self.opens.fetch_add(1, Ordering::SeqCst) == 0;
        let gate = {
            let mut gate = self.gate.lock().unwrap();
            let holds_here = gate
                .as_ref()
                .is_some_and(|g| initial == (g.phase == Phase::Stop));
            holds_here.then(|| gate.take().unwrap())
        };
        let mut tap = TestTap {
            initial,
            gate,
            cleaned: None,
            replacement_starts: Arc::clone(&self.replacement_starts),
        };
        if tap.gate.as_ref().is_some_and(|g| g.phase == Phase::Open) {
            tap.hold();
        }
        Ok(Box::new(tap))
    }
    fn open_mic(&self, _: &DeviceId, _: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        Ok(Box::new(FakeTap::new(
            TapId::mic("default"),
            StreamFormat::new(48_000, 1, SampleFormat::F32),
        )))
    }
}

struct TestTap {
    initial: bool,
    gate: Option<Gate>,
    cleaned: Option<oneshot::Sender<()>>,
    replacement_starts: Arc<AtomicU64>,
}

impl TestTap {
    fn hold(&mut self) {
        self.cleaned = Some(self.gate.take().unwrap().hold());
    }
}

impl Drop for TestTap {
    fn drop(&mut self) {
        if let Some(cleaned) = self.cleaned.take() {
            let _ = cleaned.send(());
        }
    }
}

impl AudioTap for TestTap {
    fn id(&self) -> &TapId {
        static ID: std::sync::LazyLock<TapId> = std::sync::LazyLock::new(TapId::system_default);
        &ID
    }
    fn format(&self) -> StreamFormat {
        StreamFormat::new(48_000, 2, SampleFormat::F32)
    }
    fn format_is_authoritative(&self) -> bool {
        true
    }
    fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        if !self.initial {
            self.replacement_starts.fetch_add(1, Ordering::SeqCst);
        }
        if self.gate.as_ref().is_some_and(|g| g.phase == Phase::Start) {
            sink.on_frames(&[0.75; 8], CaptureTimestamp::new(0, 0), FrameFlags::empty());
            self.hold();
        }
        let sample = if self.initial { 0.25 } else { 0.75 };
        sink.on_frames(
            &[sample; 8],
            CaptureTimestamp::new(0, 0),
            FrameFlags::empty(),
        );
        if self.initial {
            sink.on_error(TapError::StreamFormatChanged);
        }
        Ok(self.format())
    }
    fn stop(&mut self) -> Result<(), TapError> {
        if self.gate.as_ref().is_some_and(|g| g.phase == Phase::Stop) {
            self.hold();
        }
        Ok(())
    }
}

async fn stop_during_recovery(phase: Phase) {
    let (entered, blocked) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let (cleaned, dropped) = oneshot::channel();
    let platform = Arc::new(TestPlatform {
        base: MockPlatform::macos_taps(),
        gate: Mutex::new(Some(Gate {
            phase,
            entered,
            release: held,
            cleaned,
        })),
        opens: AtomicU64::new(0),
        replacement_starts: Arc::default(),
    });
    let root = tempfile::tempdir().unwrap();
    let mut control = SessionControl::new();
    control.deadlines.join = Duration::from_secs(1);
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run_supervised(
                root.path(),
                platform.clone(),
                ManualClock::new(),
                Transcription::Disabled,
                Duration::from_secs(60),
                control.clone(),
            ),
            async {
                blocked.await.unwrap();
                control.stop.stop();
            }
        )
    })
    .await
    .expect("recording must return while native recovery is still held");

    let dir = root.path().join(control.ready.session_id().unwrap());
    let state = fotw_pipeline::wal::SessionState::read(&dir).unwrap();
    let pcm = std::fs::read(dir.join("system.pcm")).unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), dropped)
        .await
        .expect("native owner must clean up after release")
        .unwrap();

    let outcome = outcome.expect("Stop must finish with recovery still held");
    assert!(outcome.capture_lease.is_held());
    assert!(state.manifest.ended_at_ms.is_some());
    assert_eq!(outcome.system_samples, 8);
    assert_eq!(pcm.len(), 16);
    assert!(
        outcome
            .stt_errors
            .iter()
            .any(|warning| warning.contains("Stop interrupted recovery"))
    );
    assert_eq!(
        platform.replacement_starts.load(Ordering::SeqCst),
        u64::from(phase == Phase::Start)
    );
    assert_eq!(std::fs::read(dir.join("system.pcm")).unwrap(), pcm);
    if phase == Phase::Stop {
        assert_eq!(platform.opens.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn recovery_stop_cannot_hold_wal_finalization() {
    stop_during_recovery(Phase::Stop).await;
}

#[tokio::test]
async fn recovery_open_cannot_hold_wal_finalization() {
    stop_during_recovery(Phase::Open).await;
}

#[tokio::test]
async fn recovery_start_cannot_hold_wal_finalization() {
    stop_during_recovery(Phase::Start).await;
}
