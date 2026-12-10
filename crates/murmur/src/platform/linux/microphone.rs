mod pulse;

use fotw_audio::{AudioTap, FrameSink, SampleFormat, StreamFormat, TapError, TapId};
use std::io::{Read, Seek};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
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
    reader: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
}

pub fn default_input() -> Result<String, String> {
    let source = pactl(&["get-default-source"])?;
    let device = source.trim();
    if device.is_empty() || !is_microphone(&pactl(&["list", "sources"])?, device) {
        return Err(
            "Select a microphone as the default input in Sound Settings, then retry.".into(),
        );
    }
    Ok(device.into())
}

fn is_microphone(inventory: &str, device: &str) -> bool {
    if device.ends_with(".monitor") {
        return false;
    }
    inventory.split("Source #").skip(1).any(|entry| {
        entry
            .lines()
            .any(|line| line.trim().strip_prefix("Name: ") == Some(device))
            && entry
                .lines()
                .any(|line| line.trim() == "Monitor of Sink: n/a")
    })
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
        .take(1024 * 1024 + 1)
        .read_to_string(&mut value)
        .map_err(|_| ERROR.to_string())?;
    if value.len() > 1024 * 1024 {
        return Err(ERROR.into());
    }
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
        let stopping = Arc::new(AtomicBool::new(false));
        let reader_stopping = stopping.clone();
        let device = self.device.clone();
        let id = self.id.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let reader = thread::Builder::new()
            .name("murmur-pulse-reader".into())
            .spawn(move || {
                let mut capture = match pulse::Capture::open(&device) {
                    Ok(capture) => capture,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok()
                    && let Err(error) = capture.record(&mut *sink, &reader_stopping, &id)
                {
                    sink.on_error(error);
                }
            })
            .map_err(|error| TapError::io("starting microphone reader", error))?;
        self.source = Some(Source { reader, stopping });
        started
            .recv()
            .map_err(|_| TapError::platform("Microphone reader exited"))??;
        Ok(self.format())
    }

    fn stop(&mut self) -> Result<(), TapError> {
        if let Some(source) = self.source.take() {
            source.stopping.store(true, Ordering::Release);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_inventory_requires_positive_non_monitor_evidence() {
        let inventory = "Source #1\n\tName: synthetic-mic\n\tMonitor of Sink: n/a\n\
                         Source #2\n\tName: synthetic-output\n\tMonitor of Sink: synthetic-sink\n\
                         Source #3\n\tName: incomplete\n\
                         Source #4\n\tName: synthetic.monitor\n\tMonitor of Sink: n/a\n";
        assert!(!is_microphone(inventory, "synthetic.monitor"));
        assert!(is_microphone(inventory, "synthetic-mic"));
        assert!(!is_microphone(inventory, "synthetic-output"));
        assert!(!is_microphone(inventory, "incomplete"));
        assert!(!is_microphone(inventory, "absent"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires consent and a real microphone selected in Linux Sound Settings"]
    fn native_default_microphone_delivers_frames() {
        use fotw_audio::{CaptureTimestamp, FrameFlags};
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct Observation {
            samples: AtomicUsize,
            failed: AtomicBool,
        }

        struct Counter(Arc<Observation>);

        impl FrameSink for Counter {
            fn on_frames(&mut self, pcm: &[f32], _: CaptureTimestamp, flags: FrameFlags) {
                if flags.contains(FrameFlags::DISCONTINUITY) {
                    self.0.failed.store(true, Ordering::Release);
                }
                self.0.samples.fetch_add(pcm.len(), Ordering::Relaxed);
            }

            fn on_error(&mut self, _: TapError) {
                self.0.failed.store(true, Ordering::Release);
            }
        }

        let device = default_input().expect("select a physical microphone");
        let mut microphone = Microphone {
            id: TapId::mic(&device),
            device,
            source: None,
        };
        let observation = Arc::new(Observation::default());
        let format = microphone
            .start(Box::new(Counter(observation.clone())))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while observation.samples.load(Ordering::Relaxed) < 1600
            && !observation.failed.load(Ordering::Acquire)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        microphone.stop().unwrap();
        assert_eq!(format, StreamFormat::new(16_000, 1, SampleFormat::I16));
        assert!(observation.samples.load(Ordering::Relaxed) >= 1600);
        assert!(!observation.failed.load(Ordering::Acquire));
    }
}
