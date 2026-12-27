//! A real cloud handshake, durable canonical audio, and a fake local model.
use fotw_stt::{
    DeepgramEndpoint, DeepgramStreamConfig, Recognized, Recognizer, RecognizerFactory, Source,
    StreamEvent, SttError,
};
use fotwd::failover::coverage::{CoverageJournal, SwitchReason};
use fotwd::failover::stream::{Event, FailoverConfig, FailoverStream};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Factory;
struct Model;
struct ReadyOnceFactory(std::sync::atomic::AtomicBool);
impl RecognizerFactory for ReadyOnceFactory {
    fn model(&self) -> &str {
        "fixture-local"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        if self.0.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(SttError::new(
                fotw_stt::SttErrorClass::Server,
                "fixture",
                "another native state cannot be allocated",
            ));
        }
        Ok(Box::new(Model))
    }
}
impl RecognizerFactory for Factory {
    fn model(&self) -> &str {
        "fixture-local"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(Model))
    }
}
impl Recognizer for Model {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
        Ok(vec![Recognized {
            start_ms: 0,
            end_ms: pcm.len() as u64 / 16,
            text: "yes yes please".into(),
        }])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_second_local_state_refuses_admission_before_any_cloud_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let factory: Arc<dyn RecognizerFactory> =
        Arc::new(ReadyOnceFactory(std::sync::atomic::AtomicBool::new(false)));
    let config = |source| {
        FailoverConfig::new(
            DeepgramStreamConfig::new(
                "fixture-not-a-key",
                fotw_stt::deepgram::DeepgramConfig::new("placeholder", source),
            )
            .with_endpoint(DeepgramEndpoint::loopback(port)),
            Arc::clone(&factory),
        )
    };
    assert!(
        fotwd::session::FailoverLegs::prepare(config(Source::System), Some(config(Source::Mic)))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_pump_recovers_both_tracks_without_losing_original_capture_formats() {
    use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
    use fotw_audio::{AudioTap, SampleFormat, StreamFormat, TapId};
    use fotw_pipeline::replay::{ReplayReader, ReplaySource};
    use fotwd::session::{self, FailoverLegs, Transcription};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepts = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(request.len() < 8_192);
            }
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let config = |source| {
        let cloud = DeepgramStreamConfig::new(
            "fixture-not-a-key",
            fotw_stt::deepgram::DeepgramConfig::new("placeholder", source),
        )
        .with_endpoint(DeepgramEndpoint::loopback(port));
        FailoverConfig::new(cloud, Arc::new(Factory))
    };
    let legs = FailoverLegs::prepare(config(Source::System), Some(config(Source::Mic)))
        .await
        .unwrap();
    // Preparing local states must not open either cloud connection.
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
    fn tap(rate: u32, channels: u16, source: Source) -> Box<dyn AudioTap> {
        let samples = (0..rate * 2)
            .flat_map(|i| {
                let amplitude = if (i / (rate / 20)).is_multiple_of(2) {
                    0.1
                } else {
                    0.6
                };
                let value =
                    (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * amplitude;
                std::iter::repeat_n(value, channels as usize)
            })
            .collect();
        let id = match source {
            Source::System => TapId::system_default(),
            Source::Mic => TapId::mic("fixture-mic"),
        };
        Box::new(FileAudioSource::from_wav(
            id,
            fotw_audio::wav::WavData {
                format: StreamFormat::new(rate, channels, SampleFormat::I16),
                samples,
            },
            ReplaySpeed::Realtime,
        ))
    }
    let root = tempfile::tempdir().unwrap();
    let control = session::SessionControl::new();
    let speech = control.speech.clone();
    let outcome = session::run_with_control(
        root.path(),
        tap(48_000, 2, Source::System),
        Some(tap(44_100, 1, Source::Mic)),
        Transcription::Failover(Box::new(legs)),
        Duration::from_millis(1_200),
        control,
    )
    .await
    .unwrap();
    server.await.unwrap();
    let state = fotw_pipeline::wal::SessionState::read(&outcome.dir).unwrap();
    assert!(state.is_finalized());
    assert_eq!(
        state.manifest.system_format,
        Some(fotw_pipeline::wal::TrackFormat::new(48_000, 2))
    );
    assert_eq!(
        state.manifest.mic_format,
        Some(fotw_pipeline::wal::TrackFormat::new(44_100, 1))
    );
    assert_eq!(
        std::fs::metadata(outcome.dir.join("system.pcm"))
            .unwrap()
            .len(),
        outcome.system_samples * 2
    );
    assert_eq!(
        std::fs::metadata(outcome.dir.join("mic.pcm"))
            .unwrap()
            .len(),
        outcome.mic_samples * 2
    );
    assert!(outcome.system_samples > 48_000);
    assert!(outcome.mic_samples > 22_050);
    let status = speech.snapshot();
    assert_eq!(status.len(), 2, "actual source engines were not published");
    for source in &status {
        assert_eq!(source.provider, fotw_stt::local::PROVIDER);
        assert_eq!(source.model, "fixture-local");
        assert_eq!(source.switch_reason.as_deref(), Some("auth"));
        assert_eq!(source.from_provider.as_deref(), Some("deepgram"));
        assert_eq!(source.state, fotw_web::recorder::SpeechState::Complete);
        assert_eq!(source.pending_audio_ms, Some(0));
        assert_eq!(source.worker_running, Some(false));
        assert_eq!(source.diarization_supported, Some(false));
    }
    let session_id = outcome.dir.file_name().unwrap().to_str().unwrap();
    for (source, replay_source) in [
        (Source::System, ReplaySource::System),
        (Source::Mic, ReplaySource::Mic),
    ] {
        let finals: Vec<_> = outcome
            .segments
            .iter()
            .filter(|segment| segment.source == source)
            .collect();
        assert!(
            !finals.is_empty(),
            "no local result for {source:?}: {:?}",
            outcome.stt_errors
        );
        assert!(
            finals
                .iter()
                .all(|s| s.provider == fotw_stt::local::PROVIDER)
        );
        let mut reader = ReplayReader::open(&outcome.dir, session_id, replay_source).unwrap();
        assert!(reader.is_complete().unwrap());
        let mut cursor = reader.first_sample();
        let mut canonical = Vec::new();
        loop {
            let chunk = reader.read_from(cursor, 16_000).unwrap();
            if chunk.is_empty() {
                break;
            }
            cursor += chunk.len() as u64;
            canonical.extend(chunk);
        }
        assert!(
            canonical
                .iter()
                .filter(|sample| sample.unsigned_abs() > 10)
                .count()
                * 10
                > canonical.len() * 8,
            "{source:?} canonical replay replaced original speech with echo-gate silence"
        );
        let journal = CoverageJournal::open(&outcome.dir, session_id, source).unwrap();
        assert_eq!(journal.current_epoch().reason, Some(SwitchReason::Auth));
        assert!(
            finals
                .iter()
                .all(|segment| segment.session_id == session_id)
        );
    }
    let mut db =
        fotw_store::Db::open_in_memory(&fotw_store::DbKey::from_bytes([0x28; 32])).unwrap();
    let meeting = fotwd::persist::persist_session(&mut db, &outcome, "Synthetic handoff").unwrap();
    let saved = db.export_meeting(&meeting).unwrap();
    assert_eq!(
        saved.speech_epochs.len(),
        4,
        "both source/provider histories must survive persistence"
    );
    assert!(!saved.speech_receipts.is_empty());
    assert_eq!(saved.segments.len(), outcome.segments.len());
    assert!(
        outcome
            .segments
            .iter()
            .all(|s| saved.segments.iter().any(|row| row.id == s.id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_handoff_replays_more_than_thirty_seconds_and_preserves_the_session_clock() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            socket.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() < 8_192);
        }
        gate.notified().await;
        socket
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let cloud = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port))
    .with_session_offset_ms(137);
    let mut config = FailoverConfig::new(
        cloud,
        Arc::new(ReadyOnceFactory(std::sync::atomic::AtomicBool::new(false))),
    );
    config.limits.speech_samples_without_final = 90 * 16_000;
    config.local_revision = Some("fixture-local-checksum".into());
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) = FailoverStream::open(dir.path(), config).await.unwrap();
    let header: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(dir.path().join("system.stt-coverage.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        header["header"]["fallback"]["engine"]["model"],
        "fixture-local"
    );
    assert_eq!(
        header["header"]["fallback"]["engine"]["revision"],
        "fixture-local-checksum"
    );
    assert_eq!(header["header"]["fallback"]["language"], "en");
    let pcm: Vec<i16> = (0..73 * 16_000)
        .map(|n| if (n / 480) % 2 == 0 { 1_000 } else { 8_000 })
        .collect();
    stream.write(&pcm).unwrap();
    release.notify_one();
    let mut finals = Vec::new();
    let switched = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                Event::ProviderSwitch(epoch) => break epoch,
                Event::Transcript(StreamEvent::Final(segment)) => finals.push(segment),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(switched.reason, Some(SwitchReason::Auth));
    assert_eq!(switched.from_sample, 137 * 16);
    assert!(stream.finish().await, "{:?}", stream.status());
    while let Ok(event) = events.try_recv() {
        if let Event::Transcript(StreamEvent::Final(segment)) = event {
            finals.push(segment);
        }
    }
    assert!(!finals.is_empty());
    assert_eq!(finals[0].start_ms, 137);
    assert_eq!(finals.last().unwrap().end_ms, 137 + 73_000);
    assert!(
        finals
            .iter()
            .all(|s| s.provider == fotw_stt::local::PROVIDER)
    );
    assert_eq!(
        stream.status().committed_sample,
        137 * 16 + pcm.len() as u64
    );
    assert!(
        fotw_pipeline::replay::ReplayReader::open(
            dir.path(),
            "s",
            fotw_pipeline::replay::ReplaySource::System
        )
        .unwrap()
        .is_complete()
        .unwrap()
    );
    server.await.unwrap();
    drop(stream);
    let recovered = CoverageJournal::open(dir.path(), "s", Source::System).unwrap();
    assert_eq!(recovered.committed_through(), 137 * 16 + pcm.len() as u64);
    assert_eq!(
        recovered.commits().iter().flat_map(|c| &c.segments).count(),
        finals.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_after_a_cloud_final_marks_the_ten_minute_boundary_and_recovers_the_tail() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let disconnect = Arc::new(tokio::sync::Notify::new());
    let gate = disconnect.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut samples = 0;
        while samples < 16_000 {
            if let Message::Binary(bytes) = socket.next().await.unwrap().unwrap() {
                samples += bytes.len() / 2;
            }
        }
        socket
            .send(Message::Text(
                r#"{
            "type":"Results","start":0,"duration":1,"is_final":true,"speech_final":true,
            "channel":{"alternatives":[{"transcript":"cloud words","confidence":0.9,"words":[
                {"word":"cloud","start":0,"end":0.5,"confidence":0.9},
                {"word":"words","start":0.5,"end":1,"confidence":0.9}
            ]}]}
        }"#
                .into(),
            ))
            .await
            .unwrap();
        gate.notified().await;
        drop(socket);

        let (mut retry, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            retry.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() < 8_192);
        }
        retry
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    let cloud = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port))
    .with_session_offset_ms(599_000)
    .with_backoff(fotw_stt::BackoffPolicy::fast());
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) =
        FailoverStream::open(dir.path(), FailoverConfig::new(cloud, Arc::new(Factory)))
            .await
            .unwrap();
    wait_open(&mut events).await;
    let pcm: Vec<i16> = (0..16_000)
        .map(|n| if (n / 480) % 2 == 0 { 1_000 } else { 8_000 })
        .collect();
    stream.write(&pcm).unwrap();
    let cloud_final = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                Event::Transcript(StreamEvent::Final(segment)) => break segment,
                Event::ProviderSwitch(epoch) => {
                    panic!("switched before the cloud final: {epoch:?}")
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (cloud_final.start_ms, cloud_final.end_ms),
        (599_000, 600_000)
    );
    assert_eq!(cloud_final.text, "cloud words");

    stream.write(&pcm).unwrap();
    disconnect.notify_one();
    let marker = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                Event::ProviderSwitch(epoch) => break epoch,
                Event::Transcript(StreamEvent::Final(segment)) => {
                    panic!("final before marker: {segment:?}")
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(marker.reason, Some(SwitchReason::Auth));
    assert_eq!(marker.from_sample, 600_000 * 16);
    assert_eq!(stream.status().from_provider.as_deref(), Some("deepgram"));
    assert!(stream.finish().await, "{:?}", stream.status());
    assert_eq!(stream.status().committed_sample, 601_000 * 16);
    let local_finals: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            Event::Transcript(StreamEvent::Final(segment)) => Some(segment),
            Event::ProviderSwitch(epoch) => panic!("unexpected second switch: {epoch:?}"),
            _ => None,
        })
        .collect();
    assert_eq!(local_finals.first().unwrap().start_ms, cloud_final.end_ms);
    assert_eq!(local_finals.last().unwrap().end_ms, 601_000);
    server.await.unwrap();
    drop(stream);
    let journal = CoverageJournal::open(dir.path(), "s", Source::System).unwrap();
    assert_eq!(journal.current_epoch(), &marker);
    assert_eq!(journal.commits()[0].segments[0].id, cloud_final.id);
}

struct BlockingFactory {
    release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    entered: Arc<std::sync::atomic::AtomicBool>,
}
struct BlockingModel(BlockingFactory);
struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
}
impl RecognizerFactory for BlockingFactory {
    fn model(&self) -> &str {
        "blocked-fixture"
    }
    fn language(&self) -> Option<&str> {
        None
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(BlockingModel(BlockingFactory {
            release: self.release.clone(),
            entered: self.entered.clone(),
        })))
    }
}
impl Recognizer for BlockingModel {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
        self.0
            .entered
            .store(true, std::sync::atomic::Ordering::Release);
        let (lock, wake) = &*self.0.release;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = wake.wait(released).unwrap();
        }
        Ok(vec![Recognized {
            start_ms: 0,
            end_ms: pcm.len() as u64 / 16,
            text: "must not publish after Stop".into(),
        }])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_is_bounded_and_fences_a_native_result_that_returns_after_its_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            socket.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() < 8_192);
        }
        socket
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cloud = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port));
    let mut config = FailoverConfig::new(
        cloud,
        Arc::new(BlockingFactory {
            release: release.clone(),
            entered: entered.clone(),
        }),
    );
    config.endpoint.hard_max_ms = 270;
    config.stop_timeout = Duration::from_millis(40);
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) = FailoverStream::open(dir.path(), config).await.unwrap();
    let pcm: Vec<i16> = (0..16_000)
        .map(|n| if (n / 480) % 2 == 0 { 1_000 } else { 8_000 })
        .collect();
    stream.write(&pcm).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(1), stream.finish())
        .await
        .unwrap();
    // Always release the owned fake native operation, including assertion failures.
    let pending = stream.status().worker_running;
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    assert!(!completed);
    assert!(pending);
    assert!(stream.write(&[1]).is_err());
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.status().worker_running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let mut closed = 0;
    while let Ok(event) = events.try_recv() {
        match event {
            Event::Transcript(StreamEvent::Final(segment)) => {
                panic!("late final escaped: {}", segment.text)
            }
            Event::Transcript(StreamEvent::State(fotw_stt::StreamState::Closed)) => closed += 1,
            _ => {}
        }
    }
    assert_eq!(closed, 1);
    server.await.unwrap();
    drop(stream);
    let pending = CoverageJournal::open(dir.path(), "s", Source::System).unwrap();
    assert_eq!(pending.committed_through(), 0);
    assert!(
        !fotw_pipeline::replay::ReplayReader::open(
            dir.path(),
            "s",
            fotw_pipeline::replay::ReplaySource::System
        )
        .unwrap()
        .is_complete()
        .unwrap()
    );
}

async fn silent_provider() -> (
    DeepgramStreamConfig,
    Arc<std::sync::atomic::AtomicU64>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let observed = received.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        while let Some(Ok(message)) = socket.next().await {
            if let tokio_tungstenite::tungstenite::Message::Binary(bytes) = message {
                observed.fetch_add(
                    (bytes.len() / 2) as u64,
                    std::sync::atomic::Ordering::Release,
                );
            }
        }
    });
    let config = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port));
    (config, received, server)
}

async fn wait_open(events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                Event::Transcript(StreamEvent::State(fotw_stt::StreamState::Open)) => break,
                Event::ProviderSwitch(epoch) => panic!("switched before fixture opened: {epoch:?}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_audio_processing_requires_tagged_input_and_replays_exact_saved_pcm() {
    use fotw_pipeline::{
        aec::{Output, OutputKind},
        replay::{ReplayReader, ReplaySource},
        resample::Downmixer,
    };
    use fotwd::failover::processing::{Descriptor, validate};
    let (cloud, _, server) = silent_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = FailoverConfig::new(cloud, Arc::new(Factory));
    config.processing = Some(Descriptor {
        backend: "fixture-aec".into(),
        version: "1.0".into(),
        profile: "profile-v1".into(),
    });
    config.cloud_settle = Duration::ZERO;
    let (stream, mut events) = FailoverStream::open(dir.path(), config).await.unwrap();
    wait_open(&mut events).await;
    assert!(
        stream.write(&[100; 160]).is_err(),
        "untagged input cannot enter a declared processed source"
    );
    let output = Output {
        epoch: 1,
        start_sample: 0,
        samples: vec![0.125; 160],
        kind: OutputKind::Cleaned,
    };
    stream.write_processed(&output).unwrap();
    assert!(
        stream.write_processed(&output).is_err(),
        "duplicate source positions cannot append twice"
    );
    let mut reader = ReplayReader::open(dir.path(), "s", ReplaySource::System).unwrap();
    let saved = validate(dir.path(), "s", ReplaySource::System, &mut reader)
        .unwrap()
        .unwrap();
    assert_eq!((saved.end_sample, saved.cleaned_samples), (160, 160));
    assert_eq!(
        reader.read_from(0, 160).unwrap(),
        Downmixer::to_i16(&output.samples)
    );
    assert!(stream.finish().await, "{:?}", stream.status());
    drop(stream);
    server.await.unwrap();
    let request = || fotwd::failover::stream::LocalResumeConfig {
        session_id: "s".into(),
        source: Source::System,
        local: Arc::new(Factory),
        revision: None,
        stop_timeout: Duration::from_secs(2),
    };
    let (restarted, _) = FailoverStream::resume_local(dir.path(), request())
        .await
        .unwrap();
    assert!(restarted.finish().await);
    drop(restarted);
    let processing = dir.path().join("system.stt-processing.jsonl");
    let text = std::fs::read_to_string(&processing).unwrap();
    let mut lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    lines[1]["pcm_sha256"] = serde_json::Value::String("0".repeat(64));
    let edited = lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    std::fs::write(&processing, &edited).unwrap();
    let canonical = std::fs::read(dir.path().join("system.stt16")).unwrap();
    let coverage = std::fs::read(dir.path().join("system.stt-coverage.jsonl")).unwrap();
    assert!(
        FailoverStream::resume_local(dir.path(), request())
            .await
            .is_err(),
        "restart cannot trust audio whose processing digest differs"
    );
    assert_eq!(std::fs::read_to_string(&processing).unwrap(), edited);
    assert_eq!(
        std::fs::read(dir.path().join("system.stt16")).unwrap(),
        canonical
    );
    assert_eq!(
        std::fs::read(dir.path().join("system.stt-coverage.jsonl")).unwrap(),
        coverage
    );
    std::fs::remove_file(processing).unwrap();
    assert!(
        FailoverStream::resume_local(dir.path(), request())
            .await
            .is_err(),
        "missing processing evidence cannot silently turn a processed source into legacy input"
    );
}

struct FixtureAec;
impl fotw_pipeline::aec::Backend for FixtureAec {
    type Error = ();
    fn frame_samples(&self) -> usize {
        160
    }
    fn delay_samples(&self) -> usize {
        0
    }
    fn analyze_render(&mut self, _: &[f32]) -> Result<(), ()> {
        Ok(())
    }
    fn process_capture(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), ()> {
        for (a, b) in output.iter_mut().zip(input) {
            *a = *b * 0.5;
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<(), ()> {
        Ok(())
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_output_roundtrips_through_durable_stream_without_changing_original_wal() {
    use fotw_pipeline::{
        aec::Config as AdapterConfig,
        aec_worker::{Config, Worker},
        replay::{ReplayReader, ReplaySource},
        resample::Downmixer,
        wal::{SessionWal, TrackFormat},
    };
    use fotwd::failover::processing::{Descriptor, validate};
    let root = tempfile::tempdir().unwrap();
    let mut wal =
        SessionWal::create_with_formats(root.path(), TrackFormat::new(16000, 1), None).unwrap();
    let session = wal.manifest().id.clone();
    let dir = wal.dir().to_path_buf();
    let original = [vec![0.25; 320], vec![0.75; 160]].concat();
    wal.write_system(&original).unwrap();
    wal.flush().unwrap();
    let raw_before = std::fs::read(dir.join("system.pcm")).unwrap();
    let (mut cloud, _, server) = silent_provider().await;
    cloud.normalizer.session_id = session.clone();
    let mut config = FailoverConfig::new(cloud, Arc::new(Factory));
    config.processing = Some(Descriptor {
        backend: "fixture-aec".into(),
        version: "1.0".into(),
        profile: "half-gain-v1".into(),
    });
    config.cloud_settle = Duration::ZERO;
    let (stream, mut events) = FailoverStream::open(&dir, config).await.unwrap();
    wait_open(&mut events).await;
    let mut worker = Worker::new(
        FixtureAec,
        Config {
            adapter: AdapterConfig {
                frame_samples: 160,
                delay_samples: 0,
                max_wait_samples: 320,
                max_reference_samples: 640,
            },
            queued_blocks: 2,
            block_samples: 320,
            pending_samples: 640,
            deadline_ms: 1000,
        },
        1,
        0,
    )
    .unwrap();
    let mut output = Vec::new();
    worker
        .submit(1, 0, &original[..320], Some(&[0.1; 320]), 0, &mut output)
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while worker.pending_samples() > 0 {
        worker.poll(0, &mut output).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    worker
        .submit(1, 320, &original[320..], None, 0, &mut output)
        .unwrap();
    worker.finish(0, &mut output).unwrap();
    while worker.status().is_running() || worker.pending_samples() > 0 {
        worker.poll(0, &mut output).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    for block in &output {
        stream.write_processed(block).unwrap();
    }
    assert!(stream.finish().await, "{:?}", stream.status());
    let mut reader = ReplayReader::open(&dir, &session, ReplaySource::System).unwrap();
    let saved = validate(&dir, &session, ReplaySource::System, &mut reader)
        .unwrap()
        .unwrap();
    assert_eq!(
        (saved.end_sample, saved.cleaned_samples, saved.raw_samples),
        (480, 320, 160)
    );
    let expected = Downmixer::to_i16(&[vec![0.125; 320], vec![0.75; 160]].concat());
    assert_eq!(reader.read_from(0, 480).unwrap(), expected);
    assert_eq!(std::fs::read(dir.join("system.pcm")).unwrap(), raw_before);
    assert_eq!(
        raw_before,
        Downmixer::to_i16(&original)
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>()
    );
    drop(stream);
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_provider_without_finals_demotes_for_speech_and_replays_the_whole_pending_interval()
 {
    let (cloud, _, server) = silent_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) =
        FailoverStream::open(dir.path(), FailoverConfig::new(cloud, Arc::new(Factory)))
            .await
            .unwrap();
    wait_open(&mut events).await;
    let pcm: Vec<i16> = (0..73 * 16_000)
        .map(|n| if (n / 480) % 2 == 0 { 1_000 } else { 8_000 })
        .collect();
    stream.write(&pcm).unwrap();
    let epoch = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::ProviderSwitch(epoch) = events.recv().await.unwrap() {
                break epoch;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(epoch.reason, Some(SwitchReason::SpeechStall));
    assert_eq!(epoch.from_sample, 0);
    assert!(stream.finish().await, "{:?}", stream.status());
    assert_eq!(stream.status().committed_sample, pcm.len() as u64);
    assert_eq!(stream.status().lag_samples, 0);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_minute_of_silence_stays_on_cloud_and_stop_accounts_for_the_quiet_tail() {
    let (cloud, received, server) = silent_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) =
        FailoverStream::open(dir.path(), FailoverConfig::new(cloud, Arc::new(Factory)))
            .await
            .unwrap();
    wait_open(&mut events).await;
    stream.write(&vec![0; 60 * 16_000]).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while received.load(std::sync::atomic::Ordering::Acquire) < 60 * 16_000 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(stream.status().phase, fotwd::failover::stream::Phase::Cloud);
    assert!(stream.finish().await, "{:?}", stream.status());
    assert_eq!(stream.status().committed_sample, 60 * 16_000);
    while let Ok(event) = events.try_recv() {
        match event {
            Event::Transcript(StreamEvent::Final(segment)) => {
                panic!("silence produced text: {}", segment.text)
            }
            Event::ProviderSwitch(epoch) => {
                assert_eq!(epoch.reason, Some(SwitchReason::FinishingTail))
            }
            _ => {}
        }
    }
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

/// Opt-in installed-model smoke. Only the checksum-verified public JFK fixture
/// is accepted; this never opens a capture device or a paid provider connection.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires cached public small.en weights and checksum-verified JFK WAV"]
async fn installed_whisper_recovers_a_public_clip_after_reconnect_budget_exhaustion() {
    use sha2::{Digest, Sha256};
    let model = std::path::PathBuf::from(
        std::env::var_os("FOTW_NATIVE_HANDOFF_MODEL").expect("set FOTW_NATIVE_HANDOFF_MODEL"),
    );
    let wav = std::path::PathBuf::from(
        std::env::var_os("FOTW_NATIVE_HANDOFF_WAV").expect("set FOTW_NATIVE_HANDOFF_WAV"),
    );
    let checked_model = model.clone();
    tokio::task::spawn_blocking(move || {
        let known = fotwd::stt::verify_model(&checked_model)
            .unwrap()
            .expect("only published known weights are allowed");
        assert_eq!(known.name, "small.en");
    })
    .await
    .unwrap();
    let bytes = std::fs::read(wav).unwrap();
    assert_eq!(
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
        "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e",
        "this smoke accepts only the public JFK fixture, never user audio"
    );
    let mut offset = 12;
    let pcm = loop {
        let length = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        if &bytes[offset..offset + 4] == b"data" {
            break bytes[start..start + length]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>();
        }
        offset = start + length + length % 2;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            // initial failure plus three failed reconnect cycles.
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(request.len() < 8_192);
            }
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let cloud = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port))
    .with_backoff(fotw_stt::BackoffPolicy::fast());
    let engine = Arc::new(fotw_stt::WhisperEngine::new(model, Some("en".into())));
    let mut config = FailoverConfig::new(cloud, engine.clone());
    config.local_revision =
        Some("sha256:c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d".into());
    let dir = tempfile::tempdir().unwrap();
    let began = std::time::Instant::now();
    let (stream, mut events) = FailoverStream::open(dir.path(), config).await.unwrap();
    stream.write(&pcm).unwrap();
    let mut finals = Vec::new();
    let epoch = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                Event::ProviderSwitch(epoch) => break epoch,
                Event::Transcript(StreamEvent::Final(segment)) => finals.push(segment),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(epoch.reason, Some(SwitchReason::TransportBudget));
    assert!(stream.finish().await, "{:?}", stream.status());
    let telemetry = stream.status_reader().read();
    assert_eq!(telemetry.phase, fotwd::failover::stream::Phase::Complete);
    assert_eq!(telemetry.epoch.engine.model, "small.en");
    assert!(!telemetry.worker_running);

    while let Ok(event) = events.try_recv() {
        if let Event::Transcript(StreamEvent::Final(segment)) = event {
            finals.push(segment);
        }
    }
    let transcript = finals
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        transcript.to_ascii_lowercase().contains("country"),
        "{transcript}"
    );
    assert_eq!(stream.status().committed_sample, pcm.len() as u64);
    assert_eq!(stream.status().lag_samples, 0);
    eprintln!(
        "{}",
        serde_json::json!({"fixture":"public-jfk-sha256-verified", "elapsed_ms":began.elapsed().as_millis(),
        "reason":epoch.reason, "model":epoch.engine.model, "revision":epoch.engine.revision,
        "samples":pcm.len(), "transcript":transcript})
    );
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    // Reopen a separately persisted pre-demotion source using only its saved
    // local plan and the verified installed model. No cloud transport exists.
    let plan = CoverageJournal::snapshot(dir.path(), "s", Source::System)
        .unwrap()
        .fallback
        .unwrap();
    let pending = tempfile::tempdir().unwrap();
    let mut writer = fotw_pipeline::replay::ReplayWriter::create(
        pending.path(),
        "native-restart",
        fotw_pipeline::replay::ReplaySource::System,
        0,
    )
    .unwrap();
    writer.append(&pcm).unwrap();
    writer.sync().unwrap();
    drop(writer);
    let journal = CoverageJournal::create_with_fallback(
        pending.path(),
        "native-restart",
        Source::System,
        fotwd::failover::coverage::EngineDescriptor {
            provider: "deepgram".into(),
            model: "nova-3".into(),
            revision: None,
            capabilities: fotw_stt::SttCapabilities::deepgram(),
        },
        Some(plan.clone()),
    )
    .unwrap();
    drop(journal);
    let began = std::time::Instant::now();
    let (recovered, mut events) = FailoverStream::resume_local(
        pending.path(),
        fotwd::failover::stream::LocalResumeConfig {
            session_id: "native-restart".into(),
            source: Source::System,
            local: engine,
            revision: plan.engine.revision,
            stop_timeout: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();
    assert!(recovered.finish().await, "{:?}", recovered.status());
    let mut text = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Transcript(StreamEvent::Final(segment)) = event {
            text.push(segment.text);
        }
    }
    let transcript = text.join(" ");
    assert!(
        transcript.to_ascii_lowercase().contains("country"),
        "{transcript}"
    );
    assert_eq!(recovered.status().committed_sample, pcm.len() as u64);
    assert_eq!(
        recovered.status().epoch.reason,
        Some(SwitchReason::ResumePending)
    );
    eprintln!(
        "{}",
        serde_json::json!({"fixture":"public-jfk-sha256-verified","mode":"local-restart","elapsed_ms":began.elapsed().as_millis(),"samples":pcm.len(),"transcript":transcript})
    );
}

struct PendingFixture {
    _root: tempfile::TempDir,
    dir: std::path::PathBuf,
    session: String,
    anchor: u64,
    end: u64,
    outcome: fotwd::SessionOutcome,
}

fn pending_fixture(seal: bool) -> PendingFixture {
    use fotw_pipeline::replay::{ReplaySource, ReplayWriter};
    use fotwd::failover::coverage::{EngineDescriptor, LocalPlan};
    let root = tempfile::tempdir().unwrap();
    let mut wal =
        fotw_pipeline::wal::SessionWal::create(root.path().join("sessions"), 16_000, 1).unwrap();
    let dir = wal.dir().to_owned();
    let session = dir.file_name().unwrap().to_str().unwrap().to_owned();
    let pcm: Vec<i16> = (0u32..73 * 16_000)
        .map(|n| {
            if (n / 3_200).is_multiple_of(2) {
                1000
            } else {
                8000
            }
        })
        .collect();
    wal.write_system(
        &pcm.iter()
            .map(|v| f32::from(*v) / 32768.0)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    wal.finalize().unwrap();
    let anchor = 137 * 16;
    let mut writer = ReplayWriter::create(&dir, &session, ReplaySource::System, anchor).unwrap();
    writer.append(&pcm).unwrap();
    writer.sync().unwrap();
    if seal {
        writer.seal().unwrap();
    }
    let end = writer.end_sample();
    let factory: Arc<dyn RecognizerFactory> = Arc::new(Factory);
    let local = FailoverConfig::new(
        DeepgramStreamConfig::new(
            "unused-fixture",
            fotw_stt::deepgram::DeepgramConfig::new(&session, Source::System),
        ),
        factory,
    );
    let plan = LocalPlan {
        engine: EngineDescriptor {
            provider: fotw_stt::local::PROVIDER.into(),
            model: "fixture-local".into(),
            revision: Some("fixture-local-checksum".into()),
            capabilities: local.local_capabilities,
        },
        language: Some("en".into()),
        endpoint: local.endpoint,
    };
    let mut journal = CoverageJournal::create_with_fallback(
        &dir,
        &session,
        Source::System,
        EngineDescriptor {
            provider: "deepgram".into(),
            model: "nova-3".into(),
            revision: None,
            capabilities: fotw_stt::SttCapabilities::deepgram(),
        },
        Some(plan),
    )
    .unwrap();
    let mut original =
        fotw_stt::TranscriptSegment::new(&session, Source::System, "deepgram", "nova-3");
    original.id = "stable-original-prefix".into();
    original.text = "original committed prefix".into();
    original.is_final = true;
    original.start_ms = 137;
    original.end_ms = 10_137;
    journal
        .commit(0, anchor, anchor + 10 * 16_000, vec![original.clone()])
        .unwrap();
    drop(journal);
    drop(writer);
    let outcome = fotwd::SessionOutcome {
        dir: dir.clone(),
        started_at_ms: 1_000,
        capture_ended_at_ms: Some(74_137),
        system_samples: pcm.len() as u64,
        segments: vec![original],
        ..Default::default()
    };
    PendingFixture {
        _root: root,
        dir,
        session,
        anchor,
        end,
        outcome,
    }
}
fn resume_request(fixture: &PendingFixture) -> fotwd::failover::stream::LocalResumeConfig {
    fotwd::failover::stream::LocalResumeConfig {
        session_id: fixture.session.clone(),
        source: Source::System,
        local: Arc::new(Factory),
        revision: Some("fixture-local-checksum".into()),
        stop_timeout: Duration::from_secs(5),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prefix_target_does_not_seal_or_complete_or_consume_the_remaining_original_audio() {
    let fixture = pending_fixture(false);
    let target = fixture.anchor + 30 * 16000;
    let before = std::fs::read(fixture.dir.join("system.stt16")).unwrap();
    let (stream, mut events) =
        FailoverStream::resume_prefix(&fixture.dir, resume_request(&fixture), target)
            .await
            .unwrap();
    let _ = stream.finish().await;
    assert_eq!(
        stream.status().committed_sample,
        target,
        "prefix recovery must stop at the requested source boundary"
    );
    assert_ne!(
        stream.status().phase,
        fotwd::failover::stream::Phase::Complete
    );
    assert!(!fixture.dir.join("system.stt-sealed.json").exists());
    assert!(!fixture.dir.join("system.stt-complete.json").exists());
    assert!(!fixture.dir.join("system.stt-projected.json").exists());
    assert_eq!(
        std::fs::read(fixture.dir.join("system.stt16")).unwrap(),
        before
    );
    while let Ok(event) = events.try_recv() {
        if let Event::Transcript(StreamEvent::Final(segment)) = event {
            assert!(segment.start_ms >= 10137 && segment.end_ms <= 30137);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefix_recovery_retains_torn_samples_and_refuses_invalid_targets_without_receipts() {
    use std::io::Write;
    let fixture = pending_fixture(false);
    std::fs::OpenOptions::new()
        .append(true)
        .open(fixture.dir.join("system.stt16"))
        .unwrap()
        .write_all(&[0xff])
        .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(fixture.dir.join("system.stt-coverage.jsonl"))
        .unwrap()
        .write_all(b"{incomplete")
        .unwrap();
    let before = std::fs::read(fixture.dir.join("system.stt16")).unwrap();
    let journal = std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap();
    for target in [fixture.anchor + 9 * 16000, fixture.end + 1] {
        assert!(
            FailoverStream::resume_prefix(&fixture.dir, resume_request(&fixture), target)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("system.stt16")).unwrap(),
            before
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap(),
            journal
        );
    }
    let (stream, _events) =
        FailoverStream::resume_prefix(&fixture.dir, resume_request(&fixture), fixture.end)
            .await
            .unwrap();
    assert!(
        !stream.finish().await,
        "a recovered prefix cannot claim whole-input completion"
    );
    assert_eq!(
        stream.status().phase,
        fotwd::failover::stream::Phase::PrefixRecovered
    );
    drop(stream);
    assert_eq!(
        std::fs::read(fixture.dir.join("system.stt16")).unwrap(),
        before
    );
    assert!(!fixture.dir.join("system.stt-sealed.json").exists());
    assert!(!fixture.dir.join("system.stt-complete.json").exists());
    let mut owner = fotw_pipeline::replay::ReplayWriter::resume_prefix(
        &fixture.dir,
        &fixture.session,
        fotw_pipeline::replay::ReplaySource::System,
    )
    .unwrap();
    assert!(owner.append(&[123]).is_err());
    assert!(owner.seal().is_err());
    drop(owner);
    let final_journal = std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap();
    let (stream, _events) =
        FailoverStream::resume_prefix(&fixture.dir, resume_request(&fixture), fixture.end)
            .await
            .unwrap();
    let _ = stream.finish().await;
    assert_eq!(
        std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap(),
        final_journal,
        "same completed prefix must not add another provider epoch or receipt"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_restart_recovers_only_pending_audio_and_projects_once_without_replacing_edits() {
    for sealed in [false, true] {
        let fixture = pending_fixture(sealed);
        let key = fotw_store::DbKey::from_bytes([0x29; 32]);
        let database = fixture._root.path().join("owned.sqlite3");
        let mut db = fotw_store::Db::open(&database, &key).unwrap();
        let meeting =
            fotwd::persist::persist_session(&mut db, &fixture.outcome, "Owned recovery").unwrap();
        db.conn()
            .execute(
                "UPDATE segments SET text='owned correction' WHERE id='stable-original-prefix'",
                [],
            )
            .unwrap();
        fotwd::retention::promote_session(
            &mut db,
            fixture._root.path(),
            &fixture.dir,
            &meeting,
            fixture.outcome.started_at_ms,
        )
        .unwrap();
        assert!(
            fixture.dir.exists(),
            "initial partial projection must retain canonical input"
        );
        let media_key = db.media_key().clone();
        drop(db);
        let original_pcm = std::fs::read(fixture.dir.join("system.pcm")).unwrap();
        let original_canonical = std::fs::read(fixture.dir.join("system.stt16")).unwrap();
        let (stream, mut events) =
            FailoverStream::resume_local(&fixture.dir, resume_request(&fixture))
                .await
                .unwrap();
        assert!(
            stream.write(&[123]).is_err(),
            "resumed input must stay frozen"
        );
        assert!(stream.finish().await, "{:?}", stream.status());
        assert_eq!(stream.status().written_sample, fixture.end);
        assert_eq!(stream.status().committed_sample, fixture.end);
        let mut finals = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::Transcript(StreamEvent::Final(segment)) = event {
                finals.push(segment);
            }
        }
        assert!(!finals.is_empty());
        assert!(
            finals
                .iter()
                .all(|s| s.start_ms >= 10_137 && s.provider == fotw_stt::local::PROVIDER)
        );
        assert_eq!(finals.last().unwrap().end_ms, 73_137);
        drop(stream);
        assert_eq!(
            std::fs::read(fixture.dir.join("system.pcm")).unwrap(),
            original_pcm
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("system.stt16")).unwrap(),
            original_canonical
        );
        let snapshot =
            CoverageJournal::snapshot(&fixture.dir, &fixture.session, Source::System).unwrap();
        assert_eq!(snapshot.epochs.len(), 2);
        assert_eq!(snapshot.epochs[1].from_sample, fixture.anchor + 10 * 16_000);
        assert_eq!(snapshot.epochs[1].reason, Some(SwitchReason::ResumePending));
        // Crash after inference, before projection: the filesystem-only
        // publisher cannot retire these newly recovered words yet.
        fotw_pipeline::promote::promote(&media_key, &fixture.dir, fixture._root.path()).unwrap();
        assert!(fixture.dir.join("system.stt-coverage.jsonl").exists());
        // A duplicate inference attempt adds no artificial switch or text.
        let (complete, _events) =
            FailoverStream::resume_local(&fixture.dir, resume_request(&fixture))
                .await
                .unwrap();
        assert!(complete.finish().await);
        drop(complete);
        let mut db = fotw_store::Db::open(&database, &key).unwrap();
        assert_eq!(
            db.export_meeting(&meeting).unwrap().segments.len(),
            1,
            "local inference alone must not masquerade as a committed DB projection"
        );
        // Startup projects complete receipts using the saved capture clock,
        // acknowledges that exact prefix, then may retire the canonical files.
        for result in fotwd::retention::resume_promotions(&mut db, fixture._root.path()) {
            result.unwrap();
        }
        assert!(
            !fixture.dir.exists(),
            "complete, durably projected sources should retire"
        );
        let saved = db.export_meeting(&meeting).unwrap();
        assert_eq!(
            saved
                .segments
                .iter()
                .filter(|s| s.id == "stable-original-prefix")
                .count(),
            1
        );
        assert_eq!(
            saved
                .segments
                .iter()
                .find(|s| s.id == "stable-original-prefix")
                .unwrap()
                .text,
            "owned correction"
        );
        assert_eq!(saved.segments.len(), finals.len() + 1);
        assert_eq!(saved.speech_epochs.len(), 2);
        assert_eq!(saved.meeting.duration_ms, Some(73_137));
        assert!(fotwd::retention::resume_promotions(&mut db, fixture._root.path()).is_empty());
        assert_eq!(
            fotwd::persist::persist_session(&mut db, &fixture.outcome, "Ignored retry").unwrap(),
            meeting
        );
        assert_eq!(db.export_meeting(&meeting).unwrap(), saved);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_restart_refuses_changed_model_revision_or_language_and_retains_pending_input() {
    struct WrongFactory(&'static str, Option<&'static str>);
    impl RecognizerFactory for WrongFactory {
        fn model(&self) -> &str {
            self.0
        }
        fn language(&self) -> Option<&str> {
            self.1
        }
        fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
            panic!("mismatch must be refused before native allocation")
        }
    }
    for mismatch in ["model", "revision", "language"] {
        let fixture = pending_fixture(false);
        let paths = [
            fixture.dir.join("system.stt16"),
            fixture.dir.join("system.stt-coverage.jsonl"),
        ];
        let before: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
        let mut request = resume_request(&fixture);
        match mismatch {
            "model" => request.local = Arc::new(WrongFactory("different-model", Some("en"))),
            "revision" => request.revision = Some("different-checksum".into()),
            "language" => request.local = Arc::new(WrongFactory("fixture-local", Some("fr"))),
            _ => unreachable!(),
        }
        assert!(
            FailoverStream::resume_local(&fixture.dir, request)
                .await
                .is_err()
        );
        for (path, bytes) in paths.iter().zip(before) {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        assert!(!fixture.dir.join("system.stt-sealed.json").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_restart_refuses_a_still_owned_source_and_unavailable_native_state() {
    use fotw_pipeline::replay::{ReplaySource, ReplayWriter};
    let fixture = pending_fixture(false);
    let owner = ReplayWriter::resume(&fixture.dir, &fixture.session, ReplaySource::System).unwrap();
    assert!(
        FailoverStream::resume_local(&fixture.dir, resume_request(&fixture))
            .await
            .is_err()
    );
    drop(owner);
    struct Unavailable;
    impl RecognizerFactory for Unavailable {
        fn model(&self) -> &str {
            "fixture-local"
        }
        fn language(&self) -> Option<&str> {
            Some("en")
        }
        fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
            Err(SttError::new(
                fotw_stt::SttErrorClass::Server,
                "fixture",
                "native model unavailable",
            ))
        }
    }
    let before = std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap();
    let mut request = resume_request(&fixture);
    request.local = Arc::new(Unavailable);
    assert!(
        FailoverStream::resume_local(&fixture.dir, request)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(fixture.dir.join("system.stt-coverage.jsonl")).unwrap(),
        before
    );
    assert!(!fixture.dir.join("system.stt-complete.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_provider_replay_cannot_acknowledge_an_untranscribed_prefix() {
    use futures_util::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut received = 0;
        while received < 3 * 16_000 * 2 {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes))) => {
                    received += bytes.len()
                }
                Some(Ok(_)) => {}
                other => panic!("fixture closed before all canonical input was sent: {other:?}"),
            }
        }
        drop(socket); // no provider-confirmed final before the reconnect
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        // A correct durable transport refuses this clipped replay before sending
        // it. The old transport sends only the final second, then publishes a
        // final that incorrectly certifies the missing first two seconds too.
        if let Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(_))) = socket.next().await {
            socket
                .send(tokio_tungstenite::tungstenite::Message::text(
                    serde_json::json!({
                        "type":"Results","channel_index":[0,1],"start":0.0,"duration":1.0,
                        "is_final":true,"speech_final":true,"channel":{"alternatives":[{
                            "transcript":"only the clipped tail","confidence":0.9,"words":[]
                        }]}
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
        }
    });
    let mut cloud = DeepgramStreamConfig::new(
        "fixture-not-a-key",
        fotw_stt::deepgram::DeepgramConfig::new("s", Source::System),
    )
    .with_endpoint(DeepgramEndpoint::loopback(port))
    .with_backoff(fotw_stt::BackoffPolicy::fast());
    cloud.replay_window_ms = 1_000;
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut events) =
        FailoverStream::open(dir.path(), FailoverConfig::new(cloud, Arc::new(Factory)))
            .await
            .unwrap();
    wait_open(&mut events).await;
    let pcm: Vec<i16> = (0u32..3 * 16_000)
        .map(|n| {
            if (n / 3_200).is_multiple_of(2) {
                1000
            } else {
                8000
            }
        })
        .collect();
    stream.write(&pcm).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(stream.finish().await, "{:?}", stream.status());
    let mut finals = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Transcript(StreamEvent::Final(segment)) = event {
            finals.push(segment);
        }
    }
    assert!(!finals.is_empty());
    assert!(
        finals
            .iter()
            .all(|segment| segment.provider == fotw_stt::local::PROVIDER),
        "clipped cloud replay was treated as complete coverage: {finals:?}"
    );
    assert_eq!(finals[0].start_ms, 0);
    assert_eq!(finals.last().unwrap().end_ms, 3_000);
    assert_eq!(stream.status().committed_sample, pcm.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reader_keeps_metadata_but_releases_canonical_ownership_with_the_stream() {
    use fotw_pipeline::replay::{ReplaySource, ReplayWriter};
    let fixture = pending_fixture(true);
    let (stream, _events) = FailoverStream::resume_local(&fixture.dir, resume_request(&fixture))
        .await
        .unwrap();
    let reader = stream.status_reader();
    assert!(stream.finish().await);
    assert!(ReplayWriter::resume(&fixture.dir, &fixture.session, ReplaySource::System).is_err());
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match ReplayWriter::resume(&fixture.dir, &fixture.session, ReplaySource::System) {
                Ok(owner) => {
                    drop(owner);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(5)).await
                }
                Err(e) => panic!("cannot reopen source: {e}"),
            }
        }
    })
    .await
    .expect("read-only status retained an exclusive audio-file lease");
    assert_eq!(
        reader.read().phase,
        fotwd::failover::stream::Phase::Complete
    );
    assert!(!reader.read().worker_running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorder_retains_timed_out_native_inference_without_delaying_audio_finisher() {
    use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
    use fotw_audio::{SampleFormat, StreamFormat, TapId};
    use fotw_web::{RecorderControl, RecorderError, RecordingState};
    use fotwd::session::{FailoverLegs, Transcription};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(request.len() < 8192);
            }
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished = Arc::new(AtomicUsize::new(0));
    let observed = finished.clone();
    let factory_release = release.clone();
    let factory_entered = entered.clone();
    let root = tempfile::tempdir().unwrap();
    let recorder = Arc::new(fotwd::recording::DaemonRecorder::with_parts(
        root.path().join("sessions"),
        tokio::runtime::Handle::current(),
        Default::default(),
        Default::default(),
        Box::new(|| {
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    fotw_audio::wav::WavData {
                        format: StreamFormat::new(16_000, 1, SampleFormat::I16),
                        samples: (0..64_000)
                            .map(|n| if (n / 480) % 2 == 0 { 0.03 } else { 0.24 })
                            .collect(),
                    },
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(move || {
            let mut config = FailoverConfig::new(
                DeepgramStreamConfig::new(
                    "fixture-not-a-key",
                    fotw_stt::deepgram::DeepgramConfig::new("placeholder", Source::System),
                )
                .with_endpoint(DeepgramEndpoint::loopback(port)),
                Arc::new(BlockingFactory {
                    release: factory_release.clone(),
                    entered: factory_entered.clone(),
                }),
            );
            config.endpoint.hard_max_ms = 270;
            config.stop_timeout = Duration::from_millis(40);
            Transcription::PreparingFailover(Box::pin(async move {
                FailoverLegs::prepare(config, None)
                    .await
                    .map_err(|e| e.message)
            }))
        }),
        Box::new(move |_, outcome| {
            assert!(outcome.capture_ended_at_ms.is_some());
            assert!(
                std::fs::metadata(outcome.dir.join("system.pcm"))
                    .unwrap()
                    .len()
                    > 0
            );
            observed.fetch_add(1, Ordering::SeqCst);
            None
        }),
        Duration::from_secs(5),
        Duration::from_secs(5),
    ));
    let requested = recorder.clone();
    tokio::task::spawn_blocking(move || requested.start())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !entered.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fake native inference did not begin");
    recorder.stop().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while finished.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("native cleanup prevented the audio finisher from running");
    let status = recorder.status();
    assert_eq!(status.state, RecordingState::Finishing);
    assert_eq!(status.speech_status.len(), 1);
    assert_eq!(
        status.speech_status[0].state,
        fotw_web::recorder::SpeechState::Incomplete
    );
    assert_eq!(status.speech_status[0].worker_running, Some(true));
    assert!(matches!(
        recorder.start(),
        Err(RecorderError::AlreadyRecording)
    ));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    tokio::time::timeout(Duration::from_secs(4), async {
        while recorder.status().state != RecordingState::Idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("released native worker left the old session occupied");
    let requested = recorder.clone();
    tokio::task::spawn_blocking(move || requested.start())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), server)
        .await
        .unwrap()
        .unwrap();
    recorder.stop().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while recorder.status().state != RecordingState::Idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

struct DroppingLocalFactory(BlockingFactory);
struct DroppingLocalModel(BlockingFactory);
// Recording readiness precedes asynchronous fixture delivery. This finite,
// unpaced source acknowledges playback before returning from Start so a fast
// Stop cannot turn a destructor-ownership test into an empty-recording race.
struct ReplayedBeforeReady(fotw_audio::platform::file::FileAudioSource);
impl fotw_audio::AudioTap for ReplayedBeforeReady {
    fn id(&self) -> &fotw_audio::TapId {
        self.0.id()
    }
    fn format(&self) -> fotw_audio::StreamFormat {
        self.0.format()
    }
    fn format_is_authoritative(&self) -> bool {
        self.0.format_is_authoritative()
    }
    fn start(
        &mut self,
        sink: Box<dyn fotw_audio::FrameSink>,
    ) -> Result<fotw_audio::StreamFormat, fotw_audio::TapError> {
        let format = self.0.start(sink)?;
        self.0.wait_for_completion();
        assert_eq!(self.0.delivered_frames(), self.0.total_frames() as u64);
        Ok(format)
    }
    fn stop(&mut self) -> Result<(), fotw_audio::TapError> {
        self.0.stop()
    }
}
impl RecognizerFactory for DroppingLocalFactory {
    fn model(&self) -> &str {
        "destructor-fixture"
    }
    fn language(&self) -> Option<&str> {
        None
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(DroppingLocalModel(BlockingFactory {
            release: self.0.release.clone(),
            entered: self.0.entered.clone(),
        })))
    }
}
impl Recognizer for DroppingLocalModel {
    fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
        Ok(Vec::new())
    }
}
impl Drop for DroppingLocalModel {
    fn drop(&mut self) {
        self.0
            .entered
            .store(true, std::sync::atomic::Ordering::Release);
        let (lock, wake) = &*self.0.release;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = wake.wait(released).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_only_recorder_retains_native_destructor_without_delaying_audio_finisher() {
    use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
    use fotw_audio::{SampleFormat, StreamFormat, TapId};
    use fotw_web::{RecorderControl, RecorderError, RecordingState};
    use fotwd::session::{LocalLegs, Transcription};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished = Arc::new(AtomicUsize::new(0));
    let observed = finished.clone();
    let factory_release = release.clone();
    let factory_entered = entered.clone();
    let root = tempfile::tempdir().unwrap();
    let recorder = Arc::new(fotwd::recording::DaemonRecorder::with_parts(
        root.path().join("sessions"),
        tokio::runtime::Handle::current(),
        Default::default(),
        Default::default(),
        Box::new(|| {
            Ok((
                Box::new(ReplayedBeforeReady(FileAudioSource::from_wav(
                    TapId::system_default(),
                    fotw_audio::wav::WavData {
                        format: StreamFormat::new(16_000, 1, SampleFormat::I16),
                        samples: vec![0.0; 1600],
                    },
                    ReplaySpeed::Unpaced,
                ))),
                None,
            ))
        }),
        Box::new(move || {
            Transcription::Local(LocalLegs::for_session(
                Arc::new(DroppingLocalFactory(BlockingFactory {
                    release: factory_release.clone(),
                    entered: factory_entered.clone(),
                })),
                "fixture",
                false,
                false,
            ))
        }),
        Box::new(move |_, outcome| {
            assert!(outcome.capture_ended_at_ms.is_some());
            assert!(
                std::fs::metadata(outcome.dir.join("system.pcm"))
                    .unwrap()
                    .len()
                    > 0
            );
            observed.fetch_add(1, Ordering::SeqCst);
            None
        }),
        Duration::from_secs(5),
        Duration::from_secs(5),
    ));
    let requested = recorder.clone();
    tokio::task::spawn_blocking(move || requested.start())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while recorder.status().state != RecordingState::Recording {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    recorder.stop().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while finished.load(Ordering::SeqCst) == 0 || !entered.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("local native teardown prevented the audio finisher");
    assert_eq!(
        recorder.status().state,
        RecordingState::Finishing,
        "native destructor still owns resources after the audio finisher"
    );
    let source = recorder.status().speech_status.pop().unwrap();
    assert_eq!(source.provider, fotw_stt::local::PROVIDER);
    assert_eq!(source.worker_running, Some(true));
    assert_eq!(source.epoch, Some(0));
    assert_eq!(source.pending_audio_ms, Some(0));
    assert!(matches!(
        recorder.start(),
        Err(RecorderError::AlreadyRecording)
    ));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    tokio::time::timeout(Duration::from_secs(4), async {
        while recorder.status().state != RecordingState::Idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("released local worker left the recorder occupied");
    let requested = recorder.clone();
    tokio::task::spawn_blocking(move || requested.start())
        .await
        .unwrap()
        .unwrap();
    recorder.stop().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while recorder.status().state != RecordingState::Idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fresh recording failed after native teardown");
}
