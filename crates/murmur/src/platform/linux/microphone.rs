use fotw_audio::{
    AudioTap, CaptureTimestamp, FrameFlags, FrameSink, SampleFormat, StreamFormat, TapError, TapId,
};
use std::io::{Read, Seek};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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

pub fn default_input() -> Result<String, String> {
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
    let source = pactl(&["get-default-source"])?;
    let device = source.trim();
    if device.is_empty() || device == "@NONE@" || device.ends_with(".monitor") {
        return Err(
            "Select a microphone as the default input in Sound Settings, then retry.".into(),
        );
    }
    let state = pactl(&["get-source-mute", device])?;
    if !matches!(state.trim(), "Mute: yes" | "Mute: no") {
        return Err("Cannot verify the default microphone on the audio server.".into());
    }
    Ok(device.into())
}

fn pactl(args: &[&str]) -> Result<String, String> {
    const ERROR: &str = "Cannot query the microphone through pactl. Check that PulseAudio utilities and the audio server are available.";
    // A file keeps polling and reaping independent of pipe capacity and EOF.
    let mut output = tempfile::tempfile().map_err(|_| ERROR.to_string())?;
    let mut child = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|_| ERROR.to_string())?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ERROR.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(ERROR.into()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ERROR.into());
            }
        }
    }
    let mut value = String::new();
    output.rewind().map_err(|_| ERROR.to_string())?;
    output
        .take(4096)
        .read_to_string(&mut value)
        .map_err(|_| ERROR.to_string())?;
    Ok(value)
}

impl Microphone {
    pub fn prepare() -> Result<crate::capture::PreparedInput, String> {
        let device = default_input()?;
        Ok(crate::capture::PreparedInput::new(Box::new(Self {
            id: TapId::mic(&device),
            device,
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
