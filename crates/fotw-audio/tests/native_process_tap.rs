//! Opt-in reproduction on a Mac with continuous local audio playback.
#![cfg(target_os = "macos")]

use fotw_audio::{
    AudioPlatform, CaptureTimestamp, FormatRequest, FrameFlags, FrameSink, SystemScope, TapError,
    platform,
};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::thread;
use std::time::{Duration, Instant};

const WORKER_ROLE: &str = "FOTW_NATIVE_PROCESS_TAP_WORKER";
const CAPTURE_WINDOW: Duration = Duration::from_secs(2);
const CASE_TIMEOUT: Duration = Duration::from_secs(45);
const ATTEMPTS: usize = 5;

#[derive(Default)]
struct Counts {
    buffers: AtomicUsize,
    errors: AtomicUsize,
}

struct CountSink(Arc<Counts>);

impl FrameSink for CountSink {
    fn on_frames(&mut self, samples: &[f32], _: CaptureTimestamp, _: FrameFlags) {
        if !samples.is_empty() {
            self.0.buffers.fetch_add(1, Relaxed);
        }
    }

    fn on_error(&mut self, _: TapError) {
        self.0.errors.fetch_add(1, Relaxed);
    }
}

#[test]
#[ignore = "subprocess worker; requires live Core Audio"]
fn process_tap_worker() {
    if std::env::var(WORKER_ROLE).as_deref() != Ok("probe") {
        return;
    }

    let pid = std::process::id();
    let backend = platform::host();
    let mut start = [0];
    std::io::stdin().read_exact(&mut start).unwrap();
    assert_eq!(start, [1]);

    let mut delivery_ok = true;
    for attempt in 1..=ATTEMPTS {
        let began = Instant::now();
        let phase = |message: &str| {
            eprintln!(
                "pid={pid} attempt={attempt} +{:?} {message}",
                began.elapsed()
            );
        };
        phase("opening");
        let mut tap = backend
            .open_system(SystemScope::DefaultOutputMix, FormatRequest::any())
            .expect("open system tap");
        let counts = Arc::new(Counts::default());

        phase("starting");
        tap.start(Box::new(CountSink(counts.clone())))
            .expect("start system tap");
        phase("started");
        thread::sleep(CAPTURE_WINDOW);

        let buffers = counts.buffers.load(Relaxed);
        phase(&format!("stopping buffers={buffers}"));
        tap.stop_observed(&mut || phase("capture cessation confirmed"))
            .expect("stop and release system tap");
        phase("cleanup acknowledged");
        drop(tap);
        phase("dropped");

        let errors = counts.errors.load(Relaxed);
        phase(&format!("callback_errors={errors}"));
        // Finish teardown and subsequent rebuilds even after a zero-buffer run.
        delivery_ok &= buffers > 0 && errors == 0;
    }
    assert!(delivery_ok, "pid={pid} had zero buffers or callback errors");
}

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_case(count: usize) {
    eprintln!("Running {count} process-tap worker(s)");
    let exe = std::env::current_exe().unwrap();
    let mut workers = Vec::with_capacity(count);
    for _ in 0..count {
        let child = Command::new(&exe)
            .args(["--ignored", "--exact", "process_tap_worker", "--nocapture"])
            .env(WORKER_ROLE, "probe")
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn process-tap worker");
        workers.push(Worker(child));
    }

    let deadline = Instant::now() + CASE_TIMEOUT;
    for worker in &mut workers {
        worker.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    }

    loop {
        let mut pending = Vec::new();
        let mut failed = Vec::new();
        for worker in &mut workers {
            let pid = worker.0.id();
            match worker.0.try_wait().expect("poll process-tap worker") {
                None => pending.push(pid),
                Some(status) if !status.success() => failed.push((pid, status)),
                Some(_) => {}
            }
        }
        if pending.is_empty() {
            assert!(failed.is_empty(), "{count}-worker case failed: {failed:?}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{count}-worker case timed out after {CASE_TIMEOUT:?}; pending PIDs: {pending:?}; failed: {failed:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "requires macOS process-tap permission and continuous local playback"]
fn single_process_tap() {
    run_case(1);
}

#[test]
#[ignore = "requires macOS process-tap permission and continuous local playback"]
fn concurrent_process_taps() {
    run_case(2);
}
