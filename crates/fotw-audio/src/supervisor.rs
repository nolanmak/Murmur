//! Recovery: tearing a dead tap down and building a new one mid-session.
//!
//! [`crate::watchdog`] decides *that* a tap is broken and
//! [`crate::device_change`] reports that the hardware moved. This module is
//! what does something about it, and it is where the two issues meet: the
//! response to both is the same full teardown and rebuild.
//!
//! # The rebuild is all-or-nothing, in order
//!
//! docs/REQUIREMENTS.md 6.4 and issue #25 both specify the whole sequence and
//! both say partial recovery — IOProc-only, aggregate-only — is unreliable:
//!
//! ```text
//! AudioDeviceStop -> AudioDeviceDestroyIOProcID
//!   -> AudioHardwareDestroyAggregateDevice -> AudioHardwareDestroyProcessTap
//!   -> recreate tap -> recreate aggregate -> new IOProc -> AudioDeviceStart
//! ```
//!
//! Above the seam, stop and drop the old tap before asking the factory for a
//! replacement. macOS stop explicitly unregisters and drains callbacks before
//! releasing the aggregate and process tap. Incomplete teardown fences all
//! subsequent attempts; errors with confirmed release may still recover.
//!
//! # Nothing already written is ever lost
//!
//! Recovery never touches the WAL, the ring, the encoder or the STT stream.
//! It replaces one `AudioTap` behind an unchanged [`crate::FrameSink`], so the
//! bytes already on disk are not rewound, truncated or reopened, and the
//! session continues into the same files.
//!
//! # A gap is a gap, and there are two kinds
//!
//! This is the part that is easy to get subtly and permanently wrong.
//!
//! When a tap **starves**, nothing at all was written for the outage. The
//! recording has a *hole*. If the samples either side are simply concatenated,
//! every timestamp after the hole moves earlier by the length of the outage —
//! note anchors, STT offsets, the two-stream alignment, the lot — and nothing
//! downstream can detect it. So [`GapKind::Unwritten`] carries
//! [`CaptureGap::frames_to_pad`]: the writer inserts exactly that much silence
//! and byte offset stays equal to session time.
//!
//! When a tap goes **digitally silent**, the IOProc kept firing and zeros were
//! written for every one of those seconds. The timeline is intact; only the
//! content is gone. Padding *that* would shift everything after the stall
//! later by the length of the stall — the same corruption in the opposite
//! direction. So [`GapKind::Silent`] pads nothing and exists purely to tell
//! the user, and support, that those minutes are not real audio.
//!
//! A silence stall therefore produces **two** gaps: the silent stretch that
//! was captured, then the rebuild window that was not.
//!
//! # Why recovery gives up, twice, for two different reasons
//!
//! **Rebuilds that fail.** A machine whose audio stack is genuinely broken
//! fails every rebuild, and retrying in a tight loop helps nobody. Attempts
//! are bounded ([`SupervisorConfig::max_attempts`]) and exponentially spaced,
//! and after the ceiling the supervisor says so once and stops. Device
//! notifications cannot replenish the budget. An explicit user retry starts
//! another episode, preserving the outage and the attempt-spacing floor.
//!
//! **Rebuilds that succeed and change nothing.** This is the subtler one and
//! it is the safety net under the silence rule. A denied system-audio grant
//! delivers permanent silence and never an error (docs/REQUIREMENTS.md 6.3);
//! so does a genuinely quiet meeting, which the corroboration signal cannot
//! reliably tell apart (see [`crate::watchdog`]). Either way the rebuild
//! succeeds, the silence continues, and the fault recurs on a timer. Without a
//! second ceiling that is a rebuild every thirty seconds for the length of the
//! meeting, each one spending a gap and firing a notification — turning a bad
//! recording into a shredded one and training the user to ignore the warning
//! that matters.
//!
//! Repeated faults count toward
//! [`SupervisorConfig::max_ineffective_recoveries`] until ten seconds of healthy
//! delivery confirms recovery. At the ceiling the supervisor stops acting on
//! faults and says so once. It keeps watching and delivering audio: sustained
//! frame progress with audible evidence releases quarantine, but a brief burst
//! from a flapping device cannot reset the budget.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crate::clock::Clock;
use crate::device_change::{Debounce, DeviceChangeKind, DeviceChangeSignal, DeviceChanges};
use crate::error::{CleanupState, TapError};
use crate::format::StreamFormat;
use crate::frames::{CaptureTimestamp, FrameFlags, FrameSink};
use crate::ids::TapId;
use crate::tap::AudioTap;
use crate::watchdog::{Fault, OutputProbe, TapActivity, Verdict, Watchdog, WatchdogConfig};

/// Whether the writer has to insert anything for this gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GapKind {
    /// **No samples were captured for this interval.** The writer must insert
    /// [`CaptureGap::frames_to_pad`] frames of silence, or every timestamp
    /// after the gap shifts earlier by its length.
    Unwritten,
    /// **Samples were captured and they were digitally silent.** They are
    /// already in the file; inserting more would shift everything after the
    /// gap later. The marker exists to tell the user the content is lost.
    Silent,
}

/// Why a gap exists. Written into the session manifest verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GapReason {
    /// The tap stopped delivering buffers.
    TapStalledNoBuffers,
    /// The tap delivered bit-exact silence while output was running.
    TapStalledSilent,
    /// A device change forced a rebuild.
    DeviceChanged,
    /// Sleep and the subsequent capture restart.
    SleepWake,
    /// The time spent tearing the old tap down and building the new one.
    RebuildWindow,
    /// A callback explicitly reported an invalidated device or stream format.
    CallbackFault,
    /// The optional source could not be opened or started at recording startup.
    InitiallyUnavailable,
}

impl GapReason {
    /// A stable identifier for the manifest.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TapStalledNoBuffers => "tap-stall-no-buffers",
            Self::TapStalledSilent => "tap-stall-silent",
            Self::DeviceChanged => "device-changed",
            Self::SleepWake => "sleep-wake",
            Self::RebuildWindow => "rebuild-window",
            Self::CallbackFault => "callback-fault",
            Self::InitiallyUnavailable => "initially-unavailable",
        }
    }
}

impl std::fmt::Display for GapReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An interval of the recording that is not what it appears to be.
///
/// Times are on the process-wide host clock ([`crate::clock`]), which is what
/// every tap stamps from, so the caller subtracts its own session epoch to get
/// the session-relative milliseconds the manifest wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureGap {
    /// Host-clock start.
    pub start_ns: u64,
    /// Host-clock end.
    pub end_ns: u64,
    /// Whether the writer must pad.
    pub kind: GapKind,
    /// Why it happened.
    pub reason: GapReason,
}

impl CaptureGap {
    /// Length in nanoseconds.
    #[must_use]
    pub const fn duration_ns(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Length in milliseconds, rounded down.
    #[must_use]
    pub const fn duration_ms(&self) -> u64 {
        self.duration_ns() / 1_000_000
    }

    /// Frames of silence the writer must insert to keep the timeline honest.
    ///
    /// Zero for [`GapKind::Silent`], whose samples are already in the file.
    #[must_use]
    pub fn frames_to_pad(&self, sample_rate_hz: u32) -> u64 {
        if self.kind == GapKind::Silent {
            return 0;
        }
        let ns = u128::from(self.duration_ns());
        let frames = ns * u128::from(sample_rate_hz) / 1_000_000_000;
        u64::try_from(frames).unwrap_or(u64::MAX)
    }

    /// Interleaved samples the writer must insert, for a given stream format.
    #[must_use]
    pub fn samples_to_pad(&self, format: StreamFormat) -> u64 {
        self.frames_to_pad(format.sample_rate_hz)
            .saturating_mul(u64::from(format.channels))
    }
}

/// Something the layer above needs to know, and usually the user too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthEvent {
    /// A stall was detected and recovery is starting.
    ///
    /// Not shown to the user on its own — the recovery may be invisible and
    /// instant — but issue #25 asks for it in the session log so support can
    /// diagnose the macOS 26 defect from a bug report.
    StallDetected {
        /// Which tap.
        tap: TapId,
        /// What was wrong.
        fault: Fault,
    },
    /// A device change arrived and was acted on.
    DeviceChanged {
        /// Which tap.
        tap: TapId,
        /// What changed.
        changes: DeviceChanges,
        /// Whether it caused a full rebuild.
        rebuilt: bool,
    },
    /// A tap successfully restarted. This legacy name denotes the format/gap
    /// boundary, not proven audio health. Writers must apply it immediately;
    /// user interfaces wait for `DeliveryConfirmed` or a healthy snapshot.
    Recovered {
        /// Which tap.
        tap: TapId,
        /// Which attempt succeeded, counting from 1.
        attempt: u32,
        /// The **new** authoritative format. A Bluetooth headset engaging HFP
        /// changes it mid-meeting, and a converter left on the old ASBD
        /// produces garbage audio rather than none.
        format: StreamFormat,
        /// What the recording lost, and what the writer must do about it.
        gaps: Vec<CaptureGap>,
    },
    /// Ten seconds of sustained delivery confirmed recovery. Emitted once
    /// after each recovery, separately from the writer's restart boundary.
    DeliveryConfirmed {
        /// Which tap.
        tap: TapId,
    },
    /// A rebuild attempt failed; another is scheduled.
    RecoveryFailed {
        /// Which tap.
        tap: TapId,
        /// Which attempt failed, counting from 1.
        attempt: u32,
        /// The platform's complaint.
        error: String,
        /// How long until the next attempt.
        retry_in: Duration,
    },
    /// Recovery was abandoned after the attempt ceiling.
    GaveUp {
        /// Which tap.
        tap: TapId,
        /// How many attempts were made.
        attempts: u32,
        /// The last failure.
        error: String,
    },
    /// Rebuilding keeps succeeding and keeps not helping, so supervision has
    /// paused until sustained healthy delivery confirms recovery.
    ///
    /// Distinct from [`HealthEvent::GaveUp`] because the cause is different
    /// and so is the advice: starts succeed, but delivery may still flap or
    /// remain silent because the meeting is quiet or permission is denied.
    RecoveryIneffective {
        /// Which tap.
        tap: TapId,
        /// How many rebuilds failed to restore sustained healthy delivery.
        rebuilds: u32,
        /// The fault that kept recurring.
        fault: Fault,
    },
    /// Silence that could not be corroborated has run past the notice
    /// threshold. §6.3's banner. Never a rebuild.
    NoAudioDetected {
        /// Which tap.
        tap: TapId,
        /// How long the silence has run.
        for_ns: u64,
    },
}

impl HealthEvent {
    /// Whether the user should be shown this.
    ///
    /// "A silent auto-recovery that loses 30 seconds is better than losing
    /// everything, but the user still needs to know the recording had a gap."
    #[must_use]
    pub const fn is_user_visible(&self) -> bool {
        match self {
            Self::Recovered { .. }
            | Self::DeliveryConfirmed { .. }
            | Self::GaveUp { .. }
            | Self::RecoveryIneffective { .. }
            | Self::NoAudioDetected { .. } => true,
            // Diagnostics. A stall that was recovered in 300 ms is a log line,
            // not an interruption; the Recovered event is what the user sees.
            Self::StallDetected { .. }
            | Self::DeviceChanged { .. }
            | Self::RecoveryFailed { .. } => false,
        }
    }

    /// What to tell the user.
    ///
    /// Always names the amount of audio at stake: "we recovered" without "and
    /// this much is missing" is the kind of reassurance that turns into a
    /// support ticket three weeks later when the transcript has a hole in it.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::StallDetected { fault, .. } => format!("Audio capture stalled: {fault}."),
            Self::DeviceChanged {
                changes, rebuilt, ..
            } => {
                if *rebuilt {
                    format!("Audio device changed ({changes}); rebuilding capture.")
                } else {
                    format!("Audio device changed ({changes}); capture continues.")
                }
            }
            Self::Recovered { gaps, .. } => {
                let lost: u64 = gaps.iter().map(CaptureGap::duration_ns).sum();
                format!(
                    "Audio capture restarted; confirming healthy delivery. {} of this recording is missing.",
                    human_secs(lost)
                )
            }
            Self::DeliveryConfirmed { .. } => "Audio capture: healthy delivery confirmed.".into(),
            Self::RecoveryFailed { attempt, error, .. } => {
                format!("Audio capture rebuild attempt {attempt} failed: {error}")
            }
            Self::GaveUp {
                attempts, error, ..
            } => format!(
                "Audio capture could not be restarted after {attempts} attempts \
                 ({error}). Automatic retries are paused. Recording continues, \
                 but audio from this source may be missing."
            ),
            Self::RecoveryIneffective { rebuilds, .. } => format!(
                "Restarting audio capture {rebuilds} times did not restore sustained \
                 audio. Automatic restarts are paused until ten seconds of \
                 healthy audio delivery confirms recovery. \
                 Check the audio device connection. For system audio, also \
                 check playback and System Settings > Privacy & Security > \
                 Screen & System Audio Recording."
            ),
            Self::NoAudioDetected { for_ns, .. } => format!(
                "No audio detected for {}. Check that system audio recording is \
                 allowed in System Settings > Privacy & Security > Screen & \
                 System Audio Recording.",
                human_secs(*for_ns)
            ),
        }
    }
}

fn human_secs(ns: u64) -> String {
    format!("{:.1} s", ns as f64 / 1e9)
}

/// What one [`CaptureSupervisor::poll`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    /// Not started, or stopped by the caller. Nothing is supervised.
    Stopped,
    /// Audio is flowing.
    Healthy,
    /// Silence that cannot be corroborated. Surface it; do not rebuild.
    NoAudio {
        /// How long the silence has run.
        for_ns: u64,
    },
    /// Waiting out a debounce window or a retry backoff.
    Waiting,
    /// The tap was torn down and rebuilt this poll.
    Rebuilt,
    /// A rebuild attempt failed; another is scheduled.
    Retrying,
    /// Recovery was abandoned. The session continues without this leg.
    Abandoned,
}

/// A source's delivery state, distinct from whether a device handle opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    /// The tap started, but sustained delivery is not yet confirmed.
    Confirming,
    /// Sustained delivery has been observed and no subsequent fault detected.
    Healthy,
    /// Silence without corroborating evidence of a broken tap.
    Quiet,
    /// The tap is absent while a bounded recovery episode runs.
    Recovering,
    /// Automatic attempts are exhausted; explicit retry is available.
    Exhausted,
    /// Native resources remain retained; reopening requires process restart.
    CleanupBlocked,
    /// Supervision has ended.
    Stopped,
}

/// A bounded, content-free snapshot for recorder status and user interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryStatus {
    /// Current delivery state.
    pub state: DeliveryState,
    /// Recovery attempts spent in the current episode.
    pub attempts: u32,
    /// Configured episode ceiling.
    pub max_attempts: u32,
    /// Remaining delay before a scheduled attempt, in milliseconds.
    pub retry_in_ms: Option<u64>,
}

/// Thresholds and policy for [`CaptureSupervisor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Which tap this supervises, for events and logs.
    pub id: TapId,
    /// Stall-detection thresholds.
    pub watchdog: WatchdogConfig,
    /// How long the device-change notifications must be quiet before acting.
    ///
    /// Issue #26 specifies 300 ms: one AirPods connect raises several
    /// notifications, and rebuilding on the first means rebuilding again on
    /// the third.
    pub device_change_debounce: Duration,
    /// The longest the debounce may postpone a rebuild.
    ///
    /// A device that chatters would otherwise defer the rebuild forever, and
    /// "forever" is a meeting that never gets recorded.
    pub device_change_debounce_ceiling: Duration,
    /// Delay before the second rebuild attempt. Doubles with the episode
    /// attempt number, subject to the retry ceiling and interval floor.
    pub retry_backoff: Duration,
    /// Ceiling on the doubling.
    pub max_retry_backoff: Duration,
    /// Attempts per recovery episode, counting both failed and successful
    /// starts. Ten seconds of sustained health or an explicit user retry
    /// earns a new budget. Initial session startup is not a recovery attempt.
    pub max_attempts: u32,
    /// How many rebuilds may succeed without bringing any audible audio back
    /// before supervision pauses.
    ///
    /// The safety net under the silence rule, whose corroboration signal
    /// cannot reliably distinguish a stalled tap from a quiet meeting (see
    /// [`crate::watchdog`]). Three, with the default 30 s threshold, means a
    /// meeting that simply goes quiet costs at most three short gaps and one
    /// notification over two minutes rather than one every thirty seconds
    /// forever. Reset requires ten seconds of sustained healthy delivery; a
    /// brief burst from a flapping device does not earn a new budget.
    pub max_ineffective_recoveries: u32,
    /// Which ordinary device changes are worth a rebuild. Wake always fences
    /// the old tap and enters bounded recovery.
    ///
    /// Not everything the platform reports is. [`DeviceChangeKind::DeviceList`]
    /// is excluded by default because **our own rebuild changes the device
    /// list** — recreating the aggregate does — so acting on it is a
    /// self-sustaining loop. That was measured, not theorised: it turned a
    /// 45-second recording into 27 rebuilds on the development machine. See
    /// that variant's documentation.
    pub rebuild_triggers: DeviceChanges,
    /// The shortest interval between recovery attempts, including failed
    /// opens, device changes, and explicit manual retries. Defaults to fifteen
    /// seconds. The first recovery attempt can begin immediately; subsequent
    /// attempts retain this floor even after sustained health resets the budget.
    /// Device changes within this window also avoid unnecessary teardown.
    pub min_rebuild_interval: Duration,
    /// Whether a device change forces a full rebuild.
    ///
    /// **This is a genuine open question and the default is a deliberate
    /// choice, not an assumption.** Issue #26 says the aggregate is
    /// invalidated on a default-output change and the tap must be destroyed
    /// too. docs/REQUIREMENTS.md 6.0 says the opposite is now true: a
    /// *tap-only* aggregate — which is what this codebase builds — "removes
    /// drift compensation, the default-output-device lookup, and
    /// default-output-device-change tracking from the critical path entirely".
    /// Both cannot be right, and only real hardware can settle it.
    ///
    /// Default `true`, because the costs are wildly asymmetric: an unnecessary
    /// rebuild costs one ~300 ms gap, and a missed one costs the rest of the
    /// meeting. Set `false` to keep the audio and let the stall watchdog be
    /// the backstop — it is re-armed at the moment of the change, so a tap
    /// that does die takes `no_buffer_timeout` to notice instead of 300 ms.
    pub rebuild_on_device_change: bool,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            id: TapId::system_default(),
            watchdog: WatchdogConfig::default(),
            device_change_debounce: Duration::from_millis(300),
            device_change_debounce_ceiling: Duration::from_secs(1),
            retry_backoff: Duration::from_secs(15),
            max_retry_backoff: Duration::from_secs(30),
            max_attempts: 3,
            max_ineffective_recoveries: 3,
            rebuild_triggers: DeviceChanges::of([
                DeviceChangeKind::DefaultOutput,
                DeviceChangeKind::DefaultInput,
                DeviceChangeKind::StreamFormat,
            ]),
            min_rebuild_interval: Duration::from_secs(15),
            rebuild_on_device_change: true,
        }
    }
}

/// Opens a fresh tap. Called once per rebuild.
type OpenFn = Box<dyn FnMut() -> Result<Box<dyn AudioTap>, TapError> + Send>;

/// Produces the sink for a newly started tap.
///
/// Called on the control thread before native startup. Admission fencing does
/// not join callbacks already in flight; recorders remain responsible for ring
/// ordering and format conversion across a recovery boundary.
type SinkFn = Box<dyn FnMut() -> Box<dyn FrameSink> + Send>;

// Each start owns its own mailbox. A callback retained by an old backend
// can never fault its replacement. MAX denotes no fault; the first timestamp
// is kept so delayed polling and retry spacing do not shorten the gap.
const NO_CALLBACK_FAULT: u64 = u64::MAX;

const CALLBACK_CLOSED: u8 = 1;
const CALLBACK_IN_FLIGHT: u8 = 2;

struct CallbackDelivery<'a>(&'a AtomicU8);

impl<'a> CallbackDelivery<'a> {
    fn admit(admission: &'a AtomicU8) -> Option<Self> {
        // A generation has one sink, and FrameSink requires &mut self. Only
        // retirement can race admission, so a single strong CAS suffices.
        admission
            .compare_exchange(0, CALLBACK_IN_FLIGHT, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
        Some(Self(admission))
    }
}

impl Drop for CallbackDelivery<'_> {
    fn drop(&mut self) {
        // Publish the sink's writes before clearing the in-flight bit.
        self.0.fetch_and(!CALLBACK_IN_FLIGHT, Ordering::Release);
    }
}

struct FaultObservingSink {
    inner: Box<dyn FrameSink>,
    fault: Arc<AtomicU64>,
    admission: Arc<AtomicU8>,
    clock: Arc<dyn Clock>,
    signal: Arc<DeviceChangeSignal>,
    power_generation: u64,
    last_delivery_ns: Arc<AtomicU64>,
}
impl FrameSink for FaultObservingSink {
    fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
        let Some(_delivery) = CallbackDelivery::admit(&self.admission) else {
            return;
        };
        // Sample before checking the fence so a callback admitted just
        // before sleep cannot advance the boundary with a post-wake reading.
        let now = self.clock.now_ns();
        if self.signal.permits_delivery(self.power_generation)
            && self.fault.load(Ordering::Acquire) == NO_CALLBACK_FAULT
        {
            if !pcm.is_empty() {
                self.last_delivery_ns.store(now, Ordering::Release);
            }
            self.inner.on_frames(pcm, ts, flags);
        }
    }
    fn on_error(&mut self, error: TapError) {
        let Some(_delivery) = CallbackDelivery::admit(&self.admission) else {
            return;
        };
        if !self.signal.permits_delivery(self.power_generation) {
            return;
        }
        if error.is_transient_device_fault() {
            let _ = self.fault.compare_exchange(
                NO_CALLBACK_FAULT,
                self.clock.now_ns().min(NO_CALLBACK_FAULT - 1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.inner.on_error(error);
    }
}

/// An outage in progress: what it will cost and how hard we have tried.
#[derive(Debug, Clone)]
struct Recovery {
    /// Start of the interval for which nothing is being written.
    unwritten_start_ns: u64,
    /// Silence that *was* written, if the trigger was a silence stall.
    silent_gap: Option<CaptureGap>,
    /// Reason to stamp on the unwritten gap.
    reason: GapReason,
    /// Attempts made so far.
    attempt: u32,
    /// Host time of the next attempt.
    next_attempt_ns: u64,
    /// The last failure, for the give-up message.
    last_error: String,
}

#[derive(Debug)]
enum State {
    /// Never started, or stopped.
    Idle,
    /// A tap is live and being watched.
    Running,
    /// The tap is gone and we are trying to build another.
    Recovering(Recovery),
    /// We stopped trying. The outage is kept so an explicit user retry can
    /// resume it without losing the gap that has been accumulating.
    Abandoned(Recovery),
    /// A tap **is** running and being watched, but rebuilding it has stopped
    /// helping, so faults are noted and not acted on. Released after ten
    /// seconds of sustained healthy delivery.
    Quarantined,
}

type StartedTap = Result<(Box<dyn AudioTap>, StreamFormat), TapError>;

enum NativeRecovery {
    Retiring(mpsc::Receiver<Result<(), TapError>>),
    Rebuilding(mpsc::Receiver<(OpenFn, u64, StartedTap)>),
}

fn recovery_worker_error() -> TapError {
    TapError::Cleanup {
        state: CleanupState::Unconfirmed,
        message: "capture recovery worker exited before reporting cleanup".into(),
    }
}

/// Keeps one tap alive for the length of a session.
///
/// Owns the tap, the stall watchdog and the device-change mailbox, and is
/// driven by a caller that polls it on whatever cadence suits — every 50 to
/// 250 ms in practice. Recovery runs inline by default. WAL writers can
/// opt into background recovery after initial startup.
pub struct CaptureSupervisor {
    config: SupervisorConfig,
    clock: Arc<dyn Clock>,
    open: Option<OpenFn>,
    background_recovery: bool,
    native_recovery: Option<NativeRecovery>,
    make_sink: SinkFn,
    callback_fault: Arc<AtomicU64>,
    callback_admission: Arc<AtomicU8>,
    last_delivery_ns: Arc<AtomicU64>,
    tap: Option<Box<dyn AudioTap>>,
    format: Option<StreamFormat>,
    watchdog: Watchdog,
    signal: Arc<DeviceChangeSignal>,
    debounce: Debounce,
    pending_changes: DeviceChanges,
    state: State,
    events: Vec<HealthEvent>,
    rebuilds: u32,
    last_rebuild_ns: Option<u64>,
    last_attempt_ns: Option<u64>,
    episode_attempts: u32,
    retry_requested: bool,
    cleanup_blocked: Option<(CleanupState, String)>,
    ineffective_recoveries: u32,
    health_confirmed: bool,
    healthy_since_ns: Option<u64>,
    previous_delivery: Option<(u64, TapActivity)>,
    no_audio_notified: bool,
}

impl Drop for CaptureSupervisor {
    fn drop(&mut self) {
        self.retire_callbacks();
        if self.background_recovery
            && let Some(mut tap) = self.tap.take()
        {
            std::thread::spawn(move || {
                let _ = tap.stop();
            });
        }
    }
}

impl std::fmt::Debug for CaptureSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureSupervisor")
            .field("id", &self.config.id)
            .field("state", &self.state)
            .field("format", &self.format)
            .field("rebuilds", &self.rebuilds)
            .field("pending_changes", &self.pending_changes)
            .field("queued_events", &self.events.len())
            .finish()
    }
}

impl CaptureSupervisor {
    /// Build a supervisor around a way of opening taps and a way of making
    /// sinks for them.
    pub fn new(
        config: SupervisorConfig,
        clock: Arc<dyn Clock>,
        open: impl FnMut() -> Result<Box<dyn AudioTap>, TapError> + Send + 'static,
        make_sink: impl FnMut() -> Box<dyn FrameSink> + Send + 'static,
    ) -> Self {
        let watchdog = Watchdog::new(config.watchdog);
        let debounce = Debounce::new(
            config.device_change_debounce,
            config.device_change_debounce_ceiling,
        );
        Self {
            config,
            clock,
            open: Some(Box::new(open)),
            background_recovery: false,
            native_recovery: None,
            make_sink: Box::new(make_sink),
            callback_fault: Arc::new(AtomicU64::new(NO_CALLBACK_FAULT)),
            callback_admission: Arc::new(AtomicU8::new(CALLBACK_CLOSED)),
            last_delivery_ns: Arc::new(AtomicU64::new(0)),
            tap: None,
            format: None,
            watchdog,
            signal: DeviceChangeSignal::new(),
            debounce,
            pending_changes: DeviceChanges::empty(),
            state: State::Idle,
            events: Vec::new(),
            rebuilds: 0,
            last_rebuild_ns: None,
            last_attempt_ns: None,
            episode_attempts: 0,
            retry_requested: false,
            cleanup_blocked: None,
            ineffective_recoveries: 0,
            health_confirmed: false,
            healthy_since_ns: None,
            previous_delivery: None,
            no_audio_notified: false,
        }
    }

    /// Run native recovery calls off the polling thread. The owner still
    /// polls for retry decisions and commits replacements. Stopping during
    /// a native operation cancels the attempt and retires this supervisor.
    pub fn enable_background_recovery(&mut self) {
        self.background_recovery = true;
    }

    /// Whether a native recovery operation still belongs to this session.
    #[must_use]
    pub fn has_pending_recovery(&self) -> bool {
        self.native_recovery.is_some()
    }

    fn cancel_native_recovery(&mut self) {
        if self.native_recovery.take().is_some() {
            // A native owner may still hold the device. Prevent reuse of this
            // supervisor after detaching the attempt.
            self.open = None;
        }
    }

    fn observing_sink(&mut self) -> Box<dyn FrameSink> {
        self.retire_callbacks();
        self.callback_admission = Arc::new(AtomicU8::new(0));
        self.callback_fault = Arc::new(AtomicU64::new(NO_CALLBACK_FAULT));
        self.last_delivery_ns = Arc::new(AtomicU64::new(self.clock.now_ns()));
        Box::new(FaultObservingSink {
            inner: (self.make_sink)(),
            fault: Arc::clone(&self.callback_fault),
            admission: Arc::clone(&self.callback_admission),
            clock: Arc::clone(&self.clock),
            signal: Arc::clone(&self.signal),
            power_generation: self.signal.power_generation(),
            last_delivery_ns: Arc::clone(&self.last_delivery_ns),
        })
    }

    // Close admission and preserve any in-flight delivery in the same word.
    fn retire_callbacks(&self) {
        self.callback_admission
            .fetch_or(CALLBACK_CLOSED, Ordering::AcqRel);
    }

    /// Whether admission is closed and every admitted delivery to this
    /// generation's sink has finished. Acquires the completed sink writes.
    #[must_use]
    pub fn callbacks_quiescent(&self) -> bool {
        self.callback_admission.load(Ordering::Acquire) == CALLBACK_CLOSED
    }

    fn start_observed(
        &mut self,
        tap: &mut dyn AudioTap,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StreamFormat, TapError> {
        let result = tap.start_cancellable(self.observing_sink(), cancelled);
        if let Err(error) = &result {
            self.retire_callbacks();
            self.remember_cleanup(error);
        }
        result
    }

    fn remember_cleanup(&mut self, error: &TapError) {
        if let TapError::Cleanup { state, message } = error
            && !state.resources_released()
        {
            self.cleanup_blocked = Some((*state, message.clone()));
        }
    }

    fn cleanup_error(&self) -> Option<TapError> {
        self.cleanup_blocked
            .as_ref()
            .map(|(state, message)| TapError::Cleanup {
                state: *state,
                message: message.clone(),
            })
    }

    fn stop_tap(&mut self) -> Result<(), TapError> {
        let Some(mut tap) = self.tap.take() else {
            return self.cleanup_error().map_or(Ok(()), Err);
        };
        let result = tap.stop();
        self.remember_stop_result(&result);
        result
    }

    fn remember_stop_result(&mut self, result: &Result<(), TapError>) {
        if let Err(error) = result {
            if error.cleanup_state().is_none() {
                self.cleanup_blocked = Some((CleanupState::Unconfirmed, error.to_string()));
            } else {
                self.remember_cleanup(error);
            }
        }
    }

    /// The mailbox a platform listener raises into.
    ///
    /// Handed to `MacOsPlatform::watch_devices`, or to whatever else can see
    /// the hardware move. Stop/take detach this mailbox; a caller reusing the
    /// supervisor for another session must register a new watcher.
    #[must_use]
    pub fn signal(&self) -> Arc<DeviceChangeSignal> {
        Arc::clone(&self.signal)
    }

    /// Open and start the tap.
    pub fn start(&mut self) -> Result<StreamFormat, TapError> {
        self.start_cancellable(&|| false)
    }

    /// Open and start the tap with a cancellation predicate for native setup.
    pub fn start_cancellable(
        &mut self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StreamFormat, TapError> {
        if let Some(error) = self.cleanup_error() {
            return Err(error);
        }
        if cancelled() {
            return Err(TapError::platform("capture setup cancelled"));
        }
        if !matches!(self.state, State::Idle) {
            return Err(TapError::AlreadyRunning);
        }
        let open = self.open.as_mut().ok_or(TapError::AlreadyRunning)?;
        let mut tap = match open() {
            Ok(tap) => tap,
            Err(error) => {
                self.remember_cleanup(&error);
                return Err(error);
            }
        };
        let format = self.start_observed(&mut *tap, cancelled)?;
        let now = self.clock.now_ns();
        self.tap = Some(tap);
        self.format = Some(format);
        self.watchdog.arm(now);
        self.health_confirmed = false;
        self.healthy_since_ns = None;
        self.previous_delivery = None;
        self.episode_attempts = 0;
        self.ineffective_recoveries = 0;
        self.last_attempt_ns = None;
        self.last_rebuild_ns = None;
        self.retry_requested = false;
        self.no_audio_notified = false;
        self.state = State::Running;
        Ok(format)
    }

    /// Start an optional source, retaining a failed start for later recovery.
    ///
    /// The error is still returned for diagnostics, but unlike [`Self::start`]
    /// it does not leave the source stopped. Keep polling this supervisor even
    /// when no format is available. The initial attempt counts toward the
    /// episode ceiling; further attempts respect backoff and the interval floor.
    /// A successful retry emits a [`HealthEvent::Recovered`] with the complete
    /// startup outage, and still requires sustained delivery to confirm health.
    /// Native open/start calls remain synchronous.
    pub fn start_recovering(&mut self) -> Result<StreamFormat, TapError> {
        self.start_recovering_cancellable(&|| false)
    }

    /// [`Self::start_recovering`] with a cancellation predicate for native setup.
    pub fn start_recovering_cancellable(
        &mut self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StreamFormat, TapError> {
        if !matches!(self.state, State::Idle) || self.open.is_none() {
            return Err(TapError::AlreadyRunning);
        }
        let started_at = self.clock.now_ns();
        match self.start_cancellable(cancelled) {
            Ok(format) => Ok(format),
            Err(error) => {
                self.retire_callbacks();
                self.format = None;
                self.health_confirmed = false;
                self.healthy_since_ns = None;
                self.previous_delivery = None;
                self.episode_attempts = 1;
                self.ineffective_recoveries = 0;
                self.last_attempt_ns = Some(started_at);
                self.last_rebuild_ns = None;
                self.retry_requested = false;
                self.no_audio_notified = false;
                let retry_in = self.backoff(1).max(self.config.min_rebuild_interval);
                // Count the wait after failure, including a slow failed open.
                let recovery = Recovery {
                    unwritten_start_ns: started_at,
                    silent_gap: None,
                    reason: GapReason::InitiallyUnavailable,
                    attempt: 1,
                    next_attempt_ns: self
                        .clock
                        .now_ns()
                        .saturating_add(retry_in.as_nanos() as u64),
                    last_error: error.to_string(),
                };
                if self.cleanup_blocked.is_some()
                    || self.episode_attempts >= self.config.max_attempts
                {
                    self.events.push(HealthEvent::GaveUp {
                        tap: self.config.id.clone(),
                        attempts: 1,
                        error: error.to_string(),
                    });
                    self.state = State::Abandoned(recovery);
                } else {
                    self.events.push(HealthEvent::RecoveryFailed {
                        tap: self.config.id.clone(),
                        attempt: 1,
                        error: error.to_string(),
                        retry_in,
                    });
                    self.state = State::Recovering(recovery);
                }
                Err(error)
            }
        }
    }

    /// Stop supervising and stop the tap.
    ///
    /// Idempotent. A stopped supervisor never rebuilds: the commonest reason a
    /// tap stops delivering is that the user ended the meeting, and treating
    /// that as a fault would resurrect capture after the recording closed.
    pub fn stop(&mut self) -> Result<(), TapError> {
        self.retire_callbacks();
        self.cancel_native_recovery();
        let result = self.stop_tap();
        self.state = State::Idle;
        self.debounce.clear();
        self.pending_changes = DeviceChanges::empty();
        self.retry_requested = false;
        // Detach notifications retained by a previous session generation.
        self.signal = DeviceChangeSignal::new();
        result
    }

    /// Hand the running tap out **without stopping it**, leaving the supervisor
    /// idle.
    ///
    /// [`stop`](Self::stop) calls `tap.stop()` inline, which is fine on a
    /// thread that may block: the CLI's pump owns its supervisors and stops
    /// them itself. The daemon cannot. A wedged Core Audio device blocks in
    /// `stop()`, so the daemon's finalize path (#85) closes detached taps off
    /// the pump thread. The supervisor no longer owns the detached tap.
    ///
    /// In every other respect this is [`stop`](Self::stop): the supervisor goes
    /// [`State::Idle`], will not rebuild, and clears its debounce. Returns
    /// `None` if no tap was running. Native callbacks may continue until the
    /// caller stops or drops it, but new deliveries into its sink are revoked.
    /// A callback admitted before revocation can still finish. Use
    /// [`Self::callbacks_quiescent`] before treating the ring as final.
    pub fn take_running_tap(&mut self) -> Option<Box<dyn AudioTap>> {
        self.retire_callbacks();
        self.cancel_native_recovery();
        let tap = self.tap.take();
        self.state = State::Idle;
        self.debounce.clear();
        self.pending_changes = DeviceChanges::empty();
        self.retry_requested = false;
        // Detach notifications retained by a previous session generation.
        self.signal = DeviceChangeSignal::new();
        tap
    }

    /// The current authoritative format, if a tap is running.
    #[must_use]
    pub const fn format(&self) -> Option<StreamFormat> {
        self.format
    }

    /// How many times the tap has been rebuilt.
    #[must_use]
    pub const fn rebuilds(&self) -> u32 {
        self.rebuilds
    }

    /// Whether supervision is paused because rebuilding stopped helping.
    ///
    /// A tap **is** still running. Watchdog quarantine keeps delivering its
    /// audio; an explicit callback fault suppresses further PCM until retry.
    /// What has stopped is acting on its faults. Worth surfacing — a session
    /// running in this state is one where the recording is probably silent,
    /// and it is released after ten seconds of sustained healthy delivery.
    #[must_use]
    pub const fn is_quarantined(&self) -> bool {
        matches!(self.state, State::Quarantined)
    }

    /// Take everything that has happened since the last drain.
    ///
    /// Drained rather than replayed so the caller cannot notify the user twice
    /// for one gap.
    pub fn drain_events(&mut self) -> Vec<HealthEvent> {
        std::mem::take(&mut self.events)
    }

    /// Content-free source status. Opening a tap alone never reports healthy.
    #[must_use]
    pub fn recovery_status(&self) -> RecoveryStatus {
        let (state, retry_in_ms) = if self.cleanup_blocked.is_some() {
            (DeliveryState::CleanupBlocked, None)
        } else {
            match &self.state {
                State::Idle => (DeliveryState::Stopped, None),
                State::Recovering(r) => (
                    DeliveryState::Recovering,
                    Some(r.next_attempt_ns.saturating_sub(self.clock.now_ns()) / 1_000_000),
                ),
                State::Abandoned(_) | State::Quarantined => (DeliveryState::Exhausted, None),
                State::Running if self.no_audio_notified => (DeliveryState::Quiet, None),
                State::Running if self.health_confirmed => (DeliveryState::Healthy, None),
                State::Running => (DeliveryState::Confirming, None),
            }
        };
        RecoveryStatus {
            state,
            attempts: self.episode_attempts,
            max_attempts: self.config.max_attempts,
            retry_in_ms,
        }
    }

    /// Snapshot an initial outage that has not recovered, before Stop detaches
    /// the supervisor. The recorder uses this to preserve a never-available
    /// optional source's timeline. The snapshot does not schedule recovery.
    #[must_use]
    pub fn pending_startup_gap(&self) -> Option<CaptureGap> {
        self.pending_recovery_gaps()[1].filter(|gap| gap.reason == GapReason::InitiallyUnavailable)
    }

    /// Snapshot the current recovery's silent and unwritten intervals, in
    /// recording order. Take this before stopping and apply it after draining
    /// the retiring generation. This does not schedule another attempt.
    #[must_use]
    pub fn pending_recovery_gaps(&self) -> [Option<CaptureGap>; 2] {
        let recovery = match &self.state {
            State::Recovering(recovery) | State::Abandoned(recovery) => recovery,
            _ => return [None, None],
        };
        [
            recovery.silent_gap,
            Some(CaptureGap {
                start_ns: recovery.unwritten_start_ns,
                end_ns: self.clock.now_ns(),
                kind: GapKind::Unwritten,
                reason: recovery.reason,
            }),
        ]
    }

    /// Whether an outage is open: no tap is delivering, and one is not simply
    /// quiet or being confirmed.
    #[must_use]
    pub fn is_down(&self) -> bool {
        matches!(self.state, State::Recovering(_) | State::Abandoned(_))
    }

    /// Queue an explicit user retry after exhaustion. No device work happens
    /// until the next poll; stopping cancels the request. The attempt spacing
    /// still applies, even when a user requests another episode immediately.
    pub fn request_retry(&mut self) -> bool {
        if self.cleanup_blocked.is_some()
            || !matches!(self.state, State::Abandoned(_) | State::Quarantined)
        {
            return false;
        }
        self.retry_requested = true;
        true
    }

    /// Observe the tap once and act.
    ///
    /// `activity` is a snapshot of [`crate::watchdog::ActivityCounters`] the
    /// sink has been bumping; `probe` answers whether anything on the machine
    /// is rendering output, and is consulted only when it is needed.
    pub fn poll(&mut self, activity: TapActivity, probe: &impl OutputProbe) -> PollOutcome {
        let now = self.clock.now_ns();
        if matches!(self.state, State::Idle) {
            return PollOutcome::Stopped;
        }
        if self.cleanup_blocked.is_some() {
            return PollOutcome::Abandoned;
        }
        let (changes, asleep) = self.signal.take_with_sleep_state();
        if changes.contains(DeviceChangeKind::WillSleep) {
            self.debounce.clear();
        }
        self.pending_changes = self.pending_changes.union(changes);
        if asleep {
            return PollOutcome::Waiting;
        }
        // A wake must retire the old generation even when ordinary route
        // changes are configured to keep it. Handle it before the watchdog,
        // which has no way to distinguish elapsed sleep from a tap stall.
        let waking = self.pending_changes.contains(DeviceChangeKind::DidWake);
        if changes.contains(DeviceChangeKind::DidWake)
            || changes.intersects(self.config.rebuild_triggers)
        {
            self.debounce.signal(now);
        }
        if waking && self.debounce.is_pending() && !self.debounce.poll(now) {
            return PollOutcome::Waiting;
        }
        if waking && matches!(self.state, State::Running | State::Quarantined) {
            if std::mem::take(&mut self.retry_requested) {
                self.episode_attempts = 0;
                self.ineffective_recoveries = 0;
            }
            let changes = std::mem::take(&mut self.pending_changes);
            self.events.push(HealthEvent::DeviceChanged {
                tap: self.config.id.clone(),
                changes,
                rebuilt: self.episode_attempts < self.config.max_attempts,
            });
            return self.begin_recovery(now, None, now, GapReason::SleepWake);
        }

        if std::mem::take(&mut self.retry_requested) {
            self.episode_attempts = 0;
            self.ineffective_recoveries = 0;
            self.debounce.clear();
            self.pending_changes = DeviceChanges::empty();
            match std::mem::replace(&mut self.state, State::Idle) {
                State::Abandoned(mut recovery) => {
                    recovery.next_attempt_ns = self.next_attempt_at(now);
                    self.state = State::Recovering(recovery);
                }
                State::Quarantined => {
                    let fault_at = self.callback_fault.load(Ordering::Acquire);
                    let (since, reason) = if fault_at == NO_CALLBACK_FAULT {
                        (now, GapReason::RebuildWindow)
                    } else {
                        (fault_at, GapReason::CallbackFault)
                    };
                    return self.begin_recovery(now, None, since, reason);
                }
                state => self.state = state,
            }
        }

        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => {
                self.state = State::Idle;
                PollOutcome::Stopped
            }
            State::Recovering(recovery) => {
                if let Some(native) = self.native_recovery.take() {
                    self.poll_native_recovery(now, recovery, native)
                } else if now >= recovery.next_attempt_ns {
                    self.attempt_rebuild(now, recovery)
                } else {
                    self.state = State::Recovering(recovery);
                    PollOutcome::Waiting
                }
            }
            State::Abandoned(recovery) => {
                // Route chatter cannot replenish an exhausted budget. Keep
                // the original gap for an explicit manual retry.
                self.debounce.clear();
                self.pending_changes = DeviceChanges::empty();
                self.state = State::Abandoned(recovery);
                PollOutcome::Abandoned
            }
            State::Running => {
                self.state = State::Running;
                self.poll_watching(now, activity, probe, false)
            }
            State::Quarantined => {
                self.state = State::Quarantined;
                self.poll_watching(now, activity, probe, true)
            }
        }
    }

    fn poll_watching(
        &mut self,
        now: u64,
        activity: TapActivity,
        probe: &impl OutputProbe,
        quarantined: bool,
    ) -> PollOutcome {
        let fault_at = self.callback_fault.load(Ordering::Acquire);
        if fault_at != NO_CALLBACK_FAULT {
            self.health_confirmed = false;
            self.healthy_since_ns = None;
            self.previous_delivery = None;
            if quarantined {
                return PollOutcome::Abandoned;
            }
            return self.begin_recovery(now, None, fault_at, GapReason::CallbackFault);
        }
        let verdict = self.watchdog.poll(now, activity, probe);

        // A single audible buffer can come from a device that is still
        // flapping. Only a sustained run earns a fresh recovery budget.
        let stable = self.observe_delivery(now, activity, verdict);
        if stable {
            if !self.health_confirmed && (self.episode_attempts > 0 || quarantined) {
                self.events.push(HealthEvent::DeliveryConfirmed {
                    tap: self.config.id.clone(),
                });
            }
            self.health_confirmed = true;
            self.episode_attempts = 0;
            self.ineffective_recoveries = 0;
            if quarantined {
                self.state = State::Running;
            }
        }

        // A fault outranks a pending device change: both lead to the same
        // rebuild, and the fault carries the better gap boundaries.
        if let Verdict::Faulted(fault) = verdict {
            self.health_confirmed = false;
            if quarantined {
                // A brief return of audio must not release quarantine.
                return PollOutcome::Abandoned;
            }
            self.events.push(HealthEvent::StallDetected {
                tap: self.config.id.clone(),
                fault,
            });
            self.ineffective_recoveries = self.ineffective_recoveries.saturating_add(1);
            if self.ineffective_recoveries > self.config.max_ineffective_recoveries {
                self.events.push(HealthEvent::RecoveryIneffective {
                    tap: self.config.id.clone(),
                    rebuilds: self.ineffective_recoveries - 1,
                    fault,
                });
                // Keep watching the existing tap without spending more gaps.
                self.watchdog.arm(now);
                self.health_confirmed = false;
                self.healthy_since_ns = None;
                self.previous_delivery = None;
                self.state = State::Quarantined;
                return PollOutcome::Abandoned;
            }
            let (silent_gap, unwritten_start_ns, reason) = match fault {
                Fault::NoBuffers { since_ns, .. } => {
                    (None, since_ns, GapReason::TapStalledNoBuffers)
                }
                Fault::SilentWhileOutputRunning {
                    silent_since_ns, ..
                } => (
                    Some(CaptureGap {
                        start_ns: silent_since_ns,
                        end_ns: now,
                        kind: GapKind::Silent,
                        reason: GapReason::TapStalledSilent,
                    }),
                    now,
                    GapReason::RebuildWindow,
                ),
            };
            return self.begin_recovery(now, silent_gap, unwritten_start_ns, reason);
        }

        if self.debounce.poll(now) {
            let changes = std::mem::replace(&mut self.pending_changes, DeviceChanges::empty());
            if quarantined && !stable {
                self.events.push(HealthEvent::DeviceChanged {
                    tap: self.config.id.clone(),
                    changes,
                    rebuilt: false,
                });
                return PollOutcome::Abandoned;
            }
            let too_soon = self.last_rebuild_ns.is_some_and(|last| {
                now.saturating_sub(last) < self.config.min_rebuild_interval.as_nanos() as u64
            });
            if too_soon {
                // A rebuild can provoke the notification that would trigger
                // the next one. Refusing here is what makes that terminate,
                // and it costs nothing real: the tap is alive, and the stall
                // watchdog — re-armed from this moment — is still the backstop
                // if the change did kill it.
                self.events.push(HealthEvent::DeviceChanged {
                    tap: self.config.id.clone(),
                    changes,
                    rebuilt: false,
                });
                self.watchdog.arm(now);
                self.health_confirmed = false;
                self.healthy_since_ns = None;
                self.previous_delivery = None;
                return PollOutcome::Healthy;
            }
            if self.config.rebuild_on_device_change {
                self.events.push(HealthEvent::DeviceChanged {
                    tap: self.config.id.clone(),
                    changes,
                    rebuilt: true,
                });
                return self.begin_recovery(now, None, now, GapReason::DeviceChanged);
            }
            // Policy says the tap survives a device change. Re-arm anyway: the
            // stall clock must now measure from the change, not from the last
            // buffer before it, or a tap that died in the switch is given
            // credit for audio that arrived before the hardware moved.
            self.events.push(HealthEvent::DeviceChanged {
                tap: self.config.id.clone(),
                changes,
                rebuilt: false,
            });
            self.watchdog.arm(now);
            self.health_confirmed = false;
            self.healthy_since_ns = None;
            self.previous_delivery = None;
            return PollOutcome::Healthy;
        }

        if self.debounce.is_pending() {
            return PollOutcome::Waiting;
        }

        match verdict {
            Verdict::NoAudio { for_ns } => {
                self.health_confirmed = false;
                if !self.no_audio_notified {
                    self.no_audio_notified = true;
                    self.events.push(HealthEvent::NoAudioDetected {
                        tap: self.config.id.clone(),
                        for_ns,
                    });
                }
                PollOutcome::NoAudio { for_ns }
            }
            Verdict::Healthy => {
                self.no_audio_notified = false;
                PollOutcome::Healthy
            }
            Verdict::Faulted(_) => unreachable!("faults return above"),
        }
    }

    /// Require actual frame and buffer progress on successive observations.
    /// Polls separated by a starvation timeout cannot prove continuous health;
    /// neither can empty callbacks, counter resets, silence without any audible
    /// evidence since arming, or elapsed wall time alone.
    fn observe_delivery(&mut self, now: u64, activity: TapActivity, verdict: Verdict) -> bool {
        let previous = self.previous_delivery.replace((now, activity));
        let advancing = previous.is_some_and(|(then, before)| {
            now >= then
                && now - then < self.config.watchdog.no_buffer_timeout.as_nanos() as u64
                && activity.frames > before.frames
                && activity.buffers > before.buffers
                && activity.silent_buffers >= before.silent_buffers
        });
        if !advancing || verdict != Verdict::Healthy || !self.watchdog.audible_since_arm() {
            self.healthy_since_ns = None;
            return false;
        }
        let since = *self.healthy_since_ns.get_or_insert(now);
        now.saturating_sub(since) >= Duration::from_secs(10).as_nanos() as u64
    }

    /// Tear the tap down and start trying to build another.
    fn begin_recovery(
        &mut self,
        now: u64,
        silent_gap: Option<CaptureGap>,
        unwritten_start_ns: u64,
        reason: GapReason,
    ) -> PollOutcome {
        if reason != GapReason::SleepWake && self.episode_attempts >= self.config.max_attempts {
            self.events.push(HealthEvent::GaveUp {
                tap: self.config.id.clone(),
                attempts: self.episode_attempts,
                error: "capture did not sustain healthy delivery".into(),
            });
            self.state = State::Quarantined;
            return PollOutcome::Abandoned;
        }
        self.retire_callbacks();
        self.format = None;
        let recovery = Recovery {
            unwritten_start_ns,
            silent_gap,
            reason,
            attempt: 0,
            next_attempt_ns: self.next_attempt_at(now),
            last_error: String::new(),
        };
        if self.background_recovery
            && let Some(mut tap) = self.tap.take()
        {
            let (send, receive) = mpsc::sync_channel(0);
            std::thread::spawn(move || {
                let result = tap.stop();
                drop(tap);
                let _ = send.send(result);
            });
            self.native_recovery = Some(NativeRecovery::Retiring(receive));
            self.state = State::Recovering(recovery);
            return PollOutcome::Waiting;
        }
        let cleanup = self.stop_tap();
        self.finish_retirement(now, recovery, cleanup)
    }

    fn finish_retirement(
        &mut self,
        now: u64,
        mut recovery: Recovery,
        cleanup: Result<(), TapError>,
    ) -> PollOutcome {
        if let Err(error) = cleanup {
            recovery.last_error = error.to_string();
        }
        if recovery.reason == GapReason::SleepWake {
            recovery.unwritten_start_ns = self.last_delivery_ns.load(Ordering::Acquire);
        }
        if self.episode_attempts >= self.config.max_attempts && recovery.last_error.is_empty() {
            recovery.last_error = "capture did not sustain healthy delivery".into();
        }
        if self.cleanup_blocked.is_some() || self.episode_attempts >= self.config.max_attempts {
            self.events.push(HealthEvent::GaveUp {
                tap: self.config.id.clone(),
                attempts: self.episode_attempts,
                error: recovery.last_error.clone(),
            });
            self.state = State::Abandoned(recovery);
            return PollOutcome::Abandoned;
        }
        if now < recovery.next_attempt_ns {
            self.state = State::Recovering(recovery);
            PollOutcome::Waiting
        } else {
            self.attempt_rebuild(now, recovery)
        }
    }

    fn attempt_rebuild(&mut self, now: u64, mut recovery: Recovery) -> PollOutcome {
        if self.background_recovery && !self.callbacks_quiescent() {
            self.state = State::Recovering(recovery);
            return PollOutcome::Waiting;
        }
        if self.background_recovery
            && recovery.reason == GapReason::SleepWake
            && recovery.attempt == 0
        {
            recovery.unwritten_start_ns = self.last_delivery_ns.load(Ordering::Acquire);
        }
        self.episode_attempts = self.episode_attempts.saturating_add(1);
        recovery.attempt = self.episode_attempts;
        self.last_attempt_ns = Some(now);

        if self.background_recovery {
            // This attempt services the changes already observed. A later
            // wake must survive completion because it fences this sink.
            self.pending_changes = DeviceChanges::empty();
            self.debounce.clear();
            let mut open = self.open.take().expect("recovery has an opener");
            let sink = self.observing_sink();
            let admission = Arc::clone(&self.callback_admission);
            let clock = Arc::clone(&self.clock);
            let (send, receive) = mpsc::sync_channel(0);
            std::thread::spawn(move || {
                let mut restart_ns = now;
                let started = (|| {
                    if admission.load(Ordering::Acquire) & CALLBACK_CLOSED != 0 {
                        return Err(TapError::NotRunning);
                    }
                    let mut tap = open()?;
                    // Start can synchronously deliver the replacement's first
                    // PCM. Opening the tap cannot, so that time belongs to the
                    // outage.
                    restart_ns = clock.now_ns();
                    if admission.load(Ordering::Acquire) & CALLBACK_CLOSED != 0 {
                        return Err(TapError::NotRunning);
                    }
                    let format = match tap.start(sink) {
                        Ok(format) => format,
                        Err(error) => {
                            admission.fetch_or(CALLBACK_CLOSED, Ordering::AcqRel);
                            return Err(error);
                        }
                    };
                    Ok((tap, format))
                })();
                // A rendezvous keeps ownership on this thread until poll
                // accepts the result. Cancellation disconnects the receiver,
                // including when the native call finishes after session Stop.
                if let Err(mpsc::SendError((_, _, Ok((mut tap, _))))) =
                    send.send((open, restart_ns, started))
                {
                    let _ = tap.stop();
                }
            });
            self.native_recovery = Some(NativeRecovery::Rebuilding(receive));
            self.state = State::Recovering(recovery);
            return PollOutcome::Waiting;
        }

        let mut restart_ns = now;
        let open = self.open.as_mut().expect("recovery has an opener");
        let started = open().and_then(|mut tap| {
            // Start can synchronously deliver the replacement's first PCM.
            // Opening the tap cannot, so that time belongs to the outage.
            restart_ns = self.clock.now_ns();
            let format = self.start_observed(&mut *tap, &|| false)?;
            Ok((tap, format))
        });
        let now = self.clock.now_ns();

        self.finish_rebuild(now, recovery, restart_ns, started)
    }

    fn poll_native_recovery(
        &mut self,
        now: u64,
        recovery: Recovery,
        native: NativeRecovery,
    ) -> PollOutcome {
        match native {
            NativeRecovery::Retiring(receive) => match receive.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {
                    self.native_recovery = Some(NativeRecovery::Retiring(receive));
                }
                result => {
                    let cleanup = result.unwrap_or_else(|_| Err(recovery_worker_error()));
                    self.remember_stop_result(&cleanup);
                    return self.finish_retirement(now, recovery, cleanup);
                }
            },
            NativeRecovery::Rebuilding(receive) => match receive.try_recv() {
                Ok((open, restart_ns, started)) => {
                    self.open = Some(open);
                    return self.finish_rebuild(now, recovery, restart_ns, started);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.native_recovery = Some(NativeRecovery::Rebuilding(receive));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return self.finish_rebuild(now, recovery, now, Err(recovery_worker_error()));
                }
            },
        }
        self.state = State::Recovering(recovery);
        PollOutcome::Waiting
    }

    fn finish_rebuild(
        &mut self,
        now: u64,
        mut recovery: Recovery,
        restart_ns: u64,
        started: StartedTap,
    ) -> PollOutcome {
        let (tap, format) = match started {
            Ok(pair) => pair,
            Err(e) => {
                self.retire_callbacks();
                self.remember_cleanup(&e);
                recovery.last_error = e.to_string();
                if self.cleanup_blocked.is_some() || recovery.attempt >= self.config.max_attempts {
                    self.events.push(HealthEvent::GaveUp {
                        tap: self.config.id.clone(),
                        attempts: recovery.attempt,
                        error: recovery.last_error.clone(),
                    });
                    self.state = State::Abandoned(recovery);
                    return PollOutcome::Abandoned;
                }
                let retry_in = self
                    .backoff(recovery.attempt)
                    .max(self.config.min_rebuild_interval);
                self.events.push(HealthEvent::RecoveryFailed {
                    tap: self.config.id.clone(),
                    attempt: recovery.attempt,
                    error: recovery.last_error.clone(),
                    retry_in,
                });
                recovery.next_attempt_ns = self
                    .last_attempt_ns
                    .unwrap_or(now)
                    .saturating_add(retry_in.as_nanos() as u64);
                self.state = State::Recovering(recovery);
                return PollOutcome::Retrying;
            }
        };

        let mut gaps = Vec::with_capacity(2);
        if let Some(g) = recovery.silent_gap {
            gaps.push(g);
        }
        gaps.push(CaptureGap {
            start_ns: recovery.unwritten_start_ns,
            end_ns: restart_ns,
            kind: GapKind::Unwritten,
            reason: recovery.reason,
        });

        self.tap = Some(tap);
        self.format = Some(format);
        self.rebuilds += 1;
        self.last_rebuild_ns = Some(now);
        self.watchdog.arm(now);
        self.health_confirmed = false;
        self.healthy_since_ns = None;
        self.previous_delivery = None;
        // An inline rebuild has answered the changes observed so far. A
        // background rebuild clears those when it launches, so preserve any
        // newer notifications that arrived during native open/start.
        if !self.background_recovery {
            self.debounce.clear();
            self.pending_changes = DeviceChanges::empty();
        }
        self.no_audio_notified = false;
        self.state = State::Running;
        self.events.push(HealthEvent::Recovered {
            tap: self.config.id.clone(),
            attempt: recovery.attempt,
            format,
            gaps,
        });
        PollOutcome::Rebuilt
    }

    fn next_attempt_at(&self, now: u64) -> u64 {
        self.last_attempt_ns.map_or(now, |last| {
            now.max(last.saturating_add(self.config.min_rebuild_interval.as_nanos() as u64))
        })
    }

    /// Exponential, capped. The caller also applies the interval floor so a
    /// smaller backoff cannot hammer a HAL that is already unhappy.
    fn backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let scaled = self
            .config
            .retry_backoff
            .saturating_mul(1u32 << shift.min(16));
        scaled.min(self.config.max_retry_backoff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_gap_is_never_padded_and_an_unwritten_one_always_is() {
        let silent = CaptureGap {
            start_ns: 0,
            end_ns: 8_000_000_000,
            kind: GapKind::Silent,
            reason: GapReason::TapStalledSilent,
        };
        assert_eq!(silent.duration_ms(), 8_000);
        assert_eq!(
            silent.frames_to_pad(48_000),
            0,
            "those samples are already in the file"
        );

        let hole = CaptureGap {
            kind: GapKind::Unwritten,
            reason: GapReason::TapStalledNoBuffers,
            ..silent
        };
        assert_eq!(hole.frames_to_pad(48_000), 384_000);
        assert_eq!(
            hole.samples_to_pad(StreamFormat::new(48_000, 2, crate::SampleFormat::F32)),
            768_000
        );
    }

    #[test]
    fn user_messages_name_the_cost() {
        let e = HealthEvent::Recovered {
            tap: TapId::system_default(),
            attempt: 1,
            format: StreamFormat::new(48_000, 2, crate::SampleFormat::F32),
            gaps: vec![CaptureGap {
                start_ns: 0,
                end_ns: 5_000_000_000,
                kind: GapKind::Unwritten,
                reason: GapReason::TapStalledNoBuffers,
            }],
        };
        assert!(e.is_user_visible());
        assert!(e.user_message().contains("5.0 s"), "{}", e.user_message());

        let quiet = HealthEvent::NoAudioDetected {
            tap: TapId::system_default(),
            for_ns: 30_000_000_000,
        };
        assert!(quiet.is_user_visible());
        assert!(quiet.user_message().contains("30.0 s"));
        // The commonest cause is a denied grant, so the message has to say
        // where to fix it rather than only that something is wrong.
        assert!(
            quiet
                .user_message()
                .contains("Screen & System Audio Recording")
        );
    }

    #[test]
    fn take_running_tap_releases_the_tap_without_stopping_it() {
        use crate::testing::{FakeTap, ManualClock, SinkHandle, TapEvent, TapLog};

        let clock = ManualClock::new();
        let log = TapLog::new();
        let sink = SinkHandle::new();
        let id = TapId::system_default();
        let hint = StreamFormat::new(48_000, 2, crate::SampleFormat::F32);

        let open_log = log.clone();
        let open_id = id.clone();
        let mut sup = CaptureSupervisor::new(
            SupervisorConfig {
                id,
                ..SupervisorConfig::default()
            },
            clock as Arc<dyn Clock>,
            move || {
                Ok(
                    Box::new(FakeTap::new(open_id.clone(), hint).with_log(open_log.clone()))
                        as Box<dyn AudioTap>,
                )
            },
            move || sink.sink(),
        );
        sup.start().unwrap();
        // Ignore the Opened/Started noise from bringing the tap up.
        log.clear();

        let tap = sup
            .take_running_tap()
            .expect("a running tap is handed back out");

        // The point of the method: the supervisor let go of the tap but never
        // stopped it. The caller now owns closing it — on the daemon that is a
        // deadline-bounded spawn_blocking, so a wedged device cannot block here.
        assert!(
            !log.events().contains(&TapEvent::Stopped),
            "take_running_tap must not stop the tap; log was {:?}",
            log.events()
        );
        // Idle and idempotent: a stopped/emptied supervisor never rebuilds and
        // has nothing more to give.
        assert!(
            sup.take_running_tap().is_none(),
            "there is only one tap to take"
        );

        // Dropping the returned tap is what actually closes it, and only now.
        drop(tap);
        assert!(
            log.events().contains(&TapEvent::Dropped),
            "the caller's drop is the close; log was {:?}",
            log.events()
        );
    }

    #[test]
    fn gap_reasons_have_stable_manifest_strings() {
        assert_eq!(
            GapReason::TapStalledNoBuffers.to_string(),
            "tap-stall-no-buffers"
        );
        assert_eq!(GapReason::TapStalledSilent.to_string(), "tap-stall-silent");
        assert_eq!(GapReason::DeviceChanged.to_string(), "device-changed");
        assert_eq!(GapReason::RebuildWindow.to_string(), "rebuild-window");
    }
}
