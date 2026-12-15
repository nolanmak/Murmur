//! Device-free capture and recovery over the same session WAL as native capture.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fotw_audio::platform::file::{FileAudioSource, ReplaySpeed};
use fotw_audio::{AudioTap, CaptureTimestamp, FrameFlags, FrameSink, TapError, TapId, wav};
use fotw_pipeline::capture_clock::CaptureOwner;
use fotw_pipeline::resample::{ArchiveConverter, Downmixer};
use fotw_pipeline::wal::{SessionState, SessionWal, SttRecord, TrackFormat};
use fotw_stt::local::{Chunk, LocalStreamConfig, Recognized, Recognizer, segments_for};
use fotw_stt::{Source, SttError, TranscriptSegment};

const BATCH_MS: u64 = 20_000;
const SPEECH_RATE: u32 = 16_000;

pub fn transcribe(args: &[String]) -> Result<(), String> {
    let (input, options) = Options::parse(args, Mode::Transcribe)?;
    let wav = wav::read(input).map_err(message)?;
    let format = TrackFormat::new(wav.format.sample_rate_hz, wav.format.channels);
    if !wav.format.is_plausible() || wav.format.channels > 32 || wav.frames() == 0 {
        return Err("WAV needs a supported format and at least one complete frame".into());
    }
    let mut engine = Batch::open(&options)?;
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let batch_samples = frames_at(BATCH_MS, format) as usize * usize::from(format.channels);
    for (index, samples) in wav.samples.chunks(batch_samples).enumerate() {
        for segment in engine.run("file", index as u64 * BATCH_MS, canonical(samples, format)?)? {
            serde_json::to_writer(&mut output, &segment).map_err(message)?;
            writeln!(output).map_err(message)?;
        }
    }
    Ok(())
}

pub fn recover(args: &[String]) -> Result<(), String> {
    let (dir, options) = Options::parse(args, Mode::Recover)?;
    rebuild(&dir, &options)?;
    println!("{}", dir.display());
    Ok(())
}

pub fn record(args: &[String]) -> Result<(), String> {
    let (_, options) = Options::parse(args, Mode::Record)?;
    let input = options
        .input
        .as_ref()
        .ok_or("file recording requires --input <wav>")?;
    let mut data = wav::read(input).map_err(message)?;
    let format = TrackFormat::new(data.format.sample_rate_hz, data.format.channels);
    if !data.format.is_plausible() || data.format.channels > 32 {
        return Err(format!("invalid WAV format: {}", data.format));
    }
    let frames = options.duration.map_or(data.frames() as u64, |ms| {
        frames_at(ms, format).min(data.frames() as u64)
    });
    if frames == 0 {
        return Err("the requested recording has no audio frames".into());
    }
    data.samples
        .truncate(frames as usize * usize::from(format.channels));
    if data.samples.iter().any(|sample| !sample.is_finite()) {
        return Err("WAV contains non-finite samples".into());
    }
    let root = options
        .output
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("fotw-sessions"));
    fs::create_dir_all(&root).map_err(message)?;
    let wal = SessionWal::create_with_formats(&root, format, None).map_err(message)?;
    let dir = wal.dir().to_owned();
    let capture = Arc::new(Mutex::new(FileCapture { wal, error: None }));
    let mut source = FileAudioSource::from_wav(
        TapId::system_default(),
        data,
        ReplaySpeed::Multiplier(options.speed.unwrap_or(1.0)),
    );
    source
        .start(Box::new(FileSink(Arc::clone(&capture))))
        .map_err(message)?;
    source.wait_for_completion();
    source.stop().map_err(message)?;
    let FileCapture { mut wal, error } = Arc::into_inner(capture)
        .ok_or("file replay did not release its capture sink")?
        .into_inner()
        .map_err(message)?;
    if let Some(error) = error {
        return Err(format!(
            "capture stopped with recoverable data in {}: {error}",
            dir.display()
        ));
    }
    let delivered = source.delivered_frames();
    drop(source);
    if delivered != frames {
        return Err(format!(
            "file replay ended early; partial session at {}",
            dir.display()
        ));
    }
    wal.checkpoint_capture(ms_at(frames, format), true)
        .map_err(message)?;
    let (_, _lease) = wal.finalize_keeping_lease().map_err(message)?;
    rebuild_locked(&dir, &options)
        .map_err(|err| format!("recorded to {}; recovery failed: {err}", dir.display()))?;
    println!("{}", dir.display());
    Ok(())
}

// FileAudioSource invokes this on its ordinary replay worker. It is never a
// native audio callback, so it can apply backpressure while the WAL is flushed.
struct FileCapture {
    wal: SessionWal,
    error: Option<String>,
}

struct FileSink(Arc<Mutex<FileCapture>>);

impl FrameSink for FileSink {
    fn on_frames(&mut self, pcm: &[f32], _: CaptureTimestamp, _: FrameFlags) {
        let mut capture = self.0.lock().unwrap();
        if capture.error.is_none() {
            capture.error = capture.wal.write_system(pcm).err().map(message);
        }
    }

    fn on_error(&mut self, error: TapError) {
        self.0.lock().unwrap().error = Some(error.to_string());
    }
}

#[derive(Default)]
struct Options {
    provider: Option<String>,
    model: Option<PathBuf>,
    summary_config: Option<PathBuf>,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    duration: Option<u64>,
    speed: Option<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Record,
    Recover,
    Transcribe,
}

impl Options {
    fn parse(args: &[String], mode: Mode) -> Result<(PathBuf, Self), String> {
        let recording = mode == Mode::Record;
        let mut args = args.iter();
        let path = if !recording {
            args.next()
                .filter(|arg| !arg.is_empty() && !arg.starts_with("--"))
                .map(PathBuf::from)
                .ok_or("expected an input path")?
        } else {
            PathBuf::new()
        };
        let mut options = Self::default();
        let mut seen = std::collections::HashSet::new();
        while let Some(flag) = args.next() {
            if !seen.insert(flag) {
                return Err(format!("duplicate option {flag}"));
            }
            let value = args
                .next()
                .filter(|arg| !arg.is_empty() && !arg.starts_with("--"))
                .ok_or_else(|| format!("{flag} requires a value"))?;
            match flag.as_str() {
                "--provider" if matches!(value.as_str(), "mock" | "whisper" | "local") => {
                    options.provider = Some(value.clone());
                }
                "--provider" => {
                    return Err(format!("unknown provider {value}; use whisper or mock"));
                }
                "--model" => options.model = Some(value.into()),
                "--summary-config" if mode != Mode::Transcribe => {
                    options.summary_config = Some(value.into())
                }
                "--backend" if recording && value == "file" => (),
                "--input" if recording => options.input = Some(value.into()),
                "--output" if recording => options.output = Some(value.into()),
                "--duration" if recording => options.duration = Some(duration_ms(value)?),
                "--speed" if recording => {
                    options.speed = Some(
                        value
                            .strip_suffix('x')
                            .and_then(|v| v.parse::<f32>().ok())
                            .filter(|speed| speed.is_finite() && *speed >= 1.0)
                            .ok_or("--speed must be a finite multiplier of at least 1x")?,
                    );
                }
                _ => return Err(format!("unsupported option {flag} {value}")),
            }
        }
        if options.provider.as_deref() == Some("mock") && options.model.is_some() {
            return Err("--model requires the whisper provider".into());
        }
        Ok((path, options))
    }
}

fn duration_ms(value: &str) -> Result<u64, String> {
    let (number, scale) = if let Some(v) = value.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = value.strip_suffix('h') {
        (v, 3_600_000)
    } else {
        (value.strip_suffix('s').unwrap_or(value), 1_000)
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            format!("invalid duration {value}; use whole seconds, minutes (m), or hours (h)")
        })
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn frames_at(ms: u64, format: TrackFormat) -> u64 {
    (u128::from(ms) * u128::from(format.sample_rate_hz) / 1000)
        .try_into()
        .unwrap_or(u64::MAX)
}

fn ms_at(frames: u64, format: TrackFormat) -> u64 {
    (u128::from(frames) * 1000 / u128::from(format.sample_rate_hz))
        .try_into()
        .unwrap_or(u64::MAX)
}

fn canonical(samples: &[f32], format: TrackFormat) -> Result<Vec<f32>, String> {
    let mut converter =
        ArchiveConverter::new(format.sample_rate_hz, format.channels, SPEECH_RATE, 1)
            .map_err(message)?;
    let block_samples = (format.sample_rate_hz / 10) as usize * usize::from(format.channels);
    let mut mono = Vec::new();
    for block in samples.chunks(block_samples) {
        mono.extend(converter.process(block).map_err(message)?);
    }
    mono.extend(converter.finish().map_err(message)?);
    Ok(mono)
}

struct Batch {
    recognizer: Box<dyn Recognizer>,
    provider: &'static str,
    model: String,
}

impl Batch {
    fn open(options: &Options) -> Result<Self, String> {
        if options.provider.as_deref() == Some("mock") {
            return Ok(Self {
                recognizer: Box::new(Mock),
                provider: "mock",
                model: "fixture".into(),
            });
        }
        #[cfg(target_os = "macos")]
        {
            use fotw_stt::RecognizerFactory;
            let model = options.model.clone().unwrap_or_else(|| {
                let sessions = fotwd::default_session_root();
                let root = sessions.parent().unwrap_or(&sessions);
                fotwd::stt::models_dir(root)
                    .join(fotwd::stt::model_file_name(fotwd::stt::DEFAULT_MODEL))
            });
            let engine = fotw_stt::WhisperEngine::new(model, None);
            Ok(Self {
                recognizer: engine.create().map_err(message)?,
                provider: fotw_stt::local::PROVIDER,
                model: engine.model().to_owned(),
            })
        }
        #[cfg(not(target_os = "macos"))]
        Err("whisper is available on macOS; use --provider mock for fixture tests".into())
    }

    fn run(
        &mut self,
        id: &str,
        start_ms: u64,
        pcm: Vec<f32>,
    ) -> Result<Vec<TranscriptSegment>, String> {
        if !pcm
            .iter()
            .any(|sample| sample.is_finite() && sample.abs() > 1.0 / 32768.0)
        {
            return Ok(Vec::new());
        }
        let recognized = self.recognizer.transcribe(&pcm).map_err(message)?;
        let chunk = Chunk {
            start_sample: 0,
            samples: Downmixer::to_i16(&pcm),
        };
        let config = LocalStreamConfig::new(id, Source::System).with_session_offset_ms(start_ms);
        Ok(segments_for(
            &config,
            self.provider,
            &self.model,
            None,
            &chunk,
            recognized,
        ))
    }
}

struct Mock;

impl Recognizer for Mock {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<Recognized>, SttError> {
        Ok(vec![Recognized {
            start_ms: 0,
            end_ms: pcm.len() as u64 / 16,
            text: "Mock speech (fixture provider)".into(),
        }])
    }
}

struct Track {
    file: File,
    frames: u64,
    format: TrackFormat,
}

impl Track {
    fn open(path: PathBuf, format: TrackFormat) -> Result<Option<Self>, String> {
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let meta = file.metadata().map_err(message)?;
        if !meta.is_file() {
            return Err(format!("{} must be a regular PCM file", path.display()));
        }
        let frames = meta.len() / (2 * u64::from(format.channels));
        if frames == 0 {
            return Ok(None);
        }
        if !(4_000..=768_000).contains(&format.sample_rate_hz) || format.channels > 32 {
            return Err(format!("unsupported PCM format in {}", path.display()));
        }
        Ok(Some(Self {
            file,
            frames,
            format,
        }))
    }

    fn read(&mut self, interval: &Range<u64>) -> Result<Vec<f32>, String> {
        let start = frames_at(interval.start, self.format).min(self.frames);
        let end = frames_at(interval.end, self.format).min(self.frames);
        if start == end {
            return Ok(Vec::new());
        }
        let frame_bytes = 2 * u64::from(self.format.channels);
        let mut converter = ArchiveConverter::new(
            self.format.sample_rate_hz,
            self.format.channels,
            SPEECH_RATE,
            1,
        )
        .map_err(message)?;
        let block_frames = u64::from(self.format.sample_rate_hz / 10);
        let mut bytes = vec![0; (block_frames * frame_bytes) as usize];
        let mut mono = Vec::new();
        self.file
            .seek(SeekFrom::Start(start * frame_bytes))
            .map_err(message)?;
        let mut remaining = end - start;
        while remaining != 0 {
            let frames = remaining.min(block_frames);
            let block = &mut bytes[..(frames * frame_bytes) as usize];
            self.file.read_exact(block).map_err(message)?;
            let pcm: Vec<_> = block
                .chunks_exact(2)
                .map(|pair| f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0)
                .collect();
            mono.extend(converter.process(&pcm).map_err(message)?);
            remaining -= frames;
        }
        mono.extend(converter.finish().map_err(message)?);
        Ok(mono)
    }
}

fn uncovered(records: &[SttRecord], end_ms: u64) -> Vec<Range<u64>> {
    let mut cursor = 0;
    let mut missing = Vec::new();
    for record in records
        .iter()
        .filter(|r| r.t1_ms > r.t0_ms && !r.text.trim().is_empty())
    {
        let start = record.t0_ms.min(end_ms);
        if start > cursor {
            missing.push(cursor..start);
        }
        cursor = cursor.max(record.t1_ms.min(end_ms));
    }
    if cursor < end_ms {
        missing.push(cursor..end_ms);
    }
    missing
}

fn rebuild(dir: &Path, options: &Options) -> Result<(), String> {
    // Older WALs predate the lease. A present but invalid or held lease is
    // always an error so recovery cannot race an active capture.
    let _lease = match fs::symlink_metadata(dir.join("capture-owner.lock")) {
        Ok(_) => Some(
            CaptureOwner::recover(dir)
                .map_err(|err| format!("could not acquire capture lease: {err}"))?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(message(error)),
    };
    rebuild_locked(dir, options)
}

fn rebuild_locked(dir: &Path, options: &Options) -> Result<(), String> {
    let state = SessionState::read(dir).map_err(message)?;
    let formats = state.manifest.track_formats(dir);
    let mut system = Track::open(dir.join("system.pcm"), formats.system)?;
    let mut mic = Track::open(dir.join("mic.pcm"), formats.mic)?;
    let end_ms = system
        .iter()
        .chain(mic.iter())
        .map(|t| ms_at(t.frames, t.format))
        .max()
        .unwrap_or(0);
    let mut records = state.stt;
    if end_ms == 0 && records.is_empty() {
        return Err("no recoverable PCM or transcript records".into());
    }
    records.sort_by_key(|r| (r.t0_ms, r.t1_ms, r.seq));
    let mut engine = None;
    for gap in uncovered(&records, end_ms) {
        let mut start = gap.start;
        while start < gap.end {
            let end = start.saturating_add(BATCH_MS).min(gap.end);
            let interval = start..end;
            let mut pcm = read_track(&mut system, &interval)?;
            let mic_pcm = read_track(&mut mic, &interval)?;
            // The legacy STT journal has no track identity. Use the retained
            // audio from both legs for uncovered session-clock intervals.
            pcm.resize(pcm.len().max(mic_pcm.len()), 0.0);
            for (sample, mic_sample) in pcm.iter_mut().zip(mic_pcm) {
                *sample = (*sample + mic_sample).clamp(-1.0, 1.0);
            }
            if pcm.iter().any(|s| s.abs() > 1.0 / 32768.0) {
                if engine.is_none() {
                    engine = Some(Batch::open(options)?);
                }
                for segment in engine
                    .as_mut()
                    .unwrap()
                    .run(&state.manifest.id, start, pcm)?
                {
                    records.push(SttRecord {
                        seq: 0,
                        t0_ms: segment.start_ms,
                        t1_ms: segment.end_ms.min(end),
                        text: segment.text,
                        audio_byte_offset: frames_at(segment.start_ms, formats.system)
                            .min(state.system_frames)
                            * u64::from(formats.system.channels)
                            * 2,
                    });
                }
            }
            start = end;
        }
    }
    records.sort_by_key(|r| (r.t0_ms, r.t1_ms, r.seq));
    publish(dir, "transcript.jsonl", |file| {
        for (index, mut record) in records.iter().cloned().enumerate() {
            record.seq = index as u64;
            serde_json::to_writer(&mut *file, &record).map_err(message)?;
            writeln!(file).map_err(message)?;
        }
        Ok(())
    })?;

    let segments: Vec<_> = records
        .into_iter()
        .map(|record| {
            let mut segment = TranscriptSegment::new(
                state.manifest.id.clone(),
                Source::System,
                "recovery",
                "wal",
            );
            segment.start_ms = record.t0_ms;
            segment.end_ms = record.t1_ms;
            segment.text = record.text;
            segment.is_final = true;
            segment
        })
        .collect();
    let summary = crate::cli_summary::render(
        &segments,
        options.summary_config.as_deref(),
        options.provider.as_deref() == Some("mock"),
    )?;
    publish(dir, "summary.md", |file| {
        file.write_all(summary.as_bytes()).map_err(message)
    })
}

fn read_track(track: &mut Option<Track>, interval: &Range<u64>) -> Result<Vec<f32>, String> {
    track
        .as_mut()
        .map_or_else(|| Ok(Vec::new()), |track| track.read(interval))
}

fn publish(
    dir: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(message)?;
    write(file.as_file_mut())?;
    file.as_file().sync_all().map_err(message)?;
    file.persist(dir.join(name)).map_err(message)?;
    Ok(())
}
