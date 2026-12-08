//! #243 protocol acceptance, against a helper with no model and no network.
//!
//! By default these spawn `fotw-speechd-fake`. With `FOTW_SPEECHD_BIN` set they
//! run against that binary instead, in `--fake-engines` mode, so the Swift
//! helper is held to the same contract. Tests that need a fake-only knob (a
//! helper that lies about its version or sends garbage) skip themselves then.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fotw_speechd_client::frame::{self, Frame, KIND_AUDIO, KIND_CONTROL, MAX_FRAME};
use fotw_speechd_client::message::{
    CloseReason, ErrorCode, PROTOCOL_VERSION, ProgressPhase, Reply,
};
use fotw_speechd_client::{
    ClientError, Progress, RestartPolicy, SpeechStream, SpeechdClient, SpeechdConfig, StreamConfig,
    StreamEvent,
};

#[path = "protocol/postpass.rs"]
mod postpass;

fn helper() -> (PathBuf, bool) {
    match std::env::var_os("FOTW_SPEECHD_BIN") {
        Some(path) => (PathBuf::from(path), false),
        // cargo test (Rust 1.94+) and nextest also set this at runtime, pointing
        // at the binary where it is now when the build has been relocated.
        None => (
            std::env::var_os("CARGO_BIN_EXE_fotw-speechd-fake").map_or_else(
                || PathBuf::from(env!("CARGO_BIN_EXE_fotw-speechd-fake")),
                PathBuf::from,
            ),
            true,
        ),
    }
}

fn config(extra: &[&str]) -> SpeechdConfig {
    let mut config = SpeechdConfig::new(helper().0, std::env::temp_dir()).arg("--fake-engines");
    for arg in extra {
        config = config.arg(arg);
    }
    config
}

/// Fake-only knobs; `None` means skip under `FOTW_SPEECHD_BIN`.
fn fake_only(extra: &[&str]) -> Option<SpeechdConfig> {
    helper().1.then(|| config(extra))
}

fn stream(engine: &str) -> StreamConfig {
    StreamConfig::new(engine, 16_000)
}

/// The next event, failing the test instead of hanging on it.
async fn next(stream: &mut SpeechStream) -> Option<StreamEvent> {
    tokio::time::timeout(Duration::from_secs(5), stream.next_event())
        .await
        .expect("event within 5 s")
}

/// Drain a finished stream to its final text.
async fn final_text(stream: &mut SpeechStream) -> String {
    let mut text = None;
    while let Some(event) = next(stream).await {
        match event {
            StreamEvent::Final(f) => text = Some(f.text),
            StreamEvent::Closed(CloseReason::Finished) => break,
            StreamEvent::Partial { .. } | StreamEvent::Vad { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    text.expect("a final before close")
}

// ------------------------------------------------------------------ raw pipe

/// The helper side of the contract, spoken to byte by byte.
struct Raw {
    child: std::process::Child,
}

impl Raw {
    fn spawn() -> Self {
        let child = Command::new(helper().0)
            .args(["serve", "--models-root"])
            .arg(std::env::temp_dir())
            .arg("--fake-engines")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        Self { child }
    }

    fn send(&mut self, bytes: &[u8]) {
        // The helper may already have hung up on an earlier bad frame.
        let _ = self.child.stdin.as_mut().unwrap().write_all(bytes);
        let _ = self.child.stdin.as_mut().unwrap().flush();
    }

    fn send_json(&mut self, value: serde_json::Value) {
        self.send(&frame::encode_control(&value).unwrap());
    }

    fn reply(&mut self) -> Reply {
        match frame::read_frame(self.child.stdout.as_mut().unwrap()) {
            Ok(Some(Frame::Control(json))) => serde_json::from_slice(&json).expect("a reply"),
            other => panic!("expected a control frame, got {other:?}"),
        }
    }

    fn hello(&mut self) {
        self.send_json(
            serde_json::json!({"type":"hello","id":1,"protocol":PROTOCOL_VERSION,"client":"raw"}),
        );
        assert!(matches!(
            self.reply(),
            Reply::Hello {
                protocol: PROTOCOL_VERSION,
                ..
            }
        ));
    }

    /// Exit status, failing the test if the helper lingers.
    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "helper did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_refused_with_protocol_error(&mut self) {
        match self.reply() {
            Reply::Error {
                code: ErrorCode::Protocol,
                fatal: true,
                ..
            } => {}
            other => panic!("expected a fatal protocol error, got {other:?}"),
        }
        assert_eq!(self.exit_code(), Some(65));
        let mut rest = Vec::new();
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_to_end(&mut rest)
            .unwrap();
        assert!(rest.is_empty(), "nothing after the fatal error");
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn helper_refuses_a_client_of_another_protocol_version() {
    let mut raw = Raw::spawn();
    raw.send_json(serde_json::json!({"type":"hello","id":1,"protocol":99,"client":"future"}));
    match raw.reply() {
        Reply::Error {
            id: Some(1),
            code: ErrorCode::VersionMismatch,
            supported,
            ..
        } => {
            assert_eq!(supported, vec![PROTOCOL_VERSION]);
        }
        other => panic!("expected version_mismatch, got {other:?}"),
    }
    assert_eq!(raw.exit_code(), Some(0));
}

#[test]
fn helper_refuses_anything_before_hello() {
    let mut raw = Raw::spawn();
    raw.send_json(serde_json::json!({"type":"health","id":1}));
    raw.assert_refused_with_protocol_error();
}

#[test]
fn helper_refuses_an_oversized_frame_without_reading_it() {
    let mut raw = Raw::spawn();
    raw.hello();
    let mut header = u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes().to_vec();
    header.push(KIND_AUDIO);
    // Only the header is sent: the refusal cannot be waiting for the payload.
    raw.send(&header);
    raw.assert_refused_with_protocol_error();
}

#[test]
fn helper_refuses_malformed_frames() {
    let not_json = [&[0, 0, 0, 3, KIND_CONTROL][..], b"{x"].concat();
    let unknown_type =
        frame::encode_control(&serde_json::json!({"type":"teleport","id":2})).unwrap();
    let missing_field = frame::encode_control(&serde_json::json!({"type":"load","id":2})).unwrap();
    let unknown_kind = vec![0, 0, 0, 2, 0x7f, 0];
    let odd_audio = vec![0, 0, 0, 6, KIND_AUDIO, 0, 0, 0, 1, 9];
    let audio_for_no_stream = frame::encode_audio(42, &[1, 2, 3]).unwrap();
    for bad in [
        not_json,
        unknown_type,
        missing_field,
        unknown_kind,
        odd_audio,
        audio_for_no_stream,
    ] {
        let mut raw = Raw::spawn();
        raw.hello();
        raw.send(&bad);
        raw.assert_refused_with_protocol_error();
    }
}

// ------------------------------------------------------------------ client

#[tokio::test]
async fn client_refuses_a_helper_of_another_protocol_version() {
    let Some(config) = fake_only(&["--announce-protocol", "2"]) else {
        return;
    };
    let started = Instant::now();
    match SpeechdClient::start(config).await {
        Err(ClientError::VersionMismatch { client, helper, .. }) => {
            assert_eq!((client, helper), (PROTOCOL_VERSION, Some(2)));
        }
        other => panic!("expected VersionMismatch, got {:?}", other.map(|_| ())),
    }
    // Refused outright: no restart loop behind it.
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn client_fails_open_streams_on_a_malformed_or_oversized_frame_from_the_helper() {
    // A helper's own fatal error is followed at once by its exit: the client
    // must still read the error rather than report a plain crash. Repeated,
    // because which side notices first is a race.
    let cases = ["oversized", "not-json", "missing-field", "audio"]
        .into_iter()
        .chain(std::iter::repeat_n("fatal-error", 10));
    for misbehaviour in cases {
        let Some(config) = fake_only(&["--misbehave-on-health", misbehaviour]) else {
            return;
        };
        let client = SpeechdClient::start(config).await.expect("start");
        client.load("fake-stream").await.expect("load");
        let mut open = client
            .open_stream(stream("fake-stream"))
            .await
            .expect("open");
        match client.health().await {
            Err(ClientError::Protocol(_)) => {}
            other => panic!("{misbehaviour}: expected a protocol error, got {other:?}"),
        }
        match next(&mut open).await {
            Some(StreamEvent::Failed(failure)) => {
                assert_eq!(failure.code, ErrorCode::Protocol, "{misbehaviour}");
            }
            other => panic!("{misbehaviour}: expected the stream to fail, got {other:?}"),
        }
        assert_eq!(next(&mut open).await, None);
        client.shutdown().await;
    }
}

#[tokio::test]
async fn two_concurrent_streams_cancel_independently() {
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-stream").await.expect("load");
    let mut a = client
        .open_stream(stream("fake-stream"))
        .await
        .expect("open a");
    let mut b = client
        .open_stream(stream("fake-stream"))
        .await
        .expect("open b");
    assert_ne!(a.id(), b.id());

    a.send_audio(&[1; 160]).await.expect("audio a");
    b.send_audio(&[2; 320]).await.expect("audio b");
    assert!(
        matches!(next(&mut a).await, Some(StreamEvent::Partial { ref text, .. }) if text == "samples=160")
    );
    assert!(
        matches!(next(&mut b).await, Some(StreamEvent::Partial { ref text, .. }) if text == "samples=320")
    );

    a.cancel();
    assert_eq!(
        next(&mut a).await,
        None,
        "a cancelled stream yields nothing more"
    );
    assert!(a.send_audio(&[1; 160]).await.is_err(), "nor accepts audio");
    // The helper dropped a, and only a.
    assert_eq!(client.health().await.expect("health").streams, 1);

    b.send_audio(&[2; 480]).await.expect("b keeps going");
    b.finish().await.expect("finish b");
    assert_eq!(final_text(&mut b).await, "samples=800");
    assert_eq!(client.health().await.expect("health").streams, 0);
    client.shutdown().await;
}

#[tokio::test]
async fn a_crash_fails_open_streams_within_a_second_and_the_next_stream_succeeds() {
    let started = Instant::now();
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-batch").await.expect("load");
    client.load("fake-crash").await.expect("load");
    let mut bystander = client
        .open_stream(stream("fake-batch"))
        .await
        .expect("open");
    let mut doomed = client
        .open_stream(stream("fake-crash"))
        .await
        .expect("open");

    let crashed_at = Instant::now();
    doomed
        .send_audio(&[1; 160])
        .await
        .expect("audio reaches the helper");
    for open in [&mut doomed, &mut bystander] {
        match next(open).await {
            Some(StreamEvent::Failed(failure)) => {
                assert_eq!(failure.code, ErrorCode::HelperCrashed)
            }
            other => panic!("expected helper_crashed, got {other:?}"),
        }
        assert!(
            crashed_at.elapsed() < Duration::from_secs(1),
            "failed within 1 s"
        );
        assert_eq!(next(open).await, None);
    }

    // The client restarts the helper, replays the loads, and serves again.
    let mut after = client
        .open_stream(stream("fake-batch"))
        .await
        .expect("open after restart");
    after.send_audio(&[3; 1600]).await.expect("audio");
    after.finish().await.expect("finish");
    assert_eq!(final_text(&mut after).await, "samples=1600");
    let spawns = client.status().spawns;
    assert_eq!(spawns.len(), 2, "one restart: {spawns:?}");
    assert!(
        spawns[1] - spawns[0] >= RestartPolicy::default().min_interval,
        "spawns at least 2 s apart: {:?}",
        spawns[1] - spawns[0]
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    let health = client.health().await.expect("health");
    assert!(
        health.loaded.contains(&"fake-batch".to_owned()),
        "loads replayed: {health:?}"
    );
    assert_eq!(
        client.status().restart_attempts,
        0,
        "a finished stream resets the budget"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn a_hung_helper_is_killed_and_fails_its_streams_instead_of_blocking_them() {
    let mut config = config(&[]);
    config.heartbeat_interval = Duration::from_millis(100);
    config.heartbeat_timeout = Duration::from_millis(400);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-hang").await.expect("load");
    let mut stuck = client.open_stream(stream("fake-hang")).await.expect("open");
    stuck.send_audio(&[1; 16]).await.expect("audio");
    stuck.finish().await.expect("finish is queued, not awaited");
    let waited = Instant::now();
    match next(&mut stuck).await {
        Some(StreamEvent::Failed(failure)) => {
            assert_eq!(failure.code, ErrorCode::HelperUnresponsive)
        }
        other => panic!("expected helper_unresponsive, got {other:?}"),
    }
    assert!(
        waited.elapsed() < Duration::from_secs(1),
        "found within a heartbeat and a deadline"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn a_finished_stream_with_no_result_by_its_deadline_fails_instead_of_waiting_forever() {
    // The helper still answers health, so the heartbeat alone cannot catch a
    // wedged engine.
    let mut config = config(&[]);
    config.finish_timeout = Duration::from_millis(300);
    let client = SpeechdClient::start(config).await.expect("start");
    let first_pid = client.helper_pid().expect("a helper is running");
    client.load("fake-stall").await.expect("load");
    let mut stalled = client
        .open_stream(stream("fake-stall"))
        .await
        .expect("open");
    stalled.send_audio(&[1; 16]).await.expect("audio");
    stalled.finish().await.expect("finish");
    let waited = Instant::now();
    match next(&mut stalled).await {
        Some(StreamEvent::Failed(failure)) => {
            assert_eq!(failure.code, ErrorCode::HelperUnresponsive)
        }
        other => panic!("expected helper_unresponsive, got {other:?}"),
    }
    assert!(waited.elapsed() < Duration::from_secs(1));
    // The wedged helper was killed and a replacement started.
    let replaced = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.helper_pid() {
                Some(pid) if pid != first_pid => return pid,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await;
    assert!(replaced.is_ok(), "no replacement helper");
    client.shutdown().await;
    assert_eq!(client.helper_pid(), None);
}

#[tokio::test]
async fn restarts_stop_after_three_attempts_until_reset() {
    let mut config = config(&[]);
    config.restart.min_interval = Duration::from_millis(50);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-batch").await.expect("load");
    client.load("fake-crash").await.expect("load");
    for attempt in 0..=3 {
        let mut doomed = client
            .open_stream(stream("fake-crash"))
            .await
            .unwrap_or_else(|e| {
                panic!("attempt {attempt}: {e:?}");
            });
        doomed.send_audio(&[1; 16]).await.expect("audio");
        assert!(matches!(
            next(&mut doomed).await,
            Some(StreamEvent::Failed(_))
        ));
    }
    match client.open_stream(stream("fake-batch")).await {
        Err(ClientError::HelperFailed { attempts: 3 }) => {}
        other => panic!(
            "expected HelperFailed after 3 restarts, got {:?}",
            other.map(|s| s.id())
        ),
    }
    assert!(client.status().failed);
    let spawns = client.status().spawns;
    assert_eq!(spawns.len(), 4, "the first spawn and 3 restarts");
    for pair in spawns.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(50), "{spawns:?}");
    }
    client.reset().await;
    let mut ok = client
        .open_stream(stream("fake-batch"))
        .await
        .expect("works after reset");
    ok.send_audio(&[1; 10]).await.expect("audio");
    ok.finish().await.expect("finish");
    assert_eq!(final_text(&mut ok).await, "samples=10");
    client.shutdown().await;
}

#[tokio::test]
async fn the_client_validates_engine_format_and_frame_size_before_sending() {
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    assert!(matches!(
        client.open_stream(stream("no-such-engine")).await,
        Err(ClientError::UnknownEngine(_))
    ));
    assert!(matches!(
        client
            .open_stream(StreamConfig::new("fake-batch", 44_100))
            .await,
        Err(ClientError::UnsupportedFormat(_))
    ));
    client.load("fake-batch").await.expect("load");
    let mut big = client
        .open_stream(stream("fake-batch"))
        .await
        .expect("open");
    // Three frames' worth: the client splits it rather than sending one
    // oversized frame the helper would refuse.
    let samples = vec![7i16; frame::MAX_SAMPLES_PER_FRAME * 3 + 5];
    big.send_audio(&samples).await.expect("audio");
    big.send_audio(&[]).await.expect("empty audio is a no-op");
    big.finish().await.expect("finish");
    assert_eq!(
        final_text(&mut big).await,
        format!("samples={}", samples.len())
    );
    client.shutdown().await;
}

#[tokio::test]
async fn a_result_written_just_before_the_helper_dies_is_still_delivered() {
    // The helper writes final and closed, then exits at once. Which the client
    // notices first, the exit or the frames, is a race, so run it repeatedly.
    let mut config = config(&[]);
    config.restart.min_interval = Duration::from_millis(50);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-exit-after-final").await.expect("load");
    for round in 0..10 {
        let mut last = client
            .open_stream(stream("fake-exit-after-final"))
            .await
            .unwrap_or_else(|e| panic!("round {round}: {e:?}"));
        last.send_audio(&[5; 320]).await.expect("audio");
        last.finish().await.expect("finish");
        assert_eq!(final_text(&mut last).await, "samples=320", "round {round}");
        // The helper exits right after; wait for its replacement before the
        // next round rather than racing a request into the dying one.
        let spawned = client.status().spawns.len();
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.status().spawns.len() == spawned || client.capabilities().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a replacement helper");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn the_default_deadlines_find_a_helper_hung_after_finish_within_six_seconds() {
    // After finish a batch stream sends no audio, so only the heartbeat can
    // notice. Default config: a 1 s heartbeat with a 5 s deadline, slack
    // enough for a heavily loaded Mac (see the slow-health test).
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-hang").await.expect("load");
    let mut stuck = client.open_stream(stream("fake-hang")).await.expect("open");
    stuck.send_audio(&[1; 16]).await.expect("audio");
    stuck.finish().await.expect("finish");
    let waited = Instant::now();
    match tokio::time::timeout(Duration::from_secs(10), stuck.next_event()).await {
        Ok(Some(StreamEvent::Failed(failure))) => {
            assert_eq!(failure.code, ErrorCode::HelperUnresponsive);
        }
        other => panic!("expected helper_unresponsive, got {other:?}"),
    }
    assert!(
        waited.elapsed() < Duration::from_millis(6_500),
        "{:?}",
        waited.elapsed()
    );
    client.shutdown().await;
}

#[tokio::test]
async fn a_slow_finish_never_blocks_other_streams_audio_or_health() {
    // fake-batch takes over 2 s to finish, like a long batch on the real
    // engine. Tight deadlines: a helper that read or answered nothing in the
    // meantime would be killed.
    let mut config = config(&[]);
    config.audio_stall_timeout = Duration::from_millis(500);
    config.heartbeat_interval = Duration::from_millis(100);
    config.heartbeat_timeout = Duration::from_millis(500);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-batch").await.expect("load");
    client.load("fake-stream").await.expect("load");
    let mut slow = client
        .open_stream(stream("fake-batch"))
        .await
        .expect("open");
    let mut live = client
        .open_stream(stream("fake-stream"))
        .await
        .expect("open");
    slow.send_audio(&[1; 1600]).await.expect("audio");
    slow.finish().await.expect("finish");
    let finished = Instant::now();
    for round in 1..=20u32 {
        live.send_audio(&[2; 160])
            .await
            .expect("audio while the other finishes");
        match next(&mut live).await {
            Some(StreamEvent::Partial { text, .. }) => {
                assert_eq!(text, format!("samples={}", 160 * round));
            }
            other => panic!("expected a partial, got {other:?}"),
        }
        client
            .health()
            .await
            .expect("health while the other finishes");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(final_text(&mut slow).await, "samples=1600");
    assert!(
        finished.elapsed() >= Duration::from_secs(2),
        "fake-batch must model a slow finish: {:?}",
        finished.elapsed()
    );
    client.shutdown().await;
}

#[tokio::test]
async fn unknown_messages_and_engine_kinds_from_a_newer_helper_are_ignored() {
    let Some(config) = fake_only(&["--from-the-future"]) else {
        return;
    };
    let client = SpeechdClient::start(config)
        .await
        .expect("start despite a new engine kind");
    let caps = client.capabilities().expect("capabilities");
    assert!(
        caps.engine("fake-hologram").is_none(),
        "unknown kinds are left out"
    );
    assert!(caps.engine("fake-batch").is_some());
    assert!(matches!(
        client.open_stream(stream("fake-hologram")).await,
        Err(ClientError::UnknownEngine(_))
    ));
    // Each health answer is preceded by an id-less message of an unknown type.
    for _ in 0..3 {
        client
            .health()
            .await
            .expect("unknown id-less messages are skipped");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn streaming_partials_and_finals_carry_their_utterance() {
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-stream").await.expect("load");
    let mut live = client
        .open_stream(stream("fake-stream"))
        .await
        .expect("open");
    live.send_audio(&[1; 160]).await.expect("audio");
    match next(&mut live).await {
        Some(StreamEvent::Partial { utterance, .. }) => assert_eq!(utterance, Some(1)),
        other => panic!("expected a partial, got {other:?}"),
    }
    live.finish().await.expect("finish");
    match next(&mut live).await {
        Some(StreamEvent::Final(f)) => assert_eq!(f.utterance, Some(1)),
        other => panic!("expected a final, got {other:?}"),
    }
    client.shutdown().await;
}

#[tokio::test]
async fn load_and_warmup_report_progress() {
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Progress>();
    client
        .load_with_progress("fake-batch", Some(tx.clone()))
        .await
        .expect("load");
    client
        .warmup_with_progress("fake-batch", Some(tx))
        .await
        .expect("warmup");
    let mut phases = Vec::new();
    while let Ok(progress) = rx.try_recv() {
        phases.push(progress.phase);
    }
    assert!(phases.contains(&ProgressPhase::Load), "{phases:?}");
    assert!(phases.contains(&ProgressPhase::Warmup), "{phases:?}");
    client.shutdown().await;
}

#[tokio::test]
async fn try_send_audio_reports_backpressure_instead_of_blocking() {
    let mut config = config(&[]);
    config.heartbeat_interval = Duration::from_secs(60);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-hang").await.expect("load");
    let stuck = client.open_stream(stream("fake-hang")).await.expect("open");
    let started = Instant::now();
    let mut outcome = None;
    for _ in 0..10_000 {
        if let Err(e) = stuck.try_send_audio(&[1; 1000]) {
            outcome = Some(e);
            break;
        }
    }
    assert_eq!(outcome, Some(ClientError::Backpressure));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "never blocked"
    );
    client.shutdown().await;
}

/// The fake behind a relay that hands each chunk of its output on 50 ms after
/// it was written (a fixed latency, not one per chunk that could pile up), in
/// a wrapper process that exits as soon as the fake does: the client sees the
/// exit before it has read what the helper wrote just before dying.
///
/// Unix only: the relay is a `/bin/sh` script around a FIFO and `python3`.
#[cfg(unix)]
fn behind_a_slow_relay(extra: &[&str]) -> Option<SpeechdConfig> {
    let (fake, true) = helper() else { return None };
    let script = r#"f="$(mktemp -u)"; mkfifo "$f"
python3 -u -c 'import os, queue, sys, threading, time
src, chunks = os.open(sys.argv[1], os.O_RDONLY), queue.Queue()
def read():
    while True:
        chunk = os.read(src, 65536)
        chunks.put((time.monotonic() + 0.05, chunk))
        if not chunk:
            return
threading.Thread(target=read, daemon=True).start()
while True:
    due, chunk = chunks.get()
    time.sleep(max(0.0, due - time.monotonic()))
    if not chunk:
        break
    try:
        os.write(1, chunk)
    except BrokenPipeError:
        break' "$f" &
"$0" "$@" > "$f"; status=$?; rm -f "$f"; exit $status"#;
    let mut config = SpeechdConfig::new("/bin/sh", std::env::temp_dir());
    let mut args: Vec<std::ffi::OsString> = vec!["-c".into(), script.into(), fake.into()];
    args.append(&mut config.args);
    args.push("--fake-engines".into());
    args.extend(extra.iter().map(Into::into));
    config.args = args;
    config.restart.min_interval = Duration::from_millis(50);
    Some(config)
}

#[cfg(unix)]
#[tokio::test]
async fn frames_written_before_the_helper_exits_are_read_before_it_is_declared_dead() {
    let Some(config) = behind_a_slow_relay(&[]) else {
        return;
    };
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-exit-after-final").await.expect("load");
    let mut last = client
        .open_stream(stream("fake-exit-after-final"))
        .await
        .expect("open");
    last.send_audio(&[5; 320]).await.expect("audio");
    last.finish().await.expect("finish");
    assert_eq!(
        final_text(&mut last).await,
        "samples=320",
        "the final is not lost"
    );
    client.shutdown().await;

    // The helper's own fatal error, then its exit: reported as what it is.
    let config = behind_a_slow_relay(&["--misbehave-on-health", "fatal-error"]).unwrap();
    let client = SpeechdClient::start(config).await.expect("start");
    match client.health().await {
        Err(ClientError::Protocol(message)) => {
            assert!(message.contains("told to fail"), "{message}")
        }
        other => panic!("expected the helper's protocol error, got {other:?}"),
    }
    client.shutdown().await;
}

/// Fake helpers still running whose command line contains `tag`.
///
/// Unix only: it counts them with `pgrep -f`.
#[cfg(unix)]
fn fakes_running(tag: &str) -> usize {
    let out = Command::new("pgrep")
        .args(["-f", tag])
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout).lines().count()
}

// Unix only because `fakes_running` is; the property it checks is not.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_during_a_slow_restart_returns_at_once_and_leaves_no_helper() {
    // A crash starts a background restart, whose replayed load takes 30 s.
    // Quitting the app then must not wait for it.
    let marker = std::env::temp_dir().join(format!("speechd-slow-load-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let tag = marker.to_string_lossy().into_owned();
    let Some(mut config) = fake_only(&["--slow-load-if", &tag]) else {
        return;
    };
    config.restart.min_interval = Duration::from_millis(50);
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-crash").await.expect("a fast first load");
    std::fs::write(&marker, b"").unwrap();

    let mut doomed = client
        .open_stream(stream("fake-crash"))
        .await
        .expect("open");
    doomed.send_audio(&[1; 16]).await.expect("audio");
    assert!(matches!(
        next(&mut doomed).await,
        Some(StreamEvent::Failed(_))
    ));
    // Wait until the replacement is spawned and its replayed load is pending.
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.status().spawns.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a restart");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fakes_running(&tag),
        1,
        "the replacement is up, replaying its load"
    );

    let quitting = Instant::now();
    tokio::time::timeout(Duration::from_secs(5), client.shutdown())
        .await
        .expect("shutdown must not wait for the restart");
    assert!(
        quitting.elapsed() < Duration::from_secs(1),
        "{:?}",
        quitting.elapsed()
    );
    let gone = tokio::time::timeout(Duration::from_secs(1), async {
        while fakes_running(&tag) > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    std::fs::remove_file(&marker).unwrap();
    assert!(gone.is_ok(), "the replacement helper was left running");
}

/// The next event, which must be a partial; returns (utterance, text, start_ms).
async fn partial(stream: &mut SpeechStream) -> (Option<u64>, String, u64) {
    match next(stream).await {
        Some(StreamEvent::Partial {
            utterance,
            text,
            start_ms,
            ..
        }) => (utterance, text, start_ms),
        other => panic!("expected a partial, got {other:?}"),
    }
}

#[tokio::test]
async fn live_captions_number_utterances_and_commit_each_one() {
    // #245: partials within an utterance carry its id, so the parent can
    // replace a caption in place; a final with the same id commits it, and
    // the next utterance gets the next id.
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-captions").await.expect("load");
    let mut live = client
        .open_stream(stream("fake-captions"))
        .await
        .expect("open");
    live.send_audio(&[1; 1600]).await.expect("speech");
    assert_eq!(
        partial(&mut live).await,
        (Some(1), "utterance=1 samples=1600".into(), 0)
    );
    live.send_audio(&[1; 1600]).await.expect("speech");
    assert_eq!(
        partial(&mut live).await,
        (Some(1), "utterance=1 samples=3200".into(), 0)
    );
    live.send_audio(&[0; 320]).await.expect("a pause");
    match next(&mut live).await {
        Some(StreamEvent::Final(f)) => {
            assert_eq!(
                (f.utterance, f.text.as_str()),
                (Some(1), "utterance=1 samples=3200")
            );
            assert_eq!((f.start_ms, f.end_ms), (0, 200));
        }
        other => panic!("expected the first utterance's final, got {other:?}"),
    }
    live.send_audio(&[1; 800]).await.expect("speech");
    assert_eq!(
        partial(&mut live).await,
        (Some(2), "utterance=2 samples=800".into(), 220)
    );
    live.finish().await.expect("finish");
    match next(&mut live).await {
        Some(StreamEvent::Final(f)) => assert_eq!(f.utterance, Some(2)),
        other => panic!("expected the last utterance's final, got {other:?}"),
    }
    assert_eq!(
        next(&mut live).await,
        Some(StreamEvent::Closed(CloseReason::Finished))
    );
    client.shutdown().await;
}

#[tokio::test]
async fn a_pooled_engine_refuses_a_third_stream_and_a_cancelled_one_frees_its_slot() {
    // One caption session per capture leg: two at once. A stream that ends
    // in any way must give its slot back.
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    client.load("fake-captions").await.expect("load");
    let mut mic = client
        .open_stream(stream("fake-captions"))
        .await
        .expect("mic");
    let _system = client
        .open_stream(stream("fake-captions"))
        .await
        .expect("system");
    match client.open_stream(stream("fake-captions")).await {
        Err(ClientError::Remote {
            code: ErrorCode::Busy,
            ..
        }) => {}
        other => panic!("expected busy, got {:?}", other.map(|s| s.id())),
    }
    mic.cancel();
    let mut again = client
        .open_stream(stream("fake-captions"))
        .await
        .expect("the cancelled stream's slot is free");
    again.send_audio(&[1; 160]).await.expect("audio");
    assert_eq!(partial(&mut again).await.0, Some(1));
    client.shutdown().await;
}

#[tokio::test]
async fn a_helper_slow_to_answer_health_under_load_is_not_killed() {
    // A Mac at load average 40 delayed the real helper's health answers past
    // the old 2 s deadline and got a working caption stream killed. Default
    // deadlines must ride out a 2.5 s answer.
    let Some(config) = fake_only(&["--slow-health", "2500"]) else {
        return;
    };
    let client = SpeechdClient::start(config).await.expect("start");
    client.load("fake-stream").await.expect("load");
    let mut live = client
        .open_stream(stream("fake-stream"))
        .await
        .expect("open");
    let started = Instant::now();
    let mut sent = 0;
    while started.elapsed() < Duration::from_secs(6) {
        live.send_audio(&[1; 160])
            .await
            .expect("audio keeps flowing");
        sent += 160;
        match next(&mut live).await {
            Some(StreamEvent::Partial { text, .. }) => assert_eq!(text, format!("samples={sent}")),
            other => panic!("the stream must stay up, got {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        client.health().await.is_ok(),
        "a slow answer is still an answer"
    );
    client.shutdown().await;
}

// ------------------------------------------------- streaming dictation (Murmur #100)

/// `fake-dictation` behaves like `nemotron-3.5` without a model: it decodes in
/// 250 ms steps (4000 samples), so a partial arrives once per completed step,
/// and `finish` pads the last partial step and flushes it into the final.
fn dictation(language: Option<&str>) -> StreamConfig {
    let mut config = stream("fake-dictation");
    config.options.language = language.map(str::to_owned);
    config
}

async fn dictation_client() -> SpeechdClient {
    let client = SpeechdClient::start(config(&[])).await.expect("start");
    let engines = client.capabilities().expect("capabilities").engines;
    let engine = engines
        .iter()
        .find(|e| e.id == "fake-dictation")
        .unwrap_or_else(|| panic!("fake-dictation is served: {engines:?}"));
    assert!(
        engine.partials,
        "a streaming dictation engine sends partials"
    );
    client.load("fake-dictation").await.expect("load");
    client.warmup("fake-dictation").await.expect("warmup");
    client
}

#[tokio::test]
async fn dictation_sends_a_partial_per_completed_step_and_a_padded_final_on_finish() {
    let client = dictation_client().await;
    let mut live = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open");
    // Less than a step: nothing to show yet.
    live.send_audio(&[100; 3_000]).await.expect("audio");
    // Completes step 1 and starts step 2.
    live.send_audio(&[100; 2_000]).await.expect("audio");
    match next(&mut live).await {
        Some(StreamEvent::Partial {
            text,
            utterance,
            end_ms,
            ..
        }) => {
            assert_eq!(text, "steps=1 lang=en");
            assert_eq!(utterance, Some(1));
            assert_eq!(end_ms, 312, "the partial covers the audio received so far");
        }
        other => panic!("expected the first step's partial, got {other:?}"),
    }
    // 5000 samples in: finish pads the second, partial step and decodes it.
    live.finish().await.expect("finish");
    match next(&mut live).await {
        Some(StreamEvent::Final(f)) => {
            assert_eq!(f.text, "steps=2 lang=en");
            assert_eq!(f.utterance, Some(1));
            assert_eq!(f.model.as_deref(), Some("fake-dictation@fake"));
        }
        other => panic!("expected the padded final, got {other:?}"),
    }
    assert_eq!(
        next(&mut live).await,
        Some(StreamEvent::Closed(CloseReason::Finished))
    );
    client.shutdown().await;
}

#[tokio::test]
async fn dictation_without_a_language_auto_detects() {
    let client = dictation_client().await;
    let mut live = client.open_stream(dictation(None)).await.expect("open");
    live.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut live).await,
        Some(StreamEvent::Partial { ref text, .. }) if text == "steps=1 lang=auto"
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn a_cancelled_dictation_sends_nothing_more_and_the_next_one_starts_clean() {
    let client = dictation_client().await;
    let mut first = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open");
    first.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut first).await,
        Some(StreamEvent::Partial { .. })
    ));
    // Mid-step, then cancel: no late partial, final or close may follow.
    first.send_audio(&[100; 3_999]).await.expect("audio");
    first.cancel();
    assert_eq!(next(&mut first).await, None, "nothing after cancel");

    // The engine holds one dictation's state at a time; the next stream gets
    // it back reset, so its steps count from zero.
    let mut second = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("a second dictation opens right after a cancel");
    second.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut second).await,
        Some(StreamEvent::Partial { ref text, .. }) if text == "steps=1 lang=en"
    ));
    second.finish().await.expect("finish");
    assert_eq!(final_text(&mut second).await, "steps=1 lang=en");
    client.shutdown().await;
}

#[tokio::test]
async fn an_engine_error_mid_dictation_fails_only_that_stream() {
    let client = dictation_client().await;
    let mut live = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open");
    live.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut live).await,
        Some(StreamEvent::Partial { .. })
    ));
    // The fake's failure trigger: a full-scale negative sample.
    live.send_audio(&[i16::MIN; 10]).await.expect("audio");
    match next(&mut live).await {
        Some(StreamEvent::Failed(failure)) => assert_eq!(failure.code, ErrorCode::Engine),
        other => panic!("expected the engine error, got {other:?}"),
    }
    assert_eq!(next(&mut live).await, None, "an error is terminal");
    // The helper and the engine keep serving.
    let mut next_one = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open after an error");
    next_one.send_audio(&[100; 4_000]).await.expect("audio");
    next_one.finish().await.expect("finish");
    assert_eq!(final_text(&mut next_one).await, "steps=1 lang=en");
    client.shutdown().await;
}

#[tokio::test]
async fn an_engine_is_not_unloaded_under_an_open_stream() {
    // Unloading under a live dictation would leave its recognizer for a later
    // load to duplicate (two ~1.1 GB sets for nemotron-3.5); refuse instead.
    let client = dictation_client().await;
    let mut live = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open");
    live.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut live).await,
        Some(StreamEvent::Partial { .. })
    ));
    let refused = client.unload("fake-dictation").await;
    assert!(
        refused.as_ref().is_err_and(|e| e.code() == ErrorCode::Busy),
        "unload under an open stream: {refused:?}"
    );
    live.finish().await.expect("finish");
    assert_eq!(final_text(&mut live).await, "steps=1 lang=en");
    client
        .unload("fake-dictation")
        .await
        .expect("unload once the stream is over");
    client.shutdown().await;
}

#[tokio::test]
async fn a_refused_unload_keeps_the_engine_in_the_restart_replay() {
    // The helper refused the unload, so the engine is still wanted: after a
    // crash the restarted helper must load it again.
    let client = dictation_client().await;
    client.load("fake-crash").await.expect("load");
    let mut live = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("open");
    live.send_audio(&[100; 4_000]).await.expect("audio");
    assert!(matches!(
        next(&mut live).await,
        Some(StreamEvent::Partial { .. })
    ));
    let refused = client.unload("fake-dictation").await;
    assert!(
        refused.as_ref().is_err_and(|e| e.code() == ErrorCode::Busy),
        "{refused:?}"
    );
    // Crash the helper; both streams fail and the client restarts it.
    let mut doomed = client
        .open_stream(stream("fake-crash"))
        .await
        .expect("open");
    doomed.send_audio(&[1; 160]).await.expect("audio");
    while next(&mut live).await.is_some() {}
    while next(&mut doomed).await.is_some() {}
    let mut after = client
        .open_stream(dictation(Some("en")))
        .await
        .expect("fake-dictation is loaded again after the restart");
    after.send_audio(&[100; 4_000]).await.expect("audio");
    after.finish().await.expect("finish");
    assert_eq!(final_text(&mut after).await, "steps=1 lang=en");
    assert_eq!(client.status().spawns.len(), 2, "one restart");
    client.shutdown().await;
}
