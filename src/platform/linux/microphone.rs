use fotw_audio::{
    AudioTap, CaptureTimestamp, FrameFlags, FrameSink, SampleFormat, StreamFormat, TapError, TapId,
};
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

pub const INPUT_HELP: &str = "Check that the microphone is enabled and selected in Sound Settings, and that Murmur can access the PulseAudio or PipeWire audio server.";

pub struct Microphone {
    id: TapId,
    device: String,
    source: Option<Source>,
}

struct Source {
    child: Child,
    reader: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
}

impl Microphone {
    pub fn prepare() -> Result<crate::capture::PreparedInput, String> {
        // Resolve the executable without opening the microphone.
        let available = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                rustix::fs::access(dir.join("parec"), rustix::fs::Access::EXEC_OK).is_ok()
                    && dir.join("parec").is_file()
            })
        });
        if !available {
            return Err("Microphone recorder unavailable. Install the package that provides parec (PulseAudio utilities), then retry.".into());
        }
        let default_source = Command::new("pactl")
            .arg("get-default-source")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|_| "Cannot check microphone selection. Install pactl (PulseAudio utilities), then retry.".to_string())?;
        if !default_source.status.success() {
            return Err("Cannot read the default microphone from the audio server.".into());
        }
        let device = std::str::from_utf8(&default_source.stdout)
            .map_err(|_| "Cannot identify the default microphone.")?
            .trim();
        if device.is_empty() || device == "@NONE@" || device.ends_with(".monitor") {
            return Err(
                "Select a microphone as the default input in Sound Settings, then retry.".into(),
            );
        }
        Ok(crate::capture::PreparedInput::new(Box::new(Self {
            id: TapId::mic(device),
            device: device.into(),
            source: None,
        })))
    }
}

impl AudioTap for Microphone {
    fn id(&self) -> &TapId {
        &self.id
    }
    fn format(&self) -> StreamFormat {
        StreamFormat::new(16_000, 1, SampleFormat::I16)
    }
    fn format_is_authoritative(&self) -> bool {
        self.source.is_some()
    }
    fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        if self.source.is_some() {
            return Err(TapError::AlreadyRunning);
        }

        let mut command = Command::new("parec");
        command
            .args([
                "--raw",
                "--device",
                &self.device,
                "--format=s16le",
                "--rate=16000",
                "--channels=1",
                "--latency-msec=40",
                "--client-name=Murmur",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Kill the recorder if its owner dies before it can close the stream.
        // SAFETY: only prctl and getppid are called between fork and exec.
        #[cfg(target_os = "linux")]
        unsafe {
            let parent = rustix::process::getpid();
            command.pre_exec(move || {
                rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ))?;
                if rustix::process::getppid() != Some(parent) {
                    return Err(std::io::Error::from_raw_os_error(
                        rustix::io::Errno::PIPE.raw_os_error(),
                    ));
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|error| TapError::io("starting parec", error))?;
        let mut output = child.stdout.take().expect("piped audio");
        let stopping = Arc::new(AtomicBool::new(false));
        let reader_stopping = stopping.clone();
        let reader = thread::Builder::new()
            .name("murmur-pulse-reader".into())
            .spawn(move || {
                let mut bytes = [0; 640];
                let mut samples = [0.0; 320];
                let mut frames = 0;
                while output.read_exact(&mut bytes).is_ok() {
                    for (sample, pair) in samples.iter_mut().zip(bytes.chunks_exact(2)) {
                        *sample = f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
                    }
                    sink.on_frames(
                        &samples,
                        CaptureTimestamp::new(frames, fotw_audio::clock::host_ns()),
                        FrameFlags::TIMESTAMP_ERROR,
                    );
                    frames += samples.len() as u64;
                }
                if !reader_stopping.load(Ordering::Acquire) {
                    sink.on_error(TapError::platform("Microphone recorder disconnected"));
                }
            });
        match reader {
            Ok(reader) => {
                self.source = Some(Source {
                    child,
                    reader,
                    stopping,
                })
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(TapError::io("starting microphone reader", error));
            }
        }
        Ok(self.format())
    }
    fn stop(&mut self) -> Result<(), TapError> {
        if let Some(source) = &mut self.source {
            source.stopping.store(true, Ordering::Release);
            let _ = source.child.kill();
            source
                .child
                .wait()
                .map_err(|error| TapError::io("reaping parec", error))?;
            let source = self.source.take().expect("owned recorder");
            source.reader.join().map_err(|_| TapError::Cleanup {
                state: fotw_audio::CleanupState::Released,
                message: "Microphone reader crashed".into(),
            })?;
        }
        Ok(())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
