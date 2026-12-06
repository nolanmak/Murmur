//! Capture diagnostics, device-free recording, and manual session recovery.

mod cli_summary;
mod offline;
mod record;
mod record_options;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use fotw_audio::{
    AudioPlatform, CaptureTimestamp, FormatRequest, FrameFlags, FrameSink, SystemScope, TapError,
    platform,
};

const USAGE: &str = "\
Usage:
  fotw doctor
  fotw record [seconds] [dir] [--library directory]
  fotw record --backend file --input <wav> [--duration 90m] [--speed 50x] [--output <dir>]
  fotw transcribe <wav> --provider <whisper|mock> [--model <path>]
  fotw recover <session-dir> [--provider <whisper|mock>] [--model <path>]

File recording also accepts --provider and --model. Record and recover accept
--summary-config <json> for a configured local summary runtime.";

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    if let Some(result) = fotwd::local_summary::run_worker_if_requested() {
        return report(result);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("doctor") if args.len() == 1 => doctor(),
        Some("doctor") => report(Err("usage: fotw doctor".into())),
        Some("transcribe") => report(offline::transcribe(&args[1..])),
        Some("recover") => report(offline::recover(&args[1..])),
        Some("record") if args.iter().any(|arg| arg == "--backend") => {
            report(offline::record(&args[1..]))
        }
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("record") => {
            let options = match record_options::RecordOptions::parse(&args[1..]) {
                Ok(options) => options,
                Err(error) => {
                    eprintln!("fotw: {error}");
                    return ExitCode::FAILURE;
                }
            };
            println!("FlyOnTheWall record — {}s", options.seconds);
            match options.run(
                fotwd::capture_settings::configured_diagnostic,
                record::record,
            ) {
                Ok(dir) => {
                    println!("\n  ✓ session written to {}", dir.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    println!("\n  ✗ {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(other) => {
            eprintln!("fotw: unknown command `{other}`");
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
        None => {
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn report(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fotw: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    callbacks: AtomicUsize,
    samples: AtomicU64,
    nonzero: AtomicU64,
    silent_buffers: AtomicUsize,
    errors: AtomicUsize,
    permission_denied: AtomicBool,
}

struct ProbeSink(Arc<Stats>);

impl FrameSink for ProbeSink {
    fn on_frames(&mut self, pcm: &[f32], _ts: CaptureTimestamp, flags: FrameFlags) {
        self.0.callbacks.fetch_add(1, Ordering::Relaxed);
        self.0
            .samples
            .fetch_add(pcm.len() as u64, Ordering::Relaxed);
        if flags.contains(FrameFlags::SILENT) {
            self.0.silent_buffers.fetch_add(1, Ordering::Relaxed);
        } else {
            let nonzero = pcm.iter().filter(|s| s.is_finite() && **s != 0.0).count() as u64;
            self.0.nonzero.fetch_add(nonzero, Ordering::Relaxed);
        }
    }

    fn on_error(&mut self, error: TapError) {
        if error.is_permission() {
            self.0.permission_denied.store(true, Ordering::Relaxed);
        }
        self.0.errors.fetch_add(1, Ordering::Relaxed);
    }
}

fn doctor() -> ExitCode {
    println!("FlyOnTheWall doctor");
    println!("  os            : {}", os_version());
    println!(
        "  bundled       : {}",
        if in_bundle() {
            "yes"
        } else {
            "no (capture may use the terminal’s permission)"
        }
    );

    println!("  default output: {}", default_output());
    println!("  daemon        : {}", daemon_status());
    let plat = platform::host();
    let caps = plat.caps();
    println!("  system mix    : {}", caps.system_mix);
    println!("  needs consent : {}", caps.needs_consent_for_system);
    println!(
        "  system audio  : {:?} (no API exists to query this — probing instead)",
        plat.permission(fotw_audio::Permission::SystemAudio)
    );

    let mut tap = match plat.open_system(SystemScope::DefaultOutputMix, FormatRequest::any()) {
        Ok(t) => t,
        Err(e) => {
            println!("  tap creation  : failed ({e})");
            return probe_error(&e);
        }
    };

    println!("  tap creation  : succeeded");
    let stats = Arc::new(Stats::default());
    let format = match tap.start(Box::new(ProbeSink(Arc::clone(&stats)))) {
        Ok(f) => f,
        Err(e) => {
            println!("  tap start     : failed ({e})");
            return probe_error(&e);
        }
    };
    println!("  tap format    : {format}");

    let probe = Duration::from_secs(1);
    println!("\n  capturing the default output for {}s…", probe.as_secs());
    #[cfg(target_os = "macos")]
    let tone = fotwd::onboard::ToneSource::start();
    #[cfg(target_os = "macos")]
    let tone_started = tone.playing();
    #[cfg(not(target_os = "macos"))]
    let tone_started = false;
    println!(
        "  test tone     : {}",
        if tone_started {
            "started"
        } else {
            "unavailable; play audio manually"
        }
    );
    let began = Instant::now();
    while began.elapsed() < probe {
        std::thread::sleep(Duration::from_millis(50));
    }
    let stop = tap.stop();

    let callbacks = stats.callbacks.load(Ordering::Relaxed);
    let samples = stats.samples.load(Ordering::Relaxed);
    let nonzero = stats.nonzero.load(Ordering::Relaxed);
    let silent = stats.silent_buffers.load(Ordering::Relaxed);
    let bytes_per_sec = (samples as f64 * 4.0) / probe.as_secs_f64();
    let theoretical = f64::from(format.sample_rate_hz) * f64::from(format.channels) * 4.0;

    println!("\n  callbacks     : {callbacks}");
    println!("  samples       : {samples}");
    println!(
        "  throughput    : {bytes_per_sec:.0} B/s vs {theoretical:.0} B/s theoretical ({:.1}%)",
        bytes_per_sec / theoretical * 100.0
    );
    println!(
        "  non-zero      : {nonzero} ({:.1}%)",
        nonzero as f64 / samples.max(1) as f64 * 100.0
    );
    println!("  silent buffers: {silent}/{callbacks}");

    let errors = stats.errors.load(Ordering::Relaxed);
    println!("  tap errors    : {errors}");
    let result = probe_result(
        stats.permission_denied.load(Ordering::Relaxed),
        callbacks,
        nonzero,
        tone_started,
    );
    println!("  TCC probe     : {}", result.message());
    if let Err(error) = stop {
        println!("  tap stop      : failed ({error})");
        return ExitCode::FAILURE;
    }
    if result == ProbeResult::Working && errors == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ProbeResult {
    Working,
    PermissionDenied,
    NoCallbacks,
    Silence,
    SilentWithTone,
}

impl ProbeResult {
    fn message(&self) -> &'static str {
        match self {
            Self::Working => "working (non-zero system audio received)",
            Self::PermissionDenied => "permission denied by the capture backend",
            Self::NoCallbacks => "inconclusive (no callbacks; check permission and output device)",
            Self::SilentWithTone => {
                "permission denial suspected (silence during the test tone; check the output device and System Settings > Privacy & Security > Screen & System Audio Recording)"
            }
            Self::Silence => {
                "inconclusive (silence; play known audible audio and check System Settings > Privacy & Security > Screen & System Audio Recording)"
            }
        }
    }
}

fn probe_result(denied: bool, callbacks: usize, nonzero: u64, tone_started: bool) -> ProbeResult {
    if denied {
        ProbeResult::PermissionDenied
    } else if nonzero > 0 {
        ProbeResult::Working
    } else if callbacks == 0 {
        ProbeResult::NoCallbacks
    } else if tone_started {
        ProbeResult::SilentWithTone
    } else {
        ProbeResult::Silence
    }
}

fn probe_error(error: &TapError) -> ExitCode {
    let result = if error.is_permission() {
        ProbeResult::PermissionDenied.message()
    } else {
        "unavailable (tap could not run)"
    };
    println!("  TCC probe     : {result}");
    ExitCode::FAILURE
}

fn default_output() -> String {
    #[cfg(target_os = "macos")]
    {
        platform::macos::default_output_uid().unwrap_or_else(|| "unavailable".into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        "unavailable on this platform".into()
    }
}

fn daemon_status() -> &'static str {
    match std::process::Command::new("pgrep")
        .args(["-x", "fotwd"])
        .output()
    {
        Ok(process) if process.status.success() => "fotwd process running",
        Ok(process) if process.status.code() == Some(1) => "fotwd process not found",
        _ => "unknown (process lookup unavailable)",
    }
}

fn in_bundle() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.ends_with("Contents/MacOS")))
        .unwrap_or(false)
}

fn os_version() -> String {
    std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod doctor_tests {
    use super::*;

    #[test]
    fn silence_and_missing_callbacks_do_not_prove_permission_denial() {
        assert_eq!(probe_result(false, 10, 0, false), ProbeResult::Silence);
        assert_eq!(
            probe_result(false, 10, 0, true),
            ProbeResult::SilentWithTone
        );
        assert_eq!(probe_result(false, 0, 0, true), ProbeResult::NoCallbacks);
        assert_eq!(
            probe_result(true, 0, 0, false),
            ProbeResult::PermissionDenied
        );
        assert_eq!(probe_result(false, 10, 20, true), ProbeResult::Working);
    }

    #[test]
    fn invalid_samples_and_buffers_marked_silent_are_not_signal() {
        let stats = Arc::new(Stats::default());
        let mut sink = ProbeSink(Arc::clone(&stats));
        let stamp = CaptureTimestamp::new(0, 0);
        sink.on_frames(&[0.0, f32::NAN, f32::INFINITY], stamp, FrameFlags::empty());
        sink.on_frames(&[0.8], stamp, FrameFlags::SILENT);
        assert_eq!(stats.nonzero.load(Ordering::Relaxed), 0);
        sink.on_frames(&[-0.1], stamp, FrameFlags::empty());
        assert_eq!(stats.nonzero.load(Ordering::Relaxed), 1);
    }
}
