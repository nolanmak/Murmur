//! The daemon half of the Start button, driven without a device.
//!
//! `DaemonRecorder::with_parts` takes its taps and its finisher as arguments
//! for exactly this: the state machine — start, refuse a second start, stop,
//! clear the slot when the meeting is genuinely on disk — is the part that can
//! be wrong, and none of it needs Core Audio to be exercised.
//!
//! What is *not* covered here, deliberately: whether the audio grant belongs
//! to the bundle or to the terminal that launched it. That is a property of
//! the process, not of this type, and no unit test on a CI runner can observe
//! it. `DaemonRecorder::launched_as_app` exists so the daemon can say which it
//! got, and `serve` prints a warning when it is the wrong one.

#[path = "fixtures/scratch.rs"]
mod scratch;
#[path = "fixtures/tone.rs"]
mod tone;

use scratch::scratch;
use tone::tone;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fotw_audio::TapId;
use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
use fotw_web::{RecorderControl, RecorderError, RecordingState};
use fotwd::recording::{DaemonRecorder, Finisher};

/// A recorder whose taps are a file and whose finisher is the caller's.
///
/// The ceiling is short so a test that forgets to stop still ends.
fn recorder_with(root: &Path, finish: Finisher) -> DaemonRecorder {
    DaemonRecorder::with_parts(
        root.to_path_buf(),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        // No hub behind a unit test, and the finisher here is the caller's
        // rather than `persist_and_promote`, so there is nothing to announce.
        fotwd::recording::ReadyTap::default(),
        Box::new(|| {
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        // Never the real keychain: see `TranscriptionFactory`. A test that
        // read it would raise an approval dialog on every rebuild.
        Box::new(|| fotwd::session::Transcription::Disabled),
        finish,
        Duration::from_secs(5),
        // Generous: these taps start instantly, and a deadline that raced the
        // scheduler would make the suite flaky rather than strict.
        Duration::from_secs(10),
    )
}

/// A recorder whose finisher only counts.
fn recorder(root: &Path, finished: Arc<AtomicU64>) -> DaemonRecorder {
    recorder_with(
        root,
        Box::new(move |_root, _outcome| {
            finished.fetch_add(1, Ordering::Relaxed);
            None
        }),
    )
}

/// A finisher the test holds open, so `Finishing` lasts long enough to observe.
///
/// The rig persists a tone in milliseconds, so a test that tried to catch the
/// finishing window by timing would race the session task and pass or fail
/// with the scheduler. This parks *inside* the finisher instead — the daemon
/// runs it on `spawn_blocking`, so blocking that thread costs the runtime
/// nothing — and the window is then exactly as wide as the assertions need.
#[derive(Default)]
struct Gate {
    inner: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    /// How many finishers have arrived at the gate.
    arrivals: u64,
    open: bool,
}

impl Gate {
    /// Called from the finisher: announce arrival, then wait to be let go.
    fn hold(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.arrivals += 1;
        self.changed.notify_all();
        while !inner.open {
            inner = self.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Whether the session task has reached the gate — from here the recorder
    /// is finishing and stays there until [`Gate::open`].
    fn reached(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.arrivals > 0
    }

    /// Let the meeting land, so the slot clears.
    fn open(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.open = true;
        self.changed.notify_all();
    }
}

/// A recorder that cannot finish until the returned gate is opened.
fn gated_recorder(root: &Path, gate: Arc<Gate>) -> DaemonRecorder {
    recorder_with(
        root,
        Box::new(move |_root, _outcome| {
            gate.hold();
            None
        }),
    )
}

/// Wait for a predicate, so the test does not race the session task.
async fn until(mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_recorder_is_idle() {
    let root_dir = scratch("idle");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    assert!(!rec.status().is_recording());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unattended_recording_finalizes_on_its_own() {
    let root_dir = scratch("automatic-stop");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&root.join("sessions"), Arc::clone(&gate));
    let started = rec.start().expect("start");
    assert_eq!(
        started.auto_stop_at_ms,
        started.started_at_ms.map(|t| t + 5000)
    );

    // Nobody presses Stop: the ceiling ends capture, the session winds down,
    // and the finisher parks. Under Option A that parking happens only after
    // the slot is freed, so reaching it proves the deadline finalized the
    // meeting *and* freed the recorder without any help from the UI.
    assert!(
        until(|| gate.reached()).await,
        "the deadline must finalize without pressing Stop"
    );
    assert_eq!(
        rec.status().state,
        RecordingState::Idle,
        "the slot frees when capture is safe, before background persist"
    );

    gate.open();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_reports_recording_and_writes_the_audit_entry() {
    let root_dir = scratch("start");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));

    let status = rec.start().expect("start");
    assert!(status.is_recording());
    assert!(status.started_at_ms.is_some());
    assert!(rec.status().is_recording());

    // CON-01: the audit entry is written before the tap opens, and it names
    // the origin so "who started this" survives the session.
    let log = std::fs::read_to_string(root.join("audit.jsonl")).expect("audit log");
    assert!(
        log.contains("\"origin\":\"web-ui\""),
        "the audit entry must name the web UI as the origin: {log}"
    );
    assert!(log.contains("session_start"));

    rec.stop().ok();
}

/// A double-clicked button must not open a second tap on the same device.
#[tokio::test(flavor = "multi_thread")]
async fn starting_twice_is_refused() {
    let root_dir = scratch("twice");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));

    rec.start().expect("first start");
    let again = rec.start();

    assert!(
        matches!(again, Err(RecorderError::AlreadyRecording)),
        "the second start was not refused"
    );

    let log = std::fs::read_to_string(root.join("audit.jsonl")).unwrap();
    assert_eq!(
        log.matches("session_start").count(),
        1,
        "the refused start still wrote an audit entry"
    );

    rec.stop().ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_when_idle_says_so() {
    let root_dir = scratch("stop-idle");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    assert!(matches!(rec.stop(), Err(RecorderError::NotRecording)));
    let log = fotwd::audit::AuditLog::at(&root.join("sessions"))
        .read()
        .unwrap();
    let event =
        serde_json::to_value(log.first().expect("idle Stop request must be audited")).unwrap();
    assert_eq!(event["event"], "web_stop_requested");
    assert_eq!(event["active"], false);
    assert!(event["session_id"].is_null());
}

/// Stop trips the finishing signal, the slot frees when capture is safe, and
/// the finisher still runs to completion in the background — the counter is the
/// proof that persist happened after the slot was already let go.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_session_finishes_and_frees_the_slot() {
    let root_dir = scratch("finish");
    let root = root_dir.path();
    let finished = Arc::new(AtomicU64::new(0));
    let rec = recorder(&root.join("sessions"), Arc::clone(&finished));

    let started = rec.start().expect("start");
    assert!(until(|| rec.status().state == RecordingState::Recording).await);

    let stopping = rec.stop().expect("stop");
    let log = fotwd::audit::AuditLog::at(&root.join("sessions"))
        .read()
        .unwrap();
    let event = log
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .find(|event| event["event"] == "web_stop_requested")
        .expect("Stop requests reaching the recorder must leave an audit entry");
    assert_eq!(event["active"], true);
    assert_eq!(
        event["session_id"].as_str().expect("audited session ID"),
        started.session_id.as_deref().expect("started session ID")
    );
    assert_eq!(
        stopping.state,
        RecordingState::Finishing,
        "stop reports the truth: capture is over, the session is still being written"
    );
    assert!(
        !stopping.is_recording(),
        "the clock the dashboard renders stops with capture, not with the file"
    );

    assert!(
        until(|| finished.load(Ordering::Relaxed) == 1).await,
        "the session never finished"
    );
    // `Idle`, not `!is_recording()`: finishing is already not recording, so
    // that spelling would have passed the instant stop tripped and told us
    // nothing about the slot.
    assert!(
        until(|| rec.status().state == RecordingState::Idle).await,
        "the slot was never cleared, so Start stays refused forever"
    );
}

/// After a full cycle the recorder is reusable — a second meeting in the same
/// daemon is the normal case, not an edge one.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_meeting_can_start_after_the_first_finishes() {
    let root_dir = scratch("second");
    let root = root_dir.path();
    let finished = Arc::new(AtomicU64::new(0));
    let rec = recorder(&root.join("sessions"), Arc::clone(&finished));

    rec.start().expect("first");
    assert!(until(|| rec.status().state == RecordingState::Recording).await);
    rec.stop().expect("stop");
    // Waiting on `Idle` rather than `!is_recording()`: the latter is true the
    // moment stop trips, and the start below would then race the first
    // session's own teardown for the slot.
    assert!(until(|| rec.status().state == RecordingState::Idle).await);

    rec.start().expect("a second meeting must be startable");
    assert!(rec.status().is_recording());
    rec.stop().expect("stop");
}

// --------------------------------------------------------- #77, finishing

/// The clock the dashboard draws stops with capture. It used to keep climbing
/// for as long as finalization took — measured at 23 seconds on a real
/// session, and unbounded once enrichment was in the path.
///
/// `stop()` is the deterministic finishing signal: it returns the frozen length
/// and end time the instant capture ends, never a climbing clock. Under Option
/// A the slot then frees before persist, so the meeting "lands" in the
/// background; the numbers `stop()` reported are the meeting's final ones and
/// nothing after capture can grow them (the second-stop test pins that).
#[tokio::test(flavor = "multi_thread")]
async fn stopping_freezes_the_clock_it_reports() {
    let root_dir = scratch("frozen-clock");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&root.join("sessions"), Arc::clone(&gate));

    rec.start().expect("start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stopping = rec.stop().expect("stop");

    assert_eq!(stopping.state, RecordingState::Finishing);
    assert!(
        stopping.elapsed_ms.is_some(),
        "a finished meeting has a length"
    );
    assert!(stopping.ended_at_ms.is_some(), "and an end time");
    assert!(
        !stopping.is_recording(),
        "the clock stops with capture, not with the file"
    );

    // The finisher parks only after the slot frees, so reaching it proves the
    // meeting is finalizing in the background with the recorder already idle.
    assert!(
        until(|| gate.reached()).await,
        "the session never reached the finisher"
    );
    assert_eq!(
        rec.status().state,
        RecordingState::Idle,
        "the slot must free before persist, not after"
    );

    gate.open();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

/// Option A, the contract this change turns on: the slot frees the moment
/// capture is safe on disk — before persist — so a Start arriving while the
/// previous meeting is still finalizing in the background is *accepted*, not
/// refused. The gate parks inside the finisher, which under Option A runs only
/// after the slot is freed, so `gate.reached()` proves the slot is already open.
#[tokio::test(flavor = "multi_thread")]
async fn starting_while_the_previous_meeting_finalizes_is_allowed() {
    let root_dir = scratch("start-while-finalizing");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&root.join("sessions"), Arc::clone(&gate));

    rec.start().expect("start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    rec.stop().expect("stop");

    // The finisher is parked. Under Option A that only happens after the slot is
    // freed: persist runs in the background, not while holding the recorder.
    assert!(
        until(|| gate.reached()).await,
        "the session never reached the finisher"
    );
    assert_eq!(
        rec.status().state,
        RecordingState::Idle,
        "the slot must free before persist, not after"
    );

    // The point of the change: a second meeting starts while the first one is
    // still being written to disk.
    let second = rec.start();
    assert!(
        second.is_ok(),
        "a Start during background finalization must be accepted: {second:?}"
    );
    assert!(rec.status().is_recording());

    // CON-01: the accepted Start wrote its own audit entry — two starts, two rows.
    let log = std::fs::read_to_string(root.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("session_start").count(), 2);

    rec.stop().ok();
    gate.open();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

/// A reloaded tab presses Stop again. The end time is set once and never
/// moves — a meeting that grows after it ended is one nobody can trust. Under
/// Option A the slot frees as soon as capture is safe, so a later Stop may
/// instead find the meeting already gone; either way it never reports a *new*
/// end time.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_stop_never_moves_the_end_time() {
    let root_dir = scratch("second-stop");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&root.join("sessions"), Arc::clone(&gate));

    rec.start().expect("start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first = rec.stop().expect("stop");
    // No await between the two Stops: the second lands in the same finishing
    // window, while the slot is still occupied, so the idempotent end time is
    // observable rather than raced away by the background finalize.
    match rec.stop() {
        Ok(second) => {
            assert_eq!(second.state, RecordingState::Finishing);
            assert_eq!(second.ended_at_ms, first.ended_at_ms);
            assert_eq!(second.elapsed_ms, first.elapsed_ms);
        }
        // The background finalize already freed the slot — also correct: the
        // meeting ended at `first`'s time and cannot grow.
        Err(RecorderError::NotRecording) => {}
        other => panic!("a second stop reported something new: {other:?}"),
    }

    gate.open();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

/// The bridge between the two doubles. `FakeRecorder` in the web suite pins
/// these same three words from the other side; before #77 the two encoded
/// opposite contracts — the fake returned `idle` from stop, the daemon
/// returned `recording` — and nothing compared them, which is why the bug
/// survived a green CI for the life of the feature.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_cycle_spells_recording_then_finishing_then_idle() {
    let root_dir = scratch("wire-cycle");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&root.join("sessions"), Arc::clone(&gate));

    let word = |s: &fotw_web::RecordingStatus| serde_json::to_value(s).unwrap()["state"].clone();

    let started = rec.start().expect("start");
    assert_eq!(word(&started), "recording");
    assert_eq!(word(&rec.status()), "recording");

    tokio::time::sleep(Duration::from_millis(300)).await;
    // `stop()` is the finishing signal — the wire word the dashboard renders
    // the instant capture ends, however long the background finalize runs.
    let stopping = rec.stop().expect("stop");
    assert_eq!(word(&stopping), "finishing");

    // Under Option A the slot frees before persist, so once the finisher parks
    // the recorder already reads idle: persist is running in the background.
    assert!(until(|| gate.reached()).await);
    assert_eq!(word(&rec.status()), "idle");

    gate.open();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
    let idle = serde_json::to_value(rec.status()).unwrap();
    assert_eq!(idle["state"], "idle");
    assert!(idle["started_at_ms"].is_null());
    assert!(idle["ended_at_ms"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn live_status_names_the_capture_session_not_the_saved_meeting() {
    let root_dir = scratch("session-identity");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    let started = rec.start().expect("start");
    let id = started.session_id.as_deref().expect("capture identity");
    assert!(
        root.join("sessions")
            .join(id)
            .join("manifest.json")
            .exists()
    );
    assert_eq!(rec.status().session_id, started.session_id);
    assert_eq!(rec.stop().unwrap().session_id, started.session_id);
    assert!(until(|| !rec.status().is_active()).await);
    assert!(rec.status().session_id.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_native_stop_target_cannot_stop_a_new_recording() {
    let root_dir = scratch("native-stale-stop");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    rec.start().unwrap();
    let old = rec.observe().stop_target().cloned().unwrap();
    rec.stop().unwrap();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
    rec.start().unwrap();
    let result = rec.stop_observed(&old);
    assert!(
        result.is_err(),
        "a stale native Stop changed the replacement recording"
    );
    assert_eq!(rec.status().state, RecordingState::Recording);
    let current = rec.observe().stop_target().cloned().unwrap();
    assert_eq!(
        rec.stop_observed(&current).unwrap().state,
        RecordingState::Finishing
    );
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn native_stop_targets_cannot_cross_recorder_instances() {
    let aroot_dir = scratch("native-stop-owner-a");
    let aroot = aroot_dir.path();
    let broot_dir = scratch("native-stop-owner-b");
    let broot = broot_dir.path();
    let a = recorder(&aroot.join("sessions"), Arc::new(AtomicU64::new(0)));
    let b = recorder(&broot.join("sessions"), Arc::new(AtomicU64::new(0)));
    a.start().unwrap();
    b.start().unwrap();
    let a_target = a.observe().stop_target().cloned().unwrap();
    assert!(
        b.stop_observed(&a_target).is_err(),
        "another recorder's target must not authorize Stop"
    );
    assert_eq!(b.status().state, RecordingState::Recording);
    a.stop_observed(&a_target).unwrap();
    b.stop().unwrap();
    assert!(
        until(
            || a.status().state == RecordingState::Idle && b.status().state == RecordingState::Idle
        )
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_native_observation_has_no_stop_target() {
    let root_dir = scratch("native-idle-observation");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    let observation = rec.observe();
    assert_eq!(observation.status().state, RecordingState::Idle);
    assert!(observation.stop_target().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_native_stop_target_exists_during_setup_and_cannot_reach_the_next_attempt() {
    struct Release(Arc<Gate>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let root_dir = scratch("native-stop-during-setup");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let _release = Release(Arc::clone(&gate));
    let tap_gate = Arc::clone(&gate);
    let rec = Arc::new(DaemonRecorder::with_parts(
        root.join("sessions"),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(move || {
            tap_gate.hold();
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(|| fotwd::session::Transcription::Disabled),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    ));
    let start_rec = Arc::clone(&rec);
    let start = tokio::task::spawn_blocking(move || start_rec.start());
    assert!(until(|| rec.status().state == RecordingState::Starting).await);
    let observed = rec.observe();
    assert!(observed.status().session_id.is_none());
    let old = observed
        .stop_target()
        .cloned()
        .expect("setup must already own its stop target");
    let stopped = rec.stop_observed(&old).unwrap();
    assert_eq!(stopped.state, RecordingState::Starting);
    assert!(stopped.preparation_cancel_requested);
    gate.open();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
    rec.start().unwrap();
    assert!(
        rec.stop_observed(&old).is_err(),
        "cancelled preparation cannot stop a later capture"
    );
    assert_eq!(rec.status().state, RecordingState::Recording);
    rec.stop_observed(&rec.observe().stop_target().cloned().unwrap())
        .unwrap();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

fn counted_native_recorder(
    root: &Path,
    configured: Arc<AtomicU64>,
    opened: Arc<AtomicU64>,
) -> DaemonRecorder {
    DaemonRecorder::with_parts(
        root.to_path_buf(),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(move || {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(move || {
            configured.fetch_add(1, Ordering::SeqCst);
            fotwd::session::Transcription::Disabled
        }),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn native_start_without_acknowledgement_never_resolves_transcription_or_opens_capture() {
    for origin in [
        fotw_shell::StartOrigin::Menu,
        fotw_shell::StartOrigin::Hotkey,
    ] {
        let root_dir = scratch(&format!("native-no-ack-{}", origin.label()));
        let root = root_dir.path();
        let configured = Arc::new(AtomicU64::new(0));
        let opened = Arc::new(AtomicU64::new(0));
        let rec =
            counted_native_recorder(&root.join("sessions"), configured.clone(), opened.clone());
        let result = rec.start_native(origin, false, fotwd::session::StopSignal::new());
        if result.is_ok() {
            rec.stop().unwrap();
            assert!(until(|| rec.status().state == RecordingState::Idle).await);
        }
        assert!(
            result.is_err(),
            "unacknowledged native Start must be rejected"
        );
        assert_eq!(configured.load(Ordering::SeqCst), 0);
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        assert!(!root.join("audit.jsonl").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_start_cancelled_before_admission_never_configures_or_opens_capture() {
    let root_dir = scratch("native-precancelled-start");
    let root = root_dir.path();
    let configured = Arc::new(AtomicU64::new(0));
    let opened = Arc::new(AtomicU64::new(0));
    let rec = counted_native_recorder(&root.join("sessions"), configured.clone(), opened.clone());
    let cancel = fotwd::session::StopSignal::new();
    cancel.stop();
    let result = rec.start_native(fotw_shell::StartOrigin::Menu, true, cancel);
    if result.is_ok() {
        rec.stop().unwrap();
        assert!(until(|| rec.status().state == RecordingState::Idle).await);
    }
    assert!(
        result.is_err(),
        "cancelled native Start must not open capture"
    );
    assert_eq!(configured.load(Ordering::SeqCst), 0);
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert!(!root.join("audit.jsonl").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn native_start_records_the_actual_human_origin() {
    let root_dir = scratch("native-start-origin");
    let root = root_dir.path();
    let rec = recorder(&root.join("sessions"), Arc::new(AtomicU64::new(0)));
    rec.start_native(
        fotw_shell::StartOrigin::Hotkey,
        true,
        fotwd::session::StopSignal::new(),
    )
    .unwrap();
    rec.stop().unwrap();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
    let audit = std::fs::read_to_string(root.join("audit.jsonl")).unwrap();
    let starts: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|e| e["event"] == "session_start")
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["origin"], "hotkey");
}

#[tokio::test(flavor = "multi_thread")]
async fn native_start_cancelled_during_configuration_never_opens_capture() {
    struct Release(Arc<Gate>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let root_dir = scratch("native-cancel-during-config");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let _release = Release(gate.clone());
    let configuration_gate = gate.clone();
    let opened = Arc::new(AtomicU64::new(0));
    let tap_count = opened.clone();
    let rec = Arc::new(DaemonRecorder::with_parts(
        root.join("sessions"),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(move || {
            tap_count.fetch_add(1, Ordering::SeqCst);
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(move || {
            configuration_gate.hold();
            fotwd::session::Transcription::Disabled
        }),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    ));
    let cancel = fotwd::session::StopSignal::new();
    let request_cancel = cancel.clone();
    let start_rec = rec.clone();
    let start = tokio::task::spawn_blocking(move || {
        start_rec.start_native(fotw_shell::StartOrigin::Menu, true, request_cancel)
    });
    assert!(until(|| gate.reached()).await);
    cancel.stop();
    gate.open();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert_eq!(rec.status().state, RecordingState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn native_configuration_keeps_observation_and_stop_responsive() {
    struct Release(Arc<Gate>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let root_dir = scratch("native-observe-during-config");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let _release = Release(gate.clone());
    let configuration_gate = gate.clone();
    let opened = Arc::new(AtomicU64::new(0));
    let tap_count = opened.clone();
    let rec = Arc::new(DaemonRecorder::with_parts(
        root.join("sessions"),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(move || {
            tap_count.fetch_add(1, Ordering::SeqCst);
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(move || {
            configuration_gate.hold();
            fotwd::session::Transcription::Disabled
        }),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    ));
    let cancel = fotwd::session::StopSignal::new();
    let request_cancel = cancel.clone();
    let start_rec = rec.clone();
    let start = tokio::task::spawn_blocking(move || {
        start_rec.start_native(fotw_shell::StartOrigin::Menu, true, request_cancel)
    });
    assert!(until(|| gate.reached()).await);
    let observe_rec = rec.clone();
    let observed = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || observe_rec.observe()),
    )
    .await
    .expect("status must not wait for configuration")
    .unwrap();
    assert_eq!(observed.status().state, RecordingState::Preparing);
    assert!(observed.status().session_id.is_none());
    let target = observed
        .stop_target()
        .cloned()
        .expect("preparation stop target");
    let stop_rec = rec.clone();
    let stopped = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || stop_rec.stop_observed(&target)),
    )
    .await
    .expect("Stop must not wait for configuration")
    .unwrap()
    .unwrap();
    assert!(stopped.preparation_cancel_requested);
    assert!(cancel.is_stopped());
    assert!(matches!(
        rec.start(),
        Err(fotw_web::RecorderError::AlreadyRecording)
    ));
    gate.open();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert_eq!(rec.status().state, RecordingState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_audit_releases_preparation_without_configuring_or_opening_capture() {
    let root_dir = scratch("native-audit-reservation");
    let root = root_dir.path();
    std::fs::create_dir(root.join("audit.jsonl")).unwrap();
    let rec = Arc::new(DaemonRecorder::with_parts(
        root.join("sessions"),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(|| panic!("failed audit must not open capture")),
        Box::new(|| panic!("failed audit must not configure transcription")),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    ));
    let cancel = fotwd::session::StopSignal::new();
    let request_cancel = cancel.clone();
    let start_rec = rec.clone();
    let error = tokio::task::spawn_blocking(move || {
        start_rec.start_native(fotw_shell::StartOrigin::Menu, true, request_cancel)
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.to_string().contains("audit log"));
    assert!(cancel.is_stopped());
    assert_eq!(rec.observe().status().state, RecordingState::Idle);
    assert!(rec.observe().stop_target().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn configuration_unwind_releases_only_its_reserved_attempt() {
    let root_dir = scratch("native-config-unwind");
    let root = root_dir.path();
    let attempts = Arc::new(AtomicU64::new(0));
    let factory_attempts = attempts.clone();
    let opened = Arc::new(AtomicU64::new(0));
    let tap_count = opened.clone();
    let rec = Arc::new(DaemonRecorder::with_parts(
        root.join("sessions"),
        tokio::runtime::Handle::current(),
        fotwd::session::SegmentTap::default(),
        fotwd::recording::ReadyTap::default(),
        Box::new(move || {
            tap_count.fetch_add(1, Ordering::SeqCst);
            Ok((
                Box::new(FileAudioSource::from_wav(
                    TapId::system_default(),
                    tone(30.0),
                    ReplaySpeed::Realtime,
                )),
                None,
            ))
        }),
        Box::new(move || {
            if factory_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("injected configuration failure");
            }
            fotwd::session::Transcription::Disabled
        }),
        Box::new(|_, _| None),
        Duration::from_secs(5),
        Duration::from_secs(10),
    ));
    let cancel = fotwd::session::StopSignal::new();
    let request_cancel = cancel.clone();
    let start_rec = rec.clone();
    let failed = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            start_rec.start_native(fotw_shell::StartOrigin::Menu, true, request_cancel)
        }))
    })
    .await
    .unwrap();
    assert!(failed.is_err());
    assert!(cancel.is_stopped());
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert_eq!(rec.observe().status().state, RecordingState::Idle);
    let start_rec = rec.clone();
    let started = tokio::task::spawn_blocking(move || start_rec.start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.state, RecordingState::Recording);
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    rec.stop().unwrap();
    assert!(until(|| rec.status().state == RecordingState::Idle).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_waits_for_background_persistence_after_the_live_slot_is_idle() {
    struct Release(Arc<Gate>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let root_dir = scratch("native-shutdown-persist");
    let root = root_dir.path();
    let gate = Arc::new(Gate::default());
    let _release = Release(gate.clone());
    let rec = gated_recorder(&root.join("sessions"), gate.clone());
    rec.start().unwrap();
    rec.begin_shutdown();
    assert!(until(|| gate.reached()).await);
    assert_eq!(rec.status().state, RecordingState::Idle);
    assert!(rec.status().last_failure.is_none());
    let waiting = rec.shutdown_status();
    assert!(waiting.closing);
    assert_eq!(waiting.outstanding, 1);
    assert!(!waiting.drained(), "Idle is not save completion");
    assert!(
        rec.start().is_err(),
        "shutdown must refuse new dashboard admission"
    );
    assert!(
        rec.start_native(
            fotw_shell::StartOrigin::Hotkey,
            true,
            fotwd::session::StopSignal::new()
        )
        .is_err()
    );
    gate.open();
    assert!(until(|| rec.shutdown_status().drained()).await);
    assert!(
        rec.shutdown_status().save_failed,
        "the injected finisher deliberately confirms no save"
    );
    assert!(until(|| rec.status().last_failure.is_some()).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_persistence_worker_releases_ownership_and_reports_unconfirmed_save() {
    let root_dir = scratch("native-shutdown-save-panic");
    let root = root_dir.path();
    let rec = recorder_with(
        &root.join("sessions"),
        Box::new(|_, _| panic!("injected save failure")),
    );
    rec.start().unwrap();
    rec.begin_shutdown();
    assert!(until(|| rec.shutdown_status().drained()).await);
    assert!(rec.shutdown_status().save_failed);
    assert!(until(|| rec.status().last_failure.is_some()).await);
}
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_before_start_refuses_configuration_audit_and_capture() {
    let root_dir = scratch("native-shutdown-before-start");
    let root = root_dir.path();
    let configured = Arc::new(AtomicU64::new(0));
    let opened = Arc::new(AtomicU64::new(0));
    let rec = counted_native_recorder(&root.join("sessions"), configured.clone(), opened.clone());
    rec.begin_shutdown();
    assert!(rec.shutdown_status().drained());
    assert!(rec.start().is_err());
    assert!(
        rec.start_native(
            fotw_shell::StartOrigin::Menu,
            true,
            fotwd::session::StopSignal::new()
        )
        .is_err()
    );
    assert_eq!(configured.load(Ordering::SeqCst), 0);
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert!(!root.join("audit.jsonl").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_leaves_a_session_alone_while_its_live_finisher_is_saving() {
    use fotw_pipeline::capture_clock::CaptureOwner;
    let root_dir = scratch("lease-while-saving");
    let root = root_dir.path();
    let sessions = root.join("sessions");
    let gate = Arc::new(Gate::default());
    let rec = gated_recorder(&sessions, gate.clone());
    rec.start().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    rec.stop().unwrap();
    if !until(|| gate.reached()).await {
        gate.open();
        panic!("finisher did not reach the gate");
    }
    let dir = std::fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let during = CaptureOwner::recover(&dir);
    gate.open();
    assert_eq!(during.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert!(until(|| CaptureOwner::recover(&dir).is_ok()).await);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn objection_discards_the_active_capture_without_running_the_finisher() {
    let root = scratch("object-discard");
    let finished = Arc::new(AtomicU64::new(0));
    let recorder = Arc::new(recorder(root.path(), finished.clone()));
    let start = recorder.clone();
    let status = tokio::task::spawn_blocking(move || start.start())
        .await
        .unwrap()
        .unwrap();
    let session = status.session_id.unwrap();
    assert!(recorder.object("stale-session").is_err());
    recorder.object(&session).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while recorder.status().state != RecordingState::Idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(finished.load(Ordering::Relaxed), 0);
    assert!(!root.path().join(session).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_start_saves_a_disclosure_acknowledgement_with_the_meeting() {
    let root = scratch("confirmed-disclosure");
    let (saved, result) = std::sync::mpsc::sync_channel(1);
    let recorder = recorder_with(
        root.path(),
        Box::new(move |_root, outcome| {
            let mut db =
                fotw_store::Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
            let id = fotwd::persist::persist_session(&mut db, outcome, "Confirmed").unwrap();
            saved.send(db.export_meeting(&id).unwrap()).unwrap();
            None
        }),
    );
    recorder.start_with_acknowledgement().unwrap();
    recorder.stop().unwrap();
    let doc =
        tokio::task::spawn_blocking(move || result.recv_timeout(Duration::from_secs(10)).unwrap())
            .await
            .unwrap();
    assert_eq!(doc.meeting.disclosed, 1);
    assert_eq!(doc.disclosures.len(), 1);
    assert_eq!(doc.disclosures[0].channel, "acknowledgement");
    assert!(doc.disclosures[0].disclosed_at_ms <= doc.meeting.started_at_ms);
}

/// Dictation shares the recorder's process and may restart it to free a
/// stuck microphone (docs/specs/MURMUR_MERGE.md D11). Once that restart is
/// permitted nothing may begin; if it is called off, recording works again.
#[tokio::test(flavor = "multi_thread")]
async fn a_permitted_restart_refuses_new_recordings_until_it_is_called_off() {
    let root_dir = scratch("relaunching-refuses-start");
    let root = root_dir.path();
    let configured = Arc::new(AtomicU64::new(0));
    let opened = Arc::new(AtomicU64::new(0));
    let rec = Arc::new(counted_native_recorder(
        &root.join("sessions"),
        configured.clone(),
        opened.clone(),
    ));
    let gate = fotwd::quiescence::Quiescence::new(rec.clone());
    assert!(gate.quiescent(), "{:?}", gate.busy());
    assert!(gate.permit_restart());

    let refused = rec.start().expect_err("the dashboard start is refused");
    assert!(format!("{refused:?}").contains("restarting"), "{refused:?}");
    assert!(
        rec.start_native(
            fotw_shell::StartOrigin::Hotkey,
            true,
            fotwd::session::StopSignal::new()
        )
        .is_err(),
        "and so is the hotkey"
    );
    assert_eq!(opened.load(Ordering::SeqCst), 0, "no capture was opened");
    assert!(!rec.shutdown_status().closing, "this is not a shutdown");

    // Other work appears before the restart happens: the gate says no and
    // the refusal is lifted.
    let gate = fotwd::quiescence::Quiescence::new(rec.clone()).also("a model install", || true);
    assert_eq!(gate.busy(), ["a model install"]);
    assert!(!gate.permit_restart());
    rec.start().expect("recording works again");
    assert!(until(|| rec.status().state == RecordingState::Recording).await);

    // And a recording in progress is a reason on its own.
    let gate = fotwd::quiescence::Quiescence::new(rec.clone());
    assert!(gate.busy().contains(&"recording"), "{:?}", gate.busy());
    assert!(!gate.permit_restart());
    let _ = rec.stop();
}
