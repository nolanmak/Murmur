//! The seam between the UI and whatever actually opens an audio tap.
//!
//! `fotw-web` cannot start a recording and must not learn how. Core Audio
//! lives in `fotw-audio`, session lifecycle in `fotwd`, and `just seam` fails
//! the build if any of the platform device or buffer types appears outside
//! `fotw-audio/src/platform/macos/` — this comment does not spell them for
//! exactly that reason. So the web layer takes a trait, exactly
//! as it takes [`MeetingSource`](crate::source::MeetingSource) for the
//! library, and `fotwd` supplies the implementation that knows about devices.
//!
//! # Why the status is data and never a status code
//!
//! "Nothing is recording" is `200 {"state":"idle"}` rather than a 404 or a
//! 409. A status code that varied with recording state would answer *is this
//! person in a meeting right now* to anything that could reach the port, and
//! that is the one fact ING-09 is written to withhold. The HTTP layer says
//! only whether the request was well-formed and authorised; what the recorder
//! is doing is in the body.

use serde::{Deserialize, Serialize};

/// What the recorder is doing, as one word.
///
/// The UI switches on this, so its wire spelling is part of the contract
/// rather than an implementation detail — see the test that pins it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    /// No capture in flight.
    Idle,
    /// Preparing a recording; no capture clock exists yet.
    Preparing,
    /// Native capture setup is underway; it may already have buffered audio.
    Starting,
    /// Capture is running.
    Recording,
    /// Capture has stopped; the meeting is still being written to the library.
    ///
    /// The name matches `fotw_shell::Phase::Finishing`, which has modelled
    /// this correctly since the menu bar shipped. The dashboard had only two
    /// words, so it spent the whole of finalization saying `recording` — a
    /// clock that kept climbing after Stop and a button that still offered to
    /// stop something (#77). The recorder's slot is occupied here, so a second
    /// Start is refused exactly as it is while recording.
    Finishing,
}

/// A capture source. Kept separate from provider/transcription failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    /// Computer output.
    System,
    /// Local microphone.
    Mic,
}

/// What has been observed about this source's audio delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDelivery {
    /// Startup has not yet demonstrated sustained audio delivery.
    Confirming,
    /// Sustained delivery has been confirmed.
    Healthy,
    /// Silence without evidence that the device failed.
    Quiet,
    /// A bounded retry episode is in progress.
    Recovering,
    /// Automatic retry budget is exhausted.
    Exhausted,
    /// Native resources remain retained; the app must restart before reopening.
    CleanupBlocked,
    /// The recording has stopped.
    Stopped,
    /// This source could not be opened.
    Unavailable,
}

/// Content-free health of one source; no native error text or device identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCaptureStatus {
    /// Delivery state.
    pub state: CaptureDelivery,
    /// Attempts spent in the current episode.
    pub attempts: u32,
    /// Episode ceiling.
    pub max_attempts: u32,
    /// Remaining delay for a queued attempt.
    pub retry_in_ms: Option<u64>,
}

/// Independent health for each capture source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureHealth {
    /// Computer output.
    pub system: SourceCaptureStatus,
    /// Microphone.
    pub mic: SourceCaptureStatus,
    /// System audio could not start and is being retried, so other people may
    /// be missing.
    #[serde(default)]
    pub microphone_only: bool,
}

/// Current source lifecycle. Closed legacy streams do not prove full coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechState {
    /// Cloud is selected by the durable runtime; not a socket-health assertion.
    Cloud,
    /// Sticky local inference is selected by the durable runtime.
    Local,
    /// A legacy stream has not yet opened.
    Connecting,
    /// A legacy stream reports Open.
    Open,
    /// A legacy cloud stream is retrying.
    Reconnecting,
    /// A legacy stream closed; durable coverage is not measured.
    Closed,
    /// Durable coverage accounts for all frozen input.
    Complete,
    /// Audio is retained with pending or failed transcription.
    Incomplete,
}

/// Content-free engine provenance and coverage on one original audio source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechSourceStatus {
    /// Microphone or computer output, never an inferred speaker identity.
    pub source: CaptureSource,
    /// Actual stream's provider and model, not the next-recording preference.
    pub provider: String,
    /// Actual engine model identity.
    pub model: String,
    /// Verified revision when the runtime recorded one.
    pub revision: Option<String>,
    /// Stream lifecycle, separate from capture lifecycle.
    pub state: SpeechState,
    /// Per-source provider epoch and original audio offset. None for legacy streams.
    pub epoch: Option<u64>,
    /// Epoch boundary on the original audio clock.
    pub from_ms: Option<u64>,
    /// Stable switch-reason code. None for an initial engine.
    pub switch_reason: Option<String>,
    /// Actual provider before the switch, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_provider: Option<String>,
    /// Uncommitted audio duration; None when the runtime cannot measure it.
    pub pending_audio_ms: Option<u64>,
    /// Backend streaming capabilities; None means unknown, not supported.
    pub word_timestamps_supported: Option<bool>,
    /// Whether this backend supports streaming speaker labels.
    pub diarization_supported: Option<bool>,
    /// Native worker liveness when measured. None for older runtimes.
    pub worker_running: Option<bool>,
    /// Actionable current failure without transcript content or credentials.
    pub error: Option<String>,
    /// Live captions on this source (#245), when they run. `paused` means
    /// the caption engine failed repeatedly and is off for the session;
    /// recording and final text are unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captions: Option<CaptionStatus>,
}

/// Live-caption state of one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionStatus {
    /// Captions are running.
    Live,
    /// Off for the rest of the session after repeated caption-engine errors.
    Paused,
}

/// What the recorder is doing, with the timings the UI renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingStatus {
    /// Capture session identity (also carried by live deltas), not a saved meeting ID.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Scheduled automatic stop, in epoch milliseconds; absent for older
    /// recorders and while idle. Enforced by the daemon, not the browser.
    #[serde(default)]
    pub auto_stop_at_ms: Option<u64>,
    /// Idle, preparing, starting, recording or finishing. Never absent: the UI switches
    /// on this word; preparing has no capture clock.
    pub state: RecordingState,
    /// Epoch milliseconds capture began; `null` while idle.
    ///
    /// Deliberately `null` rather than absent or zero: the UI renders a
    /// "recording since HH:MM" from it, and zero is a value that renders.
    pub started_at_ms: Option<u64>,
    /// How long the meeting has run, in milliseconds; `null` while idle.
    ///
    /// While recording this counts up. While finishing it is *frozen* at the
    /// length the meeting ended on: capture has stopped, so the session cannot
    /// get any longer, and a number that kept moving would be a lie the user
    /// watches (#77).
    pub elapsed_ms: Option<u64>,
    /// Epoch milliseconds capture stopped; `null` unless finishing.
    ///
    /// Carried rather than derived from `started_at_ms + elapsed_ms` because
    /// the daemon genuinely holds it, and a client that reconstructed it would
    /// be reconstructing the one value this state exists to freeze. Defaulted
    /// so an older client's stored body still deserializes.
    #[serde(default)]
    pub ended_at_ms: Option<u64>,
    /// User-facing failure of the last recording, while idle. Kept in memory
    /// until the next capture, including when no library row could be created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
    /// What the transcription provider last failed with, or `null`.
    ///
    /// Surfaced live rather than only at the end. Two Deepgram bugs each
    /// killed the stream on connect and produced nothing anywhere, so hours of
    /// audio were recorded beside an empty transcript that looked exactly like
    /// a quiet meeting. `null` means nothing has gone wrong; it is never an
    /// empty string, which the UI would render as a blank warning.
    #[serde(default)]
    pub transcription_error: Option<String>,
    /// Independent capture health, absent when the backend has no monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_health: Option<CaptureHealth>,
    /// Stop/cancel is waiting for owned model or capture setup to finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preparation_cancel_requested: bool,
    /// Actual active-source transcription telemetry; older recorders omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speech_status: Vec<SpeechSourceStatus>,
    /// User-facing label of an explicitly enabled, unqualified audio processor
    /// (experimental echo cancellation). Absent for every default recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental_processing: Option<String>,
}

impl RecordingStatus {
    /// Nothing in flight.
    #[must_use]
    pub fn idle() -> Self {
        Self {
            state: RecordingState::Idle,
            auto_stop_at_ms: None,
            session_id: None,
            started_at_ms: None,
            elapsed_ms: None,
            ended_at_ms: None,
            last_failure: None,
            transcription_error: None,
            capture_health: None,
            preparation_cancel_requested: false,
            speech_status: Vec::new(),
            experimental_processing: None,
        }
    }

    /// No audio has started; cancellation can still be requested.
    #[must_use]
    pub fn preparing(cancel_requested: bool) -> Self {
        Self {
            state: RecordingState::Preparing,
            preparation_cancel_requested: cancel_requested,
            ..Self::idle()
        }
    }

    /// Native capture setup has begun. Stop may retain buffered audio.
    #[must_use]
    pub fn starting(stop_requested: bool) -> Self {
        let mut status = Self::preparing(stop_requested);
        status.state = RecordingState::Starting;
        status
    }

    /// Capture running since `started_at_ms`.
    #[must_use]
    pub fn recording(started_at_ms: u64, elapsed_ms: u64) -> Self {
        Self {
            state: RecordingState::Recording,
            auto_stop_at_ms: None,
            session_id: None,
            started_at_ms: Some(started_at_ms),
            elapsed_ms: Some(elapsed_ms),
            ended_at_ms: None,
            last_failure: None,
            transcription_error: None,
            capture_health: None,
            preparation_cancel_requested: false,
            speech_status: Vec::new(),
            experimental_processing: None,
        }
    }

    /// Capture stopped at `ended_at_ms`; the meeting is still being written.
    ///
    /// `elapsed_ms` is computed here rather than passed in so there is one
    /// place the frozen clock can come from, and it cannot disagree with the
    /// two timestamps beside it.
    #[must_use]
    pub fn finishing(started_at_ms: u64, ended_at_ms: u64) -> Self {
        Self {
            state: RecordingState::Finishing,
            auto_stop_at_ms: None,
            session_id: None,
            started_at_ms: Some(started_at_ms),
            elapsed_ms: Some(ended_at_ms.saturating_sub(started_at_ms)),
            ended_at_ms: Some(ended_at_ms),
            last_failure: None,
            transcription_error: None,
            capture_health: None,
            preparation_cancel_requested: false,
            speech_status: Vec::new(),
            experimental_processing: None,
        }
    }

    /// Attach the capture identity once the taps are ready.
    #[must_use]
    pub fn with_session_id(mut self, id: Option<String>) -> Self {
        self.session_id = id;
        self
    }

    /// Attach the daemon's recording deadline.
    #[must_use]
    pub fn with_auto_stop_at_ms(mut self, deadline: u64) -> Self {
        self.auto_stop_at_ms = Some(deadline);
        self
    }

    /// Name an explicitly enabled experimental processor; blank means none.
    #[must_use]
    pub fn with_experimental_processing(mut self, label: Option<String>) -> Self {
        self.experimental_processing = label.filter(|l| !l.trim().is_empty());
        self
    }

    /// Attach the provider's last failure, if there is one.
    #[must_use]
    pub fn with_transcription_error(mut self, error: Option<String>) -> Self {
        self.transcription_error = error.filter(|e| !e.trim().is_empty());
        self
    }

    /// Attach actual stream metadata, independently of capture health.
    #[must_use]
    pub fn with_speech_status(mut self, status: Vec<SpeechSourceStatus>) -> Self {
        self.speech_status = status;
        self
    }

    /// Attach a content-free snapshot of both capture sources.
    #[must_use]
    pub fn with_capture_health(mut self, health: Option<CaptureHealth>) -> Self {
        self.capture_health = health;
        self
    }

    /// Whether capture is in flight — a live tap, a running clock.
    ///
    /// Deliberately false while finishing: the microphone is closed and the
    /// session cannot get any longer. Callers asking "may I start?" want
    /// [`RecordingStatus::is_active`] instead.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.state == RecordingState::Recording
    }

    /// Whether the recorder's single slot is occupied.
    ///
    /// True while recording *and* while finishing: a Start arriving during
    /// finalization would open a second tap on the same device, so the slot
    /// stays taken until the meeting is on disk.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.state != RecordingState::Idle
    }
}

/// Why a start or a stop did not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum RecorderError {
    /// Start was called while capture was already running.
    ///
    /// Not a failure the user needs to see — a double-clicked button produces
    /// it — but the recorder must not open a second tap on the same device.
    #[error("already recording")]
    AlreadyRecording,

    /// Stop was called with nothing in flight.
    #[error("not recording")]
    NotRecording,

    /// The device, the library or the consent gate refused.
    #[error("{0}")]
    Failed(String),
}

/// Anything that can start and stop a recording on the UI's behalf.
///
/// `Send + Sync + 'static` because the handlers hand it to
/// [`tokio::task::spawn_blocking`]: opening a Core Audio tap blocks, and
/// blocking a runtime worker would stall the live delta stream of the very
/// meeting being started.
pub trait RecorderControl: Send + Sync + 'static {
    /// Begin capturing, returning the state that results.
    ///
    /// The implementation owns the consent obligations that survive the HTTP
    /// layer — the audit entry (CON-08) and the jurisdiction escalation
    /// (CON-05) — because they must hold for the AppKit shell and the CLI too,
    /// and a rule enforced in a handler is a rule the next caller forgets.
    ///
    /// # Errors
    ///
    /// [`RecorderError::AlreadyRecording`] if capture is in flight, or
    /// [`RecorderError::Failed`] if the device or the library refused.
    fn start(&self) -> Result<RecordingStatus, RecorderError>;

    /// Begin capture after receiving an explicit pre-flight consent acknowledgement.
    fn start_with_acknowledgement(&self) -> Result<RecordingStatus, RecorderError> {
        self.start()
    }

    /// Stop capturing and finalize the session.
    ///
    /// Returns as soon as the tap is closed, not when the meeting is on disk:
    /// encoding a long call takes minutes and an HTTP handler cannot wait for
    /// it. The status that comes back is therefore
    /// [`RecordingState::Finishing`], with the clock frozen at the meeting's
    /// final length — an implementation that answers `Idle` here is claiming a
    /// meeting exists in the library before it does.
    ///
    /// # Errors
    ///
    /// [`RecorderError::NotRecording`] if nothing is in flight, or
    /// [`RecorderError::Failed`] if finalizing failed.
    fn stop(&self) -> Result<RecordingStatus, RecorderError>;

    /// Stop and discard the entire named capture when a participant objects.
    fn object(&self, _session_id: &str) -> Result<RecordingStatus, RecorderError> {
        Err(RecorderError::Failed(
            "This recorder does not support discarding captures.".into(),
        ))
    }

    /// Queue a retry for an exhausted source in the named active session.
    /// The session ID fences late requests from old tabs. Implementations must
    /// refuse finishing/stopped sessions and sources that are not exhausted.
    fn retry_capture(
        &self,
        _session_id: &str,
        _source: CaptureSource,
    ) -> Result<(), RecorderError> {
        Err(RecorderError::Failed("capture retry is unavailable".into()))
    }

    /// What is happening right now. Must not block for long: the UI polls it.
    fn status(&self) -> RecordingStatus;
}
