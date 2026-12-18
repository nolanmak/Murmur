//! Local-only sources have no cloud configuration and retain exact restart input.
use fotw_pipeline::replay::{ReplayReader, ReplaySource, ReplayWriter};
use fotw_stt::{
    LocalStreamConfig, Recognized, Recognizer, RecognizerFactory, Source, SttError, SttErrorClass,
};
use fotwd::failover::{
    coverage::CoverageJournal,
    stream::{FailoverStream, LocalResumeConfig, LocalSourceConfig, Phase},
};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "support/held_local.rs"]
mod held_local;
use held_local::{Release, TIMEOUT, held_after_more_input};

struct Factory {
    fail: bool,
    block_drop: Option<Arc<(Mutex<bool>, Condvar)>>,
    entered: Arc<AtomicBool>,
}
struct Model {
    fail: bool,
    block_drop: Option<Arc<(Mutex<bool>, Condvar)>>,
    entered: Arc<AtomicBool>,
}
impl RecognizerFactory for Factory {
    fn model(&self) -> &str {
        "fixture-local"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(Model {
            fail: self.fail,
            block_drop: self.block_drop.clone(),
            entered: self.entered.clone(),
        }))
    }
}
impl Recognizer for Model {
    fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
        if self.fail {
            Err(SttError::new(
                SttErrorClass::Server,
                "fixture",
                "synthetic inference failure",
            ))
        } else {
            Ok(vec![Recognized {
                start_ms: 0,
                end_ms: 100,
                text: "local recorded words".into(),
            }])
        }
    }
}
impl Drop for Model {
    fn drop(&mut self) {
        if let Some(release) = &self.block_drop {
            self.entered.store(true, Ordering::Release);
            let mut ready = release.0.lock().unwrap();
            while !*ready {
                ready = release.1.wait(ready).unwrap();
            }
        }
    }
}
fn factory(fail: bool) -> Arc<dyn RecognizerFactory> {
    Arc::new(Factory {
        fail,
        block_drop: None,
        entered: Arc::new(AtomicBool::new(false)),
    })
}
fn pcm() -> Vec<i16> {
    (0..32000)
        .map(|n| if (n / 480) % 2 == 0 { 1000 } else { 8000 })
        .collect()
}
fn config(local: Arc<dyn RecognizerFactory>) -> LocalSourceConfig {
    let mut config = LocalSourceConfig::new(
        LocalStreamConfig::new("fixture", Source::Mic).with_session_offset_ms(137),
        local,
    );
    config.revision = Some("fixture-v1".into());
    config.stop_timeout = Duration::from_secs(2);
    config
}
fn resume(local: Arc<dyn RecognizerFactory>) -> LocalResumeConfig {
    LocalResumeConfig {
        session_id: "fixture".into(),
        source: Source::Mic,
        local,
        revision: Some("fixture-v1".into()),
        stop_timeout: Duration::from_secs(2),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_local_inference_can_restart_exact_input_with_no_cloud_plan() {
    let dir = tempfile::tempdir().unwrap();
    let (stream, _) = FailoverStream::open_local(dir.path(), config(factory(true)))
        .await
        .unwrap();
    let audio = pcm();
    stream.write(&audio).unwrap();
    assert!(!stream.finish().await);
    assert_eq!(stream.status().phase, Phase::Incomplete);
    let status = stream.status_reader();
    drop(stream);
    let deadline = Instant::now() + Duration::from_secs(2);
    while status.read().worker_running {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    let mut reader = ReplayReader::open(dir.path(), "fixture", ReplaySource::Mic).unwrap();
    let mut retained = reader.read_from(137 * 16, 16000).unwrap();
    retained.extend(reader.read_from(137 * 16 + 16000, 16000).unwrap());
    assert_eq!(retained, audio);
    let saved = CoverageJournal::snapshot(dir.path(), "fixture", Source::Mic).unwrap();
    assert_eq!(saved.epochs[0].engine.provider, fotw_stt::local::PROVIDER);
    assert_eq!(saved.epochs[0].reason, None);
    assert_eq!(
        saved.fallback.unwrap().engine.revision.as_deref(),
        Some("fixture-v1")
    );
    let (restarted, _) = FailoverStream::resume_local(dir.path(), resume(factory(false)))
        .await
        .unwrap();
    assert!(restarted.finish().await, "{:?}", restarted.status());
    assert_eq!(
        restarted.status().committed_sample,
        137 * 16 + audio.len() as u64
    );
    assert_eq!(restarted.status().lag_samples, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_data_releases_file_leases_while_native_cleanup_still_excludes_restart() {
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let _release = Release(release.clone());
    let entered = Arc::new(AtomicBool::new(false));
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Factory {
        fail: false,
        block_drop: Some(release.clone()),
        entered: entered.clone(),
    });
    let (stream, _) = FailoverStream::open_local(dir.path(), config(model))
        .await
        .unwrap();
    stream.write(&pcm()).unwrap();
    assert!(stream.finish().await);
    let status = stream.status_reader();
    drop(stream);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    assert!(status.read().worker_running);
    assert_eq!(status.read().phase, Phase::Complete);
    let prefix = ReplayWriter::resume_prefix(dir.path(), "fixture", ReplaySource::Mic).unwrap();
    let journal = CoverageJournal::open(dir.path(), "fixture", Source::Mic).unwrap();
    drop(journal);
    drop(prefix);
    assert!(
        FailoverStream::resume_local(dir.path(), resume(factory(false)))
            .await
            .is_err(),
        "native source lease must outlive data publication"
    );
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    while status.read().worker_running {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    let (restarted, _) = FailoverStream::resume_local(dir.path(), resume(factory(false)))
        .await
        .unwrap();
    assert!(restarted.finish().await);
}

struct Initializing {
    release: Arc<(Mutex<bool>, Condvar)>,
    entered: Arc<AtomicBool>,
    inferred: Arc<AtomicBool>,
}
struct Initialized(Arc<AtomicBool>);
impl RecognizerFactory for Initializing {
    fn model(&self) -> &str {
        "fixture-local"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        self.entered.store(true, Ordering::Release);
        let mut ready = self.release.0.lock().unwrap();
        while !*ready {
            ready = self.release.1.wait(ready).unwrap();
        }
        Ok(Box::new(Initialized(self.inferred.clone())))
    }
}
impl Recognizer for Initialized {
    fn transcribe(&mut self, _: &[f32]) -> Result<Vec<Recognized>, SttError> {
        self.0.store(true, Ordering::Release);
        Ok(vec![])
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_local_initialization_keeps_input_and_cannot_infer_after_the_stop_deadline() {
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let _release = Release(release.clone());
    let entered = Arc::new(AtomicBool::new(false));
    let inferred = Arc::new(AtomicBool::new(false));
    let local = Arc::new(Initializing {
        release: release.clone(),
        entered: entered.clone(),
        inferred: inferred.clone(),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(local);
    cfg.stop_timeout = Duration::from_millis(30);
    let (stream, _) = tokio::time::timeout(
        Duration::from_secs(1),
        FailoverStream::open_local(dir.path(), cfg),
    )
    .await
    .unwrap()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    let audio = pcm();
    stream.write(&audio).unwrap();
    let mut reader = ReplayReader::open(dir.path(), "fixture", ReplaySource::Mic).unwrap();
    assert_eq!(reader.saved_end().unwrap(), 137 * 16 + audio.len() as u64);
    assert!(
        !tokio::time::timeout(Duration::from_secs(1), stream.finish())
            .await
            .unwrap()
    );
    assert!(stream.status().worker_running);
    let status = stream.status_reader();
    drop(stream);
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    while status.read().worker_running {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    assert!(!inferred.load(Ordering::Acquire));
    assert_eq!(reader.read_from(137 * 16, 16000).unwrap(), audio[..16000]);
    assert_eq!(
        reader.read_from(137 * 16 + 16000, 16000).unwrap(),
        audio[16000..]
    );
}

/// A source that ends without Stop sealing its input has no final end: the
/// worker must still stop once the model returns, keep every sample, and
/// leave the source to a restart rather than complete it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_dropped_during_inference_without_stop_ends_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (stream, release, audio) = held_after_more_input(dir.path()).await;
    let status = stream.status_reader();
    drop(stream);
    drop(release);
    let deadline = Instant::now() + TIMEOUT;
    while status.read().worker_running {
        assert!(Instant::now() < deadline, "the worker never stopped");
        tokio::task::yield_now().await;
    }
    // `Drop` already set the phase, so it says nothing about the worker. The
    // checks that do are: the worker stopped, nothing was sealed, every sample
    // was kept, and a restart completes the source.
    let mut reader = ReplayReader::open(dir.path(), "fixture", ReplaySource::Mic).unwrap();
    assert_eq!(reader.sealed_end().unwrap(), None);
    assert_eq!(reader.saved_end().unwrap(), 137 * 16 + audio.len() as u64);
    let mut retained = Vec::new();
    while retained.len() < audio.len() {
        let at = 137 * 16 + retained.len() as u64;
        let want = (audio.len() - retained.len()).min(16_000);
        retained.extend(reader.read_from(at, want).unwrap());
    }
    assert_eq!(retained, audio);
    drop(reader);
    let (restarted, _) = FailoverStream::resume_local(dir.path(), resume(factory(false)))
        .await
        .unwrap();
    assert!(restarted.finish().await, "{:?}", restarted.status());
    assert_eq!(
        restarted.status().committed_sample,
        137 * 16 + audio.len() as u64
    );
}

#[derive(Clone)]
struct BoundaryModel {
    calls: Arc<Mutex<Vec<usize>>>,
    malformed: bool,
}
impl RecognizerFactory for BoundaryModel {
    fn model(&self) -> &str {
        "fixture-local"
    }
    fn language(&self) -> Option<&str> {
        Some("en")
    }
    fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
        Ok(Box::new(self.clone()))
    }
}
impl Recognizer for BoundaryModel {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(pcm.len());
        if calls.len() == 1 {
            return Ok(vec![Recognized {
                start_ms: 400,
                end_ms: 990,
                text: "Keep these words.".into(),
            }]);
        }
        if self.malformed {
            return Ok(vec![
                Recognized {
                    start_ms: 0,
                    end_ms: 200,
                    text: "partial".into(),
                },
                Recognized {
                    start_ms: 400,
                    end_ms: 300,
                    text: "invalid".into(),
                },
            ]);
        }
        Ok(vec![
            Recognized {
                start_ms: 0,
                end_ms: 150,
                text: "context only".into(),
            },
            Recognized {
                start_ms: 200,
                end_ms: 900,
                text: "THESE words once".into(),
            },
            Recognized {
                start_ms: 900,
                end_ms: 1100,
                text: "once".into(),
            },
        ])
    }
}

async fn boundary_case(restart: bool) {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = |malformed| {
        Arc::new(BoundaryModel {
            calls: calls.clone(),
            malformed,
        })
    };
    let mut setup = config(model(restart));
    setup.stream.endpoint.soft_max_ms = 990;
    setup.stream.endpoint.hard_max_ms = 990;
    let (stream, _) = FailoverStream::open_local(dir.path(), setup).await.unwrap();
    stream.write(&pcm()[..1980 * 16]).unwrap();
    if restart {
        assert!(
            !stream.finish().await,
            "malformed second chunk must remain pending"
        );
        assert_eq!(stream.status().phase, Phase::Incomplete);
        assert_eq!(stream.status().committed_sample, (137 + 990) * 16);
        assert_eq!(stream.status().lag_samples, 990 * 16);
        assert!(
            stream
                .status()
                .error
                .unwrap()
                .contains("audio retained for retry")
        );
        let status = stream.status_reader();
        drop(stream);
        tokio::time::timeout(TIMEOUT, async {
            while status.read().worker_running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (retry, _) = FailoverStream::resume_local(dir.path(), resume(model(false)))
            .await
            .unwrap();
        assert!(retry.finish().await, "{:?}", retry.status());
    } else {
        assert!(stream.finish().await, "{:?}", stream.status());
    }
    let saved = CoverageJournal::snapshot(dir.path(), "fixture", Source::Mic).unwrap();
    assert_eq!(saved.commits.len(), 2);
    assert_eq!(saved.commits[1].from_sample, (137 + 990) * 16);
    assert_eq!(saved.commits[1].through_sample, (137 + 1980) * 16);
    let rows: Vec<_> = saved
        .commits
        .iter()
        .flat_map(|c| &c.segments)
        .map(|s| (s.text.as_str(), s.start_ms, s.end_ms))
        .collect();
    assert_eq!(
        rows,
        [
            ("Keep these words.", 537, 1127),
            ("once", 1127, 1427),
            ("once", 1427, 1627)
        ]
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), if restart { 3 } else { 2 });
    assert_eq!(calls[0], 990 * 16);
    assert!(calls[1..].iter().all(|&n| n == (990 + 600) * 16));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adjacent_chunks_reconcile_only_replayed_speech() {
    boundary_case(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_chunk_restarts_from_the_last_complete_boundary_with_context() {
    boundary_case(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skewed_local_tracks_keep_independent_clocks_and_speaker_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let (mic, _) = FailoverStream::open_local(dir.path(), config(factory(false)))
        .await
        .unwrap();
    let mut system_config = config(factory(false));
    system_config.stream.source = Source::System;
    system_config.stream.session_offset_ms = 721;
    let (system, _) = FailoverStream::open_local(dir.path(), system_config)
        .await
        .unwrap();
    mic.write(&pcm()).unwrap();
    system.write(&pcm()[..16000]).unwrap();
    assert_eq!(tokio::join!(mic.finish(), system.finish()), (true, true));
    for (source, start, duration) in [(Source::Mic, 137, 2000), (Source::System, 721, 1000)] {
        let saved = CoverageJournal::snapshot(dir.path(), "fixture", source).unwrap();
        let segment = &saved.commits[0].segments[0];
        assert_eq!(segment.source, source);
        assert_eq!(segment.start_ms, start);
        assert_eq!(
            segment.speaker.as_deref(),
            (source == Source::Mic).then_some(fotw_stt::speaker::ME)
        );
        assert_eq!(
            saved.epochs[0].engine.capabilities.diarization,
            fotw_stt::FeatureAvailability::None
        );
        assert_eq!(
            saved.commits.last().unwrap().through_sample,
            (start + duration) * 16
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_and_steady_room_noise_checkpoint_without_calling_the_model() {
    for level in [0, 1500] {
        let dir = tempfile::tempdir().unwrap();
        let (stream, _) = FailoverStream::open_local(dir.path(), config(factory(true)))
            .await
            .unwrap();
        stream.write(&vec![level; 48000]).unwrap();
        assert!(stream.finish().await, "{:?}", stream.status());
        let saved = CoverageJournal::snapshot(dir.path(), "fixture", Source::Mic).unwrap();
        assert!(
            saved
                .commits
                .iter()
                .all(|c| c.segments.is_empty() && c.gap.is_none())
        );
        assert_eq!(
            saved.commits.last().unwrap().through_sample,
            137 * 16 + 48000
        );
    }
}
