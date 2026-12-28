//! One hands-free turn against a fake microphone and a loopback engine.
use fotw_audio::{
    AudioTap, CaptureTimestamp, FrameFlags, FrameSink, SampleFormat, StreamFormat, TapError, TapId,
};
use fotw_stt::DeepgramEndpoint;
use futures_util::{SinkExt, StreamExt};
use murmur::{
    agent::{
        speaking,
        talk::{hear, wait_for_quiet},
    },
    capture::{CaptureProvider, InputPreparation, PreparedInput},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_tungstenite::tungstenite::Message;

/// Speaks for half a second, then stays quiet until it is stopped.
struct Mic {
    id: TapId,
    speech: bool,
    fault: bool,
    open: Arc<AtomicBool>,
    stops: Arc<AtomicUsize>,
}
impl AudioTap for Mic {
    fn id(&self) -> &TapId {
        &self.id
    }
    fn format(&self) -> StreamFormat {
        StreamFormat::new(48000, 1, SampleFormat::F32)
    }
    fn format_is_authoritative(&self) -> bool {
        true
    }
    fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        self.open.store(true, Ordering::SeqCst);
        let (open, speech, fault) = (self.open.clone(), self.speech, self.fault);
        let id = self.id.clone();
        std::thread::spawn(move || {
            for frame in 0.. {
                if !open.load(Ordering::SeqCst) {
                    return;
                }
                if fault && frame == 20 {
                    sink.on_error(TapError::DeviceInvalidated(id));
                    return;
                }
                let level = if speech && frame < 50 { 0.25 } else { 0.001 };
                sink.on_frames(
                    &[level; 480],
                    CaptureTimestamp::new(frame * 480, frame * 10_000_000),
                    FrameFlags::empty(),
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(self.format())
    }
    fn stop(&mut self) -> Result<(), TapError> {
        self.open.store(false, Ordering::SeqCst);
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Turn {
    result: Result<String, String>,
    open: Arc<AtomicBool>,
    stops: Arc<AtomicUsize>,
}

/// Runs `hear` as the command does. `end` sets the control after a delay.
fn turn(
    speech: bool,
    fault: bool,
    end: Option<(u64, u8)>,
    other: impl FnMut() -> bool + Send + 'static,
) -> Turn {
    let (port, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                port.send(listener.local_addr().unwrap().port()).unwrap();
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    if matches!(&message, Message::Text(t) if t.contains("CloseStream")) {
                        let _ = ws.send(Message::text(r#"{"type":"Results","is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":"Fixture speech."}]}}"#)).await;
                        let _ = ws
                            .send(Message::text(r#"{"type":"Metadata","duration":0.3}"#))
                            .await;
                        return;
                    }
                }
            });
    });
    let (open, stops) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let mic = Mic {
        id: TapId::mic("hands-free-fixture"),
        speech,
        fault,
        open: open.clone(),
        stops: stops.clone(),
    };
    let control = Arc::new(AtomicU8::new(0));
    if let Some((after, value)) = end {
        let control = control.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(after));
            control.store(value, Ordering::Release);
        });
    }
    let result = hear(
        InputPreparation::new(move || Ok(PreparedInput::new(Box::new(mic)))),
        CaptureProvider::Deepgram {
            key: "fixture".into(),
            endpoint: DeepgramEndpoint::loopback(ready.recv().unwrap()),
        },
        control,
        Default::default(),
        fotw_audio::device_change::DeviceChangeSignal::new(),
        other,
    );
    Turn {
        result,
        open,
        stops,
    }
}

impl Turn {
    /// The microphone's owner may acknowledge Stop just after the result.
    fn assert_released(&self) {
        let start = Instant::now();
        while self.stops.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(self.stops.load(Ordering::SeqCst), 1);
        assert!(!self.open.load(Ordering::SeqCst), "microphone left open");
    }
}

#[test]
fn quiet_after_speech_ends_the_turn_and_releases_the_microphone() {
    let turn = turn(true, false, None, || false);
    assert_eq!(turn.result.as_deref(), Ok("Fixture speech."));
    turn.assert_released();
}

#[test]
fn a_turn_that_another_murmur_voice_spoke_over_is_never_sent() {
    let mut frames = 0;
    let turn = turn(true, false, None, move || {
        frames += 1;
        frames == 3
    });
    assert_eq!(turn.result.as_deref(), Ok(""));
    turn.assert_released();
}

#[test]
fn a_capture_cut_off_before_the_end_of_speech_is_not_sent() {
    let turn = turn(true, false, Some((150, 1)), || false);
    assert_eq!(turn.result.as_deref(), Ok(""));
    turn.assert_released();
}

#[test]
fn quitting_and_a_microphone_fault_release_the_microphone() {
    let cancelled = turn(false, false, Some((150, 2)), || false);
    assert!(cancelled.result.as_ref().unwrap_err().contains("Cancelled"));
    cancelled.assert_released();
    let faulted = turn(true, true, None, || false);
    assert!(faulted.result.is_err());
    faulted.assert_released();
}

#[test]
fn listening_waits_for_other_speech_to_stay_quiet() {
    let start = Instant::now();
    let mut polls = 0;
    // Speaks, pauses for less than the settling time, and speaks again.
    assert!(wait_for_quiet(
        || {
            polls += 1;
            polls < 4 || polls == 6
        },
        || false,
        Duration::from_millis(200),
    ));
    assert!(polls > 6 && start.elapsed() >= Duration::from_millis(400));
    assert!(!wait_for_quiet(|| true, || true, Duration::ZERO));
}

#[test]
fn speech_in_another_process_is_seen_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speaking.lock");
    let mut probe = speaking::Probe::open(&path).unwrap();
    assert!(!probe.active());
    // A lock belongs to its open file, so this stands in for a process.
    let first = speaking::mark(&path).unwrap();
    let second = speaking::mark(&path).unwrap();
    assert!(probe.active());
    drop(first);
    assert!(probe.active());
    drop(second);
    assert!(!probe.active());
}
