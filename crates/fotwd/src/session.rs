//! The meeting session: everything from a microphone to a stored transcript.
//!
//! This is the composition root. Each crate below it is independently
//! testable; this module is where they become a meeting recorder.
//!
//! ```text
//!  system tap ─┐                             ┌─→ WAL system.pcm  (raw, crash-safe)
//!              ├─→ ring ─→ pump ─→ resample ─┤
//!  mic tap ────┘   (RT)   (normal)  48k→16k  └─→ STT ─→ segments ─┬→ WAL stt.jsonl
//!                                              mono i16           └→ SQLite
//! ```
//!
//! # Two invariants this layering exists to protect
//!
//! **Raw audio is written before anything derived.** The WAL write happens on
//! the pump thread whether or not a provider is configured, whether or not
//! the network is up, and whether or not transcription succeeds. A meeting is
//! never lost because an API key expired.
//!
//! **The network never reaches the audio thread.** The real-time callback
//! copies into a ring and returns. Everything that can block — disk, TLS,
//! sockets — happens downstream of a bounded queue, and a stalled provider
//! degrades the transcript rather than the recording.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fotw_audio::clock::Clock;
use fotw_audio::supervisor::{
    CaptureGap, CaptureSupervisor, GapKind, HealthEvent, SupervisorConfig,
};
use fotw_audio::watchdog::{ActivityCounters, OutputActivity, TapActivity, WatchdogConfig};
use fotw_audio::{
    AudioPlatform, AudioTap, CaptureTimestamp, DeviceId, FormatRequest, FrameFlags, FrameSink,
    PlatformProbe, StreamFormat, SystemScope, TapError, TapId,
};
use fotw_pipeline::resample::{CaptureArchive, Downmixer};
use fotw_pipeline::ring::{AudioRing, RingConsumer, RingProducer};
use fotw_pipeline::wal::{SessionWal, SttRecord, TrackFormat};
use fotw_stt::deepgram::DeepgramConfig;
use fotw_stt::{
    DeepgramStream, DeepgramStreamConfig, LocalStreamConfig, RecognizerFactory, Source,
    StreamEvent, TranscriptSegment,
};
mod processing;
use processing::NativeContext;
#[cfg(feature = "experimental-aec")]
use processing::PumpAec;

/// Ring capacity per leg, in samples. Ten seconds at 48 kHz stereo.
const RING_SAMPLES: usize = 48_000 * 2 * 10;

/// How long the pump waits when both rings are empty.
const IDLE_POLL: Duration = Duration::from_millis(50);

/// How often the pump asks each supervised leg to look at its tap.
///
/// The daemon's live recovery (mirroring `fotw::record::SUPERVISE_INTERVAL`):
/// fast enough that a gap's boundaries are accurate to a fraction of a second,
/// slow enough that a healthy meeting spends no measurable time on it.
const SUPERVISE_INTERVAL: Duration = Duration::from_millis(100);

/// Silence is written in blocks of this many samples so padding a long gap
/// needs no single allocation proportional to its length.
const PAD_CHUNK_SAMPLES: usize = 48_000;

/// How long the session waits for both taps' first buffer before it gives up
/// on anchoring the two legs to one clock (#86).
///
/// See [`anchor_legs`] for why there is a wait here and why it is nearly always
/// over on the first look. A quarter of a second is far longer than a working
/// device needs and far shorter than [`crate::recording::READY_DEADLINE`], so
/// it can only ever delay a session that was already about to be reported as
/// having a dead leg.
pub const ANCHOR_DEADLINE: Duration = Duration::from_millis(250);

/// How long the session waits for the taps to close (#85).
///
/// A healthy `stop()` returns in microseconds. This is the point at which the
/// session stops believing the device — the same judgement
/// [`crate::recording::READY_DEADLINE`] makes about `start()`, and for the
/// same reason: a Core Audio HAL that still believes a dead client holds the
/// device blocks rather than failing, and nothing in this process can cancel
/// the syscall it is stuck in.
pub const CLOSE_DEADLINE: Duration = Duration::from_secs(10);

/// How long the pump keeps draining after the taps have been asked to close
/// (#85).
///
/// A ring holds ten seconds of audio and the pump empties it in milliseconds,
/// so this is not a budget the ordinary path spends: it is the point at which
/// the session stops waiting for a tap that never really stopped.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(10);

/// How long the session then waits for the pump's counts (#85).
///
/// The backstop for the blocking points no latch can reach: a `write(2)` into
/// a filesystem that has stopped answering, an `fsync` on a disk that has gone
/// away. Generous, because a long meeting's final flush is real work, and
/// finite, because `pump.join()` used to have no clock at all.
pub const PUMP_JOIN_DEADLINE: Duration = Duration::from_secs(30);

/// How long the `Finishing` state may last (#85).
///
/// #77 named that state and drew it honestly; it did not give it an end. The
/// tail of [`run_with_control`] is three blocking calls on a tokio worker —
/// `system.stop()`, `mic.stop()` and the wait on the pump — and a device that
/// would not close, or a pump that would not come back, held the recorder's
/// slot until the daemon restarted. These are that state's clock.
///
/// One field per step rather than one budget for the lot, because the three
/// fail differently and only the middle one is repairable in-process:
/// [`close`](Self::close) gives up on the device, [`drain`](Self::drain) is
/// what makes the pump *able* to return, and [`join`](Self::join) is what
/// happens when it does not anyway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FinishDeadlines {
    /// How long the session waits for the taps to close.
    ///
    /// On expiry the taps are abandoned open and the session says so: only
    /// the user can clear a wedged HAL.
    pub close: Duration,
    /// How long the pump then keeps draining what the rings still hold.
    ///
    /// Whatever is left when it expires is audio that will exist nowhere, so
    /// the session says so on the one degradation channel with a reader on the
    /// other end (#79). The session is still finalized — that is the point.
    pub drain: Duration,
    /// How long the session then waits for the pump to hand back its counts.
    ///
    /// Expiry detaches the pump thread and fails the session; see
    /// [`run_with_control`] for what that leaves behind, and why it is a
    /// last resort rather than the design.
    pub join: Duration,
}

impl Default for FinishDeadlines {
    fn default() -> Self {
        Self {
            close: CLOSE_DEADLINE,
            drain: DRAIN_DEADLINE,
            join: PUMP_JOIN_DEADLINE,
        }
    }
}

/// A finalized session's capture lease, held until its meeting is saved.
///
/// The WAL releases its lease when it is dropped, and the meeting is written
/// to the library afterwards. In that window the session directory is the only
/// record of the meeting, and start-up recovery (this daemon's, or another
/// process's) must not index it while its finisher is alive: the finisher's own
/// save would then find a meeting already there. Recovery takes this same
/// lease before it touches a session, so holding it here closes the window.
/// It covers only this session's directory: the next recording has its own.
///
/// [`release`](Self::release) it once the meeting is saved (or the save has
/// failed for good) and before archiving, which takes the lease itself. Dropping
/// the outcome releases it too.
#[derive(Debug, Default)]
pub struct CaptureLease(std::sync::Mutex<Option<fotw_pipeline::capture_clock::CaptureOwner>>);

impl CaptureLease {
    /// Hold `owner` until released.
    #[must_use]
    pub fn new(owner: Option<fotw_pipeline::capture_clock::CaptureOwner>) -> Self {
        Self(std::sync::Mutex::new(owner))
    }

    /// Let recovery and archiving take the session.
    pub fn release(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Whether this outcome still holds its session's lease.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// What a session produced.
#[derive(Debug, Default)]
pub struct SessionOutcome {
    /// Where the session lives on disk.
    pub dir: PathBuf,
    /// Wall clock when capture actually began, in epoch milliseconds.
    ///
    /// Carried explicitly rather than stamped at persist time: those differ by
    /// the length of the meeting, and using the later one makes every
    /// recording show a duration of zero.
    pub started_at_ms: u64,
    /// First capture-stop time, excluding transcription and persistence drain.
    /// None for legacy imports without an authoritative stop clock.
    pub capture_ended_at_ms: Option<u64>,
    /// Interleaved samples written for the system leg.
    pub system_samples: u64,
    /// Interleaved samples written for the mic leg.
    pub mic_samples: u64,
    /// How this meeting was degraded, if it was: what the transcription
    /// provider failed with, and what capture lost on the way in.
    ///
    /// Empty is not the same as "transcription worked": a session with
    /// [`Transcription::Disabled`] also has none. The two are distinguished by
    /// what the caller configured, not by this field.
    ///
    /// Named for the provider because that is all it used to carry. Ring drops
    /// joined it in #79 for live status and logging. Capture warnings are also
    /// retained separately for the saved meeting's report.
    pub stt_errors: Vec<String>,
    /// Final capture warnings, independent of transcription provider errors.
    /// `Some(empty)` is a healthy capture; `None` means no report was observed.
    pub capture_warnings: Option<Vec<String>>,
    /// What the system tap delivered. Required, so always present: a session
    /// whose system tap refuses to start never gets this far.
    pub system_buffers: LegBuffers,
    /// What the mic tap delivered, excluding discarded initial-start samples.
    /// `None` means the prebuilt path omitted the mic leg. Supervised recording
    /// keeps an optional source even when initially unavailable; zero counts
    /// mean it never delivered retained audio.
    pub mic_buffers: Option<LegBuffers>,
    /// Interleaved samples the system leg's rings dropped because the pump
    /// fell behind, including rings retired by a tap rebuild (#93).
    pub system_dropped_samples: u64,
    /// The same for the mic leg. Reported per leg rather than summed, for the
    /// reason [`LegBuffers`] is: a total cannot say which device has the hole.
    /// [`dropped_samples`](Self::dropped_samples) is their sum.
    pub mic_dropped_samples: u64,
    /// Finalized transcript segments.
    pub segments: Vec<TranscriptSegment>,
    /// Held from finalize until the meeting is saved; see [`CaptureLease`].
    pub capture_lease: CaptureLease,
}

impl SessionOutcome {
    /// Samples the rings dropped because the pump fell behind, both legs
    /// together. Derived from the per-leg counts, so it cannot drift from them.
    #[must_use]
    pub const fn dropped_samples(&self) -> u64 {
        self.system_dropped_samples
            .saturating_add(self.mic_dropped_samples)
    }

    /// Whether any audible audio was captured at all.
    ///
    /// # Why either leg is enough
    ///
    /// This is the one question with a single answer, and the only honest one
    /// is *did anything reach the disk*. Neither leg's silence proves a
    /// failure on its own, because which leg is legitimately quiet is a fact
    /// about the meeting, not about the machine: a note to self has no far end
    /// to capture, and a meeting where the user only listened has a quiet mic.
    /// A rule that failed on either leg would call both of those a broken
    /// recording. Only *both* legs silent means nothing was captured — which
    /// is the case the CLI's permission guidance exists for.
    ///
    /// The sharper question — *which* leg was quiet, and was that expected —
    /// needs the per-leg counts, which is why [`system_buffers`] and
    /// [`mic_buffers`] are reported rather than summed (#81). Summing them
    /// destroys exactly the disagreement worth reading.
    ///
    /// [`system_buffers`]: Self::system_buffers
    /// [`mic_buffers`]: Self::mic_buffers
    #[must_use]
    pub const fn captured_audio(&self) -> bool {
        matches!(self.system_buffers.audio(), LegAudio::Audible)
            || matches!(self.mic_buffers, Some(b) if matches!(b.audio(), LegAudio::Audible))
    }

    /// The transcript as plain text.
    #[must_use]
    pub fn transcript_text(&self) -> String {
        self.segments
            .iter()
            .map(|s| s.text.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What one capture leg's tap delivered, counted on the audio thread.
///
/// Per leg rather than summed, because "the system leg was live" and "the mic
/// leg was live" are different questions and the interesting answer is the one
/// where they disagree — a dead microphone beside a working system tap is
/// invisible in a total (#81).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegBuffers {
    /// How many of those buffers were bit-exact digital silence.
    pub silent: u64,
    /// Buffers the tap delivered to its sink.
    pub total: u64,
}

// Silence can be legitimate. Report the observation by leg and name the
// possible causes so the saved meeting can explain missing audio.
fn capture_buffer_warnings(
    system_buffers: LegBuffers,
    mic_buffers: Option<LegBuffers>,
    no_audio: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (leg, buffers) in [("system", Some(system_buffers)), ("mic", mic_buffers)] {
        let Some(buffers) = buffers else { continue };
        match buffers.audio() {
            LegAudio::Audible => {}
            LegAudio::Nothing => warnings.push(format!("capture ({leg}): {no_audio}")),
            LegAudio::Silent => warnings.push(format!(
                "capture ({leg}): every one of {} buffers was digitally silent \
                 — {}",
                buffers.total,
                if leg == "mic" {
                    "a muted, denied or dead microphone, so this meeting has \
                     none of the near end"
                } else {
                    "either nothing was playing, or system-audio capture was \
                     denied (macOS answers a denial with silence, not an error)"
                }
            )),
        }
    }

    warnings
}

impl LegBuffers {
    /// These counts less those of a failed start whose samples were discarded.
    const fn without(self, discarded: Self) -> Self {
        Self {
            silent: self.silent.saturating_sub(discarded.silent),
            total: self.total.saturating_sub(discarded.total),
        }
    }

    /// What these counts say about the leg.
    #[must_use]
    pub const fn audio(&self) -> LegAudio {
        if self.total == 0 {
            LegAudio::Nothing
        } else if self.silent >= self.total {
            LegAudio::Silent
        } else {
            LegAudio::Audible
        }
    }
}

/// What a capture leg's buffers said about it.
///
/// Three states, not a bool: "the tap never fired" and "the tap fired and
/// every buffer was silence" are different faults with different causes, and
/// collapsing them is how a dead device reads as a quiet room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegAudio {
    /// The tap started and then delivered no buffer at all. A stalled IOProc,
    /// not a quiet one.
    Nothing,
    /// Every buffer it delivered was bit-exact digital silence — a muted or
    /// dead device, a denied permission (macOS answers a denial with silence
    /// rather than an error), or genuinely nothing to hear.
    Silent,
    /// At least one buffer carried audio. This leg was live.
    Audible,
}

/// The counters one leg's [`RingSink`] bumps on the audio thread, and the
/// session's own handle on them.
///
/// A type rather than two loose `Arc`s at the construction site, because #81
/// was precisely that: the system leg's sink was handed clones of the pair the
/// session read, and the mic leg's was handed a pair constructed inline that
/// nobody else held. Building the sink *from* the counters leaves nowhere to
/// spell the orphaned version.
#[derive(Clone, Debug)]
struct LegCounters {
    silent: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    /// This leg's t0: the host-clock nanosecond of its **first** buffer, and
    /// [`NO_BUFFER`](Self::NO_BUFFER) until one arrives (#86).
    ///
    /// This session-wide anchor remains fixed across recovery. The ring's
    /// separate latest capture observation carries continuous callback timing
    /// and accepted sample positions within each isolated tap generation.
    /// Neither establishes hardware presentation time or corrects clock drift.
    first_host_ns: Arc<AtomicU64>,
}

impl Default for LegCounters {
    fn default() -> Self {
        Self {
            silent: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(0)),
            first_host_ns: Arc::new(AtomicU64::new(Self::NO_BUFFER)),
        }
    }
}

impl LegCounters {
    /// [`first_host_ns`](Self::first_host_ns) before the tap has fired.
    ///
    /// Not zero: zero is a legitimate reading, taken by any tap that delivers
    /// its first buffer in the same nanosecond the process-wide epoch was, and
    /// a sentinel that a real value can collide with is a clock that silently
    /// un-anchors itself.
    const NO_BUFFER: u64 = u64::MAX;

    /// A sink for `producer` that reports to these counters.
    fn sink(&self, producer: RingProducer) -> Box<dyn FrameSink> {
        Box::new(RingSink {
            producer,
            counters: self.clone(),
        })
    }

    /// This leg's t0 on the shared host clock, or `None` before its first
    /// buffer.
    fn t0_ns(&self) -> Option<u64> {
        match self.first_host_ns.load(Ordering::Relaxed) {
            Self::NO_BUFFER => None,
            ns => Some(ns),
        }
    }

    /// Read both counters. Not atomic *together*, which costs at most one
    /// buffer of skew and only ever while the tap is still running — the
    /// session reads this after `stop()`, so its snapshot is settled.
    fn snapshot(&self) -> LegBuffers {
        LegBuffers {
            silent: self.silent.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
        }
    }
}

/// A sink that copies into a ring and returns. Nothing else may happen here.
struct RingSink {
    producer: RingProducer,
    counters: LegCounters,
}

impl FrameSink for RingSink {
    fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
        // Counted here, at the tap, and nowhere downstream: this is what the
        // *device* delivered. The echo gate's suppression (#79) rewrites what
        // the mic's STT feed is handed, far below this line, so a mic that
        // spends a meeting being suppressed still counts every buffer it heard
        // as audible — which is the whole point of counting here.
        self.counters.total.fetch_add(1, Ordering::Relaxed);
        if flags.contains(FrameFlags::SILENT) {
            self.counters.silent.fetch_add(1, Ordering::Relaxed);
        }
        // This leg's t0 on the process-wide host clock, which is the one thing
        // in a `CaptureTimestamp` that means anything across two devices —
        // `frames.rs` calls it "what makes the mic leg and the system leg line
        // up: seam rule 3". It used to be discarded right here, which is why
        // the two legs had no shared epoch and any path that withheld audio
        // from one of them skewed its timeline for good (#86). A predictable
        // branch and a relaxed store: still no allocation, no lock and no log
        // on this thread (CAP-04).
        if self.counters.first_host_ns.load(Ordering::Relaxed) == LegCounters::NO_BUFFER {
            self.counters
                .first_host_ns
                .store(ts.host_ns, Ordering::Relaxed);
        }
        // If capacity is insufficient, drop/count the whole callback rather
        // than splitting an interleaved frame. Never retry on the audio thread.
        let _ = self
            .producer
            .push_capture_block(pcm, ts.device_frames, ts.host_ns, flags.bits());
    }

    fn on_error(&mut self, _e: TapError) {}
}

// ------------------------------------------------------------ live recovery
//
// Everything below mirrors `fotw::record`'s supervisor wiring — the CLI path
// that has always rebuilt a stalled tap mid-meeting — and brings it to the
// daemon, which never had it: a wedged Core Audio tap was recorded as silence
// for the rest of the call and only reported once, at the end (#25/#82).
//
// The daemon differs from the CLI in exactly one place, [`SupervisedSink`]: its
// sink feeds *both* the watchdog's [`ActivityCounters`] and the session's
// [`LegCounters`], so a rebuilt tap's audio still reaches degradation (#79/#81)
// and anchoring (#86). Read `fotw::record`'s module header for the rationale of
// the rest (why the supervisor is polled from the pump, why the ring producer
// is isolated per generation, why an unwritten gap is padded).

/// Allocate a separate bounded ring for each tap attempt. The pump retains
/// the old consumer through its final drain and gap padding, then switches to
/// the replacement consumer. No lock or allocation occurs on the audio thread.
#[derive(Clone)]
struct ProducerSlot(fotw_pipeline::ring::GenerationRing);

impl ProducerSlot {
    fn holding(producer: RingProducer) -> Self {
        Self(fotw_pipeline::ring::GenerationRing::new(producer))
    }
    fn take(&self) -> Option<RingProducer> {
        Some(self.0.producer())
    }
    fn replacement(&self) -> Result<RingConsumer, String> {
        self.0
            .take_replacement()
            .ok_or_else(|| "missing replacement capture generation".into())
    }

    /// A sink drawing on this slot that reports to **both** counter sets.
    fn sink(
        &self,
        activity: Arc<ActivityCounters>,
        counters: LegCounters,
        channels: u16,
    ) -> Box<dyn FrameSink> {
        Box::new(SupervisedSink {
            producer: self.take(),
            activity,
            counters,
            channels: channels.max(1),
        })
    }
}

/// A capture sink that copies into the ring and updates both counter sets, and
/// does nothing else on the audio thread.
///
/// [`ActivityCounters`] is the watchdog's view — frames, and whether they were
/// silent — and is what the [`CaptureSupervisor`] reads to decide the tap has
/// stalled. [`LegCounters`] is the session's view — buffer counts and this
/// leg's t0 — and is what #79/#81/#86 read. `fotw::record`'s `RingSink` bumps
/// only the first; a daemon that did the same would rebuild a stalled tap
/// correctly and then report the recovered meeting as dead.
struct SupervisedSink {
    /// This attempt owns its ring; no producer is reused across generations.
    producer: Option<RingProducer>,
    activity: Arc<ActivityCounters>,
    counters: LegCounters,
    channels: u16,
}

impl FrameSink for SupervisedSink {
    fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
        let silent = flags.contains(FrameFlags::SILENT);
        // The watchdog's three relaxed atomic adds — its whole real-time cost.
        self.activity
            .record(pcm.len() as u64 / u64::from(self.channels), silent);
        // The session's view: the same stores `RingSink` makes, so a supervised
        // leg degrades and anchors exactly as an unsupervised one does. No
        // allocation, no lock, no log on this thread (CAP-04).
        self.counters.total.fetch_add(1, Ordering::Relaxed);
        if silent {
            self.counters.silent.fetch_add(1, Ordering::Relaxed);
        }
        if self.counters.first_host_ns.load(Ordering::Relaxed) == LegCounters::NO_BUFFER {
            self.counters
                .first_host_ns
                .store(ts.host_ns, Ordering::Relaxed);
        }
        if let Some(producer) = self.producer.as_mut() {
            let _ = producer.push_capture_block(pcm, ts.device_frames, ts.host_ns, flags.bits());
        }
    }

    fn on_error(&mut self, _e: TapError) {}
}

/// Where a supervised leg's samples go in the WAL.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LegChannel {
    System,
    Mic,
}

impl LegChannel {
    fn write(self, wal: &mut SessionWal, pcm: &[f32]) -> std::io::Result<()> {
        match self {
            Self::System => wal.write_system(pcm),
            Self::Mic => wal.write_mic(pcm),
        }
    }
}

fn system_start_error(error: TapError) -> String {
    if error.is_permission() {
        return format!(
            "Could not start the system tap: macOS has not allowed Murmur to record system \
             audio. Allow it in System Settings → Privacy & Security → Screen & System Audio \
             Recording, then start again ({error})."
        );
    }
    let message = format!("Could not start the system tap: {error}");
    if error
        .cleanup_state()
        .is_some_and(|state| !state.resources_released())
    {
        return format!("{message}. Restart the app.");
    }
    message
}

fn archive_converter(format: StreamFormat, archive: TrackFormat) -> Result<CaptureArchive, String> {
    CaptureArchive::new(
        format.sample_rate_hz,
        format.channels,
        archive.sample_rate_hz,
        archive.channels,
    )
    .map_err(|e| format!("archive converter: {e}"))
}

/// One supervised capture leg's control-side state — everything the pump needs
/// to service it *except* the ring consumer, which the pump already owns and
/// drains on the normal path. Keeping the consumer out is what lets
/// [`supervise_channel_observed`] run inside `pump_loop` against the same `sys`/`mic`
/// consumers the ordinary drain reads, rather than a second private copy.
struct ChannelMeta {
    generation: u64,
    native_samples: u64,
    slot: ProducerSlot,
    converter: CaptureArchive,
    retired_drops: u64,
    archive_warnings: Vec<String>,
    /// Initial outage already padded through this host-clock boundary.
    startup_padded_until: Option<u64>,
    /// System audio was not there at the start and the microphone records on
    /// its own: keep trying for as long as that lasts.
    keep_trying: bool,
    monitor: crate::capture_health::CaptureMonitor,
    label: &'static str,
    channel: LegChannel,
    supervisor: CaptureSupervisor,
    /// The watchdog's counters, read every poll to tell the supervisor whether
    /// the tap is delivering. The session holds its own clone of the *other*
    /// counter set (`LegCounters`) elsewhere.
    activity: Arc<ActivityCounters>,
    /// The shape **this leg's** PCM is written in, fixed for the session and
    /// not necessarily the other leg's — a mono mic beside a stereo system tap
    /// is the ordinary case. Padding a gap from the wrong one fills it with the
    /// wrong amount of silence (#82).
    wal_format: TrackFormat,
}
impl ChannelMeta {
    fn native_context<'a>(&self, consumer: &RingConsumer, samples: &'a [f32]) -> NativeContext<'a> {
        let (rate, channels) = self.converter.input_format();
        NativeContext {
            generation: self.generation,
            format: StreamFormat::new(rate, channels, fotw_audio::SampleFormat::F32),
            phase: self.converter.output_origin(),
            accepted_start: self.native_samples,
            observation: consumer.capture_observation(),
            samples,
        }
    }
}

/// Poll one supervised leg and apply whatever it decided to the WAL.
///
/// Runs on the pump thread, between drains — the only place a gap's padding can
/// be inserted in the right position in the stream. `cons` is the leg's ring
/// consumer, owned by the pump and passed in so the pre-gap tail can be flushed
/// before the padding. Mirrors `fotw::record::supervise`; the daemon logs
/// through [`crate::diag`] rather than `println!` because its stderr is
/// discarded (#101).
#[cfg(test)]
fn supervise_channel(
    wal: &mut SessionWal,
    meta: &mut ChannelMeta,
    cons: &mut RingConsumer,
    plat: &(impl AudioPlatform + ?Sized),
    epoch_ns: u64,
    scratch: &mut [f32],
) -> Result<(), String> {
    supervise_channel_observed(wal, meta, cons, plat, epoch_ns, scratch, &mut |_, _, _| {
        Ok(())
    })
}

type ArchiveObserver<'a> = dyn for<'b> FnMut(&mut SessionWal, &[f32], Option<NativeContext<'b>>) -> Result<(), String>
    + 'a;

#[allow(clippy::too_many_arguments)] // capture state plus a post-WAL feed observer
fn supervise_channel_observed(
    wal: &mut SessionWal,
    meta: &mut ChannelMeta,
    cons: &mut RingConsumer,
    plat: &(impl AudioPlatform + ?Sized),
    epoch_ns: u64,
    scratch: &mut [f32],
    on_pcm: &mut ArchiveObserver<'_>,
) -> Result<(), String> {
    let source = match meta.channel {
        LegChannel::System => fotw_web::recorder::CaptureSource::System,
        LegChannel::Mic => fotw_web::recorder::CaptureSource::Mic,
    };
    if meta.monitor.take_retry(source) {
        meta.supervisor.request_retry();
    }
    let activity: TapActivity = meta.activity.snapshot();
    // The mic leg gets no corroboration: "is anything rendering output?" is
    // evidence about the *system* mixdown and says nothing about an input
    // device, so `Unknown` disables the silence rule for it and leaves
    // starvation — the real mic failure — armed. See `fotw::record::supervise`.
    let poll = |supervisor: &mut CaptureSupervisor| match source {
        fotw_web::recorder::CaptureSource::System => {
            supervisor.poll(activity, &PlatformProbe(plat))
        }
        fotw_web::recorder::CaptureSource::Mic => {
            supervisor.poll(activity, &OutputActivity::Unknown)
        }
    };
    poll(&mut meta.supervisor);
    let mut trying_again = false;
    if meta.keep_trying && !meta.supervisor.has_pending_recovery() {
        meta.keep_trying = meta.supervisor.is_down();
        // The supervisor pauses after a few attempts. Half a meeting is
        // missing, so begin the next round; the spacing between attempts
        // still holds. It refuses if the old tap was never released.
        trying_again = meta.keep_trying && meta.supervisor.request_retry();
        if trying_again {
            poll(&mut meta.supervisor);
        }
    }

    meta.monitor
        .publish(source, meta.supervisor.recovery_status());
    if meta.channel == LegChannel::System {
        meta.monitor.publish_microphone_only(meta.keep_trying);
    }
    for event in meta.supervisor.drain_events() {
        if trying_again && matches!(event, HealthEvent::GaveUp { .. }) {
            continue;
        }
        if event.is_user_visible() {
            crate::diag!("  ! [{}] {}", meta.label, event.user_message());
        }
        let HealthEvent::Recovered { gaps, format, .. } = event else {
            continue;
        };

        // A separate ring holds the replacement, including callbacks fired
        // inside start(). Drain only the retired generation before the gap.
        let mut remaining = cons.slots();
        while remaining > 0 {
            let limit = remaining.min(scratch.len());
            let n = cons.pop_into(&mut scratch[..limit]);
            if n == 0 {
                break;
            }
            remaining -= n;
            let pcm = meta.converter.process(&mut scratch[..n]);
            meta.channel.write(wal, &pcm).map_err(|e| e.to_string())?;
            on_pcm(wal, &pcm, Some(meta.native_context(cons, &scratch[..n])))?;
            meta.native_samples = meta
                .native_samples
                .checked_add(n as u64)
                .ok_or("native capture position overflow")?;
        }
        let tail = meta.converter.finish();
        meta.channel.write(wal, &tail).map_err(|e| e.to_string())?;
        on_pcm(wal, &tail, None)?;
        meta.archive_warnings.extend(meta.converter.warnings());
        meta.retired_drops += cons.dropped_frames();
        *cons = meta.slot.replacement()?;
        meta.converter = archive_converter(format, meta.wal_format)?;
        meta.generation = meta
            .generation
            .checked_add(1)
            .ok_or("capture generation overflow")?;
        meta.native_samples = 0;

        for mut gap in gaps {
            if gap.reason == fotw_audio::supervisor::GapReason::InitiallyUnavailable {
                gap.start_ns = gap
                    .start_ns
                    .max(meta.startup_padded_until.take().unwrap_or(epoch_ns));
            }
            apply_leg_gap(
                wal,
                meta.channel,
                meta.label,
                &gap,
                meta.wal_format,
                epoch_ns,
                scratch,
                on_pcm,
            )?;
        }
    }
    // Keep a long initial outage durable while recording, rather than leaving
    // it all for Stop. Whole seconds preserve exact sample counts. During
    // native recovery, the replacement may already be buffering audio.
    if !meta.supervisor.has_pending_recovery()
        && let (Some(until), Some(mut gap)) = (
            meta.startup_padded_until,
            meta.supervisor.pending_startup_gap(),
        )
    {
        gap.start_ns = until;
        gap.end_ns = until + gap.end_ns.saturating_sub(until) / 1_000_000_000 * 1_000_000_000;
        if gap.end_ns > until {
            apply_leg_gap(
                wal,
                meta.channel,
                meta.label,
                &gap,
                meta.wal_format,
                epoch_ns,
                scratch,
                on_pcm,
            )?;
            meta.startup_padded_until = Some(gap.end_ns);
        }
    }
    Ok(())
}

/// Record a gap in the manifest and, if nothing was captured for it, put the
/// missing time back into the stream as silence in this leg's own shape.
#[allow(clippy::too_many_arguments)] // gap metadata and post-WAL observer
fn apply_leg_gap(
    wal: &mut SessionWal,
    channel: LegChannel,
    label: &str,
    gap: &CaptureGap,
    format: TrackFormat,
    epoch_ns: u64,
    scratch: &mut [f32],
    on_pcm: &mut ArchiveObserver<'_>,
) -> Result<(), String> {
    let gap = CaptureGap {
        start_ns: gap.start_ns.max(epoch_ns),
        ..*gap
    };
    if gap.duration_ns() == 0 {
        return Ok(());
    }
    let start_ms = gap.start_ns.saturating_sub(epoch_ns) / 1_000_000;
    let end_ms = gap.end_ns.saturating_sub(epoch_ns) / 1_000_000;
    wal.mark_gap(start_ms, end_ms, format!("{label}: {}", gap.reason))
        .map_err(|e| format!("could not record the gap: {e}"))?;

    // A Silent gap's samples are already in the file. Padding it too would push
    // everything after the stall later by the length of the stall — the same
    // corruption as not padding an Unwritten one, in the other direction.
    if gap.kind == GapKind::Silent {
        return Ok(());
    }

    // Counted in *this* leg's interleaved samples: the gap's duration is the
    // same on both legs, but a mono mic needs half the samples a stereo system
    // tap does, and padding it with the system tap's count doubles the silence
    // and shifts everything after it in that leg (#82).
    let mut remaining = gap
        .frames_to_pad(format.sample_rate_hz)
        .saturating_mul(u64::from(format.channels)) as usize;
    let chunk = PAD_CHUNK_SAMPLES.min(scratch.len());
    scratch[..chunk].fill(0.0);
    while remaining > 0 {
        let n = remaining.min(chunk);
        channel
            .write(wal, &scratch[..n])
            .map_err(|e| format!("could not pad the gap: {e}"))?;
        on_pcm(wal, &scratch[..n], None)?;
        remaining -= n;
    }
    Ok(())
}

/// Say in the saved meeting which part has only the microphone, because system
/// audio could not start. That gap is one marker however long it lasted.
fn microphone_only_warning(gaps: &[fotw_pipeline::wal::Gap]) -> Option<String> {
    let reason = format!(
        "system: {}",
        fotw_audio::supervisor::GapReason::InitiallyUnavailable
    );
    let gap = gaps.iter().find(|gap| gap.reason == reason)?;
    let clock = |ms: u64| fotw_shell::format_elapsed(Duration::from_millis(ms));
    Some(format!(
        "Only your microphone was recorded from {} to {}, because system audio could not start. \
         Other people may be missing from that part.",
        clock(gap.start_ms),
        clock(gap.end_ms)
    ))
}

/// The pump's live-recovery state: the two supervisors it drives between
/// drains, plus the clock that paces how often it looks. Absent on the
/// prebuilt-tap path ([`run_with_control`]), where nothing rebuilds a tap and
/// the pump only drains.
struct Supervision {
    /// The backend the supervisors reopen taps through and the pump probes for
    /// output activity. A trait object so one pump serves the real Core Audio
    /// platform and a mock alike.
    plat: Arc<dyn AudioPlatform>,
    /// Session t0 on the host clock, subtracted from every gap's endpoints so a
    /// gap lands at the right offset into the meeting (#82/#86).
    epoch_ns: u64,
    system: ChannelMeta,
    mic: Option<ChannelMeta>,
    /// How often the pump polls the supervisors — real time, not the injected
    /// clock. The watchdog's *stall* decision is on the injected clock; how
    /// often the pump looks is a property of the pump thread.
    interval: Duration,
    /// When the pump last polled.
    last: Instant,
}

impl Supervision {
    /// Detach both legs' running taps and close them off the pump thread.
    ///
    /// [`CaptureSupervisor::take_running_tap`] hands the tap over *without*
    /// stopping it, so the blocking `stop()` — the same Core Audio HAL call that
    /// wedges on a dead client — runs on a thrown-away thread while the pump goes
    /// straight on to drain and finalize. That is the #85 guarantee held under
    /// supervision: a device we cannot close is never a reason to strand the
    /// recording. Detaching closes callback admission on each leg. The
    /// drain deadline bounds the wait for deliveries already in flight.
    fn stop_capture(&mut self) {
        self.system.monitor.close();
        let mut taken: Vec<Box<dyn AudioTap>> = Vec::new();
        for meta in std::iter::once(&mut self.system).chain(self.mic.as_mut()) {
            let pending = meta.supervisor.has_pending_recovery();
            if let Some(tap) = meta.supervisor.take_running_tap() {
                taken.push(tap);
            }
            if pending {
                drop(meta.slot.0.take_replacement());
                meta.archive_warnings.push(
                    "Stop interrupted recovery. Any uncommitted replacement audio was discarded."
                        .into(),
                );
            }
        }
        if !taken.is_empty() {
            std::thread::spawn(move || {
                for mut tap in taken {
                    let _ = tap.stop();
                }
            });
        }
    }

    fn callbacks_quiescent(&self) -> bool {
        self.system.supervisor.callbacks_quiescent()
            && self
                .mic
                .as_ref()
                .is_none_or(|mic| mic.supervisor.callbacks_quiescent())
    }
}

/// Where each capture leg's own audio zero sits on the session clock (#86).
///
/// Both zero is not a missing answer — it is the answer for two taps that woke
/// together, and the answer whenever the legs cannot be compared at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LegAnchors {
    /// Milliseconds from session t0 to the system leg's first sample.
    system_ms: u64,
    /// Milliseconds from session t0 to the mic leg's first sample.
    mic_ms: u64,
}

/// Put the two legs on one epoch: session t0 is the earlier first buffer, and
/// each leg's anchor is its distance from it.
///
/// Both taps are required. A leg with no t0 is a tap that has not delivered a
/// buffer, and there is nothing to line the other one up against; anchoring the
/// one we can see would invent a relationship rather than measure one, so the
/// session falls back to what it did before #86 — both legs on their own
/// fed-PCM clock. Whichever leg *is* live is unaffected either way: it is
/// alone, and a single leg's timeline is internally consistent whatever its
/// epoch.
fn leg_anchors(system_t0_ns: Option<u64>, mic_t0_ns: Option<u64>) -> LegAnchors {
    let (Some(system), Some(mic)) = (system_t0_ns, mic_t0_ns) else {
        return LegAnchors::default();
    };
    let session_t0 = system.min(mic);
    LegAnchors {
        system_ms: (system - session_t0) / 1_000_000,
        mic_ms: (mic - session_t0) / 1_000_000,
    }
}

/// Wait for both legs' first buffer, then place them on one epoch (#86).
///
/// # Why the session waits at all
///
/// A leg's anchor has to be in its clock *before* the first PCM reaches its
/// socket. Deepgram stamps every segment from how much audio that socket has
/// swallowed, so an anchor applied afterwards leaves a prefix of the meeting on
/// the old epoch — a race, and a race in a clock is the class of bug this whole
/// change exists to close. Nothing above the tap can be told when the first
/// buffer landed except by looking, so the session looks.
///
/// It is cheap: `start()` has already returned on both taps, a live device
/// delivers within one IOProc period, and creating the WAL above this line
/// usually costs more than that. The deadline is not a budget for the ordinary
/// case — it is the point at which the session stops waiting for a device that
/// has not woken up, and records the meeting unanchored rather than making the
/// user wait on a clock correction.
async fn anchor_legs(system: &LegCounters, mic: &LegCounters, deadline: Duration) -> LegAnchors {
    /// How often the session looks. Well under an IOProc period, so in practice
    /// this loop tests its condition once and returns.
    const POLL: Duration = Duration::from_millis(1);

    let until = Instant::now() + deadline;
    loop {
        let (system_t0_ns, mic_t0_ns) = (system.t0_ns(), mic.t0_ns());
        if (system_t0_ns.is_some() && mic_t0_ns.is_some()) || Instant::now() >= until {
            return leg_anchors(system_t0_ns, mic_t0_ns);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// One Deepgram connection per capture leg.
///
/// Spec 7.5 called two cloud streams an explicit decision because the second
/// one doubles the bill. The decision, made in issue #60: the mic leg is **on
/// by default** — a meeting-notes tool that omits the note-taker's half of
/// every conversation fails at its one job — and declined explicitly with
/// `FOTW_MIC_STT=off`, because a bill must be declinable.
pub struct DeepgramLegs {
    /// The far end: everybody else on the call. Always transcribed.
    pub system: Box<DeepgramStreamConfig>,
    /// The near end: the user. `None` on a machine with no input device, or
    /// when the opt-out is set. The session also refuses to open this stream
    /// if the mic tap did not actually start — a paid connection fed nothing
    /// would be pure cost.
    pub mic: Option<Box<DeepgramStreamConfig>>,
}

impl DeepgramLegs {
    /// The legs for one session, from the one key both connections share.
    ///
    /// Diarization asymmetry is inherited from [`DeepgramConfig::new`]: the
    /// system leg is diarized (`S0`, `S1`, …), the mic leg is not — it is one
    /// known person, and the normalizer labels it `me`.
    #[must_use]
    pub fn for_session(
        api_key: &str,
        session_id: &str,
        mic_present: bool,
        mic_enabled: bool,
    ) -> Self {
        let system = Box::new(DeepgramStreamConfig::new(
            api_key.to_owned(),
            DeepgramConfig::new(session_id.to_owned(), Source::System),
        ));
        let mic = (mic_present && mic_enabled).then(|| {
            Box::new(DeepgramStreamConfig::new(
                api_key.to_owned(),
                DeepgramConfig::new(session_id.to_owned(), Source::Mic),
            ))
        });
        Self { system, mic }
    }
}

/// One on-device recognizer per capture leg, over one model (#33).
///
/// Nothing is billed here, but `FOTW_MIC_STT=off` is still honoured: one switch
/// that meant "do not transcribe my side" should not stop meaning it because
/// the engine changed.
pub struct LocalLegs {
    /// Pinned model revision, or the expected published revision when unavailable.
    pub revision: Option<String>,
    /// The model both legs share. It loads on the first leg's worker thread.
    pub engine: Arc<dyn RecognizerFactory>,
    /// The far end: everybody else on the call. Always transcribed.
    pub system: Box<LocalStreamConfig>,
    /// The near end: the user. `None` with no input device or the opt-out set,
    /// and not opened if the mic tap did not actually start.
    pub mic: Option<Box<LocalStreamConfig>>,
    /// Live captions (#245): a second, display-only engine on each leg.
    /// `None` keeps the leg exactly as it was.
    pub captions: Option<Arc<dyn crate::captions::CaptionEngine>>,
}

impl LocalLegs {
    /// The legs for one session.
    #[must_use]
    pub fn for_session(
        engine: Arc<dyn RecognizerFactory>,
        session_id: &str,
        mic_present: bool,
        mic_enabled: bool,
    ) -> Self {
        Self {
            revision: None,
            engine,
            system: Box::new(LocalStreamConfig::new(session_id, Source::System)),
            mic: (mic_present && mic_enabled)
                .then(|| Box::new(LocalStreamConfig::new(session_id, Source::Mic))),
            captions: None,
        }
    }
}

/// Both local states prepared before capture admission. Configuration fields stay
/// private so a recording cannot bypass native-state readiness.
pub struct FailoverLegs {
    system: crate::failover::stream::PreparedSource,
    mic: Option<crate::failover::stream::PreparedSource>,
}

impl FailoverLegs {
    /// Prepare each configured source before starting any audio tap or cloud
    /// connection. Failure drops already prepared states and refuses admission.
    pub async fn prepare(
        system: crate::failover::stream::FailoverConfig,
        mic: Option<crate::failover::stream::FailoverConfig>,
    ) -> Result<Self, fotw_stt::SttError> {
        if system.cloud.normalizer.source != Source::System
            || mic
                .as_ref()
                .is_some_and(|c| c.cloud.normalizer.source != Source::Mic)
        {
            return Err(fotw_stt::SttError::new(
                fotw_stt::SttErrorClass::BadRequest,
                "handoff",
                "fallback source configuration does not match its capture track",
            ));
        }
        let system = crate::failover::stream::FailoverStream::prepare(system).await?;
        let mic = match mic {
            Some(config) => Some(crate::failover::stream::FailoverStream::prepare(config).await?),
            None => None,
        };
        Ok(Self { system, mic })
    }
}

/// Whether the mic leg should be transcribed, from `FOTW_MIC_STT`.
///
/// Unset means on. Only the documented `off` and the spellings muscle memory
/// produces (`0`, `false`, any casing) mean off — a typo must fail toward the
/// documented default, and `FOTW_MIC_STT=on` set by a script must not read as
/// an opt-out.
#[must_use]
pub fn mic_stt_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("off") || v == "0" || v.eq_ignore_ascii_case("false")
    })
}

/// Whether the speaker-echo gate guards the mic's transcription feed.
///
/// From `FOTW_ECHO_GATE`; unset means on. Off is for A/B against the gate —
/// CAP-11's acceptance metric needs a control group — and the same spellings
/// as `FOTW_MIC_STT` mean off, for the same muscle-memory reasons.
#[must_use]
pub fn echo_gate_enabled(value: Option<&str>) -> bool {
    mic_stt_enabled(value)
}

/// Whether the cross-leg transcript dedupe runs at persist time.
///
/// From `FOTW_TEXT_DEDUPE`; unset means on. Off is the field escape hatch,
/// and the A/B control that keeps the audio gate's CAP-11 acceptance metric
/// measurable — unconditional text dedupe would erase transcript-level
/// duplicates in both arms of that experiment.
#[must_use]
pub fn text_dedupe_enabled(value: Option<&str>) -> bool {
    mic_stt_enabled(value)
}

/// Cross-leg transcript dedupe: drop mic-leg segments that duplicate the
/// system leg. Returns how many were dropped.
///
/// On speakers the mic re-transcribes the system audio, so the same passage
/// lands twice — once diarized on the system leg, once labeled `me` — with ASR
/// wording drift between the copies and seconds of offset between the two
/// spans, for the reasons [`DEDUPE_WINDOW_MS`] sets out. The audio gate
/// (CAP-11 v1) removes what it can before transcription; this pass removes
/// what leaks, because in the text domain the duplication is trivially visible
/// no matter what the room did to the waveform. Precedent: Descript's "mic
/// bleed" fix — text-only removal, audio untouched. The system copy always
/// wins: it is the clean, diarized feed.
///
/// # How a mic segment is judged
///
/// Tokens come from [`fotw_stt::normalize_tokens`], then — here only, never
/// in `normalize_tokens` itself, whose one-unit-one-token contract STT-09's
/// replay trimming depends on — digits and number words collapse to one
/// class token, because the two legs routinely disagree on "29" versus
/// "twenty nine" while transcribing the same audio.
///
/// * **Containment** (four tokens or more): the segment's tokens against the
///   concatenated multiset of every system segment overlapping its span
///   padded by [`DEDUPE_WINDOW_MS`]. Concatenated, not element-wise max — a
///   phrase played twice was transcribed twice and may match twice.
/// * **Short fragments** (under four tokens — the audio gate's warmup
///   residue): a contiguous-subsequence match inside a *single* system
///   segment overlapping within [`DEDUPE_SHORT_WINDOW_MS`]. Tight on
///   purpose: an echo overlaps its source, a spoken confirmation follows it.
///
/// # The corroboration guard
///
/// Echo is never a one-off: a session where exactly one mic utterance
/// matches moderately is a human repeating something, not a room. A
/// candidate is dropped only if it is near-verbatim on its own
/// ([`DEDUPE_VERBATIM`]), or clears [`DEDUPE_THRESHOLD`] while at least one
/// *other* mic segment in the session also clears it. Short fragments always
/// need that corroboration — a two-word interjection can be a contiguous
/// coincidence, and eating the user's real voice is the one unforgivable
/// failure here exactly as it is in the audio gate.
pub fn dedupe_cross_leg(segments: &mut Vec<TranscriptSegment>) -> usize {
    let system: Vec<(u64, u64, Vec<String>)> = segments
        .iter()
        .filter(|s| s.source == Source::System)
        .map(|s| (s.start_ms, s.end_ms, classed_tokens(&s.text)))
        .collect();
    if system.is_empty() {
        return 0;
    }

    /// What pass one learned about one mic segment.
    struct Candidate {
        index: usize,
        containment: f32,
        short: bool,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut clearers = 0usize;
    for (index, seg) in segments.iter().enumerate() {
        if seg.source != Source::Mic {
            continue;
        }
        let tokens = classed_tokens(&seg.text);
        if tokens.is_empty() {
            continue;
        }

        if tokens.len() >= DEDUPE_MIN_MATCHED {
            let from = seg.start_ms.saturating_sub(DEDUPE_WINDOW_MS);
            let to = seg.end_ms + DEDUPE_WINDOW_MS;
            let mut window: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for (start, end, sys_tokens) in &system {
                if *start <= to && *end >= from {
                    for t in sys_tokens {
                        *window.entry(t.as_str()).or_insert(0) += 1;
                    }
                }
            }
            let mut counts: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for t in &tokens {
                *counts.entry(t.as_str()).or_insert(0) += 1;
            }
            let matched: usize = counts
                .iter()
                .map(|(t, n)| (*n).min(window.get(t).copied().unwrap_or(0)))
                .sum();
            let containment = matched as f32 / tokens.len() as f32;
            if containment >= DEDUPE_THRESHOLD && matched >= DEDUPE_MIN_MATCHED {
                clearers += 1;
                candidates.push(Candidate {
                    index,
                    containment,
                    short: false,
                });
            }
        } else {
            let from = seg.start_ms.saturating_sub(DEDUPE_SHORT_WINDOW_MS);
            let to = seg.end_ms + DEDUPE_SHORT_WINDOW_MS;
            let echoed = system.iter().any(|(start, end, sys_tokens)| {
                *start <= to
                    && *end >= from
                    && sys_tokens
                        .windows(tokens.len())
                        .any(|w| w == tokens.as_slice())
            });
            if echoed {
                candidates.push(Candidate {
                    index,
                    containment: 1.0,
                    short: true,
                });
            }
        }
    }

    let mut drop: Vec<usize> = Vec::new();
    for candidate in &candidates {
        let corroborated = clearers >= if candidate.short { 1 } else { 2 };
        let alone_is_enough = !candidate.short && candidate.containment >= DEDUPE_VERBATIM;
        if alone_is_enough || corroborated {
            drop.push(candidate.index);
        }
    }
    let dropped = drop.len();
    let mut keep_index = 0usize;
    segments.retain(|_| {
        let keep = !drop.contains(&keep_index);
        keep_index += 1;
        keep
    });
    dropped
}

/// Containment above which a long mic segment reads as an echo copy.
///
/// Derived from live pairs in `tests/cross_leg_dedupe.rs` — real podcast
/// echo lands 0.83–1.0 with number-classing, independent speech under 0.4.
const DEDUPE_THRESHOLD: f32 = 0.65;

/// Containment at which a lone long match is echo even without
/// corroboration: near-verbatim duplication does not happen by accident.
const DEDUPE_VERBATIM: f32 = 0.85;

/// Minimum matched tokens for the containment path, and the boundary below
/// which the short-fragment rule applies instead. Four: any three common
/// words appear somewhere in twenty seconds of speech.
const DEDUPE_MIN_MATCHED: usize = 4;

/// Span padding for the containment window.
///
/// The number is unchanged since it was measured; what it covers is not
/// (#89). It was written for a multi-second disagreement between the two legs'
/// clocks. #79 stopped the echo gate stealing time from the mic leg's, and #86
/// put both legs on one session epoch — [`anchor_legs`] — so a clock
/// disagreement is now the thing this padding does *not* have to cover.
///
/// What is left is a genuine offset between the two spans carrying the same
/// words, and it is still seconds:
///
/// * **Segmentation.** The legs are two independent Deepgram connections that
///   each endpoint where they hear a pause, so the same passage is cut
///   differently on each. The live capture in `tests/cross_leg_dedupe.rs` has
///   one mic segment at 2 000–17 500 ms against three system segments spanning
///   0–16 000 ms. This is the dominant term, and it is the reason the window
///   has to reach *outside* the mic segment's own span at all.
/// * **The room.** The mic's copy is the system audio after rendering, playout
///   and flight, so it really did happen later. Tens to a few hundred ms.
/// * **The unanchored fallback.** [`leg_anchors`] answers `{0, 0}` whenever
///   either tap has not delivered a buffer by [`ANCHOR_DEADLINE`], which puts
///   both legs back on their own fed-PCM clocks and hands the sub-second
///   tap-start offset back.
const DEDUPE_WINDOW_MS: u64 = 10_000;

/// Span padding for the short-fragment rule — tight, bounded by the audio
/// gate's own search horizon: an echo overlaps its source, a spoken
/// confirmation follows it.
const DEDUPE_SHORT_WINDOW_MS: u64 = 3_500;

/// Whether `text` reads as an echo of any of the recent system token sets —
/// the live half of the cross-leg dedupe, sharing the persist pass's rules:
/// containment for four-plus tokens, contiguous subsequence for fragments.
/// No corroboration guard here — the live view is cosmetic and corrected at
/// persist either way, and a guard would need session history a streaming
/// callback does not hold.
pub fn echoes_recent<'a>(text: &str, recent_system: impl Iterator<Item = &'a [String]>) -> bool {
    let tokens = classed_tokens(text);
    if tokens.is_empty() {
        return false;
    }
    let recent: Vec<&[String]> = recent_system.collect();
    if recent.is_empty() {
        return false;
    }
    if tokens.len() >= DEDUPE_MIN_MATCHED {
        let mut window: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for set in &recent {
            for t in set.iter() {
                *window.entry(t.as_str()).or_insert(0) += 1;
            }
        }
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for t in &tokens {
            *counts.entry(t.as_str()).or_insert(0) += 1;
        }
        let matched: usize = counts
            .iter()
            .map(|(t, n)| (*n).min(window.get(t).copied().unwrap_or(0)))
            .sum();
        matched >= DEDUPE_MIN_MATCHED && matched as f32 / tokens.len() as f32 >= DEDUPE_THRESHOLD
    } else {
        recent
            .iter()
            .any(|set| set.windows(tokens.len()).any(|w| w == tokens.as_slice()))
    }
}

/// The dedupe's token view of a text, for callers holding their own window.
#[must_use]
pub fn dedupe_tokens(text: &str) -> Vec<String> {
    classed_tokens(text)
}

/// [`fotw_stt::normalize_tokens`], with digits and number words collapsed to
/// one class token. Local to the dedupe on purpose — see the fn doc.
fn classed_tokens(text: &str) -> Vec<String> {
    const NUMBER_WORDS: &[&str] = &[
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
        "thirty",
        "forty",
        "fifty",
        "sixty",
        "seventy",
        "eighty",
        "ninety",
        "hundred",
        "thousand",
        "million",
        "billion",
        "oh",
        "o",
    ];
    fotw_stt::normalize_tokens(text)
        .into_iter()
        .map(|t| {
            if t.chars().all(|c| c.is_ascii_digit()) || NUMBER_WORDS.contains(&t.as_str()) {
                "<num>".to_owned()
            } else {
                t
            }
        })
        .collect()
}

/// Put segments from both legs into spoken order.
///
/// Two streams finalize independently, so segments arrive interleaved by
/// network luck rather than by when the words were said; unmerged, a
/// two-person exchange reads as two monologues. Stable, so equal start times
/// keep arrival order and the same meeting always renders byte-identically.
pub fn order_segments(segments: &mut [TranscriptSegment]) {
    segments.sort_by_key(|s| s.start_ms);
}

/// How to transcribe, if at all.
pub enum Transcription {
    /// Record only: the meeting and its audio are kept; nothing shipped transcribes it later.
    Disabled,
    /// Stream to Deepgram as the meeting runs, one connection per leg.
    Deepgram(DeepgramLegs),
    /// Transcribe on this machine as the meeting runs, one worker per leg.
    Local(LocalLegs),
    /// Prefer cloud and durably finish pending speech locally after a bounded outage.
    Failover(Box<FailoverLegs>),
    /// Deferred admission: the session must finish preparing both native states
    /// before opening capture. The owner remains alive through cancellation.
    PreparingFailover(
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<FailoverLegs, String>> + Send>>,
    ),
    /// Resolve local model identity without blocking the capture callback or
    /// silently enabling a provider when model preparation fails.
    PreparingLocal(
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<LocalLegs, String>> + Send>>,
    ),
}

impl Transcription {
    pub(crate) fn needs_preparation(&self) -> bool {
        matches!(self, Self::PreparingFailover(_) | Self::PreparingLocal(_))
    }

    /// Resolve deferred backup admission before a caller opens capture taps.
    /// Cancellation waits for owned native work and discards its result.
    /// Other transcription modes pass through unchanged.
    pub async fn prepare(self, control: &SessionControl) -> Result<Self, String> {
        match self {
            Self::PreparingLocal(future) => {
                control.ready.set_preparing(true);
                let result = if control.stop.is_stopped() {
                    Err("local model preparation cancelled".into())
                } else {
                    use futures_util::FutureExt;
                    std::panic::AssertUnwindSafe(future).catch_unwind().await.unwrap_or_else(|_|Err("local model preparation failed unexpectedly; capture was not started".into()))
                };
                if control.stop.is_stopped() {
                    drop(result);
                    control.ready.set_preparing(false);
                    return Err("local model preparation cancelled; capture was not started".into());
                }
                control.ready.set_preparing(false);
                result.map(Self::Local)
            }
            Self::PreparingFailover(future) => {
                control.ready.set_preparing(true);
                // Await the owned preparation even after cancellation. Dropping
                // a blocking native allocation would hide outstanding resources.
                let result = if control.stop.is_stopped() {
                    Err("local backup preparation cancelled".into())
                } else {
                    use futures_util::FutureExt;
                    std::panic::AssertUnwindSafe(future)
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| {
                            Err("local backup model preparation failed unexpectedly; capture was not started".into())
                        })
                };
                if control.stop.is_stopped() {
                    drop(result);
                    control.ready.set_preparing(false);
                    return Err(
                        "local backup preparation cancelled; capture was not started".into(),
                    );
                }
                control.ready.set_preparing(false);
                result.map(|legs| Self::Failover(Box::new(legs)))
            }
            ready => Ok(ready),
        }
    }

    /// Whether the mic leg is to be transcribed, should the mic start.
    fn transcribes_mic(&self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Deepgram(legs) => legs.mic.is_some(),
            Self::Local(legs) => legs.mic.is_some(),
            Self::Failover(legs) => legs.mic.is_some(),
            Self::PreparingFailover(_) | Self::PreparingLocal(_) => {
                unreachable!("admission must precede capture setup")
            }
        }
    }
}

impl std::fmt::Debug for Transcription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "Disabled"),
            Self::Deepgram(_) => write!(f, "Deepgram(..)"),
            Self::Local(_) => write!(f, "Local(..)"),
            Self::Failover(_) => write!(f, "Failover(..)"),
            Self::PreparingFailover(_) => write!(f, "PreparingFailover(..)"),
            Self::PreparingLocal(_) => write!(f, "PreparingLocal(..)"),
        }
    }
}

/// A latch an external caller can use to end a running session.
///
/// The CLI never needs one — `fotwd record 3600` ends on its stopwatch — but a
/// Start/Stop button does: nobody knows how long a meeting is when it begins.
///
/// # Why a `Notify` and not a bare `AtomicBool`
///
/// The pump already polls its own latch every [`IDLE_POLL`], because it is a
/// blocking thread with nowhere to await. The async side has somewhere to
/// await, and a second poller would be a wake-up ten times a second for a flag
/// that changes exactly once. `Notify` lets the session sleep until either the
/// duration expires or someone asks it to stop.
#[derive(Clone, Debug, Default)]
pub struct StopSignal(Arc<StopInner>);

#[derive(Debug, Default)]
struct StopInner {
    requested: AtomicBool,
    notify: tokio::sync::Notify,
}

impl StopSignal {
    /// A signal nobody has tripped yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the session to end. Idempotent; a second call is a no-op.
    pub fn stop(&self) {
        self.0.requested.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    /// Whether [`stop`](Self::stop) has been called.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.0.requested.load(Ordering::Acquire)
    }

    /// Resolve once the signal is tripped, now or later.
    ///
    /// The `notified()` future is constructed *before* the flag is read, and
    /// that order is the whole correctness argument: `notify_waiters` wakes
    /// only those already waiting and leaves no permit behind, so a `stop()`
    /// landing between a read and an await would be lost forever. Registering
    /// first turns that race into a redundant wake-up.
    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.0.notify.notified();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }
}

/// A latch the session trips once capture is genuinely live.
///
/// The counterpart to [`StopSignal`], and the answer to a specific bug: the
/// taps are started *inside* the session, so a caller that spawned it and
/// returned would report "recording" while a Core Audio device sat blocked in
/// `start()`. That produced a red badge, a ticking clock and an empty disk —
/// the one failure mode this project exists to avoid.
///
/// # Why a `Condvar` and not a `Notify`
///
/// The waiter is not async. `RecorderControl::start` is called on a blocking
/// pool thread and has to answer before it returns, so it needs a blocking
/// wait with a deadline; the signaller is on the runtime and only sets a flag.
#[derive(Clone, Debug, Default)]
pub struct ReadySignal(Arc<ReadyInner>);

#[derive(Debug, Default)]
struct ReadyInner {
    session_id: std::sync::OnceLock<String>,
    capture_started_at_ms: std::sync::OnceLock<u64>,
    capture_ended_at_ms: std::sync::OnceLock<u64>,
    ready: std::sync::Mutex<bool>,
    failure: std::sync::OnceLock<String>,
    save_failure: std::sync::OnceLock<&'static str>,
    preparing: AtomicBool,
    capture_setup: AtomicBool,
    woke: std::sync::Condvar,
}

impl ReadySignal {
    /// A signal nobody has tripped yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Serialize capture admission with cancellation. Once setup wins, the
    /// caller must describe Stop as potentially retaining captured audio.
    pub(crate) fn begin_capture_setup(&self, stop: &StopSignal) -> bool {
        let _ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        if stop.is_stopped() || self.0.failure.get().is_some() {
            return false;
        }
        self.0.capture_setup.store(true, Ordering::Release);
        true
    }
    pub(crate) fn capture_setup_started(&self) -> bool {
        self.0.capture_setup.load(Ordering::Acquire)
    }
    pub(crate) fn request_stop(&self, stop: &StopSignal) -> bool {
        let _ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        stop.stop();
        self.capture_setup_started()
    }

    pub(crate) fn set_preparing(&self, value: bool) {
        self.0.preparing.store(value, Ordering::Release);
    }
    pub(crate) fn is_preparing(&self) -> bool {
        self.0.preparing.load(Ordering::Acquire)
    }
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    // Keep paths, OS errors and provider diagnostics out of the status API.
    pub(crate) fn report_save_failure(&self, message: &'static str) {
        let _ = self.0.save_failure.set(message);
    }

    pub(crate) fn save_failure(&self) -> Option<String> {
        self.0
            .save_failure
            .get()
            .map(|message| (*message).to_owned())
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.0.failure.get().cloned()
    }
    pub(crate) fn fail(&self, message: String) {
        let _ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.0.failure.set(message);
        self.0.woke.notify_all();
    }

    /// The WAL identity shared by status and live transcript deltas.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.0.session_id.get().cloned()
    }

    /// Original capture clock, available once the WAL exists.
    #[must_use]
    pub fn capture_started_at_ms(&self) -> Option<u64> {
        self.0.capture_started_at_ms.get().copied()
    }
    /// Frozen capture-stop clock, independent of transcription drain.
    #[must_use]
    pub fn capture_ended_at_ms(&self) -> Option<u64> {
        self.0
            .capture_ended_at_ms
            .get()
            .map(|end| (*end).max(self.capture_started_at_ms().unwrap_or(0)))
    }
    /// Publish capture identity and its authoritative start before readiness.
    pub fn signal_capture(&self, session_id: String, started_at_ms: u64) {
        let mut ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.0.capture_started_at_ms.set(started_at_ms);
        let _ = self.0.session_id.set(session_id);
        // A Stop/timeout during a native start must not suppress the fact that
        // capture subsequently returned and its audio is being finalized.
        *ready = true;
        self.0.woke.notify_all();
    }
    /// Freeze the first capture-stop request.
    pub fn signal_capture_stopped(&self, ended_at_ms: u64) {
        let _ = self.0.capture_ended_at_ms.set(ended_at_ms);
    }

    /// Publish identity before releasing callers waiting for live capture.
    pub fn signal_session(&self, session_id: String) {
        let _ = self.0.session_id.set(session_id);
        self.signal();
    }

    /// Announce that capture is live. Idempotent.
    pub fn signal(&self) {
        let mut ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.failure.get().is_some() {
            return;
        }
        *ready = true;
        // `notify_all`, not `notify_one`: the flag is level-triggered and more
        // than one thread may be waiting on a slow start.
        self.0.woke.notify_all();
    }

    /// Whether capture has been announced.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        *self.0.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Block until capture is live, or `timeout` elapses.
    ///
    /// Returns whether it became ready. Loops on the predicate rather than
    /// trusting a single wake, because a `Condvar` may wake spuriously.
    #[must_use]
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut ready = self.0.ready.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready {
            if self.0.failure.get().is_some() {
                return false;
            }
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .0
                .woke
                .wait_timeout(ready, left)
                .unwrap_or_else(|e| e.into_inner());
            ready = guard;
        }
        true
    }
}

/// What the transcription provider said went wrong, as it happens.
///
/// # Why this type exists at all
///
/// `run` used to consume `StreamEvent::Final` and drop `StreamEvent::Error`.
/// Two separate bugs each killed the Deepgram stream on connect — a handshake
/// the provider rejected, and a frame shape the reader could not parse — and
/// neither produced a single line of output anywhere. An empty `stt.jsonl`
/// beside hours of good audio is indistinguishable from a meeting where nobody
/// spoke, so both survived until someone went looking with a packet-level
/// probe. A failure nobody can see is a failure nobody fixes.
#[derive(Clone, Debug, Default)]
pub struct SttErrors(Arc<std::sync::Mutex<Vec<String>>>);

impl SttErrors {
    /// An empty record.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Note that the provider failed.
    pub fn record(&self, message: impl Into<String>) {
        self.lock().push(message.into());
    }

    /// The most recent failure, if any.
    ///
    /// The latest rather than the first: a stream that reconnects and fails
    /// again should surface why it is failing *now*, not the reason it first
    /// tripped an hour ago.
    #[must_use]
    pub fn latest(&self) -> Option<String> {
        self.lock().last().cloned()
    }

    /// How many failures have been seen.
    #[must_use]
    pub fn count(&self) -> usize {
        self.lock().len()
    }

    /// Take everything recorded so far.
    #[must_use]
    pub fn drain(&self) -> Vec<String> {
        std::mem::take(&mut *self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The closure shape a [`SegmentTap`] holds.
type SegmentFn = dyn Fn(&TranscriptSegment, TapKind) + Send + Sync;

/// A callback the collector hands every finalized segment, as it arrives.
///
/// This is the live-transcript producer seam (#61): the hub, its flusher and
/// the WebSocket all existed with nothing feeding them, so a transcript was
/// only ever visible after the meeting finalized. The default is silence —
/// every caller that does not name the feature keeps its old behavior.
///
/// A wrapper rather than a bare `Option<Arc<dyn Fn>>` so `SessionControl`
/// keeps deriving `Clone` and `Default`, and so `Debug` can redact: segments
/// are meeting content, and §10's never-log rule does not stop at log files.
#[derive(Clone, Default)]
pub struct SegmentTap(Option<Arc<SegmentFn>>);

/// Whether a tapped segment is settled or still being revised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapKind {
    /// A revision of an utterance in progress. The next partial with the
    /// same utterance replaces it; only the final is stored.
    Partial,
    /// Settled text. This is what the sink buffers and persist writes.
    Final,
}

impl std::fmt::Debug for SegmentTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "SegmentTap(<set>)"
        } else {
            "SegmentTap(<none>)"
        })
    }
}

impl SegmentTap {
    /// A tap that hands each segment to `f`.
    ///
    /// `f` runs on the collector task while the meeting is live, so it must
    /// not block: the hub's `publish` is a buffered push by design.
    #[must_use]
    pub fn new(f: impl Fn(&TranscriptSegment, TapKind) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(f)))
    }

    /// Hand one segment over, or do nothing when no tap was set.
    pub fn emit(&self, segment: &TranscriptSegment, kind: TapKind) {
        if let Some(f) = &self.0 {
            f(segment, kind);
        }
    }
}

/// The latches a caller outside the session holds, and the clock on its end.
#[cfg_attr(
    not(feature = "experimental-aec"),
    doc = r#"
Experimental processing cannot be selected in a normal build:

```compile_fail
let mut control = fotwd::session::SessionControl::new();
control.processing = None;
```
"#
)]
#[derive(Clone, Debug, Default)]
pub struct SessionControl {
    /// Consent and retention frozen at admission.
    pub preflight: Option<crate::disclosure::Preflight>,
    /// Frozen application exclusions reused by every system-tap rebuild.
    pub system_scope: SystemScope,
    /// Explicit single-use preloaded audio processing; no backend is selected
    /// by default. Its native cleanup remains part of recording ownership.
    #[cfg(feature = "experimental-aec")]
    pub processing: Option<crate::live_aec::Processing>,
    /// Actual source/model telemetry, independent of capture health.
    pub speech: crate::speech_status::SpeechMonitor,
    /// Independent source health and session-scoped recovery requests.
    pub capture_health: crate::capture_health::CaptureMonitor,
    /// Trip to end the session early.
    pub stop: StopSignal,
    /// Tripped by the session once capture is live.
    pub ready: ReadySignal,
    /// Filled in by the session when the transcription provider fails.
    pub errors: SttErrors,
    /// Handed every finalized segment as it arrives, for the live transcript.
    pub on_segment: SegmentTap,
    /// How long the wind-down may take before the session stops waiting on
    /// the device (#85). The default is right for a laptop; a test that would
    /// otherwise sit out a ten-second drain names its own.
    pub deadlines: FinishDeadlines,
}

impl SessionControl {
    /// A fresh pair.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[cfg(feature = "experimental-aec")]
    fn take_processing(&self) -> Result<Option<crate::live_aec::Prepared>, String> {
        self.processing
            .as_ref()
            .map(|processing| {
                self.speech.bind_processing(processing.status());
                processing.take()
            })
            .transpose()
    }
}

/// Run a meeting session to completion.
///
/// `system` is required; `mic` is optional so a machine with no input device
/// still records the far end rather than refusing to start.
pub async fn run(
    root: &Path,
    system: Box<dyn AudioTap>,
    mic: Option<Box<dyn AudioTap>>,
    transcription: Transcription,
    duration: Duration,
) -> Result<SessionOutcome, String> {
    run_with_stop(
        root,
        system,
        mic,
        transcription,
        duration,
        StopSignal::new(),
    )
    .await
}

/// [`run`], with the stop latch named.
///
/// The seam that lets a caller who did not start a stopwatch still end the
/// session — mirroring `open_library` / `open_library_with` and
/// `AuditLog::record` / `record_at` elsewhere in this crate.
///
/// `duration` remains a ceiling rather than becoming optional. An unbounded
/// session is a real failure mode: it runs until the disk fills, and
/// [`crate::retention::recording_in_flight`] vetoes the sweeper for as long as
/// it is alive, so a forgotten recording disables retention too. Whichever
/// arrives first wins.
///
/// # Errors
///
/// Whatever [`run`] fails with.
pub async fn run_with_stop(
    root: &Path,
    system: Box<dyn AudioTap>,
    mic: Option<Box<dyn AudioTap>>,
    transcription: Transcription,
    duration: Duration,
    stop: StopSignal,
) -> Result<SessionOutcome, String> {
    run_with_control(
        root,
        system,
        mic,
        transcription,
        duration,
        SessionControl {
            preflight: None,
            system_scope: SystemScope::default(),
            #[cfg(feature = "experimental-aec")]
            processing: None,
            speech: crate::speech_status::SpeechMonitor::default(),
            capture_health: crate::capture_health::CaptureMonitor::default(),
            stop,
            ready: ReadySignal::new(),
            errors: SttErrors::new(),
            on_segment: SegmentTap::default(),
            deadlines: FinishDeadlines::default(),
        },
    )
    .await
}

/// [`run_with_stop`], and the caller also learns when capture went live.
///
/// # Errors
///
/// Whatever [`run`] fails with.
pub async fn run_with_control(
    root: &Path,
    system: Box<dyn AudioTap>,
    mic: Option<Box<dyn AudioTap>>,
    transcription: Transcription,
    duration: Duration,
    control: SessionControl,
) -> Result<SessionOutcome, String> {
    run_unsupervised(
        root,
        system,
        mic,
        transcription,
        duration,
        control,
        Arc::new(fotw_audio::clock::HostClock),
    )
    .await
}

/// [`run_with_control`], with audio processing timed on `clock` rather than
/// the host clock.
///
/// The capture-host clock that processing deadlines, reference freshness and
/// owner waits are measured on. Production uses [`run_with_control`]; a test
/// whose taps stamp a generated timeline passes a clock that follows that
/// timeline, so a descheduled pump is not mistaken for late audio (#262).
/// [`run_supervised`] already takes its clock the same way.
///
/// # Errors
///
/// Whatever [`run`] fails with.
#[cfg(feature = "experimental-aec")]
pub async fn run_with_control_on_clock(
    root: &Path,
    system: Box<dyn AudioTap>,
    mic: Option<Box<dyn AudioTap>>,
    transcription: Transcription,
    duration: Duration,
    control: SessionControl,
    clock: Arc<dyn Clock>,
) -> Result<SessionOutcome, String> {
    run_unsupervised(root, system, mic, transcription, duration, control, clock).await
}

async fn run_unsupervised(
    root: &Path,
    mut system: Box<dyn AudioTap>,
    mut mic: Option<Box<dyn AudioTap>>,
    transcription: Transcription,
    duration: Duration,
    control: SessionControl,
    clock: Arc<dyn Clock>,
) -> Result<SessionOutcome, String> {
    #[cfg(not(feature = "experimental-aec"))]
    let _ = clock;
    #[cfg(feature = "experimental-aec")]
    let processing = control.take_processing()?;
    #[cfg(feature = "experimental-aec")]
    let processing_descriptor = processing.as_ref().map(|p| p.descriptor.clone());
    #[cfg(not(feature = "experimental-aec"))]
    let processing_descriptor = None;
    if control.stop.is_stopped() {
        return Err("recording cancelled before capture setup".into());
    }
    let model_work = Arc::new(crate::model_setup::WorkLease::capture(root)?);
    system = crate::model_setup::lease_tap(system, model_work.clone());
    mic = mic.map(|tap| crate::model_setup::lease_tap(tap, model_work.clone()));
    let transcription = transcription.prepare(&control).await?;
    if !control.ready.begin_capture_setup(&control.stop) {
        return Err("recording cancelled before capture setup".into());
    }
    let stop_signal = control.stop;
    let deadlines = control.deadlines;
    // One pair per leg, both held here. The mic's used to be constructed
    // inline inside its sink, so its liveness was unobservable (#81).
    let sys_counters = LegCounters::default();
    let mic_counters = LegCounters::default();

    // Every allocation happens here, before anything real-time is running.
    let (sys_prod, sys_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
    let (mic_prod, mic_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);

    let setup_stop = stop_signal.clone();
    let sys_sink = sys_counters.sink(sys_prod);
    let mic_sink = mic_counters.sink(mic_prod);
    let setup_root = root.to_path_buf();
    let (mut system, mut mic, sys_format, mic_format, wal) =
        tokio::task::spawn_blocking(move || {
            // Start physical input before creating the process-tap aggregate.
            let cancelled = || setup_stop.is_stopped();
            let mic_format = mic
                .as_mut()
                .and_then(|tap| tap.start_cancellable(mic_sink, &cancelled).ok());
            let sys_format = system
                .start_cancellable(sys_sink, &cancelled)
                .map_err(system_start_error)?;
            // A format per leg, because the two taps are two devices: the system tap
            // is 48 kHz stereo and the mic is usually mono. Recording the system's
            // count for both is #80 — the encoder then reads the mono mic WAL as
            // stereo and archives it at half its real length, at 2× speed.
            let wal = SessionWal::create_with_formats(
                &setup_root,
                TrackFormat::new(sys_format.sample_rate_hz, sys_format.channels),
                mic_format.map(|f| TrackFormat::new(f.sample_rate_hz, f.channels)),
            )
            .map_err(|e| format!("could not create the session: {e}"))?;
            Ok::<_, String>((system, mic, sys_format, mic_format, wal))
        })
        .await
        .map_err(|e| format!("capture setup worker failed: {e}"))??;

    let dir = wal.dir().to_path_buf();
    if let Some(preflight) = &control.preflight {
        preflight
            .write(&dir)
            .map_err(|error| format!("could not save recording pre-flight: {error}"))?;
    }
    let started_at_ms = wal.manifest().started_at_ms;

    // Both legs on one epoch, settled before either socket exists (#86) — see
    // `anchor_legs` for why this cannot wait until after they do.
    //
    // Only when both are actually being transcribed: a lone leg has nothing to
    // be lined up with — its timeline is internally consistent whatever its
    // epoch — so waiting on a tap nobody will read would cost the user
    // readiness for nothing.
    let both_legs_transcribed = mic_format.is_some() && transcription.transcribes_mic();
    let anchors = if both_legs_transcribed {
        anchor_legs(&sys_counters, &mic_counters, ANCHOR_DEADLINE).await
    } else {
        LegAnchors::default()
    };

    // The STT side, if configured: one stream per leg. `write` is
    // non-blocking, so the pump can feed it without ever waiting on the
    // network or the model.
    let session_id = dir
        .file_name()
        .expect("session directory")
        .to_string_lossy()
        .into_owned();
    let (sys_stt, sys_events, mic_stt, mic_events) = open_legs(
        transcription,
        &dir,
        &session_id,
        anchors,
        mic_format.is_some(),
        control.errors.clone(),
        control.speech.clone(),
        processing_descriptor,
    )
    .await;

    let stop = Arc::new(AtomicBool::new(false));
    let pump_stop = Arc::clone(&stop);
    let feeds = SttFeeds {
        timing: PumpTiming {
            mic_anchor: anchors.mic_ms.checked_mul(16),
            #[cfg(feature = "experimental-aec")]
            clock,
        },
        #[cfg(feature = "experimental-aec")]
        processing,
        system: sys_stt.clone().map(|s| s as Arc<dyn PcmFeed>),
        mic: mic_stt.clone().map(|s| s as Arc<dyn PcmFeed>),
        // Durable replay must retain original near-end speech, including
        // speaker overlap. The suppressive gate substitutes silence and cannot
        // run before the canonical spool; genuine AEC is a separate stage.
        echo_gate: (sys_stt.is_some()
            && mic_stt.is_some()
            && !sys_stt.as_ref().is_some_and(|s| s.requires_original_pcm())
            && !mic_stt.as_ref().is_some_and(|s| s.requires_original_pcm())
            && echo_gate_enabled(std::env::var("FOTW_ECHO_GATE").ok().as_deref()))
        .then(|| fotw_pipeline::echo::EchoGate::new(16_000)),
    };

    // The pump owns the WAL and does every blocking thing.
    //
    // Its counts come back over a channel rather than off the `JoinHandle`:
    // `join()` blocks with no deadline, and this is an `async fn` on the
    // multi-threaded runtime, so a pump that never returned held the
    // recorder's slot until the daemon restarted — and, because a blocked
    // worker stops driving the runtime's time source, took every `tokio::time`
    // future in the process with it (#85). A channel can be waited on with a
    // clock; the handle is dropped, so a pump still inside a syscall nothing
    // can cancel is detached rather than waited for.
    let (pump_done, pump_counts) = tokio::sync::oneshot::channel();
    let pump_clock = control.ready.clone();
    let _pump = std::thread::spawn(move || {
        let counts = pump_loop(
            wal,
            sys_cons,
            mic_cons,
            sys_format,
            mic_format,
            feeds,
            PumpStop {
                capture: Some(&pump_clock),
                stopped: &pump_stop,
                drain: deadlines.drain,
            },
        );
        // A receiver that has gone away is the join deadline having expired.
        // There is nobody left to tell.
        let _ = pump_done.send(counts);
    });

    // Drain transcript events while the meeting runs, so a long meeting does
    // not accumulate an unbounded queue. One collector per leg, into one
    // shared sink — the merge is a sort at the end, not a select here.
    let collected = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sys_collector = sys_events.map(|rx| {
        spawn_leg_collector(
            "system",
            rx,
            Arc::clone(&collected),
            control.errors.clone(),
            control.on_segment.clone(),
            control.speech.clone(),
        )
    });
    let mic_collector = mic_events.map(|rx| {
        spawn_leg_collector(
            "mic",
            rx,
            Arc::clone(&collected),
            control.errors.clone(),
            control.on_segment.clone(),
            control.speech.clone(),
        )
    });

    // Capture is genuinely live now: both taps returned from `start`, the WAL
    // exists and the pump is draining. Announced here rather than at the top
    // of the function because a tap that blocks in `start` never reaches this
    // line — which is the whole point.
    control.ready.signal_capture(
        dir.file_name()
            .expect("session directory")
            .to_string_lossy()
            .into_owned(),
        started_at_ms,
    );

    // Whichever comes first. `select!` drops the loser, and both branches are
    // cancel-safe: a dropped `sleep` is a dropped timer, and a dropped
    // `wait()` is a dropped `Notified` registration.
    tokio::select! {
        () = crate::recording_limit::wait(duration, started_at_ms) => {
            crate::journal::record("recording: automatically stopped at the session time limit");
        }
        () = stop_signal.wait() => {}
    }
    control
        .ready
        .signal_capture_stopped(crate::recording::now_ms());

    // Stop capture first, then let the pump drain what is already buffered.
    //
    // Off the runtime and under a deadline (#85): closing a tap is a blocking
    // call into the platform, and the Core Audio HAL that blocks in `start()`
    // — the one `recording::READY_DEADLINE` exists for — blocks in `stop()`
    // for the same reason, with nothing in this process able to cancel it.
    // When the deadline expires the taps are left to the blocking
    // pool: a device we cannot close is not a reason to hold the recorder,
    // and the frames it goes on delivering are the pump's deadline to bound.
    let closing = tokio::task::spawn_blocking(move || {
        let _ = system.stop();
        if let Some(t) = mic.as_mut() {
            let _ = t.stop();
        }
    });
    let taps_closed = matches!(
        tokio::time::timeout(deadlines.close, closing).await,
        Ok(Ok(()))
    );
    stop.store(true, Ordering::Release);

    let PumpCounts {
        system_samples,
        mic_samples,
        ring_losses,
        archive_warnings,
        capture_lease,
    } = join_pump(
        pump_counts,
        deadlines.join,
        &dir,
        &control.ready,
        [sys_stt.as_deref(), mic_stt.as_deref()],
        [sys_collector.as_ref(), mic_collector.as_ref()],
    )
    .await?;

    // Read after the taps are stopped, so these are final counts rather than a
    // snapshot taken mid-meeting. A tap the deadline gave up on is the
    // exception, and it is named below rather than quietly folded in.
    let system_buffers = sys_counters.snapshot();
    let mic_buffers = mic_format.is_some().then(|| mic_counters.snapshot());

    let mut capture_warnings = capture_buffer_warnings(
        system_buffers,
        mic_buffers,
        "the tap started and then delivered no audio at all — the device stalled rather than went quiet",
    );
    capture_warnings.extend(archive_warnings);
    capture_warnings.extend(ring_losses.warnings(deadlines.drain));

    // Last, so it is what `SttErrors::latest()` shows: it is the only entry
    // here with a remedy the user can carry out, and the device is still open.
    if !taps_closed {
        capture_warnings.push(format!(
            "capture: the audio device did not close within {:?} and has been \
             left open. This is usually a Core Audio HAL that still believes a \
             dead client holds the device; it blocks rather than failing, and \
             nothing in this process can cancel it. Restart the audio daemon \
             with `sudo killall coreaudiod` (this briefly interrupts all \
             audio) before recording again.",
            deadlines.close
        ));
    }

    for warning in &capture_warnings {
        control.errors.record(warning.clone());
    }

    for stream in [sys_stt, mic_stt].into_iter().flatten() {
        stream.finish().await;
    }
    for collector in [sys_collector, mic_collector].into_iter().flatten() {
        // The stream is closed, so the channel ends and this finishes.
        let _ = tokio::time::timeout(Duration::from_secs(10), collector).await;
    }

    let mut segments = collected
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .split_off(0);
    // Both legs finalized independently; put the conversation back in spoken
    // order before anything downstream renders or stores it.
    order_segments(&mut segments);

    Ok(SessionOutcome {
        dir,
        started_at_ms,
        capture_ended_at_ms: control.ready.capture_ended_at_ms(),
        system_samples,
        mic_samples,
        system_buffers,
        mic_buffers,
        system_dropped_samples: ring_losses.dropped.system,
        mic_dropped_samples: ring_losses.dropped.mic,
        segments,
        capture_lease: CaptureLease::new(capture_lease),
        // Drained after the collector has finished, so a failure that arrived
        // during the provider's final flush is still carried out.
        stt_errors: control.errors.drain(),
        capture_warnings: Some(capture_warnings),
    })
}

/// Record with live tap recovery: the daemon's capture path (#101).
///
/// The counterpart to [`run_with_control`] for taps the session builds itself
/// rather than receiving pre-started. Where that function is handed two live
/// `Box<dyn AudioTap>` and only drains them, this one owns a
/// [`CaptureSupervisor`] per leg — so a Core Audio process tap that wedges
/// mid-meeting (docs/REQUIREMENTS.md 6.4) is rebuilt in place, its gap padded
/// into the WAL in stream order, instead of recording silence to the end. It is
/// `fotw::record`'s supervised loop, adapted to the daemon: `SessionControl`
/// readiness and stop, per-leg degradation on the one channel a human reads
/// (#79/#81), two-leg anchoring (#86), and the finalize-always drain (#85).
///
/// The sinks report to *both* counter sets — the watchdog's `ActivityCounters`
/// that decides a tap has stalled, and the session's `LegCounters` that #79/#86
/// read — which is the single thing `fotw::record`'s sink does not have to do
/// and the reason a daemon that merely mirrored it would rebuild a stalled tap
/// and then report the recovered meeting as dead.
pub async fn run_supervised(
    root: &Path,
    plat: Arc<dyn AudioPlatform>,
    clock: Arc<dyn Clock>,
    transcription: Transcription,
    duration: Duration,
    control: SessionControl,
) -> Result<SessionOutcome, String> {
    #[cfg(feature = "experimental-aec")]
    let processing = control.take_processing()?;
    #[cfg(feature = "experimental-aec")]
    let processing_descriptor = processing.as_ref().map(|p| p.descriptor.clone());
    #[cfg(not(feature = "experimental-aec"))]
    let processing_descriptor = None;
    if control.stop.is_stopped() {
        return Err("recording cancelled before capture setup".into());
    }
    let model_work = Arc::new(crate::model_setup::WorkLease::capture(root)?);
    let plat = crate::model_setup::lease_platform(plat, model_work);
    let transcription = transcription.prepare(&control).await?;
    if !control.ready.begin_capture_setup(&control.stop) {
        return Err("recording cancelled before capture setup".into());
    }
    let stop_signal = control.stop;
    let deadlines = control.deadlines;
    // The session's view of each leg, held here for anchoring and the final
    // degradation snapshot. The watchdog's view is a separate `ActivityCounters`
    // per leg (below); the supervised sink bumps both.
    let sys_counters = LegCounters::default();
    let mic_counters = LegCounters::default();

    // Allocate initial rings and counters here. Replacement rings are allocated
    // on the control thread before starting each replacement tap.
    let (sys_prod, mut sys_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
    let (mic_prod, mut mic_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
    let sys_slot = ProducerSlot::holding(sys_prod);
    let mic_slot = ProducerSlot::holding(mic_prod);
    let sys_activity = Arc::new(ActivityCounters::new());
    let mic_activity = Arc::new(ActivityCounters::new());

    let mut mic_supervisor = {
        let plat = Arc::clone(&plat);
        let slot = mic_slot.clone();
        let activity = Arc::clone(&mic_activity);
        let counters = mic_counters.clone();
        CaptureSupervisor::new(
            SupervisorConfig {
                id: TapId::mic("default"),
                ..SupervisorConfig::default()
            },
            Arc::clone(&clock),
            move || plat.open_mic(&DeviceId::new("default"), FormatRequest::any()),
            move || slot.sink(Arc::clone(&activity), counters.clone(), 1),
        )
    };
    // Use stereo to scale the watchdog frame count until start reports the format.
    let mut sys_supervisor = {
        let plat = Arc::clone(&plat);
        let slot = sys_slot.clone();
        let activity = Arc::clone(&sys_activity);
        let counters = sys_counters.clone();
        let system_scope = control.system_scope.clone();
        CaptureSupervisor::new(
            SupervisorConfig {
                id: TapId::system_default(),
                watchdog: WatchdogConfig::for_caps(&plat.caps()),
                ..SupervisorConfig::default()
            },
            Arc::clone(&clock),
            move || plat.open_system(system_scope.clone(), FormatRequest::any()),
            move || slot.sink(Arc::clone(&activity), counters.clone(), 2),
        )
    };

    let setup_stop = stop_signal.clone();
    let setup_root = root.to_path_buf();
    let setup_platform = Arc::clone(&plat);
    let setup_mic_slot = mic_slot.clone();
    let setup_mic_counters = mic_counters.clone();
    let setup_sys_slot = sys_slot.clone();
    let setup_sys_counters = sys_counters.clone();
    let (
        sys_supervisor,
        mic_supervisor,
        sys_format,
        mic_format,
        sys_cons,
        discarded_sys_buffers,
        mic_cons,
        discarded_mic_buffers,
        sys_archive,
        mic_archive,
        mic_converter,
        sys_converter,
        wal,
        _system_watch,
        _mic_watch,
    ) = tokio::task::spawn_blocking(move || {
        if setup_stop.is_stopped() {
            return Err("recording cancelled before capture setup".to_owned());
        }
        // Start physical input first. On macOS 26.3 an unstarted process-tap
        // aggregate can wedge microphone starts in BlockStartOnTapStart (#268).
        let mic_format = mic_supervisor.start_recovering().ok();
        let discarded_mic_buffers = if mic_format.is_none() {
            mic_cons = setup_mic_slot.0.discard_initial_attempt();
            setup_mic_counters.snapshot()
        } else {
            LegBuffers::default()
        };
        mic_supervisor.enable_background_recovery();
        let mic_watch = setup_platform.watch_devices(mic_supervisor.signal()).ok();
        // For a passing fault the microphone records alone and system audio is
        // retried. A fault that waiting cannot fix is still refused, and so is
        // a recording that would have neither source.
        let sys_format = match sys_supervisor
            .start_recovering_cancellable(&|| setup_stop.is_stopped())
        {
            Ok(format) => Some(format),
            Err(error) if mic_format.is_some() && error.may_pass() && !setup_stop.is_stopped() => {
                crate::diag!(
                    "  ! system audio could not start ({error}). Only the microphone is being \
                     recorded while Murmur keeps trying."
                );
                None
            }
            Err(error) => return Err(system_start_error(error)),
        };
        let discarded_sys_buffers = if sys_format.is_none() {
            sys_cons = setup_sys_slot.0.discard_initial_attempt();
            setup_sys_counters.snapshot()
        } else {
            LegBuffers::default()
        };
        sys_supervisor.enable_background_recovery();
        // CAP-06: keep the listener alive through recording for device changes.
        let system_watch = setup_platform.watch_devices(sys_supervisor.signal()).ok();

        // An unavailable mic gets a default archive format. Recovery installs
        // conversion once its actual format is known.
        let mic_archive =
            mic_format.unwrap_or(StreamFormat::new(16_000, 1, fotw_audio::SampleFormat::F32));
        // What a system tap ordinarily delivers.
        let sys_archive =
            sys_format.unwrap_or(StreamFormat::new(48_000, 2, fotw_audio::SampleFormat::F32));
        let sys_track = TrackFormat::new(sys_archive.sample_rate_hz, sys_archive.channels);
        let mic_track = TrackFormat::new(mic_archive.sample_rate_hz, mic_archive.channels);
        let wal = SessionWal::create_with_formats(&setup_root, sys_track, Some(mic_track))
            .map_err(|e| format!("could not create the session: {e}"))?;
        let mic_converter = archive_converter(mic_archive, mic_track)?;
        let sys_converter = archive_converter(sys_archive, sys_track)?;
        Ok::<_, String>((
            sys_supervisor,
            mic_supervisor,
            sys_format,
            mic_format,
            sys_cons,
            discarded_sys_buffers,
            mic_cons,
            discarded_mic_buffers,
            sys_archive,
            mic_archive,
            mic_converter,
            sys_converter,
            wal,
            system_watch,
            mic_watch,
        ))
    })
    .await
    .map_err(|e| format!("capture setup worker failed: {e}"))??;

    let dir = wal.dir().to_path_buf();
    if let Some(preflight) = &control.preflight {
        preflight
            .write(&dir)
            .map_err(|error| format!("could not save recording pre-flight: {error}"))?;
    }
    let started_at_ms = wal.manifest().started_at_ms;
    // The session epoch on the same host clock every tap stamps from, so a gap's
    // host-clock bounds convert to session-relative milliseconds by subtraction
    // (#82). `SessionWal` does not record one itself.
    let epoch_ns = clock.now_ns();

    // Both legs on one epoch, settled before either socket exists (#86), and
    // only when both are actually transcribed — a lone leg has nothing to line
    // up against.
    let both_legs_transcribed =
        sys_format.is_some() && mic_format.is_some() && transcription.transcribes_mic();
    let anchors = if both_legs_transcribed {
        anchor_legs(&sys_counters, &mic_counters, ANCHOR_DEADLINE).await
    } else {
        LegAnchors::default()
    };

    let session_id = dir
        .file_name()
        .expect("session directory")
        .to_string_lossy()
        .into_owned();
    let (sys_stt, sys_events, mic_stt, mic_events) = open_legs(
        transcription,
        &dir,
        &session_id,
        anchors,
        true,
        control.errors.clone(),
        control.speech.clone(),
        processing_descriptor,
    )
    .await;

    let stop = Arc::new(AtomicBool::new(false));
    let pump_stop = Arc::clone(&stop);
    let feeds = SttFeeds {
        timing: PumpTiming {
            mic_anchor: anchors.mic_ms.checked_mul(16),
            #[cfg(feature = "experimental-aec")]
            clock: clock.clone(),
        },
        #[cfg(feature = "experimental-aec")]
        processing,
        system: sys_stt.clone().map(|s| s as Arc<dyn PcmFeed>),
        mic: mic_stt.clone().map(|s| s as Arc<dyn PcmFeed>),
        // Durable replay must retain original near-end speech, including
        // speaker overlap. The suppressive gate substitutes silence and cannot
        // run before the canonical spool; genuine AEC is a separate stage.
        echo_gate: (sys_stt.is_some()
            && mic_stt.is_some()
            && !sys_stt.as_ref().is_some_and(|s| s.requires_original_pcm())
            && !mic_stt.as_ref().is_some_and(|s| s.requires_original_pcm())
            && echo_gate_enabled(std::env::var("FOTW_ECHO_GATE").ok().as_deref()))
        .then(|| fotw_pipeline::echo::EchoGate::new(16_000)),
    };

    // Everything the pump needs to service each leg between drains. The taps
    // themselves move into the pump with their supervisors: under supervision it
    // is the pump that stops them, so nothing on this task can touch them again.
    control.capture_health.publish(
        fotw_web::recorder::CaptureSource::System,
        sys_supervisor.recovery_status(),
    );
    control.capture_health.publish(
        fotw_web::recorder::CaptureSource::Mic,
        mic_supervisor.recovery_status(),
    );
    control
        .capture_health
        .publish_microphone_only(sys_format.is_none());
    let supervision = Supervision {
        plat: Arc::clone(&plat),
        epoch_ns,
        system: ChannelMeta {
            generation: 1,
            native_samples: 0,
            slot: sys_slot,
            converter: sys_converter,
            retired_drops: 0,
            archive_warnings: Vec::new(),
            startup_padded_until: sys_format.is_none().then_some(epoch_ns),
            keep_trying: sys_format.is_none(),
            monitor: control.capture_health.clone(),
            label: "system",
            channel: LegChannel::System,
            supervisor: sys_supervisor,
            activity: Arc::clone(&sys_activity),
            wal_format: TrackFormat::new(sys_archive.sample_rate_hz, sys_archive.channels),
        },
        mic: Some(ChannelMeta {
            generation: 1,
            native_samples: 0,
            slot: mic_slot,
            converter: mic_converter,
            retired_drops: 0,
            archive_warnings: Vec::new(),
            startup_padded_until: mic_format.is_none().then_some(epoch_ns),
            keep_trying: false,
            monitor: control.capture_health.clone(),
            label: "mic",
            channel: LegChannel::Mic,
            supervisor: mic_supervisor,
            activity: Arc::clone(&mic_activity),
            wal_format: TrackFormat::new(mic_archive.sample_rate_hz, mic_archive.channels),
        }),
        interval: SUPERVISE_INTERVAL,
        last: Instant::now(),
    };

    // The pump owns the WAL, the supervisors and every blocking thing; its
    // counts come back over a channel so a wedged pump is detached rather than
    // joined, for the same reason as [`run_with_control`] (#85).
    let (pump_done, pump_counts) = tokio::sync::oneshot::channel();
    let pump_clock = control.ready.clone();
    let _pump = std::thread::spawn(move || {
        let counts = pump_drain(
            wal,
            sys_cons,
            mic_cons,
            sys_archive,
            Some(mic_archive),
            feeds,
            PumpStop {
                capture: Some(&pump_clock),
                stopped: &pump_stop,
                drain: deadlines.drain,
            },
            Some(supervision),
        );
        let _ = pump_done.send(counts);
    });

    let collected = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sys_collector = sys_events.map(|rx| {
        spawn_leg_collector(
            "system",
            rx,
            Arc::clone(&collected),
            control.errors.clone(),
            control.on_segment.clone(),
            control.speech.clone(),
        )
    });
    let mic_collector = mic_events.map(|rx| {
        spawn_leg_collector(
            "mic",
            rx,
            Arc::clone(&collected),
            control.errors.clone(),
            control.on_segment.clone(),
            control.speech.clone(),
        )
    });

    // Capture is live: one source started, the other did too or is being
    // retried, and the pump owns both supervisors.
    control.ready.signal_capture(
        dir.file_name()
            .expect("session directory")
            .to_string_lossy()
            .into_owned(),
        started_at_ms,
    );

    tokio::select! {
        () = crate::recording_limit::wait(duration, started_at_ms) => {
            crate::journal::record("recording: automatically stopped at the session time limit");
        }
        () = stop_signal.wait() => {}
    }
    control
        .ready
        .signal_capture_stopped(crate::recording::now_ms());

    // Under supervision the pump owns the taps and closes them itself the
    // instant it sees this latch — detached, so a wedged HAL teardown cannot
    // hold the drain (#85). So unlike the prebuilt path there is no tap to stop
    // on this task, and the "device did not close" diagnostic does not apply:
    // the pump always reaches `finalize`, which is the property that matters.
    stop.store(true, Ordering::Release);
    let taps_closed = true;

    let PumpCounts {
        system_samples,
        mic_samples,
        ring_losses,
        archive_warnings,
        capture_lease,
    } = join_pump(
        pump_counts,
        deadlines.join,
        &dir,
        &control.ready,
        [sys_stt.as_deref(), mic_stt.as_deref()],
        [sys_collector.as_ref(), mic_collector.as_ref()],
    )
    .await?;

    let system_buffers = sys_counters.snapshot().without(discarded_sys_buffers);
    let mic_buffers = Some(mic_counters.snapshot().without(discarded_mic_buffers));

    let mut capture_warnings = capture_buffer_warnings(
        system_buffers,
        mic_buffers,
        "the source delivered no audio — the device may be unavailable or stalled",
    );
    capture_warnings.extend(archive_warnings);
    capture_warnings.extend(ring_losses.warnings(deadlines.drain));

    // Named but never fired on this path — the pump closes the taps itself, so
    // there is no close-deadline to miss. Kept in the same shape as
    // `run_with_control` so the outcome-building tail reads identically.
    let _ = taps_closed;

    for warning in &capture_warnings {
        control.errors.record(warning.clone());
    }

    for stream in [sys_stt, mic_stt].into_iter().flatten() {
        stream.finish().await;
    }
    for collector in [sys_collector, mic_collector].into_iter().flatten() {
        let _ = tokio::time::timeout(Duration::from_secs(10), collector).await;
    }

    let mut segments = collected
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .split_off(0);
    order_segments(&mut segments);

    Ok(SessionOutcome {
        dir,
        started_at_ms,
        capture_ended_at_ms: control.ready.capture_ended_at_ms(),
        system_samples,
        mic_samples,
        system_buffers,
        mic_buffers,
        system_dropped_samples: ring_losses.dropped.system,
        mic_dropped_samples: ring_losses.dropped.mic,
        segments,
        capture_lease: CaptureLease::new(capture_lease),
        stt_errors: control.errors.drain(),
        capture_warnings: Some(capture_warnings),
    })
}

/// Both capture backends must release speech even if the pump still holds
/// its own stream references. A failed pump has no transcript to collect.
async fn join_pump(
    counts: tokio::sync::oneshot::Receiver<Result<PumpCounts, String>>,
    deadline: Duration,
    dir: &Path,
    ready: &ReadySignal,
    streams: [Option<&LegStream>; 2],
    collectors: [Option<&tokio::task::JoinHandle<()>>; 2],
) -> Result<PumpCounts, String> {
    let error = match tokio::time::timeout(deadline, counts).await {
        Ok(Ok(Ok(counts))) => return Ok(counts),
        Ok(Ok(Err(error))) => error,
        Ok(Err(_)) => "pump panicked".to_owned(),
        Err(_) => {
            ready.report_save_failure(
                "The last meeting was not saved to your library because writing audio timed out. Check the disk where your library is stored. Any remaining audio must be imported manually.",
            );
            format!(
                "the pump did not hand back its counts within {:?} of being \
                 told to stop, so the recorder has been freed and the session \
                 at {} abandoned mid-write. Its manifest has neither \
                 `ended_at_ms` nor a `claim`, both of which `promote::pending` \
                 requires, so nothing will collect it: the audio is on disk \
                 and has to be imported by hand. A pump stuck this long is \
                 stuck in a write this process cannot cancel — check the disk \
                 the library lives on.",
                deadline,
                dir.display()
            )
        }
    };
    for collector in collectors.into_iter().flatten() {
        collector.abort();
    }
    let close = async |stream: Option<&LegStream>| {
        match stream {
            // Do not replace the pump deadline with an unbounded network wait.
            Some(leg @ LegStream::Deepgram(socket))
                if tokio::time::timeout(Duration::from_secs(1), leg.finish())
                    .await
                    .is_err() =>
            {
                socket.abort();
            }
            Some(LegStream::DurableLocal { stream, .. } | LegStream::Failover { stream, .. }) => {
                stream.abort();
            }
            Some(LegStream::Deepgram(_)) | None => {}
        }
    };
    tokio::join!(close(streams[0]), close(streams[1]));
    Err(error)
}

/// Drain one leg's transcript events into the shared sink.
///
/// The error arm is named per leg — a dead mic stream must not read as a dead
/// system stream, or the user turns the wrong knob. Recording rather than
/// dropping these is the line whose absence hid two fatal bugs for the life
/// of the project.
fn spawn_leg_collector(
    leg: &'static str,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<StreamEvent>,
    sink: Arc<std::sync::Mutex<Vec<TranscriptSegment>>>,
    errors: SttErrors,
    tap: SegmentTap,
    speech: crate::speech_status::SpeechMonitor,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // The end of the last final on this leg. A live caption (#245)
        // commits after its own end-of-utterance debounce, often after the
        // final engine's text for the same speech has landed; one that starts
        // before this mark would bring back a grey row the final replaced.
        let mut covered_ms = 0u64;
        while let Some(ev) = rx.recv().await {
            speech.observe_legacy(
                if leg == "system" {
                    Source::System
                } else {
                    Source::Mic
                },
                &ev,
            );
            match ev {
                StreamEvent::Final(seg) => {
                    covered_ms = covered_ms.max(seg.end_ms);
                    // Live first, then the buffer: a viewer watching the
                    // meeting should not be behind the file on disk.
                    tap.emit(&seg, TapKind::Final);
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(seg);
                }
                // Partials feed the live view and nothing else: the next
                // revision replaces them, only finals are stored, and
                // dropping them here is why the "live" transcript only
                // moved at utterance boundaries — one to three seconds
                // after the speaker paused, which reads as "not realtime".
                StreamEvent::Partial(seg)
                    if seg.provider == crate::captions::PROVIDER && seg.start_ms < covered_ms => {}
                StreamEvent::Partial(seg) => tap.emit(&seg, TapKind::Partial),
                StreamEvent::Error(e) => {
                    crate::diag!("  ! transcription ({leg}): {e}");
                    errors.record(format!("{leg}: {e}"));
                }
                // A local worker can be stuck inside native inference even after
                // its deadline. Closed fences late output without waiting for
                // that worker to drop its event sender.
                StreamEvent::State(fotw_stt::StreamState::Closed) => break,
                _ => {}
            }
        }
    })
}

/// One leg's provider connection, as narrow as the pump's use of it.
///
/// The pump only ever hands a leg 16 kHz mono PCM, and how much of it a leg
/// has been handed *is that leg's clock* — Deepgram stamps a segment by how
/// much audio the socket has swallowed, nothing else. A trait here is what
/// makes that count observable without a socket, which is what issue #79's
/// cross-leg tests need.
trait PcmFeed: Send + Sync {
    /// Hand the provider 16-bit little-endian mono PCM.
    fn write_pcm(&self, pcm: &[i16]);
    fn write_processed(&self, output: &fotw_pipeline::aec::Output) {
        self.write_pcm(&Downmixer::to_i16(&output.samples));
    }
    fn processing_declared(&self) -> bool {
        false
    }
    fn durable_replay(&self) -> bool {
        false
    }
}

/// One leg's open transcription, whichever engine is behind it.
enum LegStream {
    Deepgram(DeepgramStream),
    DurableLocal {
        stream: crate::failover::stream::FailoverStream,
        errors: SttErrors,
        write_failed: AtomicBool,
        /// Live captions' copy of what the final engine hears. Offering never
        /// blocks, so a slow caption engine cannot slow this leg.
        captions: Option<crate::captions::CaptionFeed>,
    },
    Failover {
        stream: crate::failover::stream::FailoverStream,
        errors: SttErrors,
        write_failed: AtomicBool,
    },
}

impl LegStream {
    fn requires_original_pcm(&self) -> bool {
        matches!(self, Self::Failover { .. } | Self::DurableLocal { .. })
    }

    /// Let the engine finish what it has heard, then close it.
    ///
    /// Deepgram is asked to finalize first so the utterance in flight is not
    /// lost with the socket. A local leg's close already transcribes everything
    /// written before it within a bounded drain deadline; overload/timeouts
    /// retain audio and report incomplete transcription.
    async fn finish(&self) {
        match self {
            Self::Deepgram(stream) => {
                let _ = stream.flush().await;
                let _ = stream.close().await;
            }
            Self::DurableLocal { stream, .. } => {
                let _ = stream.finish().await;
            }
            Self::Failover { stream, errors, .. } => {
                if !stream.finish().await {
                    let status = stream.status();
                    errors.record(format!(
                        "transcription incomplete: {} samples pending; {}",
                        status.lag_samples,
                        status
                            .error
                            .as_deref()
                            .unwrap_or("native cleanup outstanding")
                    ));
                }
            }
        }
    }
}

impl PcmFeed for LegStream {
    fn processing_declared(&self) -> bool {
        match self {
            Self::Deepgram(_) => false,
            Self::Failover { stream, .. } | Self::DurableLocal { stream, .. } => {
                stream.processing_declared()
            }
        }
    }
    fn write_processed(&self, output: &fotw_pipeline::aec::Output) {
        match self {
            Self::Deepgram(_) => {} // processing admission never binds a legacy feed
            Self::Failover {
                stream,
                errors,
                write_failed,
            }
            | Self::DurableLocal {
                stream,
                errors,
                write_failed,
                ..
            } => {
                if let Self::DurableLocal {
                    captions: Some(captions),
                    ..
                } = self
                {
                    captions.offer(&Downmixer::to_i16(&output.samples));
                }
                if let Err(error) = stream.write_processed(output)
                    && !write_failed.swap(true, Ordering::AcqRel)
                {
                    errors.record(format!(
                        "processed transcription input failed; original audio retained: {error}"
                    ));
                }
            }
        }
    }
    fn durable_replay(&self) -> bool {
        self.requires_original_pcm()
    }
    fn write_pcm(&self, pcm: &[i16]) {
        match self {
            Self::Deepgram(stream) => stream.write(pcm),
            Self::Failover {
                stream,
                errors,
                write_failed,
            }
            | Self::DurableLocal {
                stream,
                errors,
                write_failed,
                ..
            } => {
                if let Self::DurableLocal {
                    captions: Some(captions),
                    ..
                } = self
                {
                    captions.offer(pcm);
                }
                if let Err(error) = stream.write(pcm)
                    && !write_failed.swap(true, Ordering::AcqRel)
                {
                    errors.record(format!(
                        "canonical transcription input failed; original audio retained: {error}"
                    ));
                }
            }
        }
    }
}

type LegEvents = tokio::sync::mpsc::UnboundedReceiver<StreamEvent>;

/// The open legs: system stream and events, then mic stream and events.
type OpenLegs = (
    Option<Arc<LegStream>>,
    Option<LegEvents>,
    Option<Arc<LegStream>>,
    Option<LegEvents>,
);

/// Open each configured leg on the session's identity and clock.
///
/// The one place a leg's anchor is spelled. From here down it is the stream's
/// own property, applied at connection zero and carried across every reconnect.
/// `session_id` is the WAL's: the factory's placeholder predates tap startup
/// and must not escape into deltas, status, or saved handoff.
///
/// The mic leg is additionally gated on the mic tap having actually started: a
/// stream for a device that is not there would be fed nothing — and, for
/// Deepgram, still billed for the socket.
#[allow(clippy::too_many_arguments)] // source identity, lifecycle monitor and optional processor declaration
async fn open_legs(
    transcription: Transcription,
    dir: &Path,
    session_id: &str,
    anchors: LegAnchors,
    mic_started: bool,
    errors: SttErrors,
    speech: crate::speech_status::SpeechMonitor,
    processing: Option<crate::failover::processing::Descriptor>,
) -> OpenLegs {
    match transcription {
        Transcription::PreparingFailover(_) | Transcription::PreparingLocal(_) => {
            unreachable!("admission must precede opening speech streams")
        }
        Transcription::Disabled => (None, None, None, None),
        Transcription::Deepgram(mut legs) => {
            speech.bind_legacy(
                Source::System,
                "deepgram",
                &legs.system.normalizer.model,
                true,
                legs.system.normalizer.diarization_enabled,
            );
            legs.system.normalizer.session_id = session_id.to_owned();
            legs.system.session_offset_ms = anchors.system_ms;
            let (s, s_rx) = DeepgramStream::open(*legs.system);
            let (m, m_rx) = match legs.mic {
                Some(mut cfg) if mic_started => {
                    speech.bind_legacy(
                        Source::Mic,
                        "deepgram",
                        &cfg.normalizer.model,
                        true,
                        cfg.normalizer.diarization_enabled,
                    );
                    cfg.normalizer.session_id = session_id.to_owned();
                    cfg.session_offset_ms = anchors.mic_ms;
                    if let Some(descriptor) = processing.clone() {
                        let mut config = crate::failover::stream::CloudSourceConfig::new(*cfg);
                        config.processing = Some(descriptor);
                        bind_durable_source(
                            crate::failover::stream::FailoverStream::open_cloud(dir, config).await,
                            errors.clone(),
                            Source::Mic,
                            speech.clone(),
                            Durable::Failover,
                        )
                    } else {
                        let (m, rx) = DeepgramStream::open(*cfg);
                        (Some(Arc::new(LegStream::Deepgram(m))), Some(rx))
                    }
                }
                _ => (None, None),
            };
            (Some(Arc::new(LegStream::Deepgram(s))), Some(s_rx), m, m_rx)
        }
        Transcription::Local(mut legs) => {
            let captions = |source, anchor_ms| {
                legs.captions.clone().map(|engine| CaptionSetup {
                    engine,
                    source,
                    session_id: session_id.to_owned(),
                    anchor_ms,
                    speech: speech.clone(),
                })
            };
            let system_captions = captions(Source::System, anchors.system_ms);
            let mic_captions = captions(Source::Mic, anchors.mic_ms);
            legs.system.session_id = session_id.to_owned();
            legs.system.session_offset_ms = anchors.system_ms;
            let mut config = crate::failover::stream::LocalSourceConfig::new(
                *legs.system,
                Arc::clone(&legs.engine),
            );
            config.revision = legs.revision.clone();
            let system = bind_durable_source(
                crate::failover::stream::FailoverStream::open_local(dir, config).await,
                errors.clone(),
                Source::System,
                speech.clone(),
                Durable::Local(system_captions),
            );
            let mic = match legs.mic {
                Some(mut cfg) if mic_started => {
                    cfg.session_id = session_id.to_owned();
                    cfg.session_offset_ms = anchors.mic_ms;
                    let mut config =
                        crate::failover::stream::LocalSourceConfig::new(*cfg, legs.engine);
                    config.revision = legs.revision;
                    config.processing = processing;
                    bind_durable_source(
                        crate::failover::stream::FailoverStream::open_local(dir, config).await,
                        errors,
                        Source::Mic,
                        speech,
                        Durable::Local(mic_captions),
                    )
                }
                _ => (None, None),
            };
            (system.0, system.1, mic.0, mic.1)
        }
        Transcription::Failover(legs) => {
            let FailoverLegs { system, mic } = *legs;
            let system = open_failover_source(
                system,
                dir,
                session_id,
                anchors.system_ms,
                errors.clone(),
                Source::System,
                speech.clone(),
            )
            .await;
            let mic = match mic {
                Some(mut config) if mic_started => {
                    if let Some(descriptor) = processing {
                        match config.with_processing(descriptor) {
                            Ok(declared) => config = declared,
                            Err(error) => {
                                errors.record(format!("audio processing declaration failed; original capture retained: {error}"));
                                return (system.0, system.1, None, None);
                            }
                        }
                    }
                    open_failover_source(
                        config,
                        dir,
                        session_id,
                        anchors.mic_ms,
                        errors,
                        Source::Mic,
                        speech,
                    )
                    .await
                }
                _ => (None, None),
            };
            (system.0, system.1, mic.0, mic.1)
        }
    }
}

async fn open_failover_source(
    prepared: crate::failover::stream::PreparedSource,
    dir: &Path,
    session_id: &str,
    offset_ms: u64,
    errors: SttErrors,
    source: Source,
    speech: crate::speech_status::SpeechMonitor,
) -> (Option<Arc<LegStream>>, Option<LegEvents>) {
    bind_durable_source(
        prepared.open(dir, session_id, offset_ms).await,
        errors,
        source,
        speech,
        Durable::Failover,
    )
}

/// What kind of leg a durable stream becomes.
enum Durable {
    /// Cloud first, local on failure.
    Failover,
    /// Local only, with live captions beside it when set up.
    Local(Option<CaptionSetup>),
}

/// A leg's live captions, before the leg exists.
struct CaptionSetup {
    engine: Arc<dyn crate::captions::CaptionEngine>,
    source: Source,
    session_id: String,
    anchor_ms: u64,
    speech: crate::speech_status::SpeechMonitor,
}

fn bind_durable_source(
    opened: Result<
        (
            crate::failover::stream::FailoverStream,
            tokio::sync::mpsc::UnboundedReceiver<crate::failover::stream::Event>,
        ),
        fotw_stt::SttError,
    >,
    errors: SttErrors,
    source: Source,
    speech: crate::speech_status::SpeechMonitor,
    kind: Durable,
) -> (Option<Arc<LegStream>>, Option<LegEvents>) {
    match opened {
        Ok((stream, mut events)) => {
            speech.bind_durable(source, stream.status_reader());
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            // Live captions write into the same channel. The collector stops
            // at the leg's Closed state, not at channel close, so this extra
            // sender cannot hold a stop open; captions after it are dropped.
            let caption_events = sender.clone();
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    match event {
                        crate::failover::stream::Event::Transcript(event) => {
                            if sender.send(event).is_err() {
                                break;
                            }
                        }
                        // The durable status reader exposes this normal lifecycle
                        // transition as typed metadata, not a transcription error.
                        crate::failover::stream::Event::ProviderSwitch(_) => {}
                    }
                }
            });
            let stream = match kind {
                Durable::Local(captions) => LegStream::DurableLocal {
                    stream,
                    errors,
                    write_failed: AtomicBool::new(false),
                    // Captions share the leg's event channel, so they take
                    // the collector's display-only path for partials.
                    captions: captions.map(|setup| {
                        let monitor = setup.speech;
                        crate::captions::start(crate::captions::CaptionLeg {
                            engine: setup.engine,
                            source: setup.source,
                            session_id: setup.session_id,
                            anchor_ms: setup.anchor_ms,
                            events: caption_events.clone(),
                            state: Arc::new(move |source, state| {
                                monitor.set_captions(source, state)
                            }),
                        })
                    }),
                },
                Durable::Failover => LegStream::Failover {
                    stream,
                    errors,
                    write_failed: AtomicBool::new(false),
                },
            };
            (Some(Arc::new(stream)), Some(receiver))
        }
        Err(error) => {
            errors.record(format!(
                "durable speech source unavailable; original audio retained: {error}"
            ));
            (None, None)
        }
    }
}

/// The provider connections the pump feeds, one per leg.
///
/// A struct rather than two more parameters: the pump's argument list was at
/// clippy's limit, and these two travel together or not at all.
#[derive(Default)]
struct SttFeeds {
    #[cfg(feature = "experimental-aec")]
    processing: Option<crate::live_aec::Prepared>,
    timing: PumpTiming,
    system: Option<Arc<dyn PcmFeed>>,
    mic: Option<Arc<dyn PcmFeed>>,
    /// CAP-11 v1 (#71): withholds echo-dominated mic chunks from the mic
    /// feed when the mic is judged to be hearing the speakers. Present only
    /// when both feeds are live — with one leg there is nothing to couple.
    echo_gate: Option<fotw_pipeline::echo::EchoGate>,
}
struct PumpTiming {
    mic_anchor: Option<u64>,
    #[cfg(feature = "experimental-aec")]
    clock: Arc<dyn Clock>,
}
impl Default for PumpTiming {
    fn default() -> Self {
        Self {
            mic_anchor: Some(0),
            #[cfg(feature = "experimental-aec")]
            clock: Arc::new(fotw_audio::clock::HostClock),
        }
    }
}

/// How the pump is told to end, and how long it may take.
///
/// One type rather than two parameters, for the reason [`SttFeeds`] is one:
/// the pump's argument list is at clippy's limit. And because neither half
/// means anything alone — a latch with nothing bounding it is #85, and a
/// deadline with no latch is nothing at all.
struct PumpStop<'a> {
    /// Original live clock, shared with the accepted Stop request.
    capture: Option<&'a ReadySignal>,
    /// Tripped by the session once the taps have been asked to close.
    stopped: &'a AtomicBool,
    /// How long the pump keeps draining after it *notices*, rather than after
    /// the store: the session cannot know when the pump will next look, so the
    /// clock has to start on the pump's side.
    drain: Duration,
}

impl PumpStop<'_> {
    fn checkpoint(&self, wal: &mut SessionWal, warnings: &mut Vec<String>) {
        if let Some(capture) = self.capture {
            // Sample now before observing Stop: a concurrent first Stop cannot
            // be earlier than a live checkpoint sampled after that observation.
            let now = crate::recording::now_ms();
            let stop = capture.capture_ended_at_ms();
            let elapsed = stop
                .unwrap_or(now)
                .saturating_sub(wal.manifest().started_at_ms);
            if let Err(error) = wal.checkpoint_capture(elapsed, stop.is_some())
                && warnings.is_empty()
            {
                // Metadata failure must not stop the raw capture pump. Keep
                // its first diagnostic bounded; recovery will refuse absent
                // evidence or expose bytes beyond the last valid checkpoint.
                warnings.push(format!("capture clock checkpoint failed: {error}"));
            }
        }
    }
}

/// A drain deadline the pump's tests are not meant to reach.
///
/// Named once so that a bare `Duration::from_secs(30)` beside a prefilled ring
/// cannot read like a tuning decision: every test that passes it is asking
/// about the *other* branch, where the rings empty first.
#[cfg(test)]
const GENEROUS_DRAIN: Duration = Duration::from_secs(30);

/// Interleaved samples counted for each capture leg on its own.
///
/// Named fields rather than a `[system, mic]` pair, so a value cannot be
/// handed to the wrong leg without the mistake being spelled out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LegSamples {
    system: u64,
    mic: u64,
}

impl LegSamples {
    /// Each leg with the label its degradation entries use.
    const fn labelled(self) -> [(&'static str, u64); 2] {
        [("system", self.system), ("mic", self.mic)]
    }
}

/// Audio the rings lost, by cause and by leg (#93).
///
/// Both causes leave a hole that exists nowhere, because the ring sits
/// upstream of the WAL: a drop is audio the pump was too slow to collect
/// (#79), an abandoned tail is audio the tap went on delivering after it was
/// told to stop, which the pump gave up draining at its deadline (#85).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RingLosses {
    /// Rejected at a full ring, including rings retired by a tap rebuild.
    dropped: LegSamples,
    /// Still in the rings when the drain deadline expired; zero on every
    /// clean stop.
    abandoned: LegSamples,
}

impl RingLosses {
    /// The degradation entries for these losses: one per leg and cause with a
    /// loss, system before mic and drops before abandoned tails, and none for
    /// a recording that lost nothing.
    ///
    /// Both recording paths build their entries here, so the text is the same
    /// on each. Which counts each path passes in is checked by a session-level
    /// test per path, not by this function.
    fn warnings(&self, drain: Duration) -> Vec<String> {
        let mut warnings = Vec::new();
        for (leg, n) in self.dropped.labelled() {
            if n > 0 {
                warnings.push(format!(
                    "capture ({leg}): {n} samples were dropped at a full ring — the \
                     pump could not keep up with the audio thread"
                ));
            }
        }
        for (leg, n) in self.abandoned.labelled() {
            if n > 0 {
                warnings.push(format!(
                    "capture ({leg}): {n} samples were still in the ring when the \
                     {drain:?} drain deadline expired — the tap kept delivering \
                     after it was stopped, so the last moments of this meeting are \
                     missing"
                ));
            }
        }
        warnings
    }
}

/// What one pump run moved, and what it did not.
struct PumpCounts {
    archive_warnings: Vec<String>,
    /// Interleaved samples written to the system leg.
    system_samples: u64,
    /// Interleaved samples written to the mic leg.
    mic_samples: u64,
    /// What the rings lost and on which leg (#79/#85/#93).
    ring_losses: RingLosses,
    /// The finalized session's capture lease, handed on to the finisher.
    capture_lease: Option<fotw_pipeline::capture_clock::CaptureOwner>,
}

/// Drain both rings until stopped, writing raw audio and feeding the provider.
///
/// The unsupervised entry point, kept for the prebuilt-tap path and every pump
/// test: it drains and never rebuilds. [`run_supervised`] calls [`pump_drain`]
/// directly with a live [`Supervision`].
fn pump_loop(
    wal: SessionWal,
    sys: RingConsumer,
    mic: RingConsumer,
    sys_format: StreamFormat,
    mic_format: Option<StreamFormat>,
    stt: SttFeeds,
    stop: PumpStop<'_>,
) -> Result<PumpCounts, String> {
    pump_drain(wal, sys, mic, sys_format, mic_format, stt, stop, None)
}

struct PumpTranscription {
    #[cfg(feature = "experimental-aec")]
    aec: Option<PumpAec>,
    archive_samples: [u64; 2],
    mic_position: u64,
    stt: SttFeeds,
    resampler: crate::raw_replay::CanonicalInput,
    mic_resampler: Option<crate::raw_replay::CanonicalInput>,
    hush: Vec<i16>,
}
impl PumpTranscription {
    fn feed_archived(
        &mut self,
        wal: &mut SessionWal,
        channel: LegChannel,
        pcm: &[f32],
        native: Option<NativeContext<'_>>,
    ) -> Result<(), String> {
        let index = if channel == LegChannel::System { 0 } else { 1 };
        #[cfg(not(feature = "experimental-aec"))]
        let _ = native;
        #[cfg(feature = "experimental-aec")]
        let has_aec = self.aec.is_some();
        #[cfg(not(feature = "experimental-aec"))]
        let has_aec = false;
        if has_aec
            || self
                .stt
                .mic
                .as_ref()
                .is_some_and(|feed| feed.processing_declared())
        {
            wal.flush()
                .map_err(|e| format!("original audio sync failed before processing: {e}"))?;
        }
        #[cfg(feature = "experimental-aec")]
        if let Some(aec) = self.aec.as_mut() {
            aec.capture(channel, native, self.archive_samples[index]);
        }
        self.feed(channel, pcm)?;
        self.archive_samples[index] = self.archive_samples[index]
            .checked_add(pcm.len() as u64)
            .ok_or("archive position overflow")?;
        Ok(())
    }
    fn feed(&mut self, channel: LegChannel, pcm: &[f32]) -> Result<(), String> {
        let mono = match channel {
            LegChannel::System if self.stt.system.is_some() => self.resampler.process(pcm)?,
            LegChannel::Mic => match self.mic_resampler.as_mut() {
                Some(r) => r.process(pcm)?,
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        self.deliver(channel, &mono)?;
        Ok(())
    }
    fn finish(&mut self) -> Result<(), String> {
        let mono = self.resampler.finish()?;
        self.deliver(LegChannel::System, &mono)?;
        if let Some(r) = self.mic_resampler.as_mut() {
            let mono = r.finish()?;
            self.deliver(LegChannel::Mic, &mono)?;
        }
        Ok(())
    }
    fn deliver(&mut self, channel: LegChannel, mono: &[f32]) -> Result<(), String> {
        if mono.is_empty() {
            return Ok(());
        }
        match channel {
            LegChannel::System => {
                if let Some(h) = self.stt.system.as_ref() {
                    // The gate's reference: what the speakers are playing is
                    // exactly what the system feed carries.
                    if let Some(gate) = self.stt.echo_gate.as_mut() {
                        gate.push_system(mono);
                    }
                    h.write_pcm(&Downmixer::to_i16(mono));
                }
            }
            LegChannel::Mic => {
                let end = self
                    .mic_position
                    .checked_add(mono.len() as u64)
                    .ok_or("microphone source clock overflow")?;
                #[cfg(feature = "experimental-aec")]
                if let Some(aec) = self.aec.as_mut() {
                    aec.write_mic(mono);
                    self.mic_position = end;
                    return Ok(());
                }
                if let Some(h) = self.stt.mic.as_ref() {
                    if h.processing_declared() {
                        for (i, chunk) in mono.chunks(3200).enumerate() {
                            h.write_processed(&fotw_pipeline::aec::Output {
                                epoch: 1,
                                start_sample: self.mic_position + i as u64 * 3200,
                                samples: chunk.to_vec(),
                                kind: fotw_pipeline::aec::OutputKind::Raw(
                                    fotw_pipeline::aec::BypassReason::BackendFailed,
                                ),
                            });
                        }
                        self.mic_position = end;
                        return Ok(());
                    }
                    // CAP-11 v1: on speakers the mic is mostly a copy of the
                    // system leg — transcribing it again costs money and
                    // attributes the far end's words to the user. Withheld
                    // from the FEED only; the WAL above already has the raw
                    // audio, so this is revertible in principle (the same
                    // text-not-audio stance Descript documents for its
                    // mic-bleed fix).
                    let suppress = self.stt.echo_gate.as_mut().is_some_and(|g| {
                        g.assess(mono) == fotw_pipeline::echo::GateVerdict::Suppress
                    });
                    if suppress {
                        // Silence, not absence (#79). This leg's clock is the
                        // amount of PCM its socket has swallowed — Deepgram
                        // stamps every segment from it — so withholding a
                        // chunk does not skip a second, it *deletes* one, and
                        // every word after it is stamped a second early.
                        // Suppression's effect survives the change because
                        // silence transcribes as nothing; what it stops
                        // costing is time. Feeding zeros also keeps the socket
                        // from going quiet through sustained far-end speech,
                        // which is the audio-starvation half of #70.
                        self.hush.clear();
                        self.hush.resize(mono.len(), 0);
                        h.write_pcm(&self.hush);
                    } else {
                        h.write_pcm(&Downmixer::to_i16(mono));
                    }
                }
                self.mic_position = end;
            }
        }
        Ok(())
    }
}

/// [`pump_loop`], plus live tap recovery when `supervision` is present.
///
/// The one loop both paths share. When supervising, every
/// [`Supervision::interval`] it polls each leg's watchdog and applies any
/// rebuild's gap padding to the WAL in stream order (see [`supervise_channel_observed`]),
/// and on the first sight of the stop latch it detaches and closes the taps
/// itself — the supervisors it owns are the only handle to them (#85).
#[allow(clippy::too_many_arguments)] // the WAL, both rings and their formats, the feeds, the latch, and supervision
fn pump_drain(
    mut wal: SessionWal,
    mut sys: RingConsumer,
    mut mic: RingConsumer,
    sys_format: StreamFormat,
    mic_format: Option<StreamFormat>,
    #[cfg_attr(not(feature = "experimental-aec"), allow(unused_mut))] mut stt: SttFeeds,
    stop: PumpStop<'_>,
    mut supervision: Option<Supervision>,
) -> Result<PumpCounts, String> {
    let mut capture_warnings = Vec::new();
    stop.checkpoint(&mut wal, &mut capture_warnings);
    let mut last_capture_checkpoint = Instant::now();
    let mut scratch = vec![0.0f32; 48_000];
    let (mut sys_written, mut mic_written) = (0u64, 0u64);
    let (mut sys_native_samples, mut mic_native_samples) = (0u64, 0u64);
    // What a suppressed mic chunk is fed as. Kept across iterations because
    // chunk sizes settle: after the first few rounds this stops growing.
    let hush: Vec<i16> = Vec::new();

    let resampler = crate::raw_replay::CanonicalInput::new(TrackFormat::new(
        sys_format.sample_rate_hz,
        sys_format.channels,
    ))
    .map_err(|e| format!("resampler: {e}"))?;

    // The mic gets its own resampler because its format is its own: the
    // system tap is 48k stereo, a USB headset mic is whatever it is, and
    // reusing the system resampler was never an option — which is exactly why
    // the old single-stream code had a `let _ = mic_format;` here.
    let mic_resampler = match (&stt.mic, mic_format) {
        (Some(_), Some(f)) => Some(
            crate::raw_replay::CanonicalInput::new(TrackFormat::new(f.sample_rate_hz, f.channels))
                .map_err(|e| format!("mic resampler: {e}"))?,
        ),
        _ => None,
    };

    let mic_position = stt.timing.mic_anchor.unwrap_or(0);
    #[cfg(feature = "experimental-aec")]
    let aec = stt.processing.take().and_then(|prepared| {
        let bound = match (
            stt.mic.clone(),
            mic_format,
            mic_resampler.as_ref(),
            stt.timing.mic_anchor,
        ) {
            (Some(sink), Some(format), Some(canonical), Some(anchor)) => PumpAec::bind(
                prepared,
                sink,
                sys_format,
                format,
                canonical.output_origin(),
                anchor,
                stt.timing.clock.clone(),
            ),
            _ => Err(
                "selected audio processing has no started microphone transcription source".into(),
            ),
        };
        match bound {
            Ok(aec) => Some(aec),
            Err(error) => {
                capture_warnings.push(format!(
                    "audio processing unavailable; original capture retained: {error}"
                ));
                None
            }
        }
    });
    let mut transcription = PumpTranscription {
        #[cfg(feature = "experimental-aec")]
        aec,
        archive_samples: [0, 0],
        mic_position,
        stt,
        resampler,
        mic_resampler,
        hush,
    };

    // The durable path preserves original microphone speech (no suppressive
    // gate). Save its exact processing recipe before accepting any raw input.
    if transcription.stt.echo_gate.is_none() {
        for (source, feed, format) in [
            (
                fotw_pipeline::replay::ReplaySource::System,
                transcription.stt.system.as_ref(),
                Some(sys_format),
            ),
            (
                fotw_pipeline::replay::ReplaySource::Mic,
                transcription.stt.mic.as_ref(),
                mic_format,
            ),
        ] {
            if feed.is_some_and(|h| h.durable_replay() && !h.processing_declared())
                && let Some(format) = format
                && let Err(error) = crate::raw_replay::save_plan(
                    wal.dir(),
                    &wal.manifest().id,
                    source,
                    TrackFormat::new(format.sample_rate_hz, format.channels),
                )
            {
                capture_warnings.push(format!(
                    "raw transcription reconstruction unavailable: {error}"
                ));
            }
        }
    }

    // Arm the deadline on the pass that first sees the latch. Check the
    // latch even when a tap keeps the rings busy after Stop (#85).
    let mut drain_by: Option<Instant> = None;
    let mut system_stop_gaps = [None, None];
    let mut mic_stop_gaps = [None, None];
    let mut abandoned = LegSamples::default();

    loop {
        if drain_by.is_none() && stop.stopped.load(Ordering::Acquire) {
            drain_by = Some(Instant::now() + stop.drain);
            // Under supervision the pump owns the taps, so it is the pump that
            // closes them — on a detached thread, so a wedged HAL teardown
            // cannot hold the drain (#85). Done the instant the latch is first
            // seen, and only once: every later pass has `drain_by == Some`, so
            // a now-tapless supervisor is never asked to rebuild below.
            if let Some(sup) = supervision.as_mut() {
                system_stop_gaps = sup.system.supervisor.pending_recovery_gaps();
                if let Some(mic) = &sup.mic {
                    mic_stop_gaps = mic.supervisor.pending_recovery_gaps();
                }
                sup.stop_capture();
            }
        }

        // Live recovery, only while still recording. A rebuild after the stop
        // latch would fight the taps the pump just detached, so this is gated on
        // `drain_by.is_none()`. Paced off real time — a busy drain must not
        // starve the watchdog, and an idle one must not spin it.
        if drain_by.is_none()
            && let Some(sup) = supervision.as_mut()
            && sup.last.elapsed() >= sup.interval
        {
            supervise_channel_observed(
                &mut wal,
                &mut sup.system,
                &mut sys,
                &*sup.plat,
                sup.epoch_ns,
                &mut scratch,
                &mut |wal, pcm, native| {
                    sys_written += pcm.len() as u64;
                    transcription.feed_archived(wal, LegChannel::System, pcm, native)
                },
            )?;
            if let Some(mic_meta) = sup.mic.as_mut() {
                supervise_channel_observed(
                    &mut wal,
                    mic_meta,
                    &mut mic,
                    &*sup.plat,
                    sup.epoch_ns,
                    &mut scratch,
                    &mut |wal, pcm, native| {
                        mic_written += pcm.len() as u64;
                        transcription.feed_archived(wal, LegChannel::Mic, pcm, native)
                    },
                )?;
            }
            sup.last = Instant::now();
        }

        // Observe completed deliveries before reading either ring. If a
        // callback finishes after this check, an empty read needs another pass.
        let stop_quiescent = drain_by.is_some()
            && supervision
                .as_ref()
                .is_none_or(Supervision::callbacks_quiescent);
        let mut moved = false;
        #[cfg(feature = "experimental-aec")]
        if let Some(aec) = transcription.aec.as_mut() {
            aec.observe(LegChannel::System, sys.capture_observation());
            aec.observe(LegChannel::Mic, mic.capture_observation());
        }

        let n = sys.pop_into(&mut scratch);
        if n > 0 {
            let normalized = supervision
                .as_mut()
                .map(|s| s.system.converter.process(&mut scratch[..n]));
            let pcm = normalized.as_deref().unwrap_or(&scratch[..n]);
            // Raw first, always. Derived work can fail; this must not.
            wal.write_system(pcm)
                .map_err(|e| format!("system write failed: {e}"))?;
            sys_written += pcm.len() as u64;
            moved = true;

            let native = if let Some(sup) = supervision.as_mut() {
                let context = sup.system.native_context(&sys, &scratch[..n]);
                sup.system.native_samples = sup
                    .system
                    .native_samples
                    .checked_add(n as u64)
                    .ok_or("native system position overflow")?;
                context
            } else {
                let context = NativeContext {
                    generation: 1,
                    format: sys_format,
                    phase: fotw_pipeline::resample::ConversionOrigin {
                        input_frame_numerator: 0,
                        denominator: 1,
                    },
                    accepted_start: sys_native_samples,
                    observation: sys.capture_observation(),
                    samples: &scratch[..n],
                };
                sys_native_samples = sys_native_samples
                    .checked_add(n as u64)
                    .ok_or("native system position overflow")?;
                context
            };
            transcription.feed_archived(&mut wal, LegChannel::System, pcm, Some(native))?;
        }

        let m = mic.pop_into(&mut scratch);
        if m > 0 {
            let normalized = supervision
                .as_mut()
                .and_then(|s| s.mic.as_mut())
                .map(|meta| meta.converter.process(&mut scratch[..m]));
            let pcm = normalized.as_deref().unwrap_or(&scratch[..m]);
            // Raw first here too, for the same reason as the system leg.
            wal.write_mic(pcm)
                .map_err(|e| format!("mic write failed: {e}"))?;
            mic_written += pcm.len() as u64;
            moved = true;

            let native = if let Some(meta) = supervision.as_mut().and_then(|s| s.mic.as_mut()) {
                let context = meta.native_context(&mic, &scratch[..m]);
                meta.native_samples = meta
                    .native_samples
                    .checked_add(m as u64)
                    .ok_or("native microphone position overflow")?;
                context
            } else {
                let context = NativeContext {
                    generation: 1,
                    format: mic_format.unwrap_or(sys_format),
                    phase: fotw_pipeline::resample::ConversionOrigin {
                        input_frame_numerator: 0,
                        denominator: 1,
                    },
                    accepted_start: mic_native_samples,
                    observation: mic.capture_observation(),
                    samples: &scratch[..m],
                };
                mic_native_samples = mic_native_samples
                    .checked_add(m as u64)
                    .ok_or("native microphone position overflow")?;
                context
            };
            transcription.feed_archived(&mut wal, LegChannel::Mic, pcm, Some(native))?;
        }

        if last_capture_checkpoint.elapsed() >= Duration::from_secs(2) {
            stop.checkpoint(&mut wal, &mut capture_warnings);
            last_capture_checkpoint = Instant::now();
        }
        #[cfg(feature = "experimental-aec")]
        if let Some(aec) = transcription.aec.as_mut() {
            aec.poll();
        }

        #[cfg(test)]
        if drain_by.is_some() && !moved {
            pump_drain_tests::observe_drain(pump_drain_tests::DrainEvent::Empty(LegSamples {
                system: sys_written,
                mic: mic_written,
            }));
        }

        let drained = !moved && stop_quiescent;
        match drain_by.map(|by| (by, Instant::now())) {
            // Still recording. Nothing to do but wait for more audio.
            None if !moved => std::thread::sleep(IDLE_POLL),
            None => {}
            Some((by, at)) if at >= by || drained => {
                #[cfg(test)]
                pump_drain_tests::observe_drain(pump_drain_tests::DrainEvent::Ended {
                    deadline: by,
                    at,
                });
                if drained {
                    break;
                }

                // Draining, and still behind when the deadline expired. What is
                // left in the rings is audio nobody will ever write — but the
                // finalize below still runs, which is the whole point: a session
                // left unfinalized is one `promote::pending` skips for good.
                if let Some(sup) = supervision.as_mut() {
                    for meta in std::iter::once(&mut sup.system).chain(sup.mic.iter_mut()) {
                        // Admission is closed. A delivery can still be in
                        // flight even when its ring has no samples to count.
                        if !meta.supervisor.callbacks_quiescent() {
                            meta.archive_warnings.push(format!(
                                "a callback was still in flight when the {:?} drain deadline \
                                 expired. Its audio may be missing.",
                                stop.drain
                            ));
                        }
                    }
                }
                // Queue occupancy measures how much PCM remains at expiry.
                // A WAL gap requires a known interval on the session clock.
                abandoned = LegSamples {
                    system: sys.slots() as u64,
                    mic: mic.slots() as u64,
                };
                break;
            }
            Some((by, _)) if !moved => {
                std::thread::sleep(IDLE_POLL.min(by.saturating_duration_since(Instant::now())));
            }
            Some(_) => {}
        }
    }

    if let Some(gate) = &transcription.stt.echo_gate {
        let (assessed, suppressed) = gate.stats();
        if suppressed > 0 {
            // Once, at the end — CAP-11's metric, and the honest nudge: the
            // gate working hard means the user is on speakers.
            crate::diag!(
                "  echo gate  : withheld {suppressed}/{assessed} mic chunks from \
                 transcription (speakers detected — headphones transcribe better)"
            );
        }
    }

    if let Some(sup) = supervision.as_mut() {
        for (meta, gaps, written) in
            std::iter::once((&mut sup.system, system_stop_gaps, &mut sys_written)).chain(
                sup.mic
                    .as_mut()
                    .map(|mic| (mic, mic_stop_gaps, &mut mic_written)),
            )
        {
            let tail = meta.converter.finish();
            meta.channel
                .write(&mut wal, &tail)
                .map_err(|e| e.to_string())?;
            *written += tail.len() as u64;
            transcription.feed_archived(&mut wal, meta.channel, &tail, None)?;
            for mut gap in gaps.into_iter().flatten() {
                if let Some(until) = meta.startup_padded_until {
                    gap.start_ns = gap.start_ns.max(until);
                }
                apply_leg_gap(
                    &mut wal,
                    meta.channel,
                    meta.label,
                    &gap,
                    meta.wal_format,
                    sup.epoch_ns,
                    &mut scratch,
                    &mut |wal, pcm, native| {
                        *written += pcm.len() as u64;
                        transcription.feed_archived(wal, meta.channel, pcm, native)
                    },
                )?;
            }
        }
    }
    capture_warnings.extend(microphone_only_warning(&wal.manifest().gaps));
    transcription.finish()?;
    #[cfg(feature = "experimental-aec")]
    if let Some(aec) = transcription.aec.as_mut() {
        aec.finish();
        capture_warnings.extend(aec.take_warnings());
    }
    stop.checkpoint(&mut wal, &mut capture_warnings);
    wal.flush().map_err(|e| format!("flush failed: {e}"))?;
    // Finalize stamps `ended_at_ms`. Without it every cleanly-ended meeting
    // looks crashed and reappears in the recovery list forever, which trains
    // the user to ignore the one prompt that matters.
    // The lease stays held past finalize, until the finisher has written the
    // meeting to the library: see `CaptureLease`.
    let (_, capture_lease) = wal
        .finalize_keeping_lease()
        .map_err(|e| format!("finalize failed: {e}"))?;
    // Read after the drain, so this is the final count rather than a snapshot
    // taken while the taps were still delivering. Kept per leg, each with the
    // drops of its own retired rings: summed, a mic overrun and a system
    // overrun are the same number and nobody can tell which leg has the hole
    // (#93). The caller still derives the one combined total from these.
    let mut archive_warnings = capture_warnings;
    if let Some(sup) = &supervision {
        for meta in std::iter::once(&sup.system).chain(sup.mic.iter()) {
            for warning in meta
                .archive_warnings
                .iter()
                .cloned()
                .chain(meta.converter.warnings())
            {
                archive_warnings.push(format!("capture [{}]: {warning}", meta.label));
            }
        }
    }
    let dropped = LegSamples {
        system: sys.dropped_frames() + supervision.as_ref().map_or(0, |s| s.system.retired_drops),
        mic: mic.dropped_frames()
            + supervision
                .as_ref()
                .and_then(|s| s.mic.as_ref())
                .map_or(0, |m| m.retired_drops),
    };
    Ok(PumpCounts {
        archive_warnings,
        system_samples: sys_written,
        mic_samples: mic_written,
        ring_losses: RingLosses { dropped, abandoned },
        capture_lease: Some(capture_lease),
    })
}

/// Append finalized segments to the session's `stt.jsonl`.
///
/// Separate from the pump because a transcript arriving after the audio has
/// stopped is normal — the provider is still finalizing when capture ends.
pub fn append_segments(dir: &Path, segments: &[TranscriptSegment]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("stt.jsonl"))?;
    for (i, s) in segments.iter().enumerate() {
        let rec = SttRecord {
            seq: i as u64,
            t0_ms: s.start_ms,
            t1_ms: s.end_ms,
            text: s.text.clone(),
            audio_byte_offset: 0,
        };
        writeln!(
            f,
            "{}",
            serde_json::to_string(&rec)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        )?;
    }
    f.sync_data()
}

#[cfg(test)]
mod raw_reconstruction_pump_tests {
    use super::*;
    use fotw_pipeline::replay::{ReplayReader, ReplaySource, ReplayWriter};
    struct Feed(std::sync::Mutex<ReplayWriter>);
    impl PcmFeed for Feed {
        fn durable_replay(&self) -> bool {
            true
        }
        fn write_pcm(&self, pcm: &[i16]) {
            self.0.lock().unwrap().append(pcm).unwrap();
        }
    }
    #[test]
    fn real_pump_records_the_recipe_and_flushes_every_source_frame_at_native_rates() {
        for (rate, channels, source) in [
            (16000, 1, ReplaySource::System),
            (44100, 1, ReplaySource::System),
            (48000, 2, ReplaySource::System),
            (16000, 1, ReplaySource::Mic),
            (44100, 1, ReplaySource::Mic),
            (48000, 2, ReplaySource::Mic),
        ] {
            let is_mic = source == ReplaySource::Mic;
            let prefix = if is_mic { "mic" } else { "system" };
            let root = tempfile::tempdir().unwrap();
            let format = TrackFormat::new(rate, channels);
            let wal =
                SessionWal::create_with_formats(root.path(), format, is_mic.then_some(format))
                    .unwrap();
            let dir = wal.dir().to_owned();
            let session = wal.manifest().id.clone();
            let feed = Arc::new(Feed(std::sync::Mutex::new(
                ReplayWriter::create(&dir, &session, source, 2192).unwrap(),
            )));
            let frames = rate as usize + 17;
            let pcm: Vec<f32> = (0..frames)
                .flat_map(|n| {
                    std::iter::repeat_n(
                        if (rate as usize / 3..rate as usize / 2).contains(&n) {
                            0.0
                        } else {
                            0.3 * (std::f32::consts::TAU * 440.0 * n as f32 / rate as f32).sin()
                        },
                        channels as usize,
                    )
                })
                .collect();
            let (mut producer, consumer) = AudioRing::with_capacity_frames(pcm.len() + 16);
            producer.push_complete_block(&pcm);
            let (_, empty) = AudioRing::with_capacity_frames(32);
            let (system, mic) = if is_mic {
                (empty, consumer)
            } else {
                (consumer, empty)
            };
            let stopped = AtomicBool::new(true);
            pump_loop(
                wal,
                system,
                mic,
                StreamFormat::new(rate, channels, fotw_audio::SampleFormat::F32),
                is_mic.then_some(StreamFormat::new(
                    rate,
                    channels,
                    fotw_audio::SampleFormat::F32,
                )),
                SttFeeds {
                    system: (!is_mic).then(|| feed.clone() as Arc<dyn PcmFeed>),
                    mic: is_mic.then(|| feed.clone() as Arc<dyn PcmFeed>),
                    echo_gate: None,
                    ..SttFeeds::default()
                },
                PumpStop {
                    capture: None,
                    stopped: &stopped,
                    drain: Duration::from_secs(1),
                },
            )
            .unwrap();
            feed.0.lock().unwrap().sync().unwrap();
            let mut reader = ReplayReader::open(&dir, &session, source).unwrap();
            let expected = frames as u64 * 16000 / u64::from(rate);
            assert_eq!(reader.complete_prefix_end().unwrap(), 2192 + expected);
            let plan: serde_json::Value = serde_json::from_slice(
                &std::fs::read(dir.join(format!("{prefix}.stt-raw-plan.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(plan["first_sample"], 2192);
            assert_eq!(plan["format"]["sample_rate_hz"], rate);
            // Re-run the persisted i16 WAL through the same recipe with
            // deliberately different input chunk boundaries.
            let raw = std::fs::read(dir.join(format!("{prefix}.pcm"))).unwrap();
            let decoded: Vec<f32> = raw
                .chunks_exact(2)
                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32767.0)
                .collect();
            let mut converter =
                fotw_pipeline::resample::ArchiveConverter::new(rate, channels, 16000, 1).unwrap();
            let mut expected_pcm = Vec::new();
            for chunk in decoded.chunks(777) {
                expected_pcm.extend(Downmixer::to_i16(&converter.process(chunk).unwrap()));
            }
            expected_pcm.extend(Downmixer::to_i16(&converter.finish().unwrap()));
            let mut actual = Vec::new();
            let mut at = 2192;
            while at < 2192 + expected {
                let chunk = reader.read_from(at, 16000).unwrap();
                at += chunk.len() as u64;
                actual.extend(chunk);
            }
            assert_eq!(actual, expected_pcm);
            assert!(
                actual.last().is_some_and(|s| s.abs() > 100),
                "audible final tail must survive"
            );
        }
    }
}

#[cfg(test)]
mod pump_clock_tests {
    //! Where the two legs' clocks meet: the pump.
    //!
    //! A segment's `start_ms` is Deepgram's connection-relative time, and
    //! Deepgram's clock is *how much PCM the socket has been fed* — `replay.rs`
    //! says so in as many words. So anything the pump declines to feed a leg is
    //! time deleted from that leg's timeline, and the echo gate declined about
    //! a third of a real 30.5-minute meeting: its mic transcript ended at 22:01
    //! against the system leg's 30:31 (#79).
    //!
    //! Nothing crossed the legs before these tests. `fotw-stt`'s clock suite is
    //! unit math, the gate's own suite counts verdicts and stops there, and
    //! `mic_stt.rs` hand-writes `start_ms` — so the one question that mattered,
    //! *what does suppression do to the downstream clock*, was never asked.
    //!
    //! #86 generalises the answer. Feeding silence keeps the gate from stealing
    //! time, but it only works where the pump *has* the audio; a leg that never
    //! captured it in the first place has nothing to substitute. So the two
    //! legs now share an epoch taken from the host clock at the tap, and the
    //! tests below drive audio being withheld from a leg *upstream of the pump*
    //! and check that the two timelines still meet.

    use super::*;
    use fotw_audio::SampleFormat;
    use fotw_stt::SessionClock;

    const CAPTURE_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;
    /// What both legs are resampled to before a provider sees them.
    const FEED_RATE: u64 = 16_000;
    /// Long enough for the gate to warm up, engage and hold; short enough that
    /// the whole fixture fits in one ring without dropping.
    const SECONDS: usize = 8;

    fn capture_format() -> StreamFormat {
        StreamFormat::new(CAPTURE_RATE, CHANNELS, SampleFormat::F32)
    }

    /// A leg's provider connection, standing in for the socket and remembering
    /// what it swallowed. Fed samples are the clock; a write that is all zeros
    /// is what suppression is supposed to look like now.
    #[derive(Default)]
    struct CountingFeed {
        samples: AtomicU64,
        writes: AtomicU64,
        silent_writes: AtomicU64,
    }

    impl PcmFeed for CountingFeed {
        fn write_pcm(&self, pcm: &[i16]) {
            self.samples.fetch_add(pcm.len() as u64, Ordering::Relaxed);
            self.writes.fetch_add(1, Ordering::Relaxed);
            if pcm.iter().all(|s| *s == 0) {
                self.silent_writes.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Deterministic speech-like audio: broadband noise under a syllable-paced
    /// envelope, mono at the capture rate.
    ///
    /// Noise under an aperiodic envelope for the reason `fotw-pipeline`'s gate
    /// suite documents at length — a periodic signal correlates with itself, so
    /// a tone would engage the gate for a reason a room never supplies.
    fn speech_like(seed: u32, n: usize) -> Vec<f32> {
        let mut carrier = seed.wrapping_mul(2_654_435_761).max(1);
        let mut envelope = seed.wrapping_mul(747_796_405).wrapping_add(1);
        let xorshift = |s: &mut u32| {
            *s ^= *s << 13;
            *s ^= *s >> 17;
            *s ^= *s << 5;
            *s
        };
        let mut level = 0.5f32;
        let mut target = 0.5f32;
        (0..n)
            .map(|i| {
                // A new loudness target every ~150 ms with a slow glide toward
                // it: deep, aperiodic, syllable-paced swings.
                if i % (CAPTURE_RATE as usize * 150 / 1_000) == 0 {
                    target = xorshift(&mut envelope) as f32 / u32::MAX as f32;
                }
                level += 0.0007 * (target - level);
                let swung = 0.03 + 0.97 * level.clamp(0.0, 1.0).powi(2);
                let noise = (xorshift(&mut carrier) as f32 / u32::MAX as f32) * 2.0 - 1.0;
                swung * 0.3 * noise
            })
            .collect()
    }

    /// The mic on speakers: a delayed, quieter copy of what is playing. Enough
    /// to make the gate engage, which is all this fixture is for — the room
    /// modelling that derives the gate's thresholds lives in its own suite.
    fn echoed(source: &[f32], lag: usize) -> Vec<f32> {
        (0..source.len())
            .map(|i| {
                i.checked_sub(lag)
                    .and_then(|j| source.get(j))
                    .copied()
                    .unwrap_or(0.0)
                    * 0.3
            })
            .collect()
    }

    fn interleave(mono: &[f32]) -> Vec<f32> {
        mono.iter().flat_map(|s| [*s, *s]).collect()
    }

    /// What each leg's socket was handed, once the pump had drained both
    /// rings — and, separately, what each leg's *tap* delivered.
    struct FedClocks {
        system_samples: u64,
        mic_samples: u64,
        mic_writes: u64,
        mic_silent_writes: u64,
        mic_buffers: LegBuffers,
        /// Each leg's first buffer on the shared host clock, which is where
        /// its anchor comes from (#86).
        system_t0_ns: Option<u64>,
        mic_t0_ns: Option<u64>,
    }

    impl FedClocks {
        /// A leg's fed-PCM position at the end of the run, in milliseconds:
        /// what its provider's clock reads once it has heard everything.
        fn system_fed_ms(&self) -> u64 {
            self.system_samples * 1_000 / FEED_RATE
        }

        fn mic_fed_ms(&self) -> u64 {
            self.mic_samples * 1_000 / FEED_RATE
        }
    }

    /// A root nobody else in this binary will touch. The counter matters:
    /// these tests run in parallel and two of them drive the same gated
    /// fixture, so a name built from the test's role alone has one clearing
    /// the directory out from under the other's open WAL.
    fn tmp_root(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("fotwd-pump-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("a temp root");
        root
    }

    /// Drive both legs through the real pump with prefilled rings.
    ///
    /// The stop latch is set before the first iteration, so the loop drains
    /// what is there and returns: no threads, no timers, byte-identical every
    /// run. The audio is the coupled case the gate exists for — the mic hears
    /// the speakers — so `gated` decides whether a third of the mic leg gets
    /// judged echo.
    fn drive_both_legs(gated: bool) -> FedClocks {
        drive_both_legs_late(gated, 0)
    }

    /// [`drive_both_legs`], with the mic tap waking up `mic_late_ms` after the
    /// system tap (#86).
    ///
    /// A late tap is the general shape of the #79 class: its first buffer is
    /// stamped that much later on the shared host clock, and the audio from
    /// before it never reaches the ring at all. Both legs still stop at the
    /// same instant, so the last sample each socket swallowed is the same
    /// moment in the room — which is the thing the two clocks have to agree
    /// about.
    fn drive_both_legs_late(gated: bool, mic_late_ms: u64) -> FedClocks {
        let root = tmp_root(if gated { "gated" } else { "open" });
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).expect("a session");

        let mono = speech_like(3, CAPTURE_RATE as usize * SECONDS);
        let system = interleave(&mono);
        let mic_full = interleave(&echoed(&mono, 40 * CAPTURE_RATE as usize / 1_000));
        // Interleaved samples the mic tap was not yet awake for.
        let missed = (mic_late_ms as usize * CAPTURE_RATE as usize / 1_000) * CHANNELS as usize;
        let mic = &mic_full[missed.min(mic_full.len())..];

        let (sys_prod, sys_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
        let (mic_prod, mic_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);

        // Through the real sinks, in tap-sized buffers, rather than one bulk
        // `push_block`: the liveness counters live on that callback, and
        // routing the fixture past them is what lets a test downstream of the
        // gate say anything about them (#81).
        let sys_counters = LegCounters::default();
        let mic_counters = LegCounters::default();
        deliver(&mut *sys_counters.sink(sys_prod), &system, 0);
        deliver(
            &mut *mic_counters.sink(mic_prod),
            mic,
            mic_late_ms * 1_000_000,
        );
        // The sink swallows a short write by design, so the fit has to be
        // checked from the other end. Without this the fixture could silently
        // shrink and these tests would measure ring drops instead.
        assert_eq!(
            (sys_cons.dropped_frames(), mic_cons.dropped_frames()),
            (0, 0),
            "the fixture has to fit the ring or the test measures drops instead"
        );

        let sys_feed = Arc::new(CountingFeed::default());
        let mic_feed = Arc::new(CountingFeed::default());
        let feeds = SttFeeds {
            system: Some(Arc::clone(&sys_feed) as Arc<dyn PcmFeed>),
            mic: Some(Arc::clone(&mic_feed) as Arc<dyn PcmFeed>),
            echo_gate: gated.then(|| fotw_pipeline::echo::EchoGate::new(FEED_RATE as u32)),
            ..SttFeeds::default()
        };

        let stop = AtomicBool::new(true);
        pump_loop(
            wal,
            sys_cons,
            mic_cons,
            capture_format(),
            Some(capture_format()),
            feeds,
            PumpStop {
                capture: None,
                stopped: &stop,
                drain: GENEROUS_DRAIN,
            },
        )
        .expect("the pump drains cleanly");
        let _ = std::fs::remove_dir_all(&root);

        FedClocks {
            system_samples: sys_feed.samples.load(Ordering::Relaxed),
            mic_samples: mic_feed.samples.load(Ordering::Relaxed),
            mic_writes: mic_feed.writes.load(Ordering::Relaxed),
            mic_silent_writes: mic_feed.silent_writes.load(Ordering::Relaxed),
            mic_buffers: mic_counters.snapshot(),
            system_t0_ns: sys_counters.t0_ns(),
            mic_t0_ns: mic_counters.t0_ns(),
        }
    }

    /// Hand `pcm` to a sink the way a tap does: fixed-size buffers, a clock
    /// that advances, and a `SILENT` flag set from what is actually in the
    /// buffer — which is where the flag comes from on the real path too.
    ///
    /// `start_ns` is where this tap's first buffer lands on the shared host
    /// clock. The two legs pass different values for the same reason two real
    /// taps do: they are started in sequence and wake up when they wake up.
    fn deliver(sink: &mut dyn FrameSink, pcm: &[f32], start_ns: u64) {
        /// 5 ms of 48 kHz stereo, near the low end of a real IOProc's block.
        const BUFFER: usize = 480 * CHANNELS as usize;
        for (i, chunk) in pcm.chunks(BUFFER).enumerate() {
            let frames = (i * BUFFER / CHANNELS as usize) as u64;
            let mut flags = FrameFlags::empty();
            flags.set(FrameFlags::SILENT, chunk.iter().all(|s| *s == 0.0));
            sink.on_frames(
                chunk,
                CaptureTimestamp::new(
                    frames,
                    start_ns + frames * 1_000_000_000 / u64::from(CAPTURE_RATE),
                ),
                flags,
            );
        }
    }

    /// The reported bug, at the seam it is made at.
    ///
    /// The gate suppresses most of this mic leg, and both legs must still come
    /// out of the pump having been fed the same amount of audio. A mic leg fed
    /// less than the system leg does not merely lose the suppressed words — it
    /// reports every word *after* them at the wrong time, and the error
    /// accumulates for the length of the meeting.
    #[test]
    fn suppressing_the_mic_leg_does_not_move_its_clock_off_the_system_legs() {
        let fed = drive_both_legs(true);

        let skew = fed.system_samples.abs_diff(fed.mic_samples) * 1_000 / FEED_RATE;
        assert!(
            skew <= 100,
            "the legs' fed-PCM clocks are {skew} ms apart after {SECONDS}s \
             (system fed {} samples, mic {})",
            fed.system_samples,
            fed.mic_samples
        );

        // And the gate really did work on this fixture — otherwise the
        // agreement above is the agreement of two ungated legs, which proves
        // nothing about suppression.
        assert!(
            fed.mic_silent_writes * 3 >= fed.mic_writes,
            "the fixture never engaged the gate: {}/{} mic chunks fed as silence",
            fed.mic_silent_writes,
            fed.mic_writes
        );
    }

    /// Suppression costs the mic leg words, never samples.
    ///
    /// The same audio with the gate off is the control: the leg's fed-sample
    /// count — its clock — must be identical either way, and only the content
    /// of the suppressed chunks may differ.
    #[test]
    fn suppression_does_not_shrink_the_mic_legs_fed_sample_count() {
        let gated = drive_both_legs(true);
        let open = drive_both_legs(false);

        assert_eq!(
            gated.mic_samples, open.mic_samples,
            "the gate changed how much audio the mic socket was fed"
        );
        assert_eq!(
            gated.mic_writes, open.mic_writes,
            "the gate changed how many chunks the mic socket saw"
        );
        assert!(
            gated.mic_silent_writes > 0,
            "the gate never engaged, so this proves nothing"
        );
        assert_eq!(
            open.mic_silent_writes, 0,
            "ungated mic audio must not arrive as silence"
        );
    }

    /// #79 meets #81: a suppressed mic leg is not a silent mic leg.
    ///
    /// The gate's suppression writes zeros into the mic's *STT feed*, and this
    /// fixture is the coupled case where it does that to most of the meeting.
    /// If the liveness counters lived anywhere downstream of that — in the
    /// pump, or off what the feed was handed — a user on speakers would come
    /// out of a working meeting with a microphone reported dead, which is the
    /// exact false positive #81's counters exist to avoid. They are read here
    /// *after* a fully gated run, so nothing between the tap and the socket
    /// gets to rewrite what the device delivered.
    #[test]
    fn suppression_cannot_make_a_working_microphone_look_silent() {
        let fed = drive_both_legs(true);

        let suppressed = 100.0 * fed.mic_silent_writes as f64 / fed.mic_writes as f64;
        assert!(
            suppressed > 50.0,
            "the gate withheld only {suppressed:.0}% of the mic feed, so this \
             proves nothing"
        );

        // The tap's own view, unmoved. The handful of silent buffers that do
        // land are the fixture's: `echoed` opens with `lag` of true zeros
        // before the delayed copy starts, which is a few dozen milliseconds
        // against a suppressed majority.
        assert_eq!(fed.mic_buffers.audio(), LegAudio::Audible);
        let silent = 100.0 * fed.mic_buffers.silent as f64 / fed.mic_buffers.total as f64;
        assert!(
            silent < 5.0,
            "the gate withheld {suppressed:.0}% of the mic feed and the leg's \
             own counters moved with it: {silent:.0}% of {} buffers read as \
             digital silence",
            fed.mic_buffers.total
        );
    }

    // -----------------------------------------------------------------------
    // The shared host clock (#86)
    // -----------------------------------------------------------------------

    /// Piece one: the `host_ns` `RingSink` used to throw away.
    ///
    /// The session anchor remains the first buffer even while the separate
    /// generation-local ring observation advances with later callbacks.
    #[test]
    fn a_leg_records_the_host_time_of_its_first_buffer_and_of_no_later_one() {
        let counters = LegCounters::default();
        assert_eq!(
            counters.t0_ns(),
            None,
            "a tap that has not delivered a buffer has no t0 to report"
        );

        let (producer, consumer) = AudioRing::with_capacity_frames(RING_SAMPLES);
        let mut sink = counters.sink(producer);
        sink.on_frames(
            &[0.5, 0.5],
            CaptureTimestamp::new(0, 4_000_000),
            FrameFlags::empty(),
        );
        sink.on_frames(
            &[0.5, 0.5],
            CaptureTimestamp::new(1, 9_000_000),
            FrameFlags::empty(),
        );

        assert_eq!(counters.t0_ns(), Some(4_000_000));
        assert_eq!(consumer.capture_observation().unwrap().host_ns, 9_000_000);
    }

    /// Piece two: session t0 is the earlier leg's, and each leg's anchor is its
    /// distance from it.
    #[test]
    fn the_later_leg_is_anchored_at_its_distance_from_the_earlier_one() {
        // The mic tap woke 700 ms after the system tap, which is the ordinary
        // case: `system.start()` is called first.
        assert_eq!(
            leg_anchors(Some(5_000_000), Some(705_000_000)),
            LegAnchors {
                system_ms: 0,
                mic_ms: 700
            }
        );
        // And the other way round, because nothing guarantees it.
        assert_eq!(
            leg_anchors(Some(705_000_000), Some(5_000_000)),
            LegAnchors {
                system_ms: 700,
                mic_ms: 0
            }
        );
        // A leg with no t0 has nothing to be lined up against, so neither leg
        // is anchored: an invented offset is worse than none, and this is
        // exactly the behaviour of the whole project before #86.
        assert_eq!(leg_anchors(Some(5_000_000), None), LegAnchors::default());
        assert_eq!(leg_anchors(None, Some(5_000_000)), LegAnchors::default());
        assert_eq!(leg_anchors(None, None), LegAnchors::default());
    }

    /// The payoff, and #86's acceptance test.
    ///
    /// The mic tap here wakes up 700 ms after the system tap, so the audio for
    /// that first 700 ms never reaches the mic's ring at all. That is the
    /// general shape of what #79 fixed one instance of, and the shape #79's
    /// own fix cannot reach: feeding suppressed audio as silence works because
    /// the pump *has* the audio and chooses not to transcribe it. Audio that
    /// was never captured cannot be substituted for.
    ///
    /// Both legs stop at the same instant, so the last sample each socket
    /// swallowed is the same moment in the room. On one session clock the two
    /// must name it as the same millisecond, and the whole of #86 is what makes
    /// that true whatever happened upstream.
    #[test]
    fn a_leg_that_missed_the_start_of_the_meeting_still_agrees_about_the_end() {
        let fed = drive_both_legs_late(true, 700);

        // The provider clocks on their own, which is all that existed before
        // #86: how much PCM each socket swallowed, and nothing else.
        let raw_skew = fed.system_fed_ms().abs_diff(fed.mic_fed_ms());
        assert!(
            raw_skew >= 600,
            "the fixture did not withhold audio from the mic leg — {} ms fed \
             to the system leg against {} ms to the mic — so this proves \
             nothing",
            fed.system_fed_ms(),
            fed.mic_fed_ms()
        );

        // The same two positions, anchored: the mic leg's zero is 700 ms into
        // the session because its first buffer was.
        let anchors = leg_anchors(fed.system_t0_ns, fed.mic_t0_ns);
        let system_end =
            SessionClock::anchored_at(anchors.system_ms).to_session_ms(fed.system_fed_ms());
        let mic_end = SessionClock::anchored_at(anchors.mic_ms).to_session_ms(fed.mic_fed_ms());

        let skew = system_end.abs_diff(mic_end);
        assert!(
            skew <= 50,
            "the legs disagree by {skew} ms about when the meeting ended: \
             system {system_end} ms against mic {mic_end} ms (anchors \
             {anchors:?})"
        );
    }

    /// The control for the test above: two taps that woke together are anchored
    /// at the same place, so anchoring changes nothing about today's meetings.
    #[test]
    fn two_legs_that_started_together_are_both_anchored_at_session_zero() {
        let fed = drive_both_legs(true);

        assert_eq!(
            leg_anchors(fed.system_t0_ns, fed.mic_t0_ns),
            LegAnchors::default()
        );
    }

    #[test]
    fn unavailable_clock_checkpoint_preserves_raw_capture_and_reports_degradation() {
        let root = tmp_root("clock-write-failure");
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).unwrap();
        let dir = wal.dir().to_owned();
        let ready = ReadySignal::default();
        ready.signal_capture(wal.manifest().id.clone(), wal.manifest().started_at_ms);
        let rejected_stop = u64::MAX;
        ready.signal_capture_stopped(rejected_stop);
        // Refuse checkpoint publication without affecting either raw track.
        std::fs::remove_file(dir.join("capture-clock.json")).unwrap();
        std::fs::create_dir(dir.join("capture-clock.json")).unwrap();
        let (mut producer, system) = AudioRing::with_capacity_frames(4096);
        producer.push_block(&[0.25; 960]);
        let (_producer, mic) = AudioRing::with_capacity_frames(4096);
        let stopped = AtomicBool::new(true);
        let counts = pump_loop(
            wal,
            system,
            mic,
            capture_format(),
            Some(capture_format()),
            SttFeeds {
                system: None,
                mic: None,
                echo_gate: None,
                ..SttFeeds::default()
            },
            PumpStop {
                capture: Some(&ready),
                stopped: &stopped,
                drain: GENEROUS_DRAIN,
            },
        )
        .expect("clock metadata failure must not stop raw recording");
        assert_eq!(counts.system_samples, 960);
        assert_eq!(
            std::fs::metadata(dir.join("system.pcm")).unwrap().len(),
            1920
        );
        assert_eq!(counts.archive_warnings.len(), 1);
        assert!(counts.archive_warnings[0].contains("capture clock checkpoint failed"));
        let finalized = fotw_pipeline::wal::SessionState::read(&dir).unwrap();
        assert!(finalized.is_finalized());
        assert_ne!(
            finalized.manifest.ended_at_ms,
            Some(rejected_stop),
            "a failed checkpoint must use the finalization clock fallback"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pump_persists_original_stop_clock_before_later_finalization() {
        let root = tmp_root("capture-clock");
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).unwrap();
        let dir = wal.dir().to_owned();
        let start = wal.manifest().started_at_ms;
        let ready = ReadySignal::default();
        ready.signal_capture(wal.manifest().id.clone(), start);
        ready.signal_capture_stopped(start + 25);
        ready.signal_capture_stopped(start + 9999);
        let (mut producer, system) = AudioRing::with_capacity_frames(4096);
        producer.push_block(&[0.25; 960]);
        let (_producer, mic) = AudioRing::with_capacity_frames(4096);
        let stopped = AtomicBool::new(true);
        pump_loop(
            wal,
            system,
            mic,
            capture_format(),
            Some(capture_format()),
            SttFeeds {
                system: None,
                mic: None,
                echo_gate: None,
                ..SttFeeds::default()
            },
            PumpStop {
                capture: Some(&ready),
                stopped: &stopped,
                drain: GENEROUS_DRAIN,
            },
        )
        .unwrap();
        let snapshot = fotw_pipeline::capture_clock::CaptureOwner::recover(&dir)
            .unwrap()
            .snapshot()
            .unwrap();
        assert_eq!(snapshot.frozen_capture_clock(), Some((start, start + 25)));
        assert_eq!(snapshot.checkpoint.system_bytes, 1920);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Ring drops were counted and then thrown away: the pump returned a
    /// hardcoded zero, so mic frames lost at a full ring reached no field, no
    /// log line and no human (#79).
    #[test]
    fn frames_dropped_at_a_full_ring_reach_the_pumps_caller() {
        let root = tmp_root("drops");
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).expect("a session");

        // A ring far smaller than the block the audio thread hands it: the
        // producer takes what fits and drops the rest, which is the whole
        // contract that makes the real-time side non-blocking.
        let (mut sys_prod, sys_cons) = AudioRing::with_capacity_frames(4_096);
        let (mut mic_prod, mic_cons) = AudioRing::with_capacity_frames(4_096);
        let block = vec![0.25f32; 6_000];
        sys_prod.push_block(&block);
        mic_prod.push_block(&block);
        let expected = 2 * (block.len() - 4_096) as u64;

        let stop = AtomicBool::new(true);
        let counts = pump_loop(
            wal,
            sys_cons,
            mic_cons,
            capture_format(),
            Some(capture_format()),
            SttFeeds {
                system: None,
                mic: None,
                echo_gate: None,
                ..SttFeeds::default()
            },
            PumpStop {
                capture: None,
                stopped: &stop,
                drain: GENEROUS_DRAIN,
            },
        )
        .expect("the pump drains cleanly");
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(
            counts.ring_losses.dropped.system + counts.ring_losses.dropped.mic,
            expected,
            "the shortfall both rings counted"
        );
    }
}

/// The pump's own way out, and what it leaves behind (#85).
///
/// `pump.join()` was unbounded, and the reason it could hang is in this loop:
/// the stop latch was read only on a pass where both rings came up empty, so a
/// leg that kept delivering after `stop()` kept `moved` true and the pump
/// never looked at the latch again. These drive the real `pump_loop` with
/// prefilled rings — no threads, no timers, byte-identical every run.
#[cfg(test)]
mod pump_drain_tests {
    use super::*;
    use fotw_pipeline::wal::SessionState;
    use std::path::PathBuf;

    const CAPTURE_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    fn capture_format() -> StreamFormat {
        StreamFormat::new(CAPTURE_RATE, CHANNELS, fotw_audio::SampleFormat::F32)
    }

    fn tmp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("fotwd-drain-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("a temp root");
        root
    }

    fn no_feeds() -> SttFeeds {
        SttFeeds {
            system: None,
            mic: None,
            echo_gate: None,
            ..SttFeeds::default()
        }
    }

    use fotw_audio::testing::{ManualClock, MockPlatform};
    use std::cell::RefCell;
    use std::sync::{Mutex, mpsc};

    pub(super) enum DrainEvent {
        Empty(LegSamples),
        Ended { deadline: Instant, at: Instant },
    }

    thread_local! {
        static DRAIN_EVENTS: RefCell<Option<mpsc::Sender<DrainEvent>>> = const { RefCell::new(None) };
    }

    pub(super) fn observe_drain(event: DrainEvent) {
        DRAIN_EVENTS.with_borrow(|events| {
            if let Some(events) = events {
                let _ = events.send(event);
            }
        });
    }

    fn wait_for_empty_pass(events: &mpsc::Receiver<DrainEvent>, samples: LegSamples) -> TestResult {
        let timeout = Instant::now() + CALLBACK_TIMEOUT;
        loop {
            match events.recv_timeout(timeout.saturating_duration_since(Instant::now()))? {
                DrainEvent::Empty(written) if written == samples => return Ok(()),
                DrainEvent::Ended { .. } => {
                    return Err("pump ended before the expected empty pass".into());
                }
                DrainEvent::Empty(_) => {}
            }
        }
    }

    const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    // Keep native stop and delivery independently controllable. A real backend
    // may hold on to the sink while its teardown is blocked.
    struct HeldTap {
        id: TapId,
        registered: mpsc::Sender<Box<dyn FrameSink>>,
        teardown: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl AudioTap for HeldTap {
        fn id(&self) -> &TapId {
            &self.id
        }
        fn format(&self) -> StreamFormat {
            capture_format()
        }
        fn format_is_authoritative(&self) -> bool {
            true
        }
        fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
            self.registered
                .send(sink)
                .map_err(|_| TapError::platform("fixture lost its callback receiver"))?;
            Ok(self.format())
        }
        fn stop(&mut self) -> Result<(), TapError> {
            if let Some((entered, release)) = self.teardown.take() {
                let _ = entered.send(());
                let _ = release.recv_timeout(CALLBACK_TIMEOUT);
            }
            Ok(())
        }
    }

    struct PausedSink {
        sink: Box<dyn FrameSink>,
        entered: mpsc::Sender<()>,
        release: Option<mpsc::Receiver<()>>,
    }

    impl FrameSink for PausedSink {
        fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
            let _ = self.entered.send(());
            if let Some(release) = self.release.take() {
                match release.recv_timeout(CALLBACK_TIMEOUT) {
                    Ok(()) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        panic!("fixture callback was never released")
                    }
                }
            }
            self.sink.on_frames(pcm, ts, flags);
        }
        fn on_error(&mut self, error: TapError) {
            self.sink.on_error(error);
        }
    }

    type PumpLeg = (ChannelMeta, RingConsumer);

    struct HeldCallback {
        sink: Box<dyn FrameSink>,
        entered: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
    }

    fn held_leg(
        channel: LegChannel,
        teardown: bool,
    ) -> TestResult<(PumpLeg, HeldCallback, NativeStop)> {
        let (registered, callback) = mpsc::channel();
        let (entered, admitted) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (stopping, stop_entered) = mpsc::channel();
        let (finish_stop, finish_requested) = mpsc::channel();
        let mut teardown = teardown.then_some((stopping, finish_requested));
        let mut resume = Some(resume);

        let (id, label) = match channel {
            LegChannel::System => (TapId::system_default(), "system"),
            LegChannel::Mic => (TapId::mic("fixture"), "mic"),
        };
        let (producer, consumer) = AudioRing::with_capacity_frames(2048);
        let slot = ProducerSlot::holding(producer);
        let activity = Arc::new(ActivityCounters::default());
        let sink_slot = slot.clone();
        let sink_activity = Arc::clone(&activity);
        let mut supervisor = CaptureSupervisor::new(
            SupervisorConfig {
                id: id.clone(),
                ..SupervisorConfig::default()
            },
            ManualClock::new(),
            move || {
                Ok(Box::new(HeldTap {
                    id: id.clone(),
                    registered: registered.clone(),
                    teardown: teardown.take(),
                }))
            },
            move || {
                Box::new(PausedSink {
                    sink: sink_slot.sink(
                        Arc::clone(&sink_activity),
                        LegCounters::default(),
                        CHANNELS,
                    ),
                    entered: entered.clone(),
                    release: resume.take(),
                })
            },
        );
        let format = supervisor.start()?;
        let track = TrackFormat::new(format.sample_rate_hz, format.channels);
        let meta = ChannelMeta {
            generation: 1,
            native_samples: 0,
            slot,
            converter: archive_converter(format, track)?,
            retired_drops: 0,
            archive_warnings: Vec::new(),
            startup_padded_until: None,
            keep_trying: false,
            monitor: crate::capture_health::CaptureMonitor::default(),
            label,
            channel,
            supervisor,
            activity,
            wal_format: track,
        };
        let held = HeldCallback {
            sink: callback.recv_timeout(CALLBACK_TIMEOUT)?,
            entered: admitted,
            release,
        };
        Ok(((meta, consumer), held, (stop_entered, finish_stop)))
    }

    type NativeStop = (mpsc::Receiver<()>, mpsc::Sender<()>);

    fn deliver(sink: &mut dyn FrameSink, pcm: &[f32]) {
        sink.on_frames(
            pcm,
            CaptureTimestamp {
                host_ns: 1,
                device_frames: 0,
            },
            FrameFlags::empty(),
        );
    }

    fn stopped_pump(
        wal: SessionWal,
        (system, sys): PumpLeg,
        mic: Option<PumpLeg>,
        stt: SttFeeds,
        drain: Duration,
        events: Option<mpsc::Sender<DrainEvent>>,
    ) -> Result<PumpCounts, String> {
        let mic_format = mic.as_ref().map(|_| capture_format());
        let (mic, mic_ring) = match mic {
            Some((meta, ring)) => (Some(meta), ring),
            None => (None, AudioRing::with_capacity_frames(2).1),
        };
        let stopped = AtomicBool::new(true);
        DRAIN_EVENTS.set(events);
        let result = pump_drain(
            wal,
            sys,
            mic_ring,
            capture_format(),
            mic_format,
            stt,
            PumpStop {
                capture: None,
                stopped: &stopped,
                drain,
            },
            Some(Supervision {
                plat: Arc::new(MockPlatform::macos_taps()),
                epoch_ns: 0,
                system,
                mic,
                interval: Duration::from_millis(10),
                last: Instant::now(),
            }),
        );
        DRAIN_EVENTS.set(None);
        result
    }

    #[test]
    fn supervised_stop_keeps_a_callback_already_admitted_to_the_ring_sink() -> TestResult {
        let root = tempfile::tempdir()?;
        let wal = SessionWal::create(root.path(), CAPTURE_RATE, CHANNELS)?;
        let dir = wal.dir().to_owned();
        let (system, callback, (stop_entered, finish_stop)) = held_leg(LegChannel::System, true)?;
        let HeldCallback {
            mut sink,
            entered,
            release,
        } = callback;

        let counts = std::thread::scope(|threads| -> TestResult<_> {
            threads.spawn(move || {
                deliver(&mut *sink, &[0.5; 160]);
                // This attempt is after admission closed, even though native
                // teardown is still waiting and the backend retains its sink.
                deliver(&mut *sink, &[0.25; 80]);
            });
            entered.recv_timeout(CALLBACK_TIMEOUT)?;
            let (done, finalized) = mpsc::channel();
            let (observe, events) = mpsc::channel();
            threads.spawn(move || {
                let _ = done.send(stopped_pump(
                    wal,
                    system,
                    None,
                    no_feeds(),
                    GENEROUS_DRAIN,
                    Some(observe),
                ));
            });
            stop_entered.recv_timeout(CALLBACK_TIMEOUT)?;
            // The callback is still held when the pump reads both rings empty.
            wait_for_empty_pass(&events, LegSamples::default())?;
            release.send(())?;
            Ok(finalized.recv_timeout(CALLBACK_TIMEOUT)??)
        })?;
        finish_stop.send(())?;
        assert!(entered.try_recv().is_err(), "a callback entered after Stop");
        assert_eq!(counts.system_samples, 160, "Stop lost an admitted callback");
        assert_eq!(
            std::fs::read(dir.join("system.pcm"))?,
            16_383_i16.to_le_bytes().repeat(160)
        );
        assert!(SessionState::read(&dir)?.manifest.ended_at_ms.is_some());
        Ok(())
    }

    #[derive(Default)]
    struct Feed(Mutex<Vec<i16>>);

    impl PcmFeed for Feed {
        fn write_pcm(&self, pcm: &[i16]) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(pcm);
        }
    }

    #[test]
    fn supervised_stop_drains_overlapping_callbacks_into_both_stt_feeds() -> TestResult {
        for mic_first in [false, true] {
            let root = tempfile::tempdir()?;
            let track = TrackFormat::new(CAPTURE_RATE, CHANNELS);
            let wal = SessionWal::create_with_formats(root.path(), track, Some(track))?;
            let dir = wal.dir().to_owned();
            let (system, sys_cb, (stop_entered, finish_stop)) = held_leg(LegChannel::System, true)?;
            let (mic, mic_cb, _) = held_leg(LegChannel::Mic, false)?;
            let system_feed = Arc::new(Feed::default());
            let mic_feed = Arc::new(Feed::default());
            let feeds = SttFeeds {
                system: Some(system_feed.clone()),
                mic: Some(mic_feed.clone()),
                ..no_feeds()
            };

            std::thread::scope(|threads| -> TestResult {
                let mut sys_sink = sys_cb.sink;
                let mut mic_sink = mic_cb.sink;
                threads.spawn(move || deliver(&mut *sys_sink, &[0.5; 960]));
                threads.spawn(move || deliver(&mut *mic_sink, &[-0.5; 1920]));
                sys_cb.entered.recv_timeout(CALLBACK_TIMEOUT)?;
                mic_cb.entered.recv_timeout(CALLBACK_TIMEOUT)?;

                let (done, finalized) = mpsc::channel();
                let (observe, events) = mpsc::channel();
                threads.spawn(move || {
                    let _ = done.send(stopped_pump(
                        wal,
                        system,
                        Some(mic),
                        feeds,
                        GENEROUS_DRAIN,
                        Some(observe),
                    ));
                });
                stop_entered.recv_timeout(CALLBACK_TIMEOUT)?;
                wait_for_empty_pass(&events, LegSamples::default())?;
                let (first, second, written) = if mic_first {
                    (
                        mic_cb.release,
                        sys_cb.release,
                        LegSamples {
                            system: 0,
                            mic: 1920,
                        },
                    )
                } else {
                    (
                        sys_cb.release,
                        mic_cb.release,
                        LegSamples {
                            system: 960,
                            mic: 0,
                        },
                    )
                };
                first.send(())?;
                // Force another empty pass after the first leg was written
                // while the other leg's callback is still held.
                let empty_pass = wait_for_empty_pass(&events, written);
                second.send(())?;
                let counts = finalized.recv_timeout(CALLBACK_TIMEOUT)??;
                assert_eq!((counts.system_samples, counts.mic_samples), (960, 1920));
                empty_pass?;
                Ok(())
            })?;
            finish_stop.send(())?;
            assert_eq!(std::fs::metadata(dir.join("system.pcm"))?.len(), 1920);
            assert_eq!(std::fs::metadata(dir.join("mic.pcm"))?.len(), 3840);
            let system_pcm = system_feed.0.lock().map_err(|_| "poisoned system feed")?;
            let mic_pcm = mic_feed.0.lock().map_err(|_| "poisoned mic feed")?;
            assert_eq!((system_pcm.len(), mic_pcm.len()), (160, 320));
            assert!(system_pcm.iter().any(|&s| s > 0));
            assert!(mic_pcm.iter().any(|&s| s < 0));
        }
        Ok(())
    }

    #[test]
    fn supervised_stop_deadline_bounds_a_held_callback_and_isolates_the_next_recording()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let wal = SessionWal::create(root.path(), CAPTURE_RATE, CHANNELS)?;
        let dir = wal.dir().to_owned();
        let (system, old, (stop_entered, finish_stop)) = held_leg(LegChannel::System, true)?;
        let drain = IDLE_POLL * 2;

        std::thread::scope(|threads| -> TestResult {
            // Drop the sender before scope joins the callback on unwind.
            let release_old = old.release;
            let mut old_sink = old.sink;
            let old_delivery = threads.spawn(move || deliver(&mut *old_sink, &[0.5; 160]));
            old.entered.recv_timeout(CALLBACK_TIMEOUT)?;
            let (done, finalized) = mpsc::channel();
            let (observe, events) = mpsc::channel();
            threads.spawn(move || {
                let _ = done.send(stopped_pump(
                    wal,
                    system,
                    None,
                    no_feeds(),
                    drain,
                    Some(observe),
                ));
            });
            stop_entered.recv_timeout(CALLBACK_TIMEOUT)?;
            let counts = finalized.recv_timeout(CALLBACK_TIMEOUT)??;
            let (deadline, ended) = events
                .try_iter()
                .find_map(|event| match event {
                    DrainEvent::Ended { deadline, at } => Some((deadline, at)),
                    DrainEvent::Empty(_) => None,
                })
                .ok_or("pump did not report the end of the drain")?;
            assert!(ended >= deadline, "pump exited before its armed deadline");
            assert_eq!(counts.system_samples, 0);
            assert_eq!(counts.ring_losses.abandoned, LegSamples::default());
            assert_eq!(
                counts.archive_warnings,
                [format!(
                    "capture [system]: a callback was still in flight when the {drain:?} drain \
                     deadline expired. Its audio may be missing."
                )]
            );
            assert!(SessionState::read(&dir)?.manifest.ended_at_ms.is_some());

            let next_wal = SessionWal::create(root.path(), CAPTURE_RATE, CHANNELS)?;
            let next_dir = next_wal.dir().to_owned();
            let (next_system, next, _) = held_leg(LegChannel::System, false)?;
            let mut next_sink = next.sink;
            threads.spawn(move || deliver(&mut *next_sink, &[-0.25; 80]));
            next.entered.recv_timeout(CALLBACK_TIMEOUT)?;
            release_old.send(())?;
            old_delivery.join().map_err(|_| "old callback panicked")?;
            finish_stop.send(())?;
            next.release.send(())?;
            let next_counts = stopped_pump(
                next_wal,
                next_system,
                None,
                no_feeds(),
                GENEROUS_DRAIN,
                None,
            )?;
            assert_eq!(next_counts.system_samples, 80);
            assert_eq!(std::fs::metadata(dir.join("system.pcm"))?.len(), 0);
            assert_eq!(
                std::fs::read(next_dir.join("system.pcm"))?,
                (-8_191_i16).to_le_bytes().repeat(80)
            );
            Ok(())
        })
    }

    /// A ring the pump cannot empty in one pass, so the deadline decides.
    ///
    /// One short of capacity: the sink drops what does not fit, and a fixture
    /// that measured drops instead of the abandoned tail would say nothing
    /// about the case under test.
    fn full_rings() -> (RingConsumer, RingConsumer, u64) {
        let filling = RING_SAMPLES - 1_024;
        let block = vec![0.25f32; filling];
        let (mut sys_prod, sys_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
        let (mut mic_prod, mic_cons) = AudioRing::with_capacity_frames(RING_SAMPLES);
        sys_prod.push_block(&block);
        mic_prod.push_block(&block);
        assert_eq!(
            (sys_cons.dropped_frames(), mic_cons.dropped_frames()),
            (0, 0),
            "the fixture has to fit the ring or the test measures drops instead"
        );
        (sys_cons, mic_cons, filling as u64)
    }

    /// The exit that did not exist: a pump whose rings are still full when its
    /// deadline expires stops anyway.
    #[test]
    fn a_stopped_pump_gives_up_on_a_ring_it_cannot_drain_in_time() {
        let root = tmp_root("abandon");
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).expect("a session");
        let dir = wal.dir().to_path_buf();
        let (sys, mic, filled) = full_rings();

        let stop = AtomicBool::new(true);
        let counts = pump_loop(
            wal,
            sys,
            mic,
            capture_format(),
            Some(capture_format()),
            no_feeds(),
            PumpStop {
                capture: None,
                stopped: &stop,
                drain: Duration::ZERO,
            },
        )
        .expect("an expired drain is not an error");

        assert!(
            counts.ring_losses.abandoned != LegSamples::default(),
            "the pump reported nothing abandoned, so either it drained a full \
             ring in no time at all or the tail went unreported"
        );
        assert!(
            counts.system_samples < filled,
            "the deadline was ignored: the whole ring was written ({} of {filled})",
            counts.system_samples
        );

        // And the argument for doing it this way rather than abandoning the
        // thread: the session is finalized, so `promote::pending` will take
        // it. An unfinalized one is skipped forever (#79).
        let state = SessionState::read(&dir).expect("the session is readable");
        assert!(
            state.manifest.ended_at_ms.is_some(),
            "an abandoned drain left the session unfinalized, which is the \
             stranded-directory failure this issue exists to avoid"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// And the deadline stays invisible to every healthy stop: a ring the pump
    /// has time for is drained to the last sample.
    #[test]
    fn a_stopped_pump_drains_a_ring_it_does_have_time_for() {
        let root = tmp_root("drained");
        let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).expect("a session");
        let (sys, mic, filled) = full_rings();

        let stop = AtomicBool::new(true);
        let counts = pump_loop(
            wal,
            sys,
            mic,
            capture_format(),
            Some(capture_format()),
            no_feeds(),
            PumpStop {
                capture: None,
                stopped: &stop,
                drain: GENEROUS_DRAIN,
            },
        )
        .expect("the pump drains cleanly");

        assert_eq!(
            (counts.system_samples, counts.mic_samples),
            (filled, filled),
            "the drain deadline ate audio a healthy stop had time to write"
        );
        assert_eq!(
            counts.ring_losses.abandoned,
            LegSamples::default(),
            "a clean drain must not report an abandoned tail"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An abandoned tail belongs to the leg whose ring still held it (#93):
    /// with only one ring left full at the deadline, the other leg reports
    /// nothing abandoned.
    #[test]
    fn an_abandoned_tail_stays_on_the_leg_that_left_it() {
        for full_leg in [0usize, 1] {
            let root = tmp_root(&format!("abandon-leg-{full_leg}"));
            let wal = SessionWal::create(&root, CAPTURE_RATE, CHANNELS).expect("a session");
            let (sys_full, mic_full, _) = full_rings();
            let (_, sys_empty) = AudioRing::with_capacity_frames(RING_SAMPLES);
            let (_, mic_empty) = AudioRing::with_capacity_frames(RING_SAMPLES);
            let (sys, mic) = if full_leg == 0 {
                (sys_full, mic_empty)
            } else {
                (sys_empty, mic_full)
            };

            let stop = AtomicBool::new(true);
            let counts = pump_loop(
                wal,
                sys,
                mic,
                capture_format(),
                Some(capture_format()),
                no_feeds(),
                PumpStop {
                    capture: None,
                    stopped: &stop,
                    drain: Duration::ZERO,
                },
            )
            .expect("an expired drain is not an error");

            let tail = counts.ring_losses.abandoned;
            let (full, empty) = if full_leg == 0 {
                (tail.system, tail.mic)
            } else {
                (tail.mic, tail.system)
            };
            assert!(
                full > 0,
                "leg {full_leg} was left full and reported nothing abandoned: {tail:?}"
            );
            assert_eq!(
                empty, 0,
                "the leg whose ring was empty was blamed for the other's tail"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The text a human reads names the leg, one entry per affected leg and
    /// cause, and nothing at all for a recording that lost none (#93).
    #[test]
    fn ring_loss_warnings_name_the_leg_that_lost_audio() {
        let drain = Duration::from_millis(1_500);
        assert!(
            RingLosses {
                dropped: LegSamples { system: 0, mic: 0 },
                abandoned: LegSamples { system: 0, mic: 0 }
            }
            .warnings(drain)
            .is_empty()
        );

        let dropped = |leg: &str, n: u64| {
            format!(
                "capture ({leg}): {n} samples were dropped at a full ring — the \
                 pump could not keep up with the audio thread"
            )
        };
        let abandoned = |leg: &str, n: u64| {
            format!(
                "capture ({leg}): {n} samples were still in the ring when the \
                 1.5s drain deadline expired — the tap kept delivering after it \
                 was stopped, so the last moments of this meeting are missing"
            )
        };
        assert_eq!(
            RingLosses {
                dropped: LegSamples { system: 0, mic: 7 },
                abandoned: LegSamples { system: 0, mic: 0 }
            }
            .warnings(drain),
            vec![dropped("mic", 7)]
        );
        assert_eq!(
            RingLosses {
                dropped: LegSamples { system: 5, mic: 0 },
                abandoned: LegSamples { system: 0, mic: 0 }
            }
            .warnings(drain),
            vec![dropped("system", 5)]
        );
        assert_eq!(
            RingLosses {
                dropped: LegSamples { system: 5, mic: 7 },
                abandoned: LegSamples { system: 0, mic: 0 }
            }
            .warnings(drain),
            vec![dropped("system", 5), dropped("mic", 7)]
        );
        assert_eq!(
            RingLosses {
                dropped: LegSamples { system: 0, mic: 0 },
                abandoned: LegSamples { system: 0, mic: 3 }
            }
            .warnings(drain),
            vec![abandoned("mic", 3)]
        );
        assert_eq!(
            RingLosses {
                dropped: LegSamples { system: 0, mic: 7 },
                abandoned: LegSamples { system: 2, mic: 0 }
            }
            .warnings(drain),
            vec![dropped("mic", 7), abandoned("system", 2)]
        );
    }
}

#[cfg(test)]
mod supervised_recovery_tests {
    //! The daemon's live tap recovery — the bug this change exists to close.
    //!
    //! The daemon capture path never wired a [`CaptureSupervisor`], so a Core
    //! Audio tap that stalled mid-meeting was never rebuilt: the daemon recorded
    //! silence for the rest of the call and only reported the degradation once,
    //! at the end. The CLI path (`fotw::record`) has always rebuilt a stalled
    //! tap and padded the hole it left. These pin the same recovery at the
    //! daemon layer, plus the one thing the daemon needs that the CLI does not:
    //! a supervised sink that feeds *both* counter sets across a rebuild.
    use super::*;
    use fotw_audio::clock::Clock;
    use fotw_audio::supervisor::{CaptureSupervisor, SupervisorConfig};
    use fotw_audio::testing::{FakeTap, ManualClock, MockPlatform};
    use fotw_audio::watchdog::ActivityCounters;
    use fotw_audio::{AudioTap, SampleFormat, TapId};
    use fotw_pipeline::wal::SessionState;
    use std::path::PathBuf;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("fotwd-supervise-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One supervised daemon leg over a scriptable tap, wired the way the real
    /// capture path wires one: its own ring, its own dual counters, its own
    /// supervisor — on a clock the test moves by hand, so a five-second stall
    /// costs no wall-clock time. Returns the leg's ring consumer (which the pump
    /// owns on the real path and [`supervise_channel_observed`] drains through) alongside
    /// the two counter handles the session would also hold, so a test can assert
    /// on either.
    fn fake_leg(
        label: &'static str,
        channel: LegChannel,
        id: TapId,
        wal_format: TrackFormat,
        clock: &Arc<ManualClock>,
    ) -> (
        ChannelMeta,
        RingConsumer,
        Arc<ActivityCounters>,
        LegCounters,
    ) {
        let channels = wal_format.channels;
        let format = StreamFormat::new(wal_format.sample_rate_hz, channels, SampleFormat::F32);
        let (producer, consumer) = AudioRing::with_capacity_frames(48_000);
        let slot = ProducerSlot::holding(producer);
        let activity = Arc::new(ActivityCounters::new());
        let counters = LegCounters::default();

        let open_id = id.clone();
        let sink_slot = slot.clone();
        let sink_activity = Arc::clone(&activity);
        let sink_counters = counters.clone();
        let mut supervisor = CaptureSupervisor::new(
            SupervisorConfig {
                id,
                ..SupervisorConfig::default()
            },
            Arc::clone(clock) as Arc<dyn Clock>,
            move || Ok(Box::new(FakeTap::new(open_id.clone(), format)) as Box<dyn AudioTap>),
            move || sink_slot.sink(Arc::clone(&sink_activity), sink_counters.clone(), channels),
        );
        supervisor.start().unwrap();
        (
            ChannelMeta {
                generation: 1,
                native_samples: 0,
                slot,
                converter: archive_converter(format, wal_format).unwrap(),
                retired_drops: 0,
                archive_warnings: Vec::new(),
                startup_padded_until: None,
                keep_trying: false,
                monitor: crate::capture_health::CaptureMonitor::default(),
                label,
                channel,
                supervisor,
                activity: Arc::clone(&activity),
                wal_format,
            },
            consumer,
            activity,
            counters,
        )
    }

    #[test]
    fn stop_during_recovery_preserves_the_unfinished_outage_after_buffered_audio() {
        let root = tempfile::tempdir().unwrap();
        let clock = ManualClock::new();
        let archive = TrackFormat::new(16_000, 1);
        let format = StreamFormat::new(16_000, 1, SampleFormat::F32);
        let (mut system, _, _, _) = fake_leg(
            "system",
            LegChannel::System,
            TapId::system_default(),
            archive,
            &clock,
        );
        system.supervisor.stop().unwrap();
        let (mut producer, consumer) = AudioRing::with_capacity_frames(32_000);
        producer.push_complete_block(&vec![0.25; 16_000]);
        let slot = ProducerSlot::holding(producer);
        let mut opens = 0;
        let activity = system.activity.clone();
        let capture_slot = slot.clone();
        system.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            move || {
                opens += 1;
                if opens == 1 {
                    Ok(Box::new(FakeTap::new(TapId::system_default(), format)))
                } else {
                    Err(TapError::platform("fixture replacement unavailable"))
                }
            },
            move || capture_slot.sink(activity.clone(), LegCounters::default(), 1),
        );
        system.supervisor.start().unwrap();
        system.slot = slot;
        system
            .supervisor
            .poll(system.activity.snapshot(), &OutputActivity::Unknown);
        clock.advance(Duration::from_secs(1));
        system.activity.record(1, false);
        system
            .supervisor
            .poll(system.activity.snapshot(), &OutputActivity::Unknown);
        clock.advance(Duration::from_secs(6));
        system
            .supervisor
            .poll(system.activity.snapshot(), &OutputActivity::Unknown);
        clock.advance(Duration::from_secs(2));

        let (mic, _, _, _) = fake_leg(
            "mic",
            LegChannel::Mic,
            TapId::mic("default"),
            archive,
            &clock,
        );
        let (mut mic_producer, mic_consumer) = AudioRing::with_capacity_frames(9 * 16_000);
        mic_producer.push_complete_block(&vec![0.5; 9 * 16_000]);
        let wal = SessionWal::create_with_formats(root.path(), archive, Some(archive)).unwrap();
        let dir = wal.dir().to_owned();
        pump_drain(
            wal,
            consumer,
            mic_consumer,
            format,
            Some(format),
            SttFeeds::default(),
            PumpStop {
                capture: None,
                stopped: &AtomicBool::new(true),
                drain: GENEROUS_DRAIN,
            },
            Some(Supervision {
                plat: Arc::new(MockPlatform::macos_taps()),
                epoch_ns: 0,
                system,
                mic: Some(mic),
                interval: SUPERVISE_INTERVAL,
                last: Instant::now(),
            }),
        )
        .unwrap();

        let pcm = std::fs::read(dir.join("system.pcm")).unwrap();
        assert_eq!(pcm.len(), 9 * 16_000 * 2);
        assert!(pcm[..32_000].chunks_exact(2).all(|s| s != [0, 0]));
        assert!(pcm[32_000..].iter().all(|&s| s == 0));
        let mic_pcm = std::fs::read(dir.join("mic.pcm")).unwrap();
        assert_eq!(mic_pcm.len(), pcm.len());
        assert!(mic_pcm.chunks_exact(2).all(|s| s != [0, 0]));
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["gaps"].as_array().unwrap().len(), 1);
        assert_eq!(
            manifest["gaps"][0]["reason"],
            "system: tap-stall-no-buffers"
        );
        assert_eq!(manifest["gaps"][0]["start_ms"], 1000);
        assert_eq!(manifest["gaps"][0]["end_ms"], 9000);
    }

    /// Issue #82 at the daemon layer: a stalled leg is rebuilt and its gap is
    /// padded in *this* leg's own channel count — a mono mic's hole with mono
    /// silence, the stereo system tap's with stereo — never one session-wide
    /// count applied to both. Asserted per leg, because a 2× overshoot on one
    /// leg is invisible in a sum across the two.
    #[test]
    fn a_stalled_daemon_leg_is_rebuilt_and_its_gap_padded_in_its_own_shape() {
        let root = scratch_dir("per-leg-gap");
        let clock = ManualClock::new();
        let plat = MockPlatform::macos_taps();
        let mut scratch = vec![0.0f32; 48_000];

        // The ordinary macOS shape: a stereo system tap and a mono mic.
        let mut wal = SessionWal::create_with_formats(
            &root,
            TrackFormat::new(48_000, 2),
            Some(TrackFormat::new(48_000, 1)),
        )
        .unwrap();
        let formats = wal.manifest().track_formats(wal.dir());
        assert_eq!(formats.system.channels, 2);
        assert_eq!(formats.mic.channels, 1, "the mic leg really is mono");

        let (mut system, mut system_cons, _, _) = fake_leg(
            "system",
            LegChannel::System,
            TapId::system_default(),
            formats.system,
            &clock,
        );
        let (mut mic, mut mic_cons, _, _) = fake_leg(
            "mic",
            LegChannel::Mic,
            TapId::mic("default"),
            formats.mic,
            &clock,
        );

        // One audible second down each leg, each in its own shape.
        LegChannel::System
            .write(&mut wal, &vec![0.5f32; 48_000 * 2])
            .unwrap();
        LegChannel::Mic
            .write(&mut wal, &vec![0.5f32; 48_000])
            .unwrap();

        // Five seconds in which neither tap delivered a buffer: both starve,
        // both rebuild, and each owes the stream five seconds of silence.
        clock.advance(Duration::from_secs(5));
        supervise_channel(
            &mut wal,
            &mut system,
            &mut system_cons,
            &plat,
            0,
            &mut scratch,
        )
        .unwrap();
        supervise_channel(&mut wal, &mut mic, &mut mic_cons, &plat, 0, &mut scratch).unwrap();

        assert_eq!(system.supervisor.rebuilds(), 1, "the system tap rebuilt");
        assert_eq!(mic.supervisor.rebuilds(), 1, "and so did the mic");

        let dir = wal.finalize().unwrap();
        let state = SessionState::read(&dir).unwrap();

        // Bytes, per leg, because that is where the error lives: a mono second
        // is half a stereo one, and padding the mic from the system's count
        // doubles its silence.
        let bytes = |name: &str| std::fs::metadata(dir.join(name)).unwrap().len();
        assert_eq!(
            bytes("system.pcm"),
            6 * 48_000 * 2 * 2,
            "1 s + 5 s of stereo silence"
        );
        assert_eq!(
            bytes("mic.pcm"),
            6 * 48_000 * 2,
            "1 s + 5 s of MONO silence, not the system tap's stereo"
        );

        // Therefore the acceptance criterion: the two legs cover the same
        // stretch of the meeting and end at the same moment.
        assert_eq!(state.system_frames, 6 * 48_000);
        assert_eq!(
            state.mic_frames, state.system_frames,
            "the legs must come out at equal duration"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pump_publishes_independent_health_and_consumes_only_the_requested_retry() {
        use fotw_web::recorder::{CaptureDelivery, CaptureSource};
        let root = scratch_dir("health-retry");
        let clock = ManualClock::new();
        let plat = MockPlatform::macos_taps();
        let format = TrackFormat::new(8_000, 1);
        let mut wal = SessionWal::create_with_formats(&root, format, Some(format)).unwrap();
        let (mut system, mut sys_cons, sys_activity, _) = fake_leg(
            "system",
            LegChannel::System,
            TapId::system_default(),
            format,
            &clock,
        );
        let (mut mic, mut mic_cons, _, _) = fake_leg(
            "mic",
            LegChannel::Mic,
            TapId::mic("fixture"),
            format,
            &clock,
        );
        mic.monitor = system.monitor.clone();
        let monitor = system.monitor.clone();
        let mut scratch = vec![0.0; 8_000];
        for _ in 0..700 {
            clock.advance(Duration::from_millis(100));
            sys_activity.record(800, false);
            supervise_channel(&mut wal, &mut system, &mut sys_cons, &plat, 0, &mut scratch)
                .unwrap();
            supervise_channel(&mut wal, &mut mic, &mut mic_cons, &plat, 0, &mut scratch).unwrap();
        }
        let health = monitor.snapshot().unwrap();
        assert_eq!(health.system.state, CaptureDelivery::Healthy);
        assert_eq!(health.mic.state, CaptureDelivery::Exhausted);
        assert_eq!(system.supervisor.rebuilds(), 0);
        assert_eq!(mic.supervisor.rebuilds(), 3);
        assert!(monitor.request_retry(CaptureSource::Mic));
        clock.advance(Duration::from_millis(100));
        supervise_channel(&mut wal, &mut mic, &mut mic_cons, &plat, 0, &mut scratch).unwrap();
        assert_eq!(mic.supervisor.rebuilds(), 4);
        assert_eq!(
            monitor.snapshot().unwrap().mic.state,
            CaptureDelivery::Confirming
        );
        assert_eq!(system.supervisor.rebuilds(), 0);
        assert!(!monitor.take_retry(CaptureSource::Mic));
        drop(wal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replacement_start_samples_stay_after_the_recovery_gap() {
        struct StartPcmTap {
            inner: FakeTap,
            pcm: Vec<f32>,
        }
        impl AudioTap for StartPcmTap {
            fn id(&self) -> &TapId {
                self.inner.id()
            }
            fn format(&self) -> StreamFormat {
                self.inner.format()
            }
            fn format_is_authoritative(&self) -> bool {
                self.inner.format_is_authoritative()
            }
            fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                let format = self.inner.start(sink)?;
                self.inner.emit(&self.pcm);
                Ok(format)
            }
            fn stop(&mut self) -> Result<(), TapError> {
                self.inner.stop()
            }
        }
        let root = tempfile::tempdir().unwrap();
        let clock = ManualClock::new();
        let plat = MockPlatform::macos_taps();
        let wal_format = TrackFormat::new(48_000, 2);
        let (mut meta, _old_consumer, activity, counters) = fake_leg(
            "system",
            LegChannel::System,
            TapId::system_default(),
            wal_format,
            &clock,
        );
        meta.supervisor.stop().unwrap();
        let (producer, fresh_consumer) = AudioRing::with_capacity_frames(48_000);
        let mut consumer = fresh_consumer;
        let slot = ProducerSlot::holding(producer);
        let sink_slot = slot.clone();
        let sink_activity = activity.clone();
        let mut generation = 0;
        meta.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            move || {
                let (format, pcm) = if generation == 0 {
                    (
                        StreamFormat::new(48_000, 2, SampleFormat::F32),
                        vec![0.25; 960],
                    )
                } else {
                    (
                        StreamFormat::new(16_000, 1, SampleFormat::F32),
                        vec![0.75; 160],
                    )
                };
                generation += 1;
                Ok(Box::new(StartPcmTap {
                    inner: FakeTap::new(TapId::system_default(), format),
                    pcm,
                }))
            },
            move || sink_slot.sink(sink_activity.clone(), counters.clone(), 2),
        );
        meta.slot = slot;
        meta.supervisor.start().unwrap();
        let mut wal = SessionWal::create_with_formats(root.path(), wal_format, None).unwrap();
        let mut scratch = vec![0.0; 48_000];
        supervise_channel(&mut wal, &mut meta, &mut consumer, &plat, 0, &mut scratch).unwrap();
        clock.advance(Duration::from_secs(6));
        let mut forwarded = Vec::new();
        let mut native_ranges = Vec::new();
        supervise_channel_observed(
            &mut wal,
            &mut meta,
            &mut consumer,
            &plat,
            0,
            &mut scratch,
            &mut |_, pcm, native| {
                if let Some(native) = native {
                    native_ranges.push((
                        native.generation,
                        native.accepted_start,
                        native.format.sample_rate_hz,
                        native.format.channels,
                        native.samples.len(),
                    ));
                }
                forwarded.extend_from_slice(pcm);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            native_ranges,
            [(1, 0, 48000, 2, 960)],
            "gap padding and converter tails have no invented native timing"
        );
        assert_eq!(
            (meta.generation, meta.native_samples),
            (2, 0),
            "replacement rings start a new accepted-sample lifetime"
        );
        assert_eq!(meta.converter.input_format(), (16000, 1));
        assert_eq!(
            forwarded.len(),
            960 + 6 * 48_000 * 2,
            "retired PCM and gap padding also advance the ASR feed clock"
        );
        wal.flush().unwrap();
        assert_eq!(
            consumer.slots(),
            160,
            "replacement PCM must remain separate until its new format is installed"
        );
        let bytes = std::fs::read(wal.dir().join("system.pcm")).unwrap();
        assert_eq!(
            bytes.len() / 2,
            960 + 6 * 48_000 * 2,
            "only old PCM belongs before gap padding"
        );
        assert!(bytes[960 * 2..].iter().all(|byte| *byte == 0));
        struct FixtureFeed(std::sync::Mutex<Vec<i16>>);
        impl PcmFeed for FixtureFeed {
            fn write_pcm(&self, pcm: &[i16]) {
                self.0.lock().unwrap().extend_from_slice(pcm);
            }
        }
        let feed = Arc::new(FixtureFeed(std::sync::Mutex::new(Vec::new())));
        let dir = wal.dir().to_owned();
        let (_unused_producer, mic_consumer) = AudioRing::with_capacity_frames(16);
        let stop = AtomicBool::new(true);
        let counts = pump_drain(
            wal,
            consumer,
            mic_consumer,
            StreamFormat::new(48_000, 2, SampleFormat::F32),
            None,
            SttFeeds {
                system: Some(feed.clone()),
                mic: None,
                echo_gate: None,
                ..SttFeeds::default()
            },
            PumpStop {
                capture: None,
                stopped: &stop,
                drain: GENEROUS_DRAIN,
            },
            Some(Supervision {
                plat: Arc::new(plat),
                epoch_ns: 0,
                system: meta,
                mic: None,
                interval: SUPERVISE_INTERVAL,
                last: Instant::now(),
            }),
        )
        .unwrap();
        assert_eq!(
            counts.system_samples, 960,
            "10 ms mono remains 10 ms archive stereo through the real pump"
        );
        assert_eq!(
            feed.0.lock().unwrap().len(),
            160,
            "ASR receives 10 ms at 16 kHz"
        );
        let final_bytes = std::fs::read(dir.join("system.pcm")).unwrap();
        assert_eq!(final_bytes.len(), bytes.len() + 960 * 2);
        assert_eq!(&final_bytes[..bytes.len()], &bytes);
        assert!(
            final_bytes[bytes.len()..]
                .chunks_exact(2)
                .any(|v| i16::from_le_bytes([v[0], v[1]]) > 20_000)
        );
    }

    // Exercise production startup, both rings, the pump and finalized WAL.
    #[tokio::test]
    async fn initially_unavailable_microphone_keeps_system_audio_and_its_full_gap() {
        use fotw_audio::{
            AppInfo, BoxFuture, DeviceInfo, Permission, PermissionState, PlatformCaps,
            PlatformEvent,
        };
        use std::sync::{Mutex, atomic::AtomicUsize};
        type SharedSink = Arc<Mutex<Option<Box<dyn FrameSink>>>>;
        struct FixtureTap {
            id: TapId,
            format: StreamFormat,
            sink: SharedSink,
            fail_start: bool,
            initial: Vec<f32>,
        }
        impl AudioTap for FixtureTap {
            fn id(&self) -> &TapId {
                &self.id
            }
            fn format(&self) -> StreamFormat {
                self.format
            }
            fn format_is_authoritative(&self) -> bool {
                false
            }
            fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                if !self.initial.is_empty() {
                    sink.on_frames(
                        &self.initial,
                        CaptureTimestamp::new(0, 0),
                        FrameFlags::empty(),
                    );
                }
                *self.sink.lock().unwrap() = Some(sink);
                if self.fail_start {
                    Err(TapError::platform("fixture failed start"))
                } else {
                    Ok(self.format)
                }
            }
            fn stop(&mut self) -> Result<(), TapError> {
                self.sink.lock().unwrap().take();
                Ok(())
            }
        }
        struct FixturePlatform {
            base: MockPlatform,
            system: SharedSink,
            opens: AtomicUsize,
            mode: u8,
        }
        impl AudioPlatform for FixturePlatform {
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
            fn open_system(
                &self,
                _: SystemScope,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Ok(Box::new(FixtureTap {
                    id: TapId::system_default(),
                    format: StreamFormat::new(16_000, 1, SampleFormat::F32),
                    sink: self.system.clone(),
                    fail_start: false,
                    initial: vec![],
                }))
            }
            fn open_mic(
                &self,
                _: &DeviceId,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                let n = self.opens.fetch_add(1, Ordering::SeqCst);
                if self.mode >= 2 || (n == 0 && self.mode == 0) {
                    return Err(TapError::platform("fixture missing mic"));
                }
                // A native reopen can return after the fixture finishes
                // advancing its clock; exercise that scheduling boundary.
                if self.mode == 0 && n > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                Ok(Box::new(FixtureTap {
                    id: TapId::mic("default"),
                    format: StreamFormat::new(48_000, 2, SampleFormat::F32),
                    sink: Arc::default(),
                    fail_start: n == 0,
                    initial: vec![if n == 0 { -0.9 } else { 0.75 }; 960],
                }))
            }
        }
        for mode in [0, 1, 2, 3] {
            let root = tempfile::tempdir().unwrap();
            let clock = ManualClock::new();
            let platform = Arc::new(FixturePlatform {
                base: MockPlatform::macos_taps(),
                system: Arc::default(),
                opens: AtomicUsize::new(0),
                mode,
            });
            let control = SessionControl::new();
            let driver = async {
                while !control.ready.is_ready() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let initial_state = control.capture_health.snapshot().unwrap().mic.state;
                let ticks = match mode {
                    2 => 500,
                    3 => 20,
                    _ => 160,
                };
                for _ in 0..ticks {
                    clock.advance(Duration::from_millis(100));
                    platform.system.lock().unwrap().as_mut().unwrap().on_frames(
                        &vec![0.25; 1600],
                        CaptureTimestamp::new(clock.now_ns(), 0),
                        FrameFlags::empty(),
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let path = root
                    .path()
                    .join(control.ready.session_id().unwrap())
                    .join("mic.pcm");
                let expected = match mode {
                    2 => fotw_web::recorder::CaptureDelivery::Exhausted,
                    3 => fotw_web::recorder::CaptureDelivery::Recovering,
                    _ => fotw_web::recorder::CaptureDelivery::Confirming,
                };
                // Reopen and pump delivery are real background work. Observe
                // their result with the fixture clock frozen, not a guessed
                // scheduler delay. Keep every original WAL/format assertion.
                let settled = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let state = control.capture_health.snapshot().unwrap().mic.state;
                        if state == expected && std::fs::metadata(&path).is_ok_and(|m| m.len() > 0)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
                let persisted_before_stop = std::fs::metadata(path).unwrap().len() > 0;
                let final_state = control.capture_health.snapshot().unwrap().mic.state;
                control.stop.stop();
                settled.expect("pump must publish recovery and persist the gap before Stop");
                (
                    ticks * 1600,
                    initial_state,
                    final_state,
                    persisted_before_stop,
                )
            };
            let (outcome, (expected_system, initial_state, final_state, persisted_before_stop)) =
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(
                        run_supervised(
                            root.path(),
                            platform.clone(),
                            clock.clone(),
                            Transcription::Disabled,
                            Duration::from_secs(60),
                            control.clone()
                        ),
                        driver
                    )
                })
                .await
                .expect("fixture recording must finish");
            let outcome = outcome.unwrap();
            assert_eq!(
                initial_state,
                fotw_web::recorder::CaptureDelivery::Recovering
            );
            assert_eq!(
                final_state,
                match mode {
                    2 => fotw_web::recorder::CaptureDelivery::Exhausted,
                    3 => fotw_web::recorder::CaptureDelivery::Recovering,
                    _ => fotw_web::recorder::CaptureDelivery::Confirming,
                }
            );
            assert!(
                persisted_before_stop,
                "missing audio must be persisted before Stop"
            );
            assert_eq!(
                outcome.mic_buffers.unwrap().total,
                if mode >= 2 { 0 } else { 1 },
                "discarded failed-start samples must not count as captured audio"
            );
            assert_eq!(
                outcome.system_samples, expected_system,
                "healthy source must keep every fixture sample"
            );
            let system = std::fs::read(outcome.dir.join("system.pcm")).unwrap();
            assert!(
                system
                    .chunks_exact(2)
                    .all(|v| i16::from_le_bytes([v[0], v[1]]) > 7000)
            );
            let mic = std::fs::read(outcome.dir.join("mic.pcm"))
                .expect("an initially missing microphone must retain its archive track");
            let manifest: serde_json::Value =
                serde_json::from_slice(&std::fs::read(outcome.dir.join("manifest.json")).unwrap())
                    .unwrap();
            let gaps = manifest["gaps"].as_array().unwrap();
            let gap = gaps
                .iter()
                .find(|g| {
                    g["reason"]
                        .as_str()
                        .unwrap_or("")
                        .contains("initially-unavailable")
                })
                .expect("startup outage must be explicit");
            assert_eq!(gap["start_ms"], 0);
            assert_eq!(
                gaps.len(),
                1,
                "incremental padding must not grow the manifest every poll"
            );
            let end_ms = gap["end_ms"].as_u64().unwrap();
            let pad_samples = end_ms as usize * 16;
            assert!(
                mic[..pad_samples * 2].iter().all(|v| *v == 0),
                "failed-start PCM must not leak before padding"
            );
            if mode >= 2 {
                assert_eq!(end_ms, if mode == 2 { 50_000 } else { 2000 });
                assert_eq!(mic.len(), pad_samples * 2);
                assert_eq!(
                    platform.opens.load(Ordering::SeqCst),
                    if mode == 2 { 3 } else { 1 }
                );
            } else {
                assert!((15_000..=16_000).contains(&end_ms));
                assert_eq!(
                    mic.len(),
                    (pad_samples + 160) * 2,
                    "48 kHz stereo recovery must become 10 ms at the reserved 16 kHz mono archive format"
                );
                assert!(
                    mic[pad_samples * 2..]
                        .chunks_exact(2)
                        .any(|v| i16::from_le_bytes([v[0], v[1]]) > 20_000)
                );
                assert_eq!(platform.opens.load(Ordering::SeqCst), 2);
            }
            assert_eq!(outcome.mic_samples as usize * 2, mic.len());
        }
    }

    /// #93 at the daemon's supervised session level, through `run_supervised`
    /// itself: whichever ring overruns, the outcome's per-leg fields and the
    /// degradation entries name that leg and never the other. Different sizes
    /// on each leg, so a loss booked on the wrong leg cannot pass.
    #[tokio::test]
    async fn a_supervised_overrun_is_reported_on_the_leg_that_overran() {
        use fotw_audio::{
            AppInfo, BoxFuture, DeviceInfo, Permission, PermissionState, PlatformCaps,
            PlatformEvent,
        };
        // Larger than the session's ring, so the supervised sink rejects the
        // whole callback and the loss is exact.
        const SYSTEM_BURST: usize = RING_SAMPLES + 48_000 * 2 * 3;
        const MIC_BURST: usize = RING_SAMPLES + 48_000 * 2 * 2;
        struct BurstTap {
            id: TapId,
            burst: usize,
        }
        impl AudioTap for BurstTap {
            fn id(&self) -> &TapId {
                &self.id
            }
            fn format(&self) -> StreamFormat {
                StreamFormat::new(48_000, 2, SampleFormat::F32)
            }
            fn format_is_authoritative(&self) -> bool {
                false
            }
            fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                if self.burst > 0 {
                    sink.on_frames(
                        &vec![0.25; self.burst],
                        CaptureTimestamp::new(0, 0),
                        FrameFlags::empty(),
                    );
                }
                // Audible audio that fits, so neither leg reports itself silent.
                sink.on_frames(
                    &[0.25; 960],
                    CaptureTimestamp::new((self.burst / 2) as u64, 0),
                    FrameFlags::empty(),
                );
                Ok(self.format())
            }
            fn stop(&mut self) -> Result<(), TapError> {
                Ok(())
            }
        }
        struct BurstPlatform {
            base: MockPlatform,
            system_burst: usize,
            mic_burst: usize,
        }
        impl AudioPlatform for BurstPlatform {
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
            fn open_system(
                &self,
                _: SystemScope,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Ok(Box::new(BurstTap {
                    id: TapId::system_default(),
                    burst: self.system_burst,
                }))
            }
            fn open_mic(
                &self,
                _: &DeviceId,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Ok(Box::new(BurstTap {
                    id: TapId::mic("default"),
                    burst: self.mic_burst,
                }))
            }
        }

        for (case, system_burst, mic_burst) in [
            ("mic only", 0, MIC_BURST),
            ("system only", SYSTEM_BURST, 0),
            ("both", SYSTEM_BURST, MIC_BURST),
        ] {
            let root = tempfile::tempdir().unwrap();
            // Never advanced, so no watchdog stall and no rebuild.
            let clock = ManualClock::new();
            let control = SessionControl::new();
            let driver = async {
                while !control.ready.is_ready() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                control.stop.stop();
            };
            let platform = Arc::new(BurstPlatform {
                base: MockPlatform::macos_taps(),
                system_burst,
                mic_burst,
            });
            let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    run_supervised(
                        root.path(),
                        platform,
                        clock.clone(),
                        Transcription::Disabled,
                        Duration::from_secs(60),
                        control.clone()
                    ),
                    driver
                )
            })
            .await
            .expect("fixture recording must finish");
            let outcome = outcome.unwrap();

            assert_eq!(
                (outcome.system_dropped_samples, outcome.mic_dropped_samples),
                (system_burst as u64, mic_burst as u64),
                "{case}: each ring's loss belongs to its own leg"
            );
            assert_eq!(
                outcome.dropped_samples(),
                (system_burst + mic_burst) as u64,
                "{case}: the combined total"
            );
            let losses: Vec<&String> = outcome
                .stt_errors
                .iter()
                .filter(|e| e.contains("dropped at a full ring"))
                .collect();
            let mut expected = Vec::new();
            if system_burst > 0 {
                expected.push(format!(
                    "capture (system): {system_burst} samples were dropped at a full ring"
                ));
            }
            if mic_burst > 0 {
                expected.push(format!(
                    "capture (mic): {mic_burst} samples were dropped at a full ring"
                ));
            }
            assert_eq!(
                losses.len(),
                expected.len(),
                "{case}: one entry per leg that lost audio: {:?}",
                outcome.stt_errors
            );
            for (entry, prefix) in losses.iter().zip(&expected) {
                assert!(
                    entry.starts_with(prefix.as_str()),
                    "{case}: expected an entry starting {prefix:?}, got {entry:?}"
                );
            }
            if system_burst == 0 {
                assert!(
                    !outcome
                        .stt_errors
                        .iter()
                        .any(|e| e.starts_with("capture (system):")),
                    "{case}: the system leg lost nothing and must not be blamed: {:?}",
                    outcome.stt_errors
                );
            }
        }
    }

    /// #93's abandoned tail through `run_supervised` itself, with a different
    /// tail on each leg so a reversed attribution cannot pass.
    ///
    /// Deterministic without sleeps or a production hook. The session's
    /// injected clock is read on the pump thread only inside the supervisors'
    /// poll, so a gate on it parks the pump there. While it is parked the test
    /// fills each ring by a known amount and stops the session. The driver and
    /// `run_supervised` share one task under `tokio::join!`, and
    /// `run_supervised` sets the pump's stop latch right after it records the
    /// stop time with no await in between. So once the driver sees the stop
    /// time, the latch is set. Only then does the gate open: the pump drains one
    /// pass, sees the latch, and with a zero drain deadline abandons what the
    /// rings still hold.
    #[tokio::test]
    async fn a_supervised_drain_deadline_reports_each_legs_own_abandoned_tail() {
        use fotw_audio::{
            AppInfo, BoxFuture, DeviceInfo, Permission, PermissionState, PlatformCaps,
            PlatformEvent,
        };
        use std::sync::{Condvar, Mutex};
        type SharedSink = Arc<Mutex<Option<Box<dyn FrameSink>>>>;
        // Under the ring's capacity so nothing is dropped, more than the pump
        // drains in the passes it gets, and different on each leg.
        const SYSTEM_FILL: usize = 48_000 * 2 * 3;
        const MIC_FILL: usize = 48_000 * 2 * 5;

        /// The fixture clock, plus a gate that parks every thread but the
        /// test's own on its next read while armed.
        #[derive(Default)]
        struct GateState {
            armed_except: Option<std::thread::ThreadId>,
            parked: bool,
        }
        struct GateClock {
            inner: Arc<ManualClock>,
            state: Mutex<GateState>,
            changed: Condvar,
        }
        impl Clock for GateClock {
            fn now_ns(&self) -> u64 {
                let mut state = self.state.lock().unwrap();
                while state
                    .armed_except
                    .is_some_and(|test| test != std::thread::current().id())
                {
                    state.parked = true;
                    self.changed.notify_all();
                    state = self.changed.wait(state).unwrap();
                }
                drop(state);
                self.inner.now_ns()
            }
        }

        /// A tap that hands its sink to the test and delivers nothing itself.
        struct HeldTap {
            id: TapId,
            sink: SharedSink,
        }
        impl AudioTap for HeldTap {
            fn id(&self) -> &TapId {
                &self.id
            }
            fn format(&self) -> StreamFormat {
                StreamFormat::new(48_000, 2, SampleFormat::F32)
            }
            fn format_is_authoritative(&self) -> bool {
                false
            }
            fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                *self.sink.lock().unwrap() = Some(sink);
                Ok(self.format())
            }
            fn stop(&mut self) -> Result<(), TapError> {
                Ok(())
            }
        }
        struct HeldPlatform {
            base: MockPlatform,
            system: SharedSink,
            mic: SharedSink,
        }
        impl AudioPlatform for HeldPlatform {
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
            fn open_system(
                &self,
                _: SystemScope,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Ok(Box::new(HeldTap {
                    id: TapId::system_default(),
                    sink: self.system.clone(),
                }))
            }
            fn open_mic(
                &self,
                _: &DeviceId,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Ok(Box::new(HeldTap {
                    id: TapId::mic("default"),
                    sink: self.mic.clone(),
                }))
            }
        }

        let root = tempfile::tempdir().unwrap();
        // The inner clock is never advanced, so no watchdog stall and no rebuild.
        let clock = Arc::new(GateClock {
            inner: ManualClock::new(),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let platform = Arc::new(HeldPlatform {
            base: MockPlatform::macos_taps(),
            system: Arc::default(),
            mic: Arc::default(),
        });
        let mut control = SessionControl::new();
        control.deadlines = FinishDeadlines {
            drain: Duration::ZERO,
            ..FinishDeadlines::default()
        };
        let driver = async {
            while !control.ready.is_ready() {
                tokio::task::yield_now().await;
            }
            // Park the pump at its next supervisor poll.
            {
                let mut state = clock.state.lock().unwrap();
                state.armed_except = Some(std::thread::current().id());
                let (state, timeout) = clock
                    .changed
                    .wait_timeout_while(state, Duration::from_secs(10), |s| !s.parked)
                    .unwrap();
                assert!(!timeout.timed_out(), "the pump never reached its poll");
                drop(state);
            }
            for (sink, fill) in [(&platform.system, SYSTEM_FILL), (&platform.mic, MIC_FILL)] {
                sink.lock().unwrap().as_mut().unwrap().on_frames(
                    &vec![0.25; fill],
                    CaptureTimestamp::new(0, 0),
                    FrameFlags::empty(),
                );
            }
            control.stop.stop();
            while control.ready.capture_ended_at_ms().is_none() {
                tokio::task::yield_now().await;
            }
            // The latch is set (see above): let the pump go.
            clock.state.lock().unwrap().armed_except = None;
            clock.changed.notify_all();
        };
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                run_supervised(
                    root.path(),
                    platform.clone(),
                    clock.clone(),
                    Transcription::Disabled,
                    Duration::from_secs(60),
                    control.clone()
                ),
                driver
            )
        })
        .await
        .expect("fixture recording must finish");
        let outcome = outcome.unwrap();

        // Whatever each leg's ring did not reach the WAL is its abandoned tail.
        let system_tail = SYSTEM_FILL as u64 - outcome.system_samples;
        let mic_tail = MIC_FILL as u64 - outcome.mic_samples;
        assert!(
            system_tail > 0 && mic_tail > 0 && system_tail != mic_tail,
            "the fixture must leave a different tail on each leg: system \
             {system_tail}, mic {mic_tail}"
        );
        let tails: Vec<&String> = outcome
            .stt_errors
            .iter()
            .filter(|e| e.contains("drain deadline expired"))
            .collect();
        assert_eq!(
            tails,
            [
                &format!(
                    "capture (system): {system_tail} samples were still in the ring when \
                     the 0ns drain deadline expired — the tap kept delivering after it \
                     was stopped, so the last moments of this meeting are missing"
                ),
                &format!(
                    "capture (mic): {mic_tail} samples were still in the ring when the \
                     0ns drain deadline expired — the tap kept delivering after it was \
                     stopped, so the last moments of this meeting are missing"
                ),
            ],
            "each leg's own tail, named and counted: {:?}",
            outcome.stt_errors
        );
        assert_eq!(outcome.dropped_samples(), 0, "a tail is not a ring drop");
        let state = SessionState::read(&outcome.dir).unwrap();
        assert!(state.manifest.ended_at_ms.is_some());
        assert!(
            state.manifest.gaps.is_empty(),
            "a drain deadline has no measured outage interval"
        );
    }

    #[test]
    fn invalid_capture_does_not_strand_the_recording() {
        for (name, pcm, expected) in [
            (
                "nonfinite",
                vec![0.25, f32::NAN, f32::INFINITY, -0.25],
                vec![8191i16, 0, 0, -8191],
            ),
            ("partial", vec![0.25, -0.25, 0.75], vec![8191i16, -8191]),
        ] {
            for retired in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let clock = ManualClock::new();
                let archive = TrackFormat::new(48_000, 2);
                let (mut meta, _, _, _) = fake_leg(
                    "system",
                    LegChannel::System,
                    TapId::system_default(),
                    archive,
                    &clock,
                );
                let (mut producer, mut consumer) = AudioRing::with_capacity_frames(16);
                producer.push_block(&pcm);
                let (_, mic) = AudioRing::with_capacity_frames(16);
                let mut wal = SessionWal::create_with_formats(root.path(), archive, None).unwrap();
                let dir = wal.dir().to_owned();
                if retired {
                    let plat = MockPlatform::macos_taps();
                    let mut scratch = vec![0.0; 48_000];
                    supervise_channel(&mut wal, &mut meta, &mut consumer, &plat, 0, &mut scratch)
                        .unwrap();
                    clock.advance(Duration::from_secs(6));
                    supervise_channel(&mut wal, &mut meta, &mut consumer, &plat, 0, &mut scratch)
                        .unwrap();
                }
                let stopped = AtomicBool::new(true);
                let counts = pump_drain(
                    wal,
                    consumer,
                    mic,
                    StreamFormat::new(48_000, 2, SampleFormat::F32),
                    None,
                    SttFeeds {
                        system: None,
                        mic: None,
                        echo_gate: None,
                        ..SttFeeds::default()
                    },
                    PumpStop {
                        capture: None,
                        stopped: &stopped,
                        drain: GENEROUS_DRAIN,
                    },
                    Some(Supervision {
                        plat: Arc::new(MockPlatform::macos_taps()),
                        epoch_ns: 0,
                        system: meta,
                        mic: None,
                        interval: SUPERVISE_INTERVAL,
                        last: Instant::now(),
                    }),
                )
                .unwrap_or_else(|error| panic!("{name} must preserve the recording: {error}"));
                assert_eq!(
                    counts.system_samples,
                    if retired { 0 } else { expected.len() as u64 }
                );
                assert_eq!(counts.archive_warnings.len(), 1, "degradation is reported");
                assert!(counts.archive_warnings[0].contains(if name == "nonfinite" {
                    "2 non-finite capture samples"
                } else {
                    "1 samples discarded"
                }));
                let manifest: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap())
                        .unwrap();
                assert!(manifest["ended_at_ms"].is_number(), "{name} must finalize");
                let samples: Vec<_> = std::fs::read(dir.join("system.pcm"))
                    .unwrap()
                    .chunks_exact(2)
                    .map(|x| i16::from_le_bytes([x[0], x[1]]))
                    .collect();
                assert_eq!(
                    &samples[..expected.len()],
                    &expected,
                    "{name} retains good audio"
                );
                assert_eq!(
                    samples.len(),
                    expected.len() + if retired { 6 * 48_000 * 2 } else { 0 }
                );
                assert!(samples[expected.len()..].iter().all(|sample| *sample == 0));
            }
        }
    }

    /// Ring capacity for the loss fixtures below, in interleaved samples.
    const LOSS_RING: usize = 4_096;
    /// What each leg's overrun loses: [system, mic]. Different, so a count on
    /// the wrong leg cannot pass for the right one.
    const LOSS: LegSamples = LegSamples {
        system: 6_000,
        mic: 8_000,
    };

    /// A ring holding `real` samples, after which a callback of `lost` samples
    /// arrives that does not fit. Capture admission takes whole callbacks or
    /// none, so exactly `lost` samples are dropped.
    fn overrun_ring(real: usize, lost: u64) -> RingConsumer {
        let (mut producer, consumer) = AudioRing::with_capacity_frames(LOSS_RING);
        if real > 0 {
            assert_eq!(producer.push_complete_block(&vec![0.25; real]), real);
        }
        if lost > 0 {
            assert_eq!(producer.push_complete_block(&vec![0.25; lost as usize]), 0);
        }
        assert_eq!(consumer.dropped_frames(), lost);
        consumer
    }

    /// Both legs, already stopped, through the unsupervised pump or the
    /// supervised one: the two entry points the two recording paths use.
    fn drain_overruns(lost: LegSamples, real: usize, supervised: bool) -> PumpCounts {
        let root = tempfile::tempdir().unwrap();
        let archive = TrackFormat::new(48_000, 2);
        let stream = StreamFormat::new(48_000, 2, SampleFormat::F32);
        let wal = SessionWal::create_with_formats(root.path(), archive, Some(archive)).unwrap();
        let supervision = supervised.then(|| {
            let clock = ManualClock::new();
            let (system, _, _, _) = fake_leg(
                "system",
                LegChannel::System,
                TapId::system_default(),
                archive,
                &clock,
            );
            let (mic, _, _, _) = fake_leg(
                "mic",
                LegChannel::Mic,
                TapId::mic("default"),
                archive,
                &clock,
            );
            Supervision {
                plat: Arc::new(MockPlatform::macos_taps()),
                epoch_ns: 0,
                system,
                mic: Some(mic),
                interval: SUPERVISE_INTERVAL,
                last: Instant::now(),
            }
        });
        let stopped = AtomicBool::new(true);
        pump_drain(
            wal,
            overrun_ring(real, lost.system),
            overrun_ring(real, lost.mic),
            stream,
            Some(stream),
            SttFeeds {
                system: None,
                mic: None,
                echo_gate: None,
                ..SttFeeds::default()
            },
            PumpStop {
                capture: None,
                stopped: &stopped,
                drain: GENEROUS_DRAIN,
            },
            supervision,
        )
        .expect("the pump drains cleanly")
    }

    /// The pump used to sum both rings' drops, so a mic overrun and a system
    /// overrun produced the same number and the same warning (#93). Each leg
    /// now keeps its own count, on both pump paths, and they agree.
    #[test]
    fn ring_drops_stay_on_the_leg_that_overran_on_both_pump_paths() {
        for (case, lost) in [
            (
                "mic only",
                LegSamples {
                    system: 0,
                    mic: LOSS.mic,
                },
            ),
            (
                "system only",
                LegSamples {
                    system: LOSS.system,
                    mic: 0,
                },
            ),
            ("both", LOSS),
            ("neither", LegSamples::default()),
        ] {
            let unsupervised = drain_overruns(lost, 960, false);
            let supervised = drain_overruns(lost, 960, true);
            for (path, counts) in [("unsupervised", &unsupervised), ("supervised", &supervised)] {
                assert_eq!(
                    counts.ring_losses.dropped, lost,
                    "{case}, {path}: each leg reports its own ring's drops"
                );
                assert_eq!(
                    counts.ring_losses.abandoned,
                    LegSamples::default(),
                    "{case}, {path}: a drop is not an abandoned tail"
                );
                assert_eq!(
                    (counts.system_samples, counts.mic_samples),
                    (960, 960),
                    "{case}, {path}: the audio that fit is still written"
                );
            }
        }
    }

    /// A rebuild retires a leg's ring and hands the pump a new one. The old
    /// ring's drops are carried on the leg it belonged to, not on whichever
    /// leg the pump happens to sum them into (#93).
    #[test]
    fn a_retired_rings_drops_stay_with_its_own_leg() {
        for (index, channel) in [(0usize, LegChannel::System), (1, LegChannel::Mic)] {
            let root = tempfile::tempdir().unwrap();
            let clock = ManualClock::new();
            let plat = MockPlatform::macos_taps();
            let mut scratch = vec![0.0; 48_000];
            let archive = TrackFormat::new(48_000, 2);
            let stream = StreamFormat::new(48_000, 2, SampleFormat::F32);
            let mut wal =
                SessionWal::create_with_formats(root.path(), archive, Some(archive)).unwrap();
            let (mut system, _, _, _) = fake_leg(
                "system",
                LegChannel::System,
                TapId::system_default(),
                archive,
                &clock,
            );
            let (mut mic, _, _, _) = fake_leg(
                "mic",
                LegChannel::Mic,
                TapId::mic("default"),
                archive,
                &clock,
            );
            let expected = if channel == LegChannel::System {
                LegSamples {
                    system: LOSS.system,
                    mic: 0,
                }
            } else {
                LegSamples {
                    system: 0,
                    mic: LOSS.mic,
                }
            };
            let mut retiring = overrun_ring(0, expected.system + expected.mic);
            let meta = if channel == LegChannel::System {
                &mut system
            } else {
                &mut mic
            };
            // Six seconds without a buffer: the leg's tap is rebuilt and the
            // overrun ring retired, as in `invalid_capture_does_not_strand_the_recording`.
            supervise_channel(&mut wal, meta, &mut retiring, &plat, 0, &mut scratch).unwrap();
            clock.advance(Duration::from_secs(6));
            supervise_channel(&mut wal, meta, &mut retiring, &plat, 0, &mut scratch).unwrap();
            assert_eq!(meta.supervisor.rebuilds(), 1, "the leg was rebuilt");
            assert_eq!(
                retiring.dropped_frames(),
                0,
                "the pump now holds a new ring"
            );

            let (_, other) = AudioRing::with_capacity_frames(LOSS_RING);
            let (sys_cons, mic_cons) = if channel == LegChannel::System {
                (retiring, other)
            } else {
                (other, retiring)
            };
            let stopped = AtomicBool::new(true);
            let counts = pump_drain(
                wal,
                sys_cons,
                mic_cons,
                stream,
                Some(stream),
                SttFeeds {
                    system: None,
                    mic: None,
                    echo_gate: None,
                    ..SttFeeds::default()
                },
                PumpStop {
                    capture: None,
                    stopped: &stopped,
                    drain: GENEROUS_DRAIN,
                },
                Some(Supervision {
                    plat: Arc::new(MockPlatform::macos_taps()),
                    epoch_ns: 0,
                    system,
                    mic: Some(mic),
                    interval: SUPERVISE_INTERVAL,
                    last: Instant::now(),
                }),
            )
            .unwrap();
            assert_eq!(
                counts.ring_losses.dropped, expected,
                "leg {index}: the retired ring's drops belong to its own leg"
            );
        }
    }

    /// A leg rebuilt twice keeps every retired ring's drops, plus its live
    /// ring's, and the other leg stays at zero. Overwriting instead of adding
    /// on each rebuild would keep only the last retired generation.
    #[test]
    fn repeated_rebuilds_of_one_leg_keep_every_retired_rings_drops() {
        for channel in [LegChannel::System, LegChannel::Mic] {
            let root = tempfile::tempdir().unwrap();
            let clock = ManualClock::new();
            let plat = MockPlatform::macos_taps();
            let mut scratch = vec![0.0; 48_000];
            let archive = TrackFormat::new(48_000, 2);
            let stream = StreamFormat::new(48_000, 2, SampleFormat::F32);
            let mut wal =
                SessionWal::create_with_formats(root.path(), archive, Some(archive)).unwrap();
            let (mut system, _, _, _) = fake_leg(
                "system",
                LegChannel::System,
                TapId::system_default(),
                archive,
                &clock,
            );
            let (mut mic, _, _, _) = fake_leg(
                "mic",
                LegChannel::Mic,
                TapId::mic("default"),
                archive,
                &clock,
            );
            let meta = if channel == LegChannel::System {
                &mut system
            } else {
                &mut mic
            };
            // Generation 1 loses 5000 and generation 2 loses 6000 before each
            // is retired by a starvation rebuild; the live ring then loses 7000.
            let mut ring = overrun_ring(0, 5_000);
            for (lost, generation) in [(5_000u64, 1u32), (6_000, 2)] {
                if generation == 2 {
                    ring = overrun_ring(0, lost);
                }
                supervise_channel(&mut wal, meta, &mut ring, &plat, 0, &mut scratch).unwrap();
                let mut polls = 0;
                while meta.supervisor.rebuilds() < generation && polls < 400 {
                    clock.advance(Duration::from_secs(1));
                    supervise_channel(&mut wal, meta, &mut ring, &plat, 0, &mut scratch).unwrap();
                    polls += 1;
                }
                assert_eq!(
                    meta.supervisor.rebuilds(),
                    generation,
                    "rebuild {generation}"
                );
            }
            let (_, other) = AudioRing::with_capacity_frames(LOSS_RING);
            let live = overrun_ring(0, 7_000);
            let (sys_cons, mic_cons) = if channel == LegChannel::System {
                (live, other)
            } else {
                (other, live)
            };
            let stopped = AtomicBool::new(true);
            let counts = pump_drain(
                wal,
                sys_cons,
                mic_cons,
                stream,
                Some(stream),
                SttFeeds {
                    system: None,
                    mic: None,
                    echo_gate: None,
                    ..SttFeeds::default()
                },
                PumpStop {
                    capture: None,
                    stopped: &stopped,
                    drain: GENEROUS_DRAIN,
                },
                Some(Supervision {
                    plat: Arc::new(MockPlatform::macos_taps()),
                    epoch_ns: 0,
                    system,
                    mic: Some(mic),
                    interval: SUPERVISE_INTERVAL,
                    last: Instant::now(),
                }),
            )
            .unwrap();
            let (expected, leg) = if channel == LegChannel::System {
                (
                    LegSamples {
                        system: 18_000,
                        mic: 0,
                    },
                    "system",
                )
            } else {
                (
                    LegSamples {
                        system: 0,
                        mic: 18_000,
                    },
                    "mic",
                )
            };
            assert_eq!(
                counts.ring_losses.dropped, expected,
                "{leg}: both retired generations and the live ring, on this leg only"
            );
        }
    }

    #[test]
    fn capture_overflow_never_leaves_a_partial_interleaved_frame() {
        for supervised in [false, true] {
            let (producer, mut consumer) = AudioRing::with_capacity_frames(5);
            let counters = LegCounters::default();
            let mut sink: Box<dyn FrameSink> = if supervised {
                ProducerSlot::holding(producer).sink(Arc::new(ActivityCounters::new()), counters, 2)
            } else {
                Box::new(RingSink { producer, counters })
            };
            sink.on_frames(
                &[1.0, -1.0, 2.0, -2.0],
                CaptureTimestamp::new(0, 0),
                FrameFlags::empty(),
            );
            sink.on_frames(
                &[3.0, -3.0, 4.0, -4.0],
                CaptureTimestamp::new(2, 1),
                FrameFlags::empty(),
            );
            let mut scratch = [0.0; 8];
            assert_eq!(
                consumer.pop_into(&mut scratch),
                4,
                "supervised={supervised}: do not append a half frame"
            );
            assert_eq!(&scratch[..4], &[1.0, -1.0, 2.0, -2.0]);
            assert_eq!(consumer.dropped_frames(), 4);
            let clock = consumer
                .capture_observation()
                .expect("capture timing survives overflow");
            assert_eq!(
                (
                    clock.sample_start,
                    clock.sample_count,
                    clock.dropped_samples
                ),
                (4, 0, 4)
            );
            assert_eq!((clock.device_frames, clock.host_ns), (2, 1));
            sink.on_frames(
                &[5.0, -5.0],
                CaptureTimestamp::new(4, 2),
                FrameFlags::empty(),
            );
            assert_eq!(consumer.pop_into(&mut scratch), 2);
            assert_eq!(&scratch[..2], &[5.0, -5.0]);
            let clock = consumer.capture_observation().unwrap();
            assert_eq!(
                (
                    clock.sample_start,
                    clock.sample_count,
                    clock.dropped_samples
                ),
                (4, 2, 4)
            );
            assert_eq!((clock.device_frames, clock.host_ns), (4, 2));
        }
    }

    /// The daemon-specific requirement the CLI path has no equivalent of: the
    /// supervised sink feeds *both* counter sets. The watchdog reads
    /// [`ActivityCounters`] to decide the tap is alive; the session reads
    /// [`LegCounters`] for degradation (#79/#81) and leg anchoring (#86). A sink
    /// that fed only the first would leave #79/#86 blind to a rebuilt tap's
    /// audio — recording it, but reporting the meeting as dead.
    #[test]
    fn the_supervised_sink_feeds_both_the_watchdog_and_the_session_counters() {
        let (producer, _consumer) = AudioRing::with_capacity_frames(48_000);
        let slot = ProducerSlot::holding(producer);
        let activity = Arc::new(ActivityCounters::new());
        let counters = LegCounters::default();
        let mut sink = slot.sink(Arc::clone(&activity), counters.clone(), 2);

        // One stereo buffer of audible audio, stamped at a known host time.
        sink.on_frames(
            &vec![0.5f32; 2 * 480],
            CaptureTimestamp::new(0, 123_456),
            FrameFlags::default(),
        );

        let watchdog = activity.snapshot();
        assert_eq!(watchdog.buffers, 1, "the watchdog saw one buffer");
        assert_eq!(watchdog.frames, 480, "and 480 stereo frames");
        assert_eq!(watchdog.silent_buffers, 0, "which were not silent");

        let session = counters.snapshot();
        assert_eq!(session.total, 1, "the session saw the same buffer");
        assert_eq!(session.silent, 0);
        assert_eq!(
            counters.t0_ns(),
            Some(123_456),
            "and captured this leg's t0 for anchoring (#86)"
        );
    }
}

#[cfg(test)]
mod local_collector_shutdown_tests {
    use super::*;

    #[test]
    fn abandoned_pump_closes_both_stalled_streams_and_cancels_collectors() {
        // Never drive this runtime. Neither socket can connect or acknowledge
        // a flush, exactly the case that needs a bounded fallback.
        let stalled = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let legs = {
            let _entered = stalled.enter();
            [Source::System, Source::Mic].map(|source| {
                let config =
                    DeepgramStreamConfig::new("fixture", DeepgramConfig::new("fixture", source));
                let (socket, events) = DeepgramStream::open(config);
                (LegStream::Deepgram(socket), events)
            })
        };
        let [(system, sys_events), (mic, mic_events)] = legs;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_pump, counts) = tokio::sync::oneshot::channel();
            let collectors = [sys_events, mic_events].map(|events| {
                spawn_leg_collector(
                    "fixture",
                    events,
                    Arc::default(),
                    SttErrors::default(),
                    SegmentTap::default(),
                    crate::speech_status::SpeechMonitor::default(),
                )
            });
            let ready = ReadySignal::new();
            let result = join_pump(
                counts,
                Duration::ZERO,
                Path::new("fixture"),
                &ready,
                [Some(&system), Some(&mic)],
                collectors.each_ref().map(Some),
            )
            .await;
            assert!(result.is_err());
            assert!(ready.save_failure().unwrap().contains("disk"));
            for leg in [system, mic] {
                assert!(matches!(leg, LegStream::Deepgram(socket) if socket.is_closed()));
            }
            for collector in collectors {
                assert!(
                    tokio::time::timeout(Duration::from_secs(1), collector)
                        .await
                        .unwrap()
                        .unwrap_err()
                        .is_cancelled()
                );
            }
        });
    }

    #[tokio::test]
    async fn closed_event_finishes_collector_even_if_model_still_owns_sender() {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut task = spawn_leg_collector(
            "fixture",
            receiver,
            sink,
            SttErrors::default(),
            SegmentTap::default(),
            crate::speech_status::SpeechMonitor::default(),
        );
        sender
            .send(StreamEvent::State(fotw_stt::StreamState::Closed))
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_millis(100), &mut task)
            .await
            .is_ok();
        task.abort();
        assert!(
            completed,
            "stalled inference sender must not hold a closed session collector alive"
        );
    }

    fn caption(utterance: u64, start_ms: u64, end_ms: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("caption-system-1-{utterance}"),
            session_id: "s".into(),
            source: Source::System,
            speaker: None,
            text: text.into(),
            start_ms,
            end_ms,
            words: Vec::new(),
            confidence: None,
            language: None,
            is_final: false,
            revision: 0,
            provider: crate::captions::PROVIDER.into(),
            model: "captions".into(),
            timestamp_source: fotw_stt::TimestampSource::Estimated,
        }
    }

    #[tokio::test]
    async fn a_caption_arriving_after_the_final_text_it_covers_is_not_shown_again() {
        // #245 review: the caption engine commits ~640 ms after an utterance
        // ends, the final engine ~190 ms after; its late caption must not
        // bring back a grey row the final text already replaced.
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let tapped = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = tapped.clone();
        let task = spawn_leg_collector(
            "system",
            receiver,
            Arc::default(),
            SttErrors::default(),
            SegmentTap::new(move |seg, kind| seen.lock().unwrap().push((seg.text.clone(), kind))),
            crate::speech_status::SpeechMonitor::default(),
        );
        let mut final_text = caption(0, 1_000, 3_000, "Hello there.");
        final_text.is_final = true;
        final_text.provider = "parakeet-unified".into();
        sender
            .send(StreamEvent::Partial(caption(1, 1_000, 2_000, "hello")))
            .unwrap();
        sender.send(StreamEvent::Final(final_text)).unwrap();
        sender
            .send(StreamEvent::Partial(caption(
                1,
                1_000,
                3_000,
                "hello there",
            )))
            .unwrap();
        sender
            .send(StreamEvent::Partial(caption(2, 3_200, 3_600, "how")))
            .unwrap();
        sender
            .send(StreamEvent::State(fotw_stt::StreamState::Closed))
            .unwrap();
        task.await.unwrap();
        let texts: Vec<_> = tapped
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        assert_eq!(
            texts,
            ["hello", "Hello there.", "how"],
            "the late caption is dropped, the next kept"
        );
    }
}

#[cfg(test)]
mod capture_admission_tests {
    use super::*;
    #[test]
    fn stop_before_capture_admission_prevents_all_setup() {
        let control = SessionControl::new();
        assert!(!control.ready.request_stop(&control.stop));
        assert!(!control.ready.begin_capture_setup(&control.stop));
        assert!(!control.ready.capture_setup_started());
    }
    #[test]
    fn stop_after_capture_admission_cannot_hide_late_capture_readiness() {
        let control = SessionControl::new();
        assert!(control.ready.begin_capture_setup(&control.stop));
        assert!(control.ready.request_stop(&control.stop));
        control.ready.fail("capture setup stop requested".into());
        control.ready.signal_capture("owned-capture".into(), 1000);
        assert!(control.ready.is_ready());
        assert_eq!(control.ready.session_id().as_deref(), Some("owned-capture"));
        assert_eq!(control.ready.capture_started_at_ms(), Some(1000));
    }
}

#[cfg(test)]
mod recovery_hang_tests;
