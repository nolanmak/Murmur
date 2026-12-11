//! Bounded, allocation-free handoff from the recorder's microphone callback.
use crate::resample::{Downmixer, Resampler16k};
use fotw_audio::{AudioTap, CaptureTimestamp, FrameFlags, FrameSink, StreamFormat, TapError};
use rtrb::{Producer, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::Duration;
/// Maximum wait for a microphone startup operation.
pub const MIC_START_DEADLINE: Duration = Duration::from_secs(4);
pub(crate) const MAX_CAPTURE_DURATION: Duration = Duration::from_secs(120);
const MAX_CAPTURE_SAMPLES: usize = 16_000 * MAX_CAPTURE_DURATION.as_secs() as usize;
const MIC_STALL_DEADLINE: Duration = Duration::from_secs(3);
const MIC_FORMAT_CHANGED: &str =
    "Microphone format changed; start a new dictation; no text inserted";
struct Sink {
    producer: Producer<f32>,
    failed: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    fault: Arc<AtomicBool>,
}
impl FrameSink for Sink {
    fn on_frames(&mut self, pcm: &[f32], _: CaptureTimestamp, flags: FrameFlags) {
        if self.failed.load(Ordering::Acquire) != 0 {
            return;
        }
        if flags.contains(FrameFlags::DISCONTINUITY) {
            self.fail(3);
            return;
        }
        if pcm.iter().any(|sample| !sample.is_finite()) {
            self.fail(4);
            return;
        }
        if self.producer.push_entire_slice(pcm).is_err() {
            self.fail(1);
        } else if !pcm.is_empty() {
            self.receiving.store(true, Ordering::Release);
        }
    }
    fn on_error(&mut self, error: TapError) {
        self.fail(match error {
            TapError::DeviceInvalidated(_) | TapError::DeviceNotFound(_) => 2,
            TapError::StreamFormatChanged | TapError::FormatChangedAfterStop => 6,
            _ => 5,
        });
    }
}
impl Sink {
    fn fail(&self, reason: u8) {
        self.fault.store(true, Ordering::Release);
        // Preserve the first fault; subsequent or stale callbacks cannot heal it.
        let _ = self
            .failed
            .compare_exchange(0, reason, Ordering::AcqRel, Ordering::Acquire);
    }
}
fn audio_failure(failed: &AtomicU8) -> Option<&'static str> {
    match failed.load(Ordering::Acquire) {
        0 => None,
        1 => Some("Audio buffer overflow; no text inserted"),
        2 => Some("Microphone disconnected; no text inserted"),
        3 => Some("Microphone audio was interrupted; no text inserted"),
        4 => Some("Microphone delivered invalid samples; no text inserted"),
        6 => Some(MIC_FORMAT_CHANGED),
        _ => Some("Microphone failure; no text inserted"),
    }
}
/// Owned result of preparing one microphone and its device watcher.
pub struct PreparedInput {
    tap: Box<dyn AudioTap>,
    watcher: Option<Box<dyn fotw_audio::DeviceWatch>>,
}
impl PreparedInput {
    pub fn new(tap: Box<dyn AudioTap>) -> Self {
        Self { tap, watcher: None }
    }
    pub fn watched(tap: Box<dyn AudioTap>, watcher: Box<dyn fotw_audio::DeviceWatch>) -> Self {
        Self {
            tap,
            watcher: Some(watcher),
        }
    }
}
/// Deferred input setup, created without touching a native device.
pub struct InputPreparation {
    prepare: Box<dyn FnOnce() -> Result<PreparedInput, String> + Send>,
    fault: Arc<AtomicBool>,
}
impl InputPreparation {
    pub fn new(prepare: impl FnOnce() -> Result<PreparedInput, String> + Send + 'static) -> Self {
        Self {
            prepare: Box::new(prepare),
            fault: Arc::new(AtomicBool::new(false)),
        }
    }
    /// Observe microphone faults separately from provider/configuration errors.
    pub fn with_fault_signal(mut self, fault: Arc<AtomicBool>) -> Self {
        self.fault = fault;
        self
    }
}

/// Maximum wait for native Stop and resource destruction after key release.
pub const MIC_STOP_DEADLINE: Duration = Duration::from_secs(4);
const CANCEL_CLEANUP_GRACE: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MicrophoneState {
    Idle = 0,
    Preparing = 1,
    Starting = 2,
    Capturing = 3,
    Stopping = 4,
    CleaningUp = 5,
    Unconfirmed = 6,
    CleanupFailed = 7,
    Inspecting = 8,
}
/// One native owner across attempts. Only confirmed resource cleanup releases it.
#[derive(Clone, Default)]
pub struct MicrophoneStartup(Arc<AtomicU8>);
struct StartupLease {
    state: Arc<AtomicU8>,
    cleaned: bool,
}
impl StartupLease {
    fn phase(&self, state: MicrophoneState) {
        self.state.store(state as u8, Ordering::Release);
    }
}
impl Drop for StartupLease {
    fn drop(&mut self) {
        let state = if self.cleaned
            || self.state.load(Ordering::Acquire) == MicrophoneState::Preparing as u8
        {
            MicrophoneState::Idle
        } else if self.state.load(Ordering::Acquire) == MicrophoneState::CleaningUp as u8 {
            MicrophoneState::CleanupFailed
        } else {
            MicrophoneState::Unconfirmed
        };
        self.state.store(state as u8, Ordering::Release);
    }
}
impl MicrophoneStartup {
    pub fn state(&self) -> MicrophoneState {
        match self.0.load(Ordering::Acquire) {
            0 => MicrophoneState::Idle,
            1 => MicrophoneState::Preparing,
            2 => MicrophoneState::Starting,
            3 => MicrophoneState::Capturing,
            4 => MicrophoneState::Stopping,
            5 => MicrophoneState::CleaningUp,
            7 => MicrophoneState::CleanupFailed,
            8 => MicrophoneState::Inspecting,
            _ => MicrophoneState::Unconfirmed,
        }
    }
    fn acquire(&self) -> Result<StartupLease, String> {
        self.0.compare_exchange(0, MicrophoneState::Preparing as u8, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "Previous microphone operation is still pending; reconnect the input device or reopen Murmur".to_string())?;
        Ok(StartupLease {
            state: self.0.clone(),
            cleaned: false,
        })
    }
    /// Run metadata-only inspection on one owned thread; never create a capture tap here.
    pub(crate) fn inspect<T: Send + 'static>(
        &self,
        inspect: impl FnOnce() -> T + Send + 'static,
    ) -> Result<std::sync::mpsc::Receiver<Result<T, ()>>, String> {
        let mut lease = self.acquire()?;
        // Inspection owns no capture objects. Even a panic releases admission,
        // but a blocked OS read retains it until this thread actually returns.
        lease.cleaned = true;
        lease.phase(MicrophoneState::Inspecting);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("input-readiness".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(inspect)).map_err(|_| ());
                drop(lease);
                let _ = send.send(result);
            })
            .map_err(|_| "Cannot start input readiness check".to_string())?;
        Ok(receive)
    }
}

#[cfg(test)]
mod inspection_tests {
    use super::*;
    #[test]
    fn metadata_panic_reports_failure_and_releases_admission() {
        let startup = MicrophoneStartup::default();
        let result = startup
            .inspect(|| -> () { panic!("fixture metadata failure") })
            .unwrap();
        assert_eq!(
            result.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(())
        );
        assert_eq!(startup.state(), MicrophoneState::Idle);
        assert!(startup.acquire().is_ok());
    }
    #[test]
    fn blocked_metadata_worker_retains_exclusive_admission_after_receiver_is_dropped() {
        let startup = MicrophoneStartup::default();
        let (release, gate) = std::sync::mpsc::channel();
        let (entered, began) = std::sync::mpsc::channel();
        let result = startup
            .inspect(move || {
                entered.send(()).unwrap();
                gate.recv().unwrap();
            })
            .unwrap();
        began.recv_timeout(Duration::from_secs(2)).unwrap();
        let state = startup.state();
        let second = startup.acquire().is_err();
        drop(result);
        let retained = startup.state();
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while startup.state() != MicrophoneState::Idle && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(state, MicrophoneState::Inspecting);
        assert!(
            second,
            "capture and other probes cannot bypass an outstanding native read"
        );
        assert_eq!(retained, MicrophoneState::Inspecting);
        assert_eq!(startup.state(), MicrophoneState::Idle);
        assert!(startup.acquire().is_ok());
    }
}

/// Lives only on the native owner thread. Drop cannot block the async caller.
struct NativeInput {
    tap: Option<Box<dyn AudioTap>>,
    watcher: Option<Box<dyn fotw_audio::DeviceWatch>>,
    stopped: Arc<AtomicBool>,
    lease: StartupLease,
}
impl NativeInput {
    fn close(&mut self) -> Result<(), String> {
        let Some(mut tap) = self.tap.take() else {
            return Ok(());
        };
        self.lease.phase(MicrophoneState::Stopping);
        let result = tap.stop_observed(&mut || {
            // Native Stop can succeed before registration/resource release.
            // Route notifications after this boundary cannot invalidate audio
            // already captured, even while cleanup still owns the lease.
            self.stopped.store(true, Ordering::Release);
            self.lease.phase(MicrophoneState::CleaningUp);
        });
        let evidence = result.as_ref().err().and_then(TapError::cleanup_state);
        if result.is_ok() || evidence.is_some_and(|state| state.capture_stopped()) {
            self.stopped.store(true, Ordering::Release);
            self.lease.phase(MicrophoneState::CleaningUp);
        } else if !self.stopped.load(Ordering::Acquire) {
            self.lease.phase(MicrophoneState::Unconfirmed);
        }
        let released = result.is_ok() || evidence.is_some_and(|state| state.resources_released());
        let format_changed = matches!(&result, Err(TapError::FormatChangedAfterStop));
        let result = result.map_err(|_| {
            if format_changed {
                MIC_FORMAT_CHANGED
            } else if released {
                "Microphone stopped; native cleanup reported an error; no text inserted; try again"
            } else if self.stopped.load(Ordering::Acquire) {
                "Microphone stopped but cleanup failed; no text inserted; reopen Murmur"
            } else {
                "Microphone stop unconfirmed; no text inserted; reopen Murmur"
            }
            .to_string()
        });
        drop(tap);
        drop(self.watcher.take());
        self.lease.cleaned = released;
        result
    }
}
impl Drop for NativeInput {
    fn drop(&mut self) {
        if self.tap.is_some() {
            let _ = self.close();
        }
    }
}
/// Async-side ownership is just a command channel and completion receiver.
/// Dropping it requests cleanup; all native destruction stays on the owner.
struct Guard {
    stop: Option<std::sync::mpsc::SyncSender<()>>,
    closed: tokio::sync::oneshot::Receiver<Result<(), String>>,
    stopped: Arc<AtomicBool>,
    result: Option<Result<(), String>>,
}
impl Guard {
    async fn close(&mut self, control: &AtomicU8) -> Result<(), String> {
        self.stop.take();
        if let Some(result) = &self.result {
            return result.clone();
        }
        // Capture-time route checks run before requesting Stop. Once Stop is
        // in flight, wait for its bounded native result: a notification can be
        // raised before stop_observed publishes successful Stop evidence. It
        // cannot by itself turn that later success into an incomplete capture.
        // Callback faults and failed/unconfirmed cleanup still reject delivery.
        let deadline = tokio::time::sleep(MIC_STOP_DEADLINE);
        tokio::pin!(deadline);
        let mut cancelled_at = None;
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let result = loop {
            if control.load(Ordering::Acquire) == 2 {
                let began = cancelled_at.get_or_insert_with(std::time::Instant::now);
                if began.elapsed() >= CANCEL_CLEANUP_GRACE {
                    break Err("Cancelled".into());
                }
            }
            tokio::select! {
                biased;
                closed = &mut self.closed => break closed.unwrap_or_else(|_| Err(if self.stopped.load(Ordering::Acquire) {
                    "Microphone stopped but cleanup failed; no text inserted; reopen Murmur"
                } else {
                    "Microphone cleanup unconfirmed; no text inserted; reopen Murmur"
                }.into())),
                _ = &mut deadline => break Err("Microphone cleanup timed out; no text inserted; cleanup is still pending".into()),
                _ = tick.tick() => {}
            }
        };
        self.result = Some(result.clone());
        result
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.take();
    }
}

// Adapted from Murmur PR nolanmak/murmur-deprecated#53 (97fe25c). Carry the RAII Guard through the
// channel too: receiver cancellation after send must still close the tap.
async fn start_within_deadline(
    input: InputPreparation,
    sink: Box<dyn FrameSink>,
    control: &Arc<AtomicU8>,
    startup: &MicrophoneStartup,
    receiving: &AtomicBool,
    changes: &Arc<fotw_audio::device_change::DeviceChangeSignal>,
) -> Result<(Guard, StreamFormat), String> {
    if let Some(error) = device_failure(changes) {
        return Err(error.into());
    }
    let lease = startup.acquire()?;
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::sync_channel::<()>(0);
    let (closed_tx, closed) = tokio::sync::oneshot::channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let guard = Guard {
        stop: Some(stop_tx),
        closed,
        stopped: stopped.clone(),
        result: None,
    };
    let worker_control = control.clone();
    let worker_changes = changes.clone();
    std::thread::Builder::new()
        .name("murmur-mic-owner".into())
        .spawn(move || {
            let early_error = if tx.is_closed() || worker_control.load(Ordering::Acquire) != 0 {
                Some("Dictation ended before microphone was ready; try again".to_string())
            } else {
                device_failure(&worker_changes).map(str::to_string)
            };
            if let Some(error) = early_error {
                // Captured prebuilt inputs, if any, also drop on this owner
                // before its lease is released. Deferred native setup is skipped.
                drop(input);
                drop(lease);
                let _ = tx.send(Err(error));
                let _ = closed_tx.send(Ok(()));
                return;
            }
            let prepared = match (input.prepare)() {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(lease);
                    let _ = tx.send(Err(error));
                    let _ = closed_tx.send(Ok(()));
                    return;
                }
            };
            if !prepared.tap.id().is_mic() {
                drop(prepared);
                drop(lease);
                let _ = tx.send(Err("Dictation requires a microphone input".into()));
                let _ = closed_tx.send(Ok(()));
                return;
            }
            let mut native = NativeInput {
                tap: Some(prepared.tap),
                watcher: prepared.watcher,
                stopped,
                lease,
            };
            let start = if tx.is_closed() || worker_control.load(Ordering::Acquire) != 0 {
                Err("Dictation ended before microphone was ready; try again".to_string())
            } else if let Some(error) = device_failure(&worker_changes) {
                Err(error.to_string())
            } else {
                native.lease.phase(MicrophoneState::Starting);
                native
                    .tap
                    .as_mut()
                    .expect("owned tap")
                    .start(sink)
                    .map_err(|error| {
                        match error {
                            TapError::StreamFormatChanged => MIC_FORMAT_CHANGED,
                            _ => "Cannot start microphone; check permission and input device",
                        }
                        .to_string()
                    })
            };
            match start {
                Ok(format) => {
                    native.lease.phase(MicrophoneState::Capturing);
                    if tx.send(Ok(format)).is_ok() {
                        // Disconnecting the async handle requests Stop, without
                        // running a native destructor on its runtime thread.
                        let _ = stop_rx.recv();
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                }
            }
            let result = native.close();
            drop(native); // drop the lease before acknowledging complete cleanup
            let _ = closed_tx.send(result);
        })
        .map_err(|_| "Cannot start microphone worker".to_string())?;
    let deadline = tokio::time::sleep(MIC_START_DEADLINE);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    loop {
        match control.load(Ordering::Acquire) {
            2 => return Err("Cancelled".into()),
            1 if !receiving.load(Ordering::Acquire) => {
                return Err("Dictation ended before microphone was ready; try again".into());
            }
            _ => {}
        }
        if let Some(error) = device_failure(changes) {
            return Err(error.into());
        }
        tokio::select! {
            started = &mut rx => {
                let format = started.map_err(|_| "Microphone startup failed")??;
                if control.load(Ordering::Acquire) == 2 { return Err("Cancelled".into()); }
                return Ok((guard, format));
            }
            _ = &mut deadline => return Err("Microphone did not start; check the input device and try again".into()),
            _ = tick.tick() => {}
        }
    }
}
/// Runs one attempt on a private runtime and returns as soon as it resolves.
/// Offline, a timed-out connect leaves getaddrinfo blocking on a pool thread for
/// tens of seconds; dropping the runtime would wait for it and keep the
/// indicator loading, so shutdown abandons that thread instead.
pub fn block_on_detached<F: std::future::Future>(attempt: F) -> Result<F::Output, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Cannot start audio runtime".to_string())?;
    let output = runtime.block_on(attempt);
    runtime.shutdown_background();
    Ok(output)
}
/// Control: 0 recording, 1 finish, 2 cancel. No audio or transcript touches disk.
pub async fn run(
    tap: Box<dyn AudioTap>,
    key: String,
    control: Arc<AtomicU8>,
) -> Result<String, String> {
    run_with_endpoint(tap, key, control, fotw_stt::DeepgramEndpoint::production()).await
}
/// Injectable endpoint for fixture tests; production always uses Deepgram TLS.
pub async fn run_with_endpoint(
    tap: Box<dyn AudioTap>,
    key: String,
    control: Arc<AtomicU8>,
    endpoint: fotw_stt::DeepgramEndpoint,
) -> Result<String, String> {
    run_observed(
        tap,
        key,
        control,
        endpoint,
        Arc::new(AtomicBool::new(false)),
    )
    .await
}
pub async fn run_observed(
    tap: Box<dyn AudioTap>,
    key: String,
    control: Arc<AtomicU8>,
    endpoint: fotw_stt::DeepgramEndpoint,
    receiving: Arc<AtomicBool>,
) -> Result<String, String> {
    run_provider_observed(
        tap,
        CaptureProvider::Deepgram { key, endpoint },
        control,
        receiving,
    )
    .await
}
#[derive(Clone)]
pub enum CaptureProvider {
    Deepgram {
        key: String,
        endpoint: fotw_stt::DeepgramEndpoint,
    },
    Local(crate::local_stt::LocalTranscriber),
    DeepgramThenLocal {
        key: String,
        endpoint: fotw_stt::DeepgramEndpoint,
        local: crate::local_stt::LocalTranscriber,
    },
    /// Local streaming dictation (nolanmak/murmur-deprecated#100), with the batch engine it falls back
    /// to when streaming is not ready or fails mid-utterance. Never cloud.
    Streaming {
        stream: crate::local_streaming::Endpoint,
        fallback: Option<crate::local_stt::LocalTranscriber>,
    },
}
pub async fn run_provider_observed(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
) -> Result<String, String> {
    run_provider_with_progress(
        tap,
        provider,
        control,
        receiving,
        crate::fallback::Progress::default(),
    )
    .await
}

pub async fn run_provider_with_progress(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
) -> Result<String, String> {
    run_provider_with_startup_and_progress(
        tap,
        provider,
        control,
        receiving,
        progress,
        MicrophoneStartup::default(),
    )
    .await
}

/// Capture with one startup coordinator retained across dictation attempts.
pub async fn run_provider_with_startup(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    startup: MicrophoneStartup,
) -> Result<String, String> {
    run_provider_with_startup_and_progress(
        tap,
        provider,
        control,
        receiving,
        crate::fallback::Progress::default(),
        startup,
    )
    .await
}

/// Capture with independent provider progress and bounded microphone startup.
pub async fn run_provider_with_startup_and_progress(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
    startup: MicrophoneStartup,
) -> Result<String, String> {
    run_provider_with_events(
        tap,
        provider,
        control,
        receiving,
        progress,
        startup,
        fotw_audio::device_change::DeviceChangeSignal::new(),
    )
    .await
}

/// Capture with notifications owned by this attempt; do not share the signal
/// with another attempt or a consumer that clears it.
pub async fn run_provider_with_events(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
    startup: MicrophoneStartup,
    changes: Arc<fotw_audio::device_change::DeviceChangeSignal>,
) -> Result<String, String> {
    run_provider_with_vocabulary(
        tap,
        provider,
        control,
        receiving,
        progress,
        startup,
        changes,
        crate::vocabulary::Profile::default(),
    )
    .await
}

/// Existing callers can supply an already-created tap; the native shell uses
/// deferred preparation so watching/opening also run inside the startup lease.
#[allow(clippy::too_many_arguments)]
pub async fn run_provider_with_vocabulary(
    tap: Box<dyn AudioTap>,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
    startup: MicrophoneStartup,
    changes: Arc<fotw_audio::device_change::DeviceChangeSignal>,
    profile: crate::vocabulary::Profile,
) -> Result<String, String> {
    run_provider_with_preparation(
        InputPreparation::new(move || Ok(PreparedInput::new(tap))),
        provider,
        control,
        receiving,
        progress,
        startup,
        changes,
        profile,
    )
    .await
}

/// One immutable profile for preflight, cloud retries, local fallback and final expansion.
#[allow(
    clippy::too_many_arguments,
    reason = "attempt-owned audio, cancellation and notification seams remain explicit"
)]
pub async fn run_provider_with_preparation(
    input: InputPreparation,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
    startup: MicrophoneStartup,
    changes: Arc<fotw_audio::device_change::DeviceChangeSignal>,
    profile: crate::vocabulary::Profile,
) -> Result<String, String> {
    let raw = run_provider_raw_with_preparation(
        input,
        provider,
        control,
        receiving,
        progress,
        startup,
        changes,
        profile.clone(),
    )
    .await?;
    Ok(profile.expand(&raw))
}

/// Capture a raw winning utterance; optional processing follows confirmed mic cleanup.
#[allow(clippy::too_many_arguments, reason = "attempt-owned capture seams")]
pub async fn run_provider_raw_with_preparation(
    input: InputPreparation,
    mut provider: CaptureProvider,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    progress: crate::fallback::Progress,
    startup: MicrophoneStartup,
    changes: Arc<fotw_audio::device_change::DeviceChangeSignal>,
    profile: crate::vocabulary::Profile,
) -> Result<String, String> {
    let fault = input.fault.clone();
    profile.validate()?;
    if control.load(Ordering::Acquire) != 0 {
        return Err("Cancelled before microphone startup".into());
    }
    if let Some(error) = observed_device_failure(&changes, &fault) {
        return Err(error.into());
    }
    if matches!(
        &provider,
        CaptureProvider::Deepgram { .. } | CaptureProvider::DeepgramThenLocal { .. }
    ) {
        crate::language::validate_deepgram(&profile.language)?;
    }
    if let CaptureProvider::Streaming { stream, fallback } = &provider {
        let readiness = stream.prepare(&profile.language, Duration::from_secs(2));
        let prepared = wait_for_preflight(readiness, &control, &changes, &fault).await?;
        provider = match prepared {
            Ok(stream) => {
                progress.set(crate::fallback::Stage::Streaming { corrections: 0 });
                CaptureProvider::Streaming {
                    stream,
                    fallback: fallback.clone(),
                }
            }
            // Not ready (still loading, not installed, no helper): the batch
            // engine takes this utterance, checked below like any other.
            Err(reason) => match fallback.clone() {
                Some(batch) => {
                    eprintln!("local streaming not ready; using the batch engine: {reason}");
                    progress.set(crate::fallback::Stage::StreamingUnavailable {
                        engine: batch.engine(),
                    });
                    CaptureProvider::Local(batch)
                }
                None => return Err(format!("{reason}. Nothing was recorded")),
            },
        };
    }
    let streaming_fallback = matches!(
        progress.stage(),
        crate::fallback::Stage::StreamingUnavailable { .. }
    );
    match &mut provider {
        CaptureProvider::Local(endpoint)
        | CaptureProvider::DeepgramThenLocal {
            local: endpoint, ..
        } => {
            if !streaming_fallback {
                progress.set(crate::fallback::Stage::CheckingLocal(endpoint.engine()));
            }
            let prepared = {
                let readiness = endpoint.prepare(&profile.language, Duration::from_secs(2));
                tokio::pin!(readiness);
                let mut tick = tokio::time::interval(Duration::from_millis(5));
                loop {
                    if control.load(Ordering::Acquire) == 2 {
                        return Err("Cancelled".into());
                    }
                    if control.load(Ordering::Acquire) != 0 {
                        return Err(
                            "Dictation ended before local engine was ready; try again".into()
                        );
                    }
                    if let Some(error) = observed_device_failure(&changes, &fault) {
                        return Err(error.into());
                    }
                    tokio::select! {
                        biased;
                        _ = tick.tick() => {}
                        result = &mut readiness => break result.map_err(|e| {
                            if streaming_fallback {
                                format!("Local streaming is not ready and {} is unavailable: {e}", endpoint.engine().label())
                            } else {
                                e
                            }
                        })?,
                    }
                }
            };
            *endpoint = prepared;
        }
        CaptureProvider::Deepgram { .. } | CaptureProvider::Streaming { .. } => {}
    }
    let failed = Arc::new(AtomicU8::new(0));
    let (producer, mut consumer) = RingBuffer::new(192_000);
    let sink = Box::new(Sink {
        producer,
        failed: failed.clone(),
        receiving: receiving.clone(),
        fault: fault.clone(),
    });
    let started_capture =
        start_within_deadline(input, sink, &control, &startup, &receiving, &changes).await;
    let (mut guard, format) = match started_capture {
        Ok(started) => started,
        Err(error) => {
            if control.load(Ordering::Acquire) == 0 {
                fault.store(true, Ordering::Release);
            }
            if control.load(Ordering::Acquire) == 2 {
                return Err("Cancelled".into());
            }
            if let Some(error) = observed_device_failure(&changes, &fault) {
                return Err(error.into());
            }
            if let Some(error) = audio_failure(&failed) {
                return Err(error.into());
            }
            return Err(error);
        }
    };
    let result = async {
        if control.load(Ordering::Acquire) == 2 {
            return Err("Cancelled".into());
        }
        if let Some(error) = observed_device_failure(&changes, &fault) {
            return Err(error.into());
        }
        if let Some(error) = audio_failure(&failed) {
            return Err(error.into());
        }
        let mut converter =
            CaptureConverter::new(format).inspect_err(|_| fault.store(true, Ordering::Release))?;
        // Ten seconds of 10 ms chunks covers the bounded eight-second TLS handshake.
        // The previous 320 ms queue overflowed before a live connection could open.
        let (tx, rx) = tokio::sync::mpsc::channel(1024);
        let finalization = finalization_limit(&provider);
        let released = std::sync::OnceLock::new();
        let network = async {
            match provider {
                CaptureProvider::Deepgram { key, endpoint } => {
                    progress.set(crate::fallback::Stage::Cloud);
                    crate::streaming::transcribe_with_profile(
                        key,
                        rx,
                        endpoint,
                        Duration::from_secs(8),
                        Duration::from_secs(8),
                        &profile,
                    )
                    .await
                    .map_err(|e| e.message)
                }
                CaptureProvider::DeepgramThenLocal {
                    key,
                    endpoint,
                    local,
                } => {
                    crate::fallback::transcribe_released(
                        key,
                        rx,
                        endpoint,
                        local,
                        control.clone(),
                        crate::fallback::Deadlines::default(),
                        progress.clone(),
                        &profile,
                        &released,
                    )
                    .await
                }
                CaptureProvider::Streaming { stream, fallback } => {
                    let corrections = crate::vocabulary::VocabularyMatcher::new(&profile);
                    progress.set(crate::fallback::Stage::Streaming {
                        corrections: u32::try_from(corrections.len()).unwrap_or(u32::MAX),
                    });
                    // The final gets the same vocabulary corrections as every
                    // local engine (nolanmak/murmur-deprecated#102) before snippets and cleanup.
                    match stream
                        .transcribe(rx, progress.clone(), control.clone())
                        .await
                    {
                        Ok(text) => Ok(corrections.apply(&text)),
                        Err(failure) if control.load(Ordering::Acquire) == 2 => {
                            drop(failure);
                            Err("Cancelled".into())
                        }
                        Err(failure) => {
                            // No transcript content is logged, only why.
                            eprintln!("local streaming failed: {}", failure.reason);
                            let engine = fallback
                                .as_ref()
                                .map(crate::local_stt::LocalTranscriber::engine);
                            retry_on_batch(
                                fallback,
                                &profile.language,
                                &failure.pcm,
                                control.clone(),
                            )
                            .await
                            .map(|text| {
                                if let Some(engine) = engine {
                                    progress
                                        .set(crate::fallback::Stage::StreamingRetried { engine });
                                }
                                corrections.apply(&text)
                            })
                            .map_err(|e| {
                                format!(
                                    "Local streaming failed ({}); {e}; no text inserted",
                                    failure.reason
                                )
                            })
                        }
                    }
                }
                CaptureProvider::Local(endpoint) => {
                    let corrections = crate::vocabulary::VocabularyMatcher::new(&profile);
                    if !streaming_fallback {
                        progress.set(crate::fallback::local_vocabulary_stage(
                            &endpoint,
                            &corrections,
                        ));
                    }
                    let mut rx = rx;
                    let mut pcm = Vec::new();
                    while let Some(chunk) = rx.recv().await {
                        append_local_pcm(&mut pcm, &chunk);
                    }
                    let text = endpoint
                        .transcribe(&pcm, control.clone(), Duration::from_secs(180))
                        .await
                        .map(|text| corrections.apply(&text));
                    if streaming_fallback {
                        // Only standing in for streaming: don't keep it resident.
                        endpoint.release_after(BATCH_IDLE);
                    }
                    text
                }
            }
        };
        tokio::pin!(network);
        let started = tokio::time::Instant::now();
        let mut last_frame = started;
        let mut finish_started = None;
        let mut sender = Some(tx);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            let completed = tokio::select! {
                result = &mut network => Some(result),
                _ = tick.tick() => None,
            };
            if control.load(Ordering::Acquire) == 2 {
                return Err("Cancelled".into());
            }
            if finish_started.is_none()
                && let Some(error) = observed_device_failure(&changes, &fault)
            {
                return Err(error.into());
            }
            if let Some(error) = audio_failure(&failed) {
                return Err(error.into());
            }
            if let Some(result) = completed {
                if result.is_ok() && finish_started.is_none() {
                    return Err(
                        "Transcription ended before microphone stopped; no text inserted".into(),
                    );
                }
                return result;
            }
            if let Some(at) = finish_started {
                if tokio::time::Instant::now().duration_since(at) > finalization {
                    return Err("Finalization timed out; no text inserted".into());
                }
                continue;
            }

            // Check the watchdog before release can mark the utterance complete.
            if last_frame.elapsed() > MIC_STALL_DEADLINE && consumer.is_empty() {
                fault.store(true, Ordering::Release);
                return Err("Microphone stopped delivering audio; no text inserted".into());
            }
            let finishing =
                control.load(Ordering::Acquire) == 1 || started.elapsed() >= MAX_CAPTURE_DURATION;
            if finishing {
                // Time spent closing the microphone spends the same cloud-final budget.
                released.get_or_init(tokio::time::Instant::now);
                guard.close(&control).await?;
                finish_started = Some(tokio::time::Instant::now());
                // Later route notifications are outside the capture epoch.
                // A callback fault reported during Stop still rejects the utterance.
                if let Some(error) = audio_failure(&failed) {
                    return Err(error.into());
                }
            }
            let mut captured = vec![0.0; consumer.slots()];
            consumer
                .pop_entire_slice(&mut captured)
                .expect("single consumer owns readable slots");
            if !captured.is_empty() {
                last_frame = tokio::time::Instant::now();
            }
            let samples = converter.process(&captured, finishing)?;
            if !samples.is_empty()
                && let Some(sender) = &sender
            {
                sender
                    .try_send(Downmixer::to_i16(&samples))
                    .map_err(|_| "Transcription cannot keep up; no text inserted")?;
            }
            if finishing {
                sender.take();
            }
        }
    }
    .await;
    let cleanup = guard.close(&control).await;
    if cleanup.is_err() && control.load(Ordering::Acquire) != 2 {
        fault.store(true, Ordering::Release);
    }
    if control.load(Ordering::Acquire) == 2 {
        return Err("Cancelled".into());
    }
    if let Some(error) = audio_failure(&failed) {
        return Err(error.into());
    }
    cleanup?;
    result
}

/// How long after release the attempt may take before it is abandoned as
/// "Finalization timed out". Each provider's own deadlines must fit inside.
pub fn finalization_limit(provider: &CaptureProvider) -> Duration {
    match provider {
        CaptureProvider::Deepgram { .. } => Duration::from_secs(10),
        // The stream's final, then the batch retry's load and transcription.
        CaptureProvider::Streaming { .. } => {
            crate::local_streaming::FINAL_DEADLINE
                + RETRY_LOAD
                + RETRY_TRANSCRIBE
                + Duration::from_secs(10)
        }
        _ => Duration::from_secs(185),
    }
}

/// A failed stream's batch retry: time to load the engine (it is not kept
/// warm beside streaming), then to transcribe up to 120 s of audio.
const RETRY_LOAD: Duration = Duration::from_secs(30);
const RETRY_TRANSCRIBE: Duration = Duration::from_secs(180);
/// How long a batch engine that stood in for streaming stays loaded after
/// its last use: long enough not to reload for a burst of fallbacks.
const BATCH_IDLE: Duration = Duration::from_secs(60);

/// Wait for a preflight check, giving up on Esc, release or a device fault.
/// The outer `Err` ends the attempt; the inner result is the check's own.
async fn wait_for_preflight<T>(
    readiness: impl std::future::Future<Output = Result<T, String>>,
    control: &AtomicU8,
    changes: &fotw_audio::device_change::DeviceChangeSignal,
    fault: &AtomicBool,
) -> Result<Result<T, String>, String> {
    tokio::pin!(readiness);
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    loop {
        if control.load(Ordering::Acquire) == 2 {
            return Err("Cancelled".into());
        }
        if control.load(Ordering::Acquire) != 0 {
            return Err("Dictation ended before local engine was ready; try again".into());
        }
        if let Some(error) = observed_device_failure(changes, fault) {
            return Err(error.into());
        }
        tokio::select! {
            biased;
            _ = tick.tick() => {}
            result = &mut readiness => return Ok(result),
        }
    }
}

/// A failed stream's audio, transcribed by the batch engine in the same attempt.
/// The batch engine is not kept warm beside streaming, so after release it
/// gets longer than a preflight to load.
async fn retry_on_batch(
    fallback: Option<crate::local_stt::LocalTranscriber>,
    language: &str,
    pcm: &[i16],
    control: Arc<AtomicU8>,
) -> Result<String, String> {
    let batch = fallback.ok_or("no batch engine to retry on")?;
    let label = batch.engine().label();
    let batch = batch
        .prepare(language, RETRY_LOAD)
        .await
        .map_err(|e| format!("retry on {label} unavailable: {e}"))?;
    let text = batch
        .transcribe(pcm, control, RETRY_TRANSCRIBE)
        .await
        .map_err(|e| format!("retry on {label} failed: {e}"));
    // Only a fallback: don't keep it resident beside streaming.
    batch.release_after(BATCH_IDLE);
    text
}

/// Retain at most 120 seconds of actual capture, including on a late stop tick.
/// Once full, discard callback overshoot.
/// The transport separately rejects oversized caller-provided input.
pub(crate) fn append_local_pcm(pcm: &mut Vec<i16>, chunk: &[i16]) -> usize {
    let retained = chunk
        .len()
        .min(MAX_CAPTURE_SAMPLES.saturating_sub(pcm.len()));
    let required = pcm.len() + retained;
    if required > pcm.capacity() {
        let capacity = required.max(pcm.capacity() * 2).min(MAX_CAPTURE_SAMPLES);
        pcm.reserve_exact(capacity - pcm.len());
    }
    pcm.extend_from_slice(&chunk[..retained]);
    retained
}

struct CaptureConverter {
    format: StreamFormat,
    resampler: Resampler16k,
    input_samples: u64,
    output_frames: u64,
    delay_frames: usize,
}
impl CaptureConverter {
    fn new(format: StreamFormat) -> Result<Self, String> {
        let resampler = Resampler16k::new(format.sample_rate_hz, format.channels)
            .map_err(|_| "Unsupported microphone format")?;
        Ok(Self {
            format,
            delay_frames: resampler.output_delay(),
            resampler,
            input_samples: 0,
            output_frames: 0,
        })
    }

    fn process(&mut self, pcm: &[f32], finishing: bool) -> Result<Vec<f32>, String> {
        let channels = usize::from(self.format.channels);
        self.input_samples += pcm.len() as u64;
        let input_frames = self.input_samples / channels as u64;
        let output_frames = input_frames * u64::from(self.resampler.output_rate())
            / u64::from(self.format.sample_rate_hz);
        let remaining = output_frames.min(MAX_CAPTURE_SAMPLES as u64) - self.output_frames;

        let mut samples = self
            .resampler
            .process_all(pcm)
            .map_err(|_| "Audio conversion failed")?;
        if finishing {
            samples.extend(
                self.resampler
                    .drain()
                    .map_err(|_| "Audio conversion failed")?,
            );
        }

        // Skip the filter's initial latency and emit only real input duration.
        let skip = self.delay_frames.min(samples.len() / channels);
        self.delay_frames -= skip;
        let frames = ((samples.len() / channels - skip) as u64).min(remaining);
        self.output_frames += frames;
        let offset = skip * channels;
        Ok(Downmixer::to_mono(
            &samples[offset..offset + frames as usize * channels],
            self.format.channels,
        ))
    }
}

fn observed_device_failure(
    changes: &fotw_audio::device_change::DeviceChangeSignal,
    fault: &AtomicBool,
) -> Option<&'static str> {
    let error = device_failure(changes);
    if error.is_some() {
        fault.store(true, Ordering::Release);
    }
    error
}

fn device_failure(changes: &fotw_audio::device_change::DeviceChangeSignal) -> Option<&'static str> {
    use fotw_audio::device_change::DeviceChangeKind;
    let pending = changes.peek();
    if pending.contains(DeviceChangeKind::DefaultInput) {
        Some("Microphone route changed; no text inserted. Start a new dictation.")
    } else if pending.contains(DeviceChangeKind::StreamFormat) {
        Some("Audio format changed; no text inserted. Start a new dictation.")
    } else if pending.contains(DeviceChangeKind::WillSleep)
        || pending.contains(DeviceChangeKind::DidWake)
    {
        Some("Computer sleep interrupted dictation; no text inserted. Start a new dictation.")
    } else {
        None
    }
}

#[cfg(test)]
mod local_buffer_tests {
    #[test]
    fn sine_fixture_produces_one_second_of_mono_pcm_at_each_device_rate() {
        use super::*;
        for rate in [16_000, 44_100, 48_000] {
            let format = StreamFormat::new(rate, 2, fotw_audio::SampleFormat::F32);
            let mut converter = CaptureConverter::new(format).unwrap();
            let input: Vec<_> = (0..rate)
                .flat_map(|frame| {
                    let tone = (std::f32::consts::TAU * 1_000.0 * frame as f32 / rate as f32).sin();
                    [tone * 0.75, tone * 0.25]
                })
                .collect();
            let mut output = converter.process(&input[..8_001], false).unwrap();
            output.extend(converter.process(&input[8_001..], true).unwrap());
            let pcm = Downmixer::to_i16(&output);
            assert_eq!(pcm.len(), 16_000, "{rate} Hz");
            let peak = pcm[800..15_200].iter().copied().max().unwrap();
            assert!((15_000..18_000).contains(&peak), "{rate} Hz: {peak}");
        }
    }
    #[test]
    fn stereo_conversion_preserves_frames_split_across_ring_drains() {
        use super::*;
        let format = StreamFormat::new(48000, 2, fotw_audio::SampleFormat::F32);
        let pcm: Vec<f32> = (0..12000)
            .flat_map(|i| {
                let x = (i % 23) as f32 / 23.0;
                [x, -x * 0.5]
            })
            .collect();
        let mut whole = CaptureConverter::new(format).unwrap();
        let mut expected = whole.process(&pcm, false).unwrap();
        expected.extend(whole.process(&[], true).unwrap());
        let mut split = CaptureConverter::new(format).unwrap();
        let mut actual = Vec::new();
        for chunk in pcm.chunks(319) {
            actual.extend(split.process(chunk, false).unwrap());
        }
        actual.extend(split.process(&[], true).unwrap());
        assert!(!expected.is_empty());
        assert_eq!(
            actual.len(),
            expected.len(),
            "ring boundaries must not drop sample frames"
        );
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| (a - b).abs() < 1e-6),
            "ring boundaries changed the stereo waveform"
        );
    }
    #[test]
    fn maximum_capture_clips_scheduler_overshoot_and_resampler_padding() {
        let mut pcm = vec![1; 16000 * 120 - 160];
        // Last 10 ms of speech, a late 10 ms callback, then the 200 ms drain.
        let mut final_chunk = vec![2; 320];
        final_chunk.extend(vec![0; 3200]);
        super::append_local_pcm(&mut pcm, &final_chunk);
        assert_eq!(pcm.len(), 16000 * 120);
        assert_eq!(&pcm[pcm.len() - 160..], &[2; 160]);
        assert_eq!(
            pcm.capacity(),
            16000 * 120,
            "PCM allocation exceeded the capture bound"
        );
        super::append_local_pcm(&mut pcm, &[3; 160]);
        assert_eq!(pcm.len(), 16000 * 120);
        assert_eq!(pcm.last(), Some(&2));
    }
}
