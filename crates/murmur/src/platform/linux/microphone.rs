use fotw_audio::device_change::{DeviceChangeKind, DeviceChangeSignal};
use fotw_audio::{
    AudioTap, CaptureTimestamp, FrameFlags, FrameSink, SampleFormat, StreamFormat, TapError, TapId,
};
use std::io::{BufRead, BufReader, Read, Seek};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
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

/// A microphone the user can choose.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Input {
    /// The audio server's name for it, which survives a reconnection.
    pub name: String,
    pub label: String,
}

/// The saved choice. No name means whatever the system default is.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub microphone: Option<String>,
}

impl Choice {
    pub fn path() -> Result<PathBuf, String> {
        crate::speech::Settings::path().map(|path| path.with_file_name("microphone.json"))
    }
    /// An unreadable file is the system default, as if nothing was chosen.
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        const ERROR: &str = "Cannot save the microphone choice.";
        let parent = path.parent().ok_or(ERROR)?;
        std::fs::create_dir_all(parent).map_err(|_| ERROR)?;
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| ERROR)?;
        serde_json::to_writer(&mut file, self).map_err(|_| ERROR)?;
        file.persist(path).map_err(|_| ERROR)?;
        Ok(())
    }
}

/// Every microphone connected now. Monitors are left out: they carry what the
/// speakers are playing.
pub fn inputs() -> Result<Vec<Input>, String> {
    parse_inputs(&pactl(&["--format=json", "list", "sources"])?).ok_or_else(|| ERROR.into())
}

fn parse_inputs(json: &str) -> Option<Vec<Input>> {
    let sources: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    Some(
        sources
            .iter()
            .filter_map(|source| {
                let name = source.get("name")?.as_str()?;
                let monitor = is_monitor(name)
                    || source["properties"]["device.class"] == "monitor"
                    || source["monitor_source"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty());
                // The window sends a name back as one line.
                if monitor || name.is_empty() || name.contains(char::is_control) {
                    return None;
                }
                Some(Input {
                    name: name.into(),
                    label: source["description"].as_str().unwrap_or(name).into(),
                })
            })
            .collect(),
    )
}

fn is_monitor(name: &str) -> bool {
    name.ends_with(".monitor")
}

/// The microphone a dictation would use now. A chosen one that is not there is
/// an error, never a different microphone.
pub fn resolve(choice: &Choice) -> Result<String, String> {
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
    if let Some(device) = &choice.microphone {
        if is_monitor(device) || !connected(device) {
            return Err(
                "The chosen microphone is not connected. Connect it, or choose another above."
                    .into(),
            );
        }
        return Ok(device.clone());
    }
    let device = system_default()?;
    if !connected(&device) {
        return Err("Cannot verify the default microphone on the audio server.".into());
    }
    Ok(device)
}

fn system_default() -> Result<String, String> {
    let source = pactl(&["get-default-source"])?;
    let device = source.trim();
    if device.is_empty() || device == "@NONE@" || is_monitor(device) {
        return Err(
            "Select a microphone as the default input in Sound Settings, then retry.".into(),
        );
    }
    Ok(device.into())
}

fn connected(device: &str) -> bool {
    pactl(&["get-source-mute", device])
        .is_ok_and(|state| matches!(state.trim(), "Mute: yes" | "Mute: no"))
}

const ERROR: &str = "Cannot query the microphone through pactl. Check that PulseAudio utilities and the audio server are available.";

fn pactl(args: &[&str]) -> Result<String, String> {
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
        .take(1024 * 1024)
        .read_to_string(&mut value)
        .map_err(|_| ERROR.to_string())?;
    Ok(value)
}

/// Watches the audio server while a dictation records. When a microphone goes
/// away the server can move its recording to another one, and a new default
/// leaves the recording on the old one. Either ends the dictation instead.
struct Watch {
    events: Child,
    stopping: Arc<AtomicBool>,
}

impl fotw_audio::DeviceWatch for Watch {}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let _ = self.events.kill();
        let _ = self.events.wait();
    }
}

/// Whether an event can mean that the microphone in use is no longer right.
/// `source-output` is a recording, not a microphone.
fn concerns_microphone(event: &str) -> bool {
    event.contains(" on server #") || event.contains(" on source #")
}

impl Watch {
    fn start(
        device: String,
        follows_default: bool,
        changes: Arc<DeviceChangeSignal>,
    ) -> Result<Self, String> {
        const ERROR: &str = "Cannot monitor microphone changes; try again.";
        let mut command = Command::new("pactl");
        command
            .arg("subscribe")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        end_with_parent(&mut command);
        let mut events = command.spawn().map_err(|_| ERROR)?;
        let output = events.stdout.take().expect("piped events");
        let stopping = Arc::new(AtomicBool::new(false));
        let watch = Self {
            events,
            stopping: stopping.clone(),
        };
        thread::Builder::new()
            .name("murmur-pulse-events".into())
            .spawn(move || {
                let mut events = BufReader::new(output)
                    .lines()
                    .map_while(Result::ok)
                    .filter(|event| concerns_microphone(event));
                while events.next().is_some() {
                    if stopping.load(Ordering::Acquire) {
                        return;
                    }
                    let right = connected(&device)
                        && (!follows_default
                            || system_default().is_ok_and(|current| current == device));
                    if !right && !stopping.load(Ordering::Acquire) {
                        changes.raise(DeviceChangeKind::DefaultInput);
                        return;
                    }
                }
            })
            .map_err(|_| ERROR)?;
        Ok(watch)
    }
}

impl Microphone {
    pub fn prepare(
        choice: &Choice,
        changes: Arc<DeviceChangeSignal>,
    ) -> Result<crate::capture::PreparedInput, String> {
        let device = resolve(choice)?;
        let watch = Watch::start(device.clone(), choice.microphone.is_none(), changes)?;
        Ok(crate::capture::PreparedInput::watched(
            Box::new(Self {
                id: TapId::mic(&device),
                device,
                source: None,
            }),
            Box::new(watch),
        ))
    }
}

/// Kill the process if its owner dies before it can end it.
fn end_with_parent(command: &mut Command) {
    // SAFETY: only prctl and getppid are called between fork and exec.
    #[cfg(target_os = "linux")]
    unsafe {
        let parent = rustix::process::getpid();
        command.pre_exec(move || {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))?;
            if rustix::process::getppid() != Some(parent) {
                return Err(std::io::Error::from_raw_os_error(
                    rustix::io::Errno::PIPE.raw_os_error(),
                ));
            }
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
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
        end_with_parent(&mut command);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_microphones_are_offered() {
        let list = r#"[
            {"index":1,"name":"alsa_input.usb-desk.mono","description":"Desk Mic",
             "monitor_source":"","properties":{"device.class":"sound"}},
            {"index":2,"name":"alsa_output.pci.monitor","description":"Monitor of Speakers",
             "monitor_source":"alsa_output.pci","properties":{"device.class":"monitor"}},
            {"index":3,"name":"renamed_loopback","description":"Loopback",
             "monitor_source":"","properties":{"device.class":"monitor"}},
            {"index":4,"name":"two\nlines","description":"Odd","monitor_source":"","properties":{}},
            {"index":5,"name":"bluez_input.headset","properties":{}}
        ]"#;
        let input = |name: &str, label: &str| Input {
            name: name.into(),
            label: label.into(),
        };
        assert_eq!(
            parse_inputs(list).unwrap(),
            [
                input("alsa_input.usb-desk.mono", "Desk Mic"),
                input("bluez_input.headset", "bluez_input.headset"),
            ]
        );
        assert_eq!(parse_inputs("[]").unwrap(), []);
        assert_eq!(parse_inputs("Failure: No such entity"), None);
    }

    #[test]
    fn other_streams_do_not_end_a_dictation() {
        for (event, concerns) in [
            ("Event 'change' on server #-1", true),
            ("Event 'remove' on source #12", true),
            ("Event 'new' on source-output #40", false),
            ("Event 'change' on sink #1", false),
            ("Event 'change' on sink-input #7", false),
            ("Event 'new' on client #9", false),
        ] {
            assert_eq!(concerns_microphone(event), concerns, "{event}");
        }
    }

    #[test]
    fn a_choice_is_saved_and_an_unreadable_one_is_the_system_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings/microphone.json");
        assert_eq!(Choice::load(&path), Choice::default());
        let choice = Choice {
            microphone: Some("bluez_input.headset".into()),
        };
        choice.save(&path).unwrap();
        assert_eq!(Choice::load(&path), choice);
        std::fs::write(&path, "{").unwrap();
        assert_eq!(Choice::load(&path), Choice::default());
    }
}
