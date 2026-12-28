//! The Core Audio process tap itself.
//!
//! The flow, and the reason for each step:
//!
//! 1. `CATapDescription` built with the *stereo global tap excluding
//!    processes* initializer. Global rather than per-process because browser
//!    meetings render audio from helper processes that cannot be reliably
//!    resolved to a bundle ID — a global exclude-based tap sidesteps that
//!    entirely by capturing the whole system mixdown.
//! 2. `AudioHardwareCreateProcessTap` — the TCC-gated call. The permission
//!    prompt does not fire here; it fires on `AudioDeviceStart` below.
//! 3. Read `kAudioTapPropertyUID` for the aggregate composition.
//! 4. Build a **tap-only** private aggregate device. No
//!    `kAudioAggregateDeviceMainSubDeviceKey`, no sub-device list: verified
//!    unnecessary, and omitting them removes drift compensation, the
//!    default-output lookup and default-device-change tracking from the
//!    critical path. **No tap auto-start** either: it makes IO wait for a
//!    tapped process to *begin* playing, which a call already running on a
//!    Bluetooth HFP headset never does (see [`aggregate_description`]).
//!    Read the IOProc format from the aggregate input stream, with the tap
//!    ASBD as a fallback (see [`io_format`]).
//! 5. `AudioDeviceCreateIOProcIDWithBlock` on a **dedicated serial dispatch
//!    queue**. Passing `None` silently fails to register the block on
//!    macOS 26 — always pass `Some`.
//! 6. `AudioDeviceStart` runs on a worker. During setup cancellation the
//!    owner can destroy the aggregate and process tap while start is pending.
//!
//! Teardown of a running tap stops and unregisters the callback, drains its queue,
//! then destroys the aggregate and process tap. Unconfirmed cleanup retains
//! callback lifetimes and blocks subsequent capture until process restart.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cidre::{
    arc, blocks, cat, cf,
    core_audio::{
        self as ca, AggregateDevice, TapDesc, aggregate_device_keys as agg, hardware::sub_tap_keys,
    },
    dispatch, ns,
};

use super::capture_assets::NativeAssets;
use super::capture_clock::CaptureSink;
use super::capture_lifecycle::{CaptureOwner, Failure};
use crate::clock;
use crate::error::TapError;
use crate::format::{SampleFormat, StreamFormat};
use crate::frames::{FrameFlags, FrameSink};
use crate::ids::{AppRef, TapId};
use crate::tap_level::TapLevel;

/// Everything the IOProc block needs, allocated before the tap starts.
struct IoState {
    sink: Mutex<Option<ActiveSink>>,
    device_frames: AtomicU64,
}

struct ActiveSink {
    sink: CaptureSink,
    level: TapLevel,
    corrected: Vec<f32>,
    sample_rate: f64,
    output_channels: Option<u32>,
}

impl ActiveSink {
    fn new(
        sink: Box<dyn FrameSink>,
        format: StreamFormat,
        capacity_frames: usize,
        output_channels: Option<u32>,
    ) -> Self {
        Self {
            sink: CaptureSink::new(sink),
            level: TapLevel::default(),
            corrected: vec![0.0; capacity_frames * usize::from(format.channels)],
            sample_rate: f64::from(format.sample_rate_hz),
            output_channels,
        }
    }
}

fn output_channels() -> Option<u32> {
    let device = ca::System::default_output_device().ok()?;
    let config = device.output_stream_cfg().ok()?;
    Some(config.buffers().iter().map(|buf| buf.number_channels).sum())
}

/// A running system-audio tap.
pub struct SystemTap {
    id: TapId,
    excluded: Vec<AppRef>,
    hint: StreamFormat,
    running: Option<Running>,
    cleanup_failure: Option<Failure>,
    state: Arc<IoState>,
}

/// The live Core Audio objects. Dropping this tears everything down in order.
struct Running {
    format: StreamFormat,
    capture: CaptureOwner<NativeAssets>,
}

impl std::fmt::Debug for SystemTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemTap")
            .field("id", &self.id)
            .field("excluded", &self.excluded)
            .field("running", &self.running.is_some())
            .field(
                "format",
                &self.running.as_ref().map_or(self.hint, |r| r.format),
            )
            .finish()
    }
}

// Builds only an owned descriptor; does not create a process tap or capture.
fn exclusion_description(excluded: &[AppRef]) -> Result<arc::R<TapDesc>, TapError> {
    let bundle_supported = cidre::api::macos_available("26.0");
    let plan = crate::system_exclusions::resolve(excluded, bundle_supported, |pid| {
        let pid = i32::try_from(pid)
            .map_err(|_| TapError::unsupported("process ID exceeds platform range"))?;
        ca::Process::with_pid(pid)
            .map(|process| process.0.0)
            .map_err(|e| TapError::platform(format!("could not resolve audio process: {e:?}")))
    })?;
    let objects: Vec<_> = plan
        .process_objects
        .iter()
        .map(|id| ns::Number::with_u32(*id))
        .collect();
    let refs: Vec<&ns::Number> = objects.iter().map(|n| n.as_ref()).collect();
    let exclude = ns::Array::from_slice(&refs);
    let mut desc = TapDesc::with_stereo_global_tap_excluding_processes(&exclude);
    if !plan.bundle_ids.is_empty() {
        let bundles: Vec<_> = plan
            .bundle_ids
            .iter()
            .map(|id| ns::String::with_str(id))
            .collect();
        let refs: Vec<&ns::String> = bundles.iter().map(|id| id.as_ref()).collect();
        let bundles = ns::Array::from_slice(&refs);
        // SAFETY: resolve refuses bundle selectors below macOS 26, and
        // the runtime check above establishes availability of both selectors.
        unsafe {
            desc.set_bundle_ids(&bundles);
            desc.set_process_restore_enabled(true);
        }
    }
    Ok(desc)
}

impl SystemTap {
    /// Prepare a tap. Nothing is created until [`crate::AudioTap::start`].
    pub fn new(id: TapId, excluded: &[AppRef]) -> Result<Self, TapError> {
        Ok(Self {
            id,
            excluded: excluded.to_vec(),
            // A hint only. Overwritten with the ASBD the platform reports.
            hint: StreamFormat::new(48_000, 2, SampleFormat::F32),
            running: None,
            cleanup_failure: None,
            state: Arc::new(IoState {
                sink: Mutex::new(None),
                device_frames: AtomicU64::new(0),
            }),
        })
    }

    fn build(
        &mut self,
        sink: Box<dyn FrameSink>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Running, TapError> {
        // --- 1. Describe the tap -----------------------------------------
        let mut desc = exclusion_description(&self.excluded)?;
        desc.set_name(Some(ns::str!(c"FlyOnTheWall system audio")));
        // Private: keeps the tap out of the user's Sound settings and Audio
        // MIDI Setup.
        //
        // It does NOT keep the aggregate device built around it out of
        // `kAudioHardwarePropertyDevices` — measured, and it matters: creating
        // and destroying this aggregate fires the system device-list
        // notification, so anything listening to that property sees our own
        // rebuild as a device change. See `crate::device_change`'s
        // `DeviceChangeKind::DeviceList`, which is why that is not a rebuild
        // trigger.
        desc.set_private(true);
        // Exclusive means `processes` is an EXCLUDE list. Inverting this
        // silently flips it to an include list and captures nothing.
        desc.set_exclusive(true);
        // Never mute the live call to record it.
        desc.set_mute_behavior(ca::TapMuteBehavior::Unmuted);

        // --- 2. Create the tap -------------------------------------------
        // A refused system-audio permission normally delivers silence. If the
        // HAL does name it, it is not a fault that retrying can fix.
        let tap = desc.create_process_tap().map_err(|e| {
            let message = format!("AudioHardwareCreateProcessTap failed: {e:?}");
            if e == ca::hardware_err::PERMISSIONS {
                TapError::PermissionDenied(message)
            } else {
                TapError::platform(message)
            }
        })?;

        let (prepared, format) = CaptureOwner::prepare(NativeAssets::system(tap), |assets| {
            // --- 3. Read the tap UID --------------------
            let tap_uid = assets
                .system_tap()
                .uid()
                .map_err(|e| TapError::platform(format!("kAudioTapPropertyUID failed: {e:?}")))?;
            // --- 4. Tap-only private aggregate device ------------------------
            let agg_uid = cf::Uuid::new().to_cf_string();
            let dict = aggregate_description(&agg_uid, &tap_uid);

            let device = AggregateDevice::with_desc(&dict).map_err(|e| {
                TapError::platform(format!("AudioHardwareCreateAggregateDevice failed: {e:?}"))
            })?;

            let input_asbd = aggregate_input_asbd(&device);
            // Reserve on the control thread. A route with a larger buffer than
            // the reservation goes through the existing format recovery path.
            let capacity_frames = device
                .buf_frame_size_range()
                .map_or(0, |range| range.max as usize)
                .clamp(16_384, 65_536);
            assets.set_system_device(device);
            let format = io_format(input_asbd, || {
                assets.system_tap().asbd().map_err(|e| {
                    TapError::platform(format!("kAudioTapPropertyFormat failed: {e:?}"))
                })
            })?;

            // --- 5. IOProc on a dedicated serial queue -----------------------
            self.state.device_frames.store(0, Ordering::Release);
            let active = ActiveSink::new(sink, format, capacity_frames, output_channels());
            {
                let mut guard = self
                    .state
                    .sink
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *guard = Some(active);
            }

            let queue = dispatch::Queue::serial_with_ar_pool();
            let state = Arc::clone(&self.state);
            let channels = format.channels as u32;

            let block = blocks::EscBlock::new5(
                move |_now: &cat::AudioTimeStamp,
                      input: &cat::AudioBufList<1>,
                      input_time: &cat::AudioTimeStamp,
                      _output: &mut cat::AudioBufList<1>,
                      _output_time: &cat::AudioTimeStamp| {
                    on_io(&state, input, channels, input_time);
                },
            );

            assets.set_callback(block, queue);
            Ok(format)
        })?;
        let capture = prepared.start_aggregate(cancelled, NativeAssets::launch_system_start)?;
        Ok(Running { format, capture })
    }
}

/// The real-time callback.
///
/// Runs on a Core Audio real-time thread. It must not allocate, lock for long,
/// log, or do I/O. The `Mutex` here is only ever contended at start/stop, and
/// `try_lock` means the audio thread never waits on the control thread.
fn on_io(
    state: &IoState,
    input: &cat::AudioBufList<1>,
    channels: u32,
    input_time: &cat::AudioTimeStamp,
) {
    let Ok(mut guard) = state.sink.try_lock() else {
        // Start or stop is in progress. Dropping one buffer is strictly better
        // than blocking a real-time thread.
        return;
    };
    let Some(active) = guard.as_mut() else {
        return;
    };

    // Never reinterpret a buffer whose layout disagrees with the format we
    // reported: a route flip to mono read as stereo halves every frame count.
    // The typed error is a callback fault, so the supervisor rebuilds and
    // re-reads the format instead of recording garbage.
    if input.number_buffers != 1 {
        active.sink.on_error(TapError::StreamFormatChanged);
        return;
    }
    let buf = &input.buffers[0];
    let channels_u64 = u64::from(channels);
    if channels == 0
        || buf.number_channels != channels
        || !u64::from(buf.data_bytes_size).is_multiple_of(channels_u64 * 4)
    {
        active.sink.on_error(TapError::StreamFormatChanged);
        return;
    }
    if buf.data.is_null() || buf.data_bytes_size == 0 {
        return;
    }
    let samples = buf.data_bytes_size as usize / std::mem::size_of::<f32>();
    let Some(corrected) = active.corrected.get_mut(..samples) else {
        active.sink.on_error(TapError::StreamFormatChanged);
        return;
    };
    // SAFETY: Core Audio guarantees `data` points to `data_bytes_size` bytes
    // of interleaved f32 for the lifetime of this callback, and we neither
    // retain nor mutate it.
    let pcm = unsafe { std::slice::from_raw_parts(buf.data as *const f32, samples) };

    let frames = samples as u64 / u64::from(channels.max(1));
    let before = state.device_frames.fetch_add(frames, Ordering::AcqRel);

    // Bit-exact silence is the signal CAP-05's watchdog keys off: on macOS 26
    // a tap can deliver all-zero buffers for minutes while the IOProc keeps
    // firing normally, which is otherwise indistinguishable from a quiet room.
    let mut flags = FrameFlags::empty();
    flags.set(FrameFlags::SILENT, pcm.iter().all(|s| *s == 0.0));

    active.level.process(
        pcm,
        corrected,
        frames as f64 / active.sample_rate,
        channels as usize,
    );
    active
        .sink
        .on_input(corrected, input_time, before, frames, flags);
}

/// The composition of our tap-only private aggregate device.
fn aggregate_description(
    agg_uid: &cf::String,
    tap_uid: &cf::String,
) -> arc::R<cf::DictionaryOf<cf::String, cf::Type>> {
    let sub_tap = cf::DictionaryOf::with_keys_values(
        &[sub_tap_keys::uid(), sub_tap_keys::drift_compensation()],
        &[
            tap_uid.as_type_ref(),
            cf::Boolean::value_true().as_type_ref(),
        ],
    );
    let tap_list = cf::ArrayOf::from_slice(&[sub_tap.as_ref()]);
    cf::DictionaryOf::with_keys_values(
        &[
            agg::uid(),
            agg::name(),
            agg::is_private(),
            agg::is_stacked(),
            agg::tap_auto_start(),
            agg::tap_list(),
        ],
        &[
            agg_uid.as_type_ref(),
            cf::str!(c"FlyOnTheWall").as_type_ref(),
            cf::Boolean::value_true().as_type_ref(),
            cf::Boolean::value_false().as_type_ref(),
            // Never auto-start. With it, AudioDeviceStart defers IO until a
            // tapped process *begins* receiving audio. Audio that was already
            // flowing when we started — a call on a Bluetooth headset in HFP —
            // never produces that edge, so the IOProc never runs (zero
            // buffers, every rebuild identical), and on macOS 26.3 coreaudiod
            // parks other processes' input starts in BlockStartOnTapStart
            // behind the unstarted tap (#268). Nothing playing at all has the
            // same no-buffer signature (#270). Chromium's CATap loopback uses
            // this same tap-only, no-auto-start composition.
            cf::Boolean::value_false().as_type_ref(),
            tap_list.as_type_ref(),
        ],
    )
}

fn aggregate_input_asbd(device: &AggregateDevice) -> Option<cat::AudioStreamBasicDesc> {
    let address =
        ca::PropSelector::DEVICE_STREAMS.addr(ca::PropScope::INPUT, ca::PropElement::MAIN);
    let streams: Vec<ca::Stream> = device.prop_vec(&address).ok()?;
    streams.first()?.virtual_format().ok()
}

/// The stream's virtual format describes what Core Audio hands the IOProc.
/// The tap can still report 48 kHz when the aggregate delivers 16 kHz in HFP.
fn io_format(
    aggregate: Option<cat::AudioStreamBasicDesc>,
    tap: impl FnOnce() -> Result<cat::AudioStreamBasicDesc, TapError>,
) -> Result<StreamFormat, TapError> {
    let asbd = match aggregate {
        Some(asbd) if asbd.sample_rate != 0.0 && asbd.channels_per_frame != 0 => asbd,
        _ => tap()?,
    };
    let channels = u16::try_from(asbd.channels_per_frame).map_err(|_| {
        TapError::FormatUnsupported("System audio channel count is too large".into())
    })?;
    let format = StreamFormat::new(asbd.sample_rate as u32, channels, SampleFormat::F32);
    let bytes_per_frame = u32::from(channels) * size_of::<f32>() as u32;
    if !asbd.sample_rate.is_finite()
        || asbd.sample_rate.fract() != 0.0
        || !format.is_plausible()
        || !asbd.is_native_endian()
        || !asbd
            .format_flags
            .contains(cat::audio::FormatFlags::NATIVE_FLOAT_PACKED)
        || asbd.bits_per_channel != 32
        || asbd.frames_per_packet != 1
        || asbd.bytes_per_frame != bytes_per_frame
        || asbd.bytes_per_packet != bytes_per_frame
        || (!asbd.is_interleaved() && channels != 1)
    {
        return Err(TapError::FormatUnsupported(
            "System audio must provide a known-rate, native packed Float32 interleaved stream (or mono Float32)".into(),
        ));
    }
    Ok(format)
}

impl Drop for SystemTap {
    fn drop(&mut self) {
        // Revoke the application sink even when callers rely on Drop alone.
        let _ = crate::tap::AudioTap::stop(self);
    }
}

impl crate::tap::AudioTap for SystemTap {
    fn id(&self) -> &TapId {
        &self.id
    }

    fn format(&self) -> StreamFormat {
        self.running.as_ref().map_or(self.hint, |r| r.format)
    }

    fn format_is_authoritative(&self) -> bool {
        self.running.is_some()
    }

    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        self.start_cancellable(sink, &|| false)
    }

    fn start_cancellable(
        &mut self,
        sink: Box<dyn FrameSink>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StreamFormat, TapError> {
        NativeAssets::check_system()?;
        if cancelled() {
            return Err(TapError::platform("system tap setup cancelled"));
        }
        if self.running.is_some() {
            return Err(TapError::platform("tap is already started"));
        }
        // Initialize the capture epoch/timebase on the control thread before
        // native startup can invoke the real-time callback.
        let _ = clock::host_ns();
        if let Some(failure) = &self.cleanup_failure {
            return Err(failure.error());
        }
        match self.build(sink, cancelled) {
            Ok(running) => {
                let format = running.format;
                self.running = Some(running);
                Ok(format)
            }
            Err(error) => {
                self.cleanup_failure = Failure::from_error(&error);
                self.state
                    .sink
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                Err(error)
            }
        }
    }

    fn stop(&mut self) -> Result<(), TapError> {
        self.stop_observed(&mut || {})
    }
    fn stop_observed(&mut self, stopped: &mut dyn FnMut()) -> Result<(), TapError> {
        // Revoke application delivery and finish any admitted sink call before
        // entering native Stop/unregistration. Retained failed callbacks see None.
        let active = self
            .state
            .sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(active) = active {
            eprintln!(
                "fotw-audio: system tap {} output_channels={:?} input_rms={:?}",
                self.id,
                active.output_channels,
                active.level.input_rms(),
            );
        }
        if let Some(failure) = &self.cleanup_failure {
            if failure.state.capture_stopped() {
                stopped();
            }
            return Err(failure.error());
        }
        let result = match self.running.take() {
            Some(mut running) => running.capture.close_observed(stopped),
            None => {
                stopped();
                Ok(())
            }
        };
        if let Err(error) = &result {
            self.cleanup_failure = Failure::from_error(error);
        }
        result
    }
}

#[cfg(test)]
mod exclusion_tests {
    use super::*;
    #[test]
    fn owned_bundle_descriptor_preserves_stable_selectors_without_opening_capture() {
        if !cidre::api::macos_available("26.0") {
            return;
        }
        let desc = exclusion_description(&[
            AppRef::BundleId("com.spotify.client".into()),
            AppRef::BundleId("com.brave.Browser.helper".into()),
        ])
        .unwrap();
        assert!(desc.processes().is_empty());
        // SAFETY: availability was checked; these getters read only our own descriptor.
        unsafe {
            assert!(desc.is_process_restore_enabled());
            let ids: Vec<_> = desc.bundle_ids().iter().map(|id| id.to_string()).collect();
            assert_eq!(ids, ["com.brave.Browser.helper", "com.spotify.client"]);
        }
    }
}

#[cfg(test)]
mod bluetooth_route_tests {
    //! A Bluetooth headset used as both mic and speaker runs in HFP: the
    //! output device is 16 kHz mono while the global tap still describes a
    //! 48 kHz stereo mixdown. None of these tests open a device or create a
    //! tap; they check only the descriptions and arithmetic we hand Core Audio.
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn flag(dict: &cf::DictionaryOf<cf::String, cf::Type>, key: &cf::String) -> Option<bool> {
        dict.get(key)
            .map(|v| v.equal(cf::Boolean::value_true().as_type_ref()))
    }

    #[test]
    fn aggregate_starts_without_waiting_for_a_tapped_process_to_begin_rendering() {
        // With tap auto-start, AudioDeviceStart defers IO until a tapped
        // process *begins* receiving audio. A call that was already playing
        // through an HFP headset never produces that edge, so the IOProc never
        // runs, and coreaudiod parks other processes' input starts behind it.
        let dict = aggregate_description(cf::str!(c"agg-fixture"), cf::str!(c"tap-fixture"));
        assert_eq!(flag(&dict, agg::tap_auto_start()), Some(false));
        assert_eq!(flag(&dict, agg::is_private()), Some(true));
        assert_eq!(flag(&dict, agg::is_stacked()), Some(false));
        assert!(dict.get(agg::tap_list()).is_some());
        // No physical sub-device: the headset is never opened as a clock.
        assert!(dict.get(agg::sub_device_list()).is_none());
        assert!(dict.get(agg::main_sub_device()).is_none());
    }

    #[test]
    fn io_format_prefers_the_aggregate_hfp_rate_and_channels() {
        let hfp = cat::AudioStreamBasicDesc::common_f32(16_000.0, 1, true);
        assert_eq!(
            io_format(Some(hfp), || panic!(
                "aggregate already supplied the IOProc format"
            ))
            .unwrap(),
            StreamFormat::new(16_000, 1, SampleFormat::F32)
        );
    }

    #[test]
    fn io_format_falls_back_to_the_tap_when_the_aggregate_cannot_say() {
        let tap = || Ok(cat::AudioStreamBasicDesc::common_f32(48_000.0, 2, true));
        let expected = StreamFormat::new(48_000, 2, SampleFormat::F32);
        assert_eq!(io_format(None, tap).unwrap(), expected);
        let uninitialised = cat::AudioStreamBasicDesc::common_f32(0.0, 0, true);
        assert_eq!(io_format(Some(uninitialised), tap).unwrap(), expected);
    }

    #[test]
    fn io_format_rejects_a_known_unsupported_layout() {
        let planar = cat::AudioStreamBasicDesc::common_f32(48_000.0, 2, false);
        assert!(matches!(
            io_format(Some(planar), || panic!("aggregate supplied a known layout")),
            Err(TapError::FormatUnsupported(_))
        ));
    }

    struct Counting {
        samples: Arc<AtomicUsize>,
        errors: Arc<AtomicUsize>,
    }
    impl FrameSink for Counting {
        fn on_frames(&mut self, pcm: &[f32], _: crate::frames::CaptureTimestamp, _: FrameFlags) {
            self.samples.fetch_add(pcm.len(), Ordering::AcqRel);
        }
        fn on_error(&mut self, error: TapError) {
            assert!(matches!(error, TapError::StreamFormatChanged));
            self.errors.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn a_buffer_whose_layout_disagrees_with_the_format_is_a_fault_not_audio() {
        let samples = Arc::new(AtomicUsize::new(0));
        let errors = Arc::new(AtomicUsize::new(0));
        let state = IoState {
            sink: Mutex::new(Some(ActiveSink::new(
                Box::new(Counting {
                    samples: samples.clone(),
                    errors: errors.clone(),
                }),
                StreamFormat::new(48_000, 2, SampleFormat::F32),
                2,
                None,
            ))),
            device_frames: AtomicU64::new(0),
        };
        let mut pcm = [0.25_f32, -0.25, 0.5, -0.5];
        let buffer = |channels: u32, pcm: &mut [f32; 4]| cat::AudioBufList {
            number_buffers: 1,
            buffers: [cat::AudioBuf {
                number_channels: channels,
                data_bytes_size: 16,
                data: pcm.as_mut_ptr().cast(),
            }],
        };
        on_io(
            &state,
            &buffer(2, &mut pcm),
            2,
            &cat::AudioTimeStamp::invalid(),
        );
        assert_eq!(samples.load(Ordering::Acquire), 4);
        assert_eq!(state.device_frames.load(Ordering::Acquire), 2);

        // Reject a mono buffer under a stereo format, multiple buffers,
        // and a stereo buffer ending in a partial frame.
        let mut multiple = buffer(2, &mut pcm);
        multiple.number_buffers = 2;
        let mut partial = buffer(2, &mut pcm);
        partial.buffers[0].data_bytes_size = 12;
        for invalid in [buffer(1, &mut pcm), multiple, partial] {
            on_io(&state, &invalid, 2, &cat::AudioTimeStamp::invalid());
        }
        assert_eq!(samples.load(Ordering::Acquire), 4, "no samples appended");
        assert_eq!(state.device_frames.load(Ordering::Acquire), 2);
        assert_eq!(errors.load(Ordering::Acquire), 3);
    }
}
