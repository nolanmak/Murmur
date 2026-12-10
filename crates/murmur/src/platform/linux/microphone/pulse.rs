//! Minimal dynamically loaded libpulse client. All handles and callbacks stay
//! on the reader thread. The same protocol works with pipewire-pulse.
use fotw_audio::{CaptureTimestamp, FrameFlags, FrameSink, TapError, TapId};
use libloading::Library;
use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

// Prefix of pa_server_info, through default_source_name.
#[repr(C)]
struct ServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: SampleSpec,
    default_sink_name: *const c_char,
    default_source_name: *const c_char,
}

type Handle = *mut c_void;
type StreamCallback = unsafe extern "C" fn(Handle, Handle);
type ServerCallback = unsafe extern "C" fn(Handle, *const ServerInfo, Handle);

macro_rules! pulse_api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?),* $(,)?) => {
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            _library: Library,
        }

        impl Api {
            fn load() -> Result<Self, TapError> {
                // SAFETY: load the system PulseAudio client ABI and retain its
                // library for the entire lifetime of the resolved functions.
                unsafe {
                    let library = Library::new("libpulse.so.0").map_err(|_| unavailable())?;
                    Ok(Self {
                        $($name: *library.get(concat!(stringify!($name), "\0").as_bytes())
                            .map_err(|_| unavailable())?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

pulse_api! {
    pa_mainloop_new: fn() -> Handle,
    pa_mainloop_free: fn(Handle),
    pa_mainloop_get_api: fn(Handle) -> Handle,
    pa_mainloop_iterate: fn(Handle, c_int, *mut c_int) -> c_int,
    pa_context_new: fn(Handle, *const c_char) -> Handle,
    pa_context_connect: fn(Handle, *const c_char, c_int, Handle) -> c_int,
    pa_context_get_state: fn(Handle) -> c_int,
    pa_context_get_server_info: fn(Handle, ServerCallback, Handle) -> Handle,
    pa_context_disconnect: fn(Handle),
    pa_context_unref: fn(Handle),
    pa_operation_get_state: fn(Handle) -> c_int,
    pa_operation_cancel: fn(Handle),
    pa_operation_unref: fn(Handle),
    pa_stream_new: fn(Handle, *const c_char, *const SampleSpec, Handle) -> Handle,
    pa_stream_connect_record: fn(Handle, *const c_char, *const BufferAttr, c_int) -> c_int,
    pa_stream_get_state: fn(Handle) -> c_int,
    pa_stream_get_device_name: fn(Handle) -> *const c_char,
    pa_stream_set_overflow_callback: fn(Handle, StreamCallback, Handle),
    pa_stream_peek: fn(Handle, *mut *const u8, *mut usize) -> c_int,
    pa_stream_drop: fn(Handle) -> c_int,
    pa_stream_disconnect: fn(Handle) -> c_int,
    pa_stream_unref: fn(Handle),
}

const CONTEXT_READY: c_int = 4;
const STREAM_READY: c_int = 2;
const OPERATION_RUNNING: c_int = 0;
const S16LE: c_int = 3;
const DONT_MOVE: c_int = 0x0200;
const ADJUST_LATENCY: c_int = 0x2000;
const POLL: Duration = Duration::from_millis(5);
const ROUTE_POLL: Duration = Duration::from_millis(250);
const BYTE_LIMIT: usize = 32_000;

fn unavailable() -> TapError {
    TapError::platform("Cannot open microphone through the PulseAudio client")
}

pub(super) struct Capture {
    api: Api,
    mainloop: NonNull<c_void>,
    context: Option<NonNull<c_void>>,
    stream: Option<NonNull<c_void>>,
    device: CString,
    overflowed: Box<Cell<bool>>,
}

impl Capture {
    pub(super) fn open(device: &str) -> Result<Self, TapError> {
        let device = CString::new(device).map_err(|_| unavailable())?;
        let api = Api::load()?;
        let deadline = Instant::now() + Duration::from_millis(1750);
        // SAFETY: the mainloop owns its API pointer. Context and stream are
        // retained until Drop, and all iterations run on this same thread.
        unsafe {
            let mainloop = NonNull::new((api.pa_mainloop_new)()).ok_or_else(unavailable)?;
            let mut capture = Self {
                api,
                mainloop,
                context: None,
                stream: None,
                device,
                overflowed: Box::new(Cell::new(false)),
            };
            let api = &capture.api;
            let context = (api.pa_context_new)(
                (api.pa_mainloop_get_api)(mainloop.as_ptr()),
                c"Murmur".as_ptr(),
            );
            capture.context = Some(NonNull::new(context).ok_or_else(unavailable)?);
            if (api.pa_context_connect)(context, ptr::null(), 0, ptr::null_mut()) < 0 {
                return Err(unavailable());
            }
            capture.wait_ready(
                deadline,
                || (api.pa_context_get_state)(context),
                CONTEXT_READY,
            )?;
            let spec = SampleSpec {
                format: S16LE,
                rate: 16_000,
                channels: 1,
            };
            let attr = BufferAttr {
                maxlength: BYTE_LIMIT as u32,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: 640,
            };
            let stream =
                (api.pa_stream_new)(context, c"Dictation".as_ptr(), &spec, ptr::null_mut());
            capture.stream = Some(NonNull::new(stream).ok_or_else(unavailable)?);
            (api.pa_stream_set_overflow_callback)(
                stream,
                mark_overflow,
                ptr::from_ref(capture.overflowed.as_ref()).cast_mut().cast(),
            );
            if (api.pa_stream_connect_record)(
                stream,
                capture.device.as_ptr(),
                &attr,
                DONT_MOVE | ADJUST_LATENCY,
            ) < 0
            {
                return Err(unavailable());
            }
            capture.wait_ready(deadline, || (api.pa_stream_get_state)(stream), STREAM_READY)?;
            if !capture.device_matches(stream) || !capture.default_matches(deadline)? {
                return Err(unavailable());
            }
            Ok(capture)
        }
    }

    fn iterate(&self) -> Result<(), TapError> {
        // SAFETY: the mainloop is live and we never block inside its iteration.
        if unsafe { (self.api.pa_mainloop_iterate)(self.mainloop.as_ptr(), 0, ptr::null_mut()) } < 0
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn wait_ready(
        &self,
        deadline: Instant,
        state: impl Fn() -> c_int,
        ready: c_int,
    ) -> Result<(), TapError> {
        loop {
            let state = state();
            if state == ready {
                return Ok(());
            }
            // Both libpulse state enums order failed/terminated after ready.
            if state > ready || Instant::now() >= deadline {
                return Err(unavailable());
            }
            self.iterate()?;
            thread::sleep(POLL);
        }
    }

    fn device_matches(&self, stream: Handle) -> bool {
        // SAFETY: the returned name is owned by the live stream and used
        // before the next mainloop iteration.
        unsafe {
            let name = (self.api.pa_stream_get_device_name)(stream);
            !name.is_null() && CStr::from_ptr(name) == self.device.as_c_str()
        }
    }

    fn default_matches(&self, deadline: Instant) -> Result<bool, TapError> {
        struct Query<'a> {
            expected: &'a CStr,
            matches: bool,
        }
        unsafe extern "C" fn server_info(_: Handle, info: *const ServerInfo, data: Handle) {
            // SAFETY: libpulse calls synchronously from iterate, before the
            // caller cancels the operation and releases its stack query.
            let query = unsafe { &mut *data.cast::<Query<'_>>() };
            if let Some(info) = unsafe { info.as_ref() } {
                let name = info.default_source_name;
                query.matches =
                    !name.is_null() && unsafe { CStr::from_ptr(name) } == query.expected;
            }
        }

        let mut query = Query {
            expected: &self.device,
            matches: false,
        };
        let context = self.context.expect("connected context").as_ptr();
        // SAFETY: the callback's stack pointer remains valid until the
        // operation is completed or cancelled and unreferenced below.
        unsafe {
            let op = (self.api.pa_context_get_server_info)(
                context,
                server_info,
                ptr::from_mut(&mut query).cast(),
            );
            let op = NonNull::new(op).ok_or_else(unavailable)?.as_ptr();
            let result = loop {
                if (self.api.pa_operation_get_state)(op) != OPERATION_RUNNING {
                    break Ok(query.matches);
                }
                if Instant::now() >= deadline {
                    break Err(unavailable());
                }
                if let Err(error) = self.iterate() {
                    break Err(error);
                }
                thread::sleep(POLL);
            };
            (self.api.pa_operation_cancel)(op);
            (self.api.pa_operation_unref)(op);
            result
        }
    }

    pub(super) fn record(
        &mut self,
        sink: &mut dyn FrameSink,
        stopping: &AtomicBool,
        id: &TapId,
    ) -> Result<(), TapError> {
        let stream = self.stream.expect("opened stream").as_ptr();
        let mut frames = 0;
        let mut next_route = Instant::now() + ROUTE_POLL;

        loop {
            let draining = stopping.load(Ordering::Acquire);
            // Stop pumping the server on release. Preserve fragments already
            // queued by the last iteration before dropping the stream.
            if !draining {
                self.iterate()?;
            }
            if self.overflowed.get() {
                sink.on_frames(
                    &[],
                    CaptureTimestamp::new(frames, 0),
                    FrameFlags::DISCONTINUITY,
                );
                return Ok(());
            }
            // SAFETY: stream stays live for this entire loop.
            if unsafe { (self.api.pa_stream_get_state)(stream) } != STREAM_READY
                || !self.device_matches(stream)
            {
                return Err(TapError::DeviceInvalidated(id.clone()));
            }
            if !draining && Instant::now() >= next_route {
                if !self.default_matches(Instant::now() + ROUTE_POLL)? {
                    return Err(TapError::DeviceInvalidated(id.clone()));
                }
                next_route = Instant::now() + ROUTE_POLL;
                // The query iterated the mainloop and could have changed the
                // stream state. Recheck the pinned route before reading.
                continue;
            }

            let mut data = ptr::null();
            let mut size = 0;
            // SAFETY: a successful peek borrows a fragment until stream_drop.
            unsafe {
                if (self.api.pa_stream_peek)(stream, &mut data, &mut size) < 0 {
                    return Err(TapError::DeviceInvalidated(id.clone()));
                }
                if size == 0 {
                    if draining {
                        return Ok(());
                    }
                    thread::sleep(POLL);
                    continue;
                }
                if data.is_null() || size > BYTE_LIMIT || !size.is_multiple_of(2) {
                    sink.on_frames(
                        &[],
                        CaptureTimestamp::new(frames, 0),
                        FrameFlags::DISCONTINUITY,
                    );
                    return Ok(());
                }
                emit_pcm(std::slice::from_raw_parts(data, size), sink, &mut frames);
                if (self.api.pa_stream_drop)(stream) < 0 {
                    return Err(TapError::DeviceInvalidated(id.clone()));
                }
            }
        }
    }
}

unsafe extern "C" fn mark_overflow(_: Handle, data: Handle) {
    // SAFETY: this points to the boxed flag retained until stream teardown.
    unsafe { &*data.cast::<Cell<bool>>() }.set(true);
}

fn emit_pcm(bytes: &[u8], sink: &mut dyn FrameSink, frames: &mut u64) {
    let mut samples = [0.0; 320];
    for bytes in bytes.chunks(samples.len() * 2) {
        let pcm = &mut samples[..bytes.len() / 2];
        for (sample, pair) in pcm.iter_mut().zip(bytes.chunks_exact(2)) {
            *sample = f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
        }
        sink.on_frames(
            pcm,
            CaptureTimestamp::new(*frames, fotw_audio::clock::host_ns()),
            FrameFlags::TIMESTAMP_ERROR,
        );
        *frames += pcm.len() as u64;
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: release in reverse ownership order while the library and
        // mainloop are still live. No callback outlives its operation.
        unsafe {
            if let Some(stream) = self.stream {
                (self.api.pa_stream_disconnect)(stream.as_ptr());
                (self.api.pa_stream_unref)(stream.as_ptr());
            }
            if let Some(context) = self.context {
                (self.api.pa_context_disconnect)(context.as_ptr());
                (self.api.pa_context_unref)(context.as_ptr());
            }
            (self.api.pa_mainloop_free)(self.mainloop.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Samples(Vec<f32>);

    impl FrameSink for Samples {
        fn on_frames(&mut self, pcm: &[f32], _: CaptureTimestamp, _: FrameFlags) {
            self.0.extend_from_slice(pcm);
        }

        fn on_error(&mut self, error: TapError) {
            panic!("unexpected fixture error: {error}");
        }
    }

    #[test]
    fn mono_linear16_preserves_endpoints_and_partial_fragments() {
        let pcm: Vec<i16> = [i16::MIN, -1, 0, 1, i16::MAX]
            .into_iter()
            .cycle()
            .take(321)
            .collect();
        let bytes: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let mut sink = Samples::default();
        let mut frames = 0;
        emit_pcm(&bytes, &mut sink, &mut frames);
        assert_eq!(frames, 321);
        assert_eq!(
            &sink.0[..5],
            &[-1.0, -1.0 / 32768.0, 0.0, 1.0 / 32768.0, 32767.0 / 32768.0]
        );
        assert_eq!(sink.0[320], -1.0);
    }
}
