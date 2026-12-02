//! PipeWire capture through its session tools. The selected ALSA source is pinned
//! for the lifetime of the recording, including when the default changes.
use crate::{capture, cleanup_config::NetworkPolicy, vocabulary::ProfileFile as _};
use fotw_audio::{
    AudioTap, CaptureTimestamp, CleanupState, FrameFlags, FrameSink, SampleFormat, StreamFormat,
    TapError, TapId,
    device_change::{DeviceChangeKind, DeviceChangeSignal},
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;
use std::{
    io::{self, BufRead, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const FINISHED: u8 = 3;
const RATE: u32 = 48_000;
const MAX_GRAPH_BYTES: u64 = 4 * 1024 * 1024;
const GRAPH_ERROR: &str = "Cannot inspect PipeWire inputs; check that PipeWire and WirePlumber are running and accessible";
const START_ERROR: &str =
    "Cannot start PipeWire microphone; check input access and the selected device";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Source {
    name: String,
    serial: u64,
    node_id: u64,
}

struct Graph {
    sources: Vec<Source>,
    default: Option<String>,
    nodes: Vec<Value>,
}

impl Graph {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let nodes: Vec<Value> = serde_json::from_slice(bytes).map_err(|_| GRAPH_ERROR)?;
        let mut sources = Vec::new();
        let mut default = None;
        for node in &nodes {
            let props = &node["info"]["props"];
            if node["type"] == "PipeWire:Interface:Node"
                && props["media.class"] == "Audio/Source"
                && props["factory.name"] == "api.alsa.pcm.source"
                && let (Some(name), Some(serial), Some(node_id)) = (
                    props["node.name"].as_str(),
                    props["object.serial"].as_u64(),
                    node["id"].as_u64(),
                )
            {
                sources.push(Source {
                    name: name.into(),
                    serial,
                    node_id,
                });
            }
            if node["type"] == "PipeWire:Interface:Metadata"
                && node["props"]["metadata.name"] == "default"
                && let Some(entries) = node["metadata"].as_array()
            {
                for entry in entries {
                    if entry["subject"] == 0 && entry["key"] == "default.audio.source" {
                        let value = &entry["value"];
                        default = value["name"].as_str().map(str::to_owned).or_else(|| {
                            let metadata: Value = serde_json::from_str(value.as_str()?).ok()?;
                            metadata["name"].as_str().map(str::to_owned)
                        });
                    }
                }
            }
        }
        Ok(Self {
            sources,
            default,
            nodes,
        })
    }

    fn captures_from(&self, recorder: &str, source_id: u64) -> bool {
        let mut recorders = self.nodes.iter().filter(|node| {
            node["type"] == "PipeWire:Interface:Node"
                && node["info"]["props"]["node.name"].as_str() == Some(recorder)
        });
        let Some(recorder_id) = recorders.next().and_then(|node| node["id"].as_u64()) else {
            return false;
        };
        if recorders.next().is_some() {
            return false;
        }
        let mut linked = false;
        for node in &self.nodes {
            let link = &node["info"];
            if node["type"] == "PipeWire:Interface:Link"
                && link["input-node-id"].as_u64() == Some(recorder_id)
            {
                if link["output-node-id"].as_u64() != Some(source_id) {
                    return false;
                }
                linked = true;
            }
        }
        linked
    }

    fn select(&self, requested: Option<&str>) -> Result<&Source, String> {
        if self.sources.is_empty() {
            return Err("No supported ALSA microphone is available in PipeWire".into());
        }
        let name = requested.or(self.default.as_deref()).ok_or(
            "No default microphone is configured; select an input from murmur microphones",
        )?;
        self.sources.iter().find(|source| source.name == name).ok_or_else(|| {
            if requested.is_some() {
                "Selected microphone is unavailable; run murmur microphones".into()
            } else {
                "Default input is unavailable or unsupported; select an input from murmur microphones".into()
            }
        })
    }
}

struct AudioChild(Child);

impl AudioChild {
    fn stop_recording(&mut self) -> io::Result<bool> {
        if self.0.try_wait()?.is_some() {
            return Ok(false);
        }
        // Let pw-record flush its stdout while the reader drains it. A stuck
        // recorder still gets killed and reaped within the stop budget.
        if kill_process(Pid::from_child(&self.0), Signal::TERM).is_ok() {
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if self.0.try_wait()?.is_some() {
                    return Ok(true);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        self.0.kill()?;
        self.0.wait()?;
        Ok(true)
    }
}

impl Drop for AudioChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn audio_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("DEEPGRAM_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn graph() -> Result<Graph, String> {
    let mut child = AudioChild(
        audio_command("timeout")
            .args(["--kill-after=0.2s", "1s", "pw-dump"])
            .spawn()
            .map_err(|_| "Install PipeWire tools and GNU coreutils to enumerate microphones")?,
    );
    let mut bytes = Vec::new();
    child
        .0
        .stdout
        .take()
        .expect("piped graph")
        .take(MAX_GRAPH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| GRAPH_ERROR)?;
    if !child.0.wait().map_err(|_| GRAPH_ERROR)?.success() || bytes.len() as u64 > MAX_GRAPH_BYTES {
        return Err(GRAPH_ERROR.into());
    }
    Graph::parse(&bytes)
}

struct PipeWireTap {
    id: TapId,
    source: Source,
    follows_default: bool,
    changes: Arc<DeviceChangeSignal>,
    active: Option<Recording>,
}

struct Recording {
    child: AudioChild,
    verified: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    reader: JoinHandle<()>,
    route_stop: mpsc::Sender<()>,
    route: JoinHandle<()>,
}

impl PipeWireTap {
    fn prepare(requested: Option<&str>, changes: Arc<DeviceChangeSignal>) -> Result<Self, String> {
        let snapshot = graph()?;
        let source = snapshot.select(requested)?;
        Ok(Self {
            id: TapId::mic(&source.name),
            source: source.clone(),
            follows_default: requested.is_none(),
            changes,
            active: None,
        })
    }
}

fn read_pcm(
    mut pipe: impl Read,
    mut sink: Box<dyn FrameSink>,
    ready: mpsc::Sender<()>,
    verified: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    id: TapId,
) {
    // Keep read fragments aligned and drain complete samples from the last
    // short block when the recorder closes the pipe.
    let mut bytes = [0; RATE as usize / 100 * 2];
    let mut pcm = [0.0; RATE as usize / 100];
    let mut filled = 0;
    let mut frames = 0;
    let mut accept_block = verified.load(Ordering::Acquire);
    loop {
        let end = match pipe.read(&mut bytes[filled..]) {
            Ok(0) => true,
            Ok(count) => {
                filled += count;
                false
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if !end && filled < bytes.len() {
            continue;
        }
        let samples = &mut pcm[..filled / 2];
        if !samples.is_empty() {
            if frames == 0 {
                let _ = ready.send(());
            }
            if accept_block {
                for (sample, bytes) in samples.iter_mut().zip(bytes[..filled].chunks_exact(2)) {
                    *sample = f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0;
                }
                sink.on_frames(
                    samples,
                    CaptureTimestamp::new(frames, 0),
                    FrameFlags::empty(),
                );
            }
            frames += samples.len() as u64;
        }
        if end {
            break;
        }
        filled = 0;
        accept_block = verified.load(Ordering::Acquire);
    }
    if frames > 0 && !stopping.load(Ordering::Acquire) {
        sink.on_error(TapError::DeviceInvalidated(id));
    }
}

impl AudioTap for PipeWireTap {
    fn id(&self) -> &TapId {
        &self.id
    }

    fn format(&self) -> StreamFormat {
        StreamFormat::new(RATE, 1, SampleFormat::F32)
    }

    fn format_is_authoritative(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|recording| recording.verified.load(Ordering::Acquire))
    }

    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        if self.active.is_some() {
            return Err(TapError::AlreadyRunning);
        }
        let recorder = format!("murmur-mic-{}", std::process::id());
        let properties = serde_json::json!({
            "node.name": recorder,
            "node.dont-fallback": true,
            "node.dont-reconnect": true,
            "node.dont-move": true,
            "stream.capture.sink": false
        })
        .to_string();
        let mut child = AudioChild(
            audio_command("pw-record")
                .process_group(0)
                .args([
                    "--target",
                    &self.source.serial.to_string(),
                    "--properties",
                    &properties,
                    "--latency",
                    "10ms",
                    "--rate",
                    &RATE.to_string(),
                    "--channels",
                    "1",
                    "--format",
                    "s16",
                    "-",
                ])
                .spawn()
                .map_err(|_| TapError::platform(START_ERROR))?,
        );
        let serial = self.source.serial;
        let source_id = self.source.node_id;
        let requested = (!self.follows_default).then(|| self.source.name.clone());
        let changes = self.changes.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let route_stopping = stopping.clone();
        let started = Arc::new(AtomicBool::new(false));
        let route_started = started.clone();
        let route_requested = requested.clone();
        let route_recorder = recorder.clone();
        let (route_stop, stop) = mpsc::channel();
        let route = thread::Builder::new()
            .name("murmur-pipewire-route".into())
            .spawn(move || {
                loop {
                    let stopped = !matches!(
                        stop.recv_timeout(Duration::from_millis(300)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    );
                    let valid = graph().is_ok_and(|graph| {
                        graph
                            .select(route_requested.as_deref())
                            .is_ok_and(|source| source.serial == serial)
                            && (!route_started.load(Ordering::Acquire)
                                || route_stopping.load(Ordering::Acquire)
                                || graph.captures_from(&route_recorder, source_id))
                    });
                    if !valid {
                        changes.raise(DeviceChangeKind::DefaultInput);
                        break;
                    }
                    if stopped {
                        break;
                    }
                }
            })
            .map_err(|_| TapError::platform(START_ERROR))?;
        let (ready, first_frame) = mpsc::channel();
        let pipe = child.0.stdout.take().expect("piped microphone");
        let reader_stopping = stopping.clone();
        let reader_verified = started.clone();
        let id = self.id.clone();
        let reader = match thread::Builder::new()
            .name("murmur-pipewire-pcm".into())
            .spawn(move || read_pcm(pipe, sink, ready, reader_verified, reader_stopping, id))
        {
            Ok(reader) => reader,
            Err(_) => {
                let _ = route_stop.send(());
                let _ = route.join();
                return Err(TapError::platform(START_ERROR));
            }
        };
        self.active = Some(Recording {
            child,
            verified: started.clone(),
            stopping,
            reader,
            route_stop,
            route,
        });
        first_frame
            .recv_timeout(Duration::from_millis(1500))
            .map_err(|_| TapError::platform(START_ERROR))?;
        if !graph().is_ok_and(|graph| {
            graph
                .select(requested.as_deref())
                .is_ok_and(|source| source.serial == serial)
                && graph.captures_from(&recorder, source_id)
        }) {
            return Err(TapError::platform(START_ERROR));
        }
        started.store(true, Ordering::Release);
        Ok(self.format())
    }

    fn stop(&mut self) -> Result<(), TapError> {
        let Some(mut recording) = self.active.take() else {
            return Ok(());
        };
        recording.stopping.store(true, Ordering::Release);
        let _ = recording.route_stop.send(());
        let stopped = recording.child.stop_recording();
        drop(recording.child);
        let reader = recording.reader.join();
        let route = recording.route.join();
        if stopped.is_err() {
            return Err(TapError::Cleanup {
                state: CleanupState::Unconfirmed,
                message: "PipeWire recorder could not be reaped".into(),
            });
        }
        if matches!(stopped, Ok(false))
            || reader.is_err()
            || route.is_err()
            || self.changes.peek().contains(DeviceChangeKind::DefaultInput)
        {
            return Err(TapError::Cleanup {
                state: CleanupState::Released,
                message: "PipeWire microphone or route changed".into(),
            });
        }
        Ok(())
    }
}

impl Drop for PipeWireTap {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn microphones() -> Result<(), String> {
    let snapshot = graph()?;
    if snapshot.sources.is_empty() {
        return Err("No supported ALSA microphone is available in PipeWire".into());
    }
    for source in &snapshot.sources {
        println!(
            "{}{}",
            source.name.escape_default(),
            if snapshot.default.as_ref() == Some(&source.name) {
                " (default)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

pub fn dictate(args: &[String]) -> Result<(), String> {
    let source = match args {
        [] => None,
        [flag, name] if flag == "--source" => Some(name.clone()),
        _ => return Err("Usage: murmur dictate [--source NAME]".into()),
    };
    if NetworkPolicy::load(&NetworkPolicy::path()?)?.offline_all {
        return Err("Offline-all blocks Deepgram dictation".into());
    }
    let key = std::env::var("DEEPGRAM_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or("Supply DEEPGRAM_API_KEY in the local environment to use Deepgram dictation")?;
    let profile = crate::vocabulary::Profile::load(&crate::vocabulary::Profile::path()?)?;
    let control = Arc::new(AtomicU8::new(0));
    let receiving = Arc::new(AtomicBool::new(false));
    let changes = Arc::new(DeviceChangeSignal::default());
    let input = {
        let changes = changes.clone();
        capture::InputPreparation::new(move || {
            let tap = PipeWireTap::prepare(source.as_deref(), changes)?;
            Ok(capture::PreparedInput::new(Box::new(tap)))
        })
    };
    eprintln!("Opening microphone for Deepgram dictation. Enter stops, cancel or Ctrl-C cancels.");
    let input_control = control.clone();
    thread::Builder::new()
        .name("murmur-terminal-controls".into())
        .spawn(move || {
            let mut lines = io::stdin().lock().lines();
            if matches!(lines.next(), Some(Ok(line)) if line.trim().is_empty()) {
                input_control.store(1, Ordering::Release);
            } else {
                input_control.store(2, Ordering::Release);
                return;
            }
            // Keep accepting a cancel command while the provider finalizes.
            if lines
                .map_while(Result::ok)
                .any(|line| line.trim() == "cancel")
            {
                input_control
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                        (state != FINISHED).then_some(2)
                    })
                    .ok();
            }
        })
        .map_err(|_| "Cannot read dictation controls")?;
    let text = capture::block_on_detached(async {
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|_| "Cannot listen for Ctrl-C")?;
        let startup = capture::MicrophoneStartup::default();
        let attempt = capture::run_provider_raw_with_preparation(
            input,
            capture::CaptureProvider::Deepgram {
                key,
                endpoint: fotw_stt::DeepgramEndpoint::production(),
            },
            control.clone(),
            receiving.clone(),
            crate::fallback::Progress::default(),
            startup.clone(),
            changes,
            profile,
        );
        tokio::pin!(attempt);
        let mut status = tokio::time::interval(Duration::from_millis(50));
        let mut announced = false;
        let result = loop {
            tokio::select! {
                biased;
                _ = interrupt.recv() => {
                    control.store(2, Ordering::Release);
                    break attempt.await;
                }
                result = &mut attempt => break result,
                _ = status.tick(), if !announced => {
                    if startup.state() == capture::MicrophoneState::Capturing
                        && receiving.load(Ordering::Acquire) && control.load(Ordering::Acquire) == 0 {
                        eprintln!("Recording. Press Enter to stop.");
                        announced = true;
                    }
                }
            }
        };
        // The shared controller can return early on cancel while the native
        // owner cleans up. This one-shot command must keep that owner alive.
        tokio::time::timeout(
            capture::MIC_START_DEADLINE + capture::MIC_STOP_DEADLINE,
            async {
                while startup.state() != capture::MicrophoneState::Idle {
                    status.tick().await;
                }
            },
        )
        .await
        .map_err(|_| "Could not confirm PipeWire microphone cleanup")?;
        result
    })??;
    // Give a concurrent cancel and publication a single ordering point.
    if control
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            (state != 2).then_some(FINISHED)
        })
        .is_err()
    {
        return Err("Cancelled".into());
    }
    if text.is_empty() {
        eprintln!("No speech recognized.");
    } else {
        println!("{text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const GRAPH: &[u8] = br#"[
      {"id":12,"type":"PipeWire:Interface:Node","info":{"props":{
        "media.class":"Audio/Source","factory.name":"api.alsa.pcm.source",
        "node.name":"fixture_mic","object.serial":42}}},
      {"id":13,"type":"PipeWire:Interface:Node","info":{"props":{
        "media.class":"Audio/Source/Virtual","factory.name":"support.null-audio-sink",
        "node.name":"fixture_monitor","object.serial":43}}},
      {"id":14,"type":"PipeWire:Interface:Node","info":{"props":{
        "media.class":"Audio/Sink","factory.name":"api.alsa.pcm.sink",
        "node.name":"fixture_speakers","object.serial":44}}},
      {"type":"PipeWire:Interface:Metadata","props":{"metadata.name":"default"},"metadata":[
        {"subject":0,"key":"default.audio.source","type":"Spa:String:JSON",
         "value":{"name":"fixture_monitor"}}
      ]}
    ]"#;

    #[test]
    fn selects_only_alsa_capture_nodes_and_refuses_a_monitor_default() {
        let graph = Graph::parse(GRAPH).unwrap();
        assert_eq!(graph.sources.len(), 1);
        assert_eq!(graph.select(Some("fixture_mic")).unwrap().serial, 42);
        assert!(graph.select(Some("fixture_monitor")).is_err());
        assert!(graph.select(None).unwrap_err().contains("Default input"));
        let graph = Graph::parse(b"[]").unwrap();
        assert!(graph.select(None).unwrap_err().contains("No supported"));
    }

    #[test]
    fn reads_the_effective_default_from_pipewire_metadata() {
        let mut json: Value = serde_json::from_slice(GRAPH).unwrap();
        json[3]["metadata"][0]["value"] = serde_json::json!({"name": "fixture_mic"});
        let graph = Graph::parse(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(graph.select(None).unwrap().serial, 42);
        json[3]["metadata"][0]["value"] = serde_json::json!("{\"name\":\"fixture_mic\"}");
        let graph = Graph::parse(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(graph.select(None).unwrap().serial, 42);
    }

    #[test]
    fn recorder_requires_links_exclusively_from_the_selected_source() {
        let mut nodes: Vec<Value> = serde_json::from_slice(GRAPH).unwrap();
        nodes.push(serde_json::json!({
            "id": 15, "type": "PipeWire:Interface:Node",
            "info": {"props": {"node.name": "fixture_recorder"}}
        }));
        let parse = |nodes: &[Value]| Graph::parse(&serde_json::to_vec(nodes).unwrap()).unwrap();
        assert!(!parse(&nodes).captures_from("fixture_recorder", 12));
        nodes.push(serde_json::json!({
            "type": "PipeWire:Interface:Link",
            "info": {"input-node-id": 15, "output-node-id": 12}
        }));
        assert!(parse(&nodes).captures_from("fixture_recorder", 12));
        nodes.push(serde_json::json!({
            "type": "PipeWire:Interface:Link",
            "info": {"input-node-id": 15, "output-node-id": 13}
        }));
        assert!(!parse(&nodes).captures_from("fixture_recorder", 12));
    }

    #[derive(Default)]
    struct Observed {
        frames: AtomicUsize,
        nonzero: AtomicUsize,
        errors: AtomicUsize,
    }

    struct Probe(Arc<Observed>);

    impl FrameSink for Probe {
        fn on_frames(&mut self, samples: &[f32], _: CaptureTimestamp, _: FrameFlags) {
            self.0.frames.fetch_add(samples.len(), Ordering::Relaxed);
            self.0.nonzero.fetch_add(
                samples.iter().filter(|sample| **sample != 0.0).count(),
                Ordering::Relaxed,
            );
        }

        fn on_error(&mut self, _: TapError) {
            self.0.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn pcm_reader_keeps_aligned_frames_and_reports_unexpected_end() {
        struct Fragmented<'a>(&'a [u8]);
        impl Read for Fragmented<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let len = buf.len().min(3);
                self.0.read(&mut buf[..len])
            }
        }

        let samples: Vec<u8> = [0i16, i16::MIN, i16::MAX]
            .into_iter()
            .cycle()
            .take(480)
            .flat_map(i16::to_le_bytes)
            .collect();
        let observed = Arc::new(Observed::default());
        let (ready, first_frame) = mpsc::channel();
        read_pcm(
            Fragmented(&samples),
            Box::new(Probe(observed.clone())),
            ready,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            TapId::mic("fixture"),
        );
        first_frame.try_recv().unwrap();
        assert_eq!(observed.frames.load(Ordering::Relaxed), 480);
        assert_eq!(observed.nonzero.load(Ordering::Relaxed), 320);
        assert_eq!(observed.errors.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn pcm_reader_drains_the_last_complete_sample_on_stop() {
        let mut bytes = vec![0; 480 * 2];
        bytes.extend(i16::MAX.to_le_bytes());
        let observed = Arc::new(Observed::default());
        let (ready, _) = mpsc::channel();
        read_pcm(
            bytes.as_slice(),
            Box::new(Probe(observed.clone())),
            ready,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            TapId::mic("fixture"),
        );
        assert_eq!(observed.frames.load(Ordering::Relaxed), 481);
        assert_eq!(observed.nonzero.load(Ordering::Relaxed), 1);
        assert_eq!(observed.errors.load(Ordering::Relaxed), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires consent and a selected physical PipeWire microphone"]
    fn native_pipewire_microphone() {
        let source = std::env::var("MURMUR_TEST_MIC_SOURCE")
            .expect("select a physical source with MURMUR_TEST_MIC_SOURCE");
        let changes = Arc::new(DeviceChangeSignal::default());
        let mut tap = PipeWireTap::prepare(Some(&source), changes).unwrap();
        let observed = Arc::new(Observed::default());
        tap.start(Box::new(Probe(observed.clone()))).unwrap();
        thread::sleep(Duration::from_secs(2));
        tap.stop().unwrap();
        assert!(observed.frames.load(Ordering::Relaxed) >= RATE as usize);
        assert!(observed.nonzero.load(Ordering::Relaxed) > 0);
        assert_eq!(observed.errors.load(Ordering::Relaxed), 0);
    }
}
