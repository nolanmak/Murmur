use super::{Tail, conversation};
use crate::{
    agent::{Agent, history, queue::Queue, speech},
    capture::{self, CaptureProvider, InputPreparation},
    cleanup_config::NetworkPolicy,
    vocabulary::Profile,
};
use fotw_audio::device_change::DeviceChangeSignal;
use std::{
    io::BufRead,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

/// Quiet needed after any Murmur speech before the microphone opens.
#[cfg(target_os = "macos")]
const SETTLE: Duration = Duration::from_millis(400);

fn configured() -> Result<(), String> {
    if NetworkPolicy::load(&NetworkPolicy::path()?)?.offline_all {
        return Err("Offline-all blocks sending messages to Codex".into());
    }
    Ok(())
}

fn target(home: &Path, id: &str) -> Result<std::path::PathBuf, String> {
    configured()?;
    history::locate(home, Agent::Codex, id)?.ok_or_else(|| "Unknown Codex session UUID".into())
}

fn queue(id: &str, text: &str) -> Result<(), String> {
    configured()?;
    let text = speech::validate_text(text)?;
    let mut child = Command::new("codex")
        .args(["queue", "--thread", id])
        // One argument, so text starting with a dash is never read as an option.
        .arg(format!("--message={text}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Cannot start codex queue")?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                return Err("codex queue failed. Check the session and CLI version.".into());
            }
            Ok(None) if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(30))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Cannot confirm delivery. Check the session before retrying.".into());
            }
        }
    }
}

pub fn send(home: &Path, id: &str, text: &str) -> Result<(), String> {
    target(home, id)?;
    queue(id, text)
}

/// Capture one turn with `input` and return its text, or nothing when the
/// turn must not be sent: it was cut off before the speech ended, or
/// `other_speech` said Murmur itself was speaking during it.
pub fn hear(
    input: InputPreparation,
    provider: CaptureProvider,
    control: Arc<AtomicU8>,
    profile: Profile,
    changes: Arc<DeviceChangeSignal>,
    mut other_speech: impl FnMut() -> bool + Send + 'static,
) -> Result<String, String> {
    let mut vad = super::Detector::default();
    let ended = Arc::new(AtomicBool::new(false));
    let overlapped = Arc::new(AtomicBool::new(false));
    let (detected, spoken_over) = (ended.clone(), overlapped.clone());
    let input = input.with_end_of_turn(move |samples| {
        if other_speech() {
            spoken_over.store(true, Ordering::Release);
        }
        let done = vad.push(samples);
        detected.store(done, Ordering::Release);
        done
    });
    let text = capture::block_on_detached(capture::run_provider_raw_with_preparation(
        input,
        provider,
        control,
        Default::default(),
        Default::default(),
        Default::default(),
        changes,
        profile,
    ))??;
    // The capture safety timeout is not permission to send a partial turn.
    let whole = ended.load(Ordering::Acquire) && !overlapped.load(Ordering::Acquire);
    Ok(if whole { text } else { String::new() })
}

/// Wait until `speaking` has been false for `settle`, which covers sound still
/// on its way out of a Bluetooth speaker. False when the user quit instead.
pub fn wait_for_quiet(
    mut speaking: impl FnMut() -> bool,
    quitting: impl Fn() -> bool,
    settle: Duration,
) -> bool {
    let mut quiet_since = None;
    while !quitting() {
        if speaking() {
            quiet_since = None;
        } else if quiet_since.get_or_insert_with(Instant::now).elapsed() >= settle {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Run `stop` on the first Ctrl-C, terminal close or termination request, so
/// the microphone and the private speech files are released in order. A second
/// signal ends the process at once.
#[cfg(unix)]
pub fn on_interrupt(stop: impl Fn() + Send + 'static) -> Result<(), String> {
    use tokio::signal::unix::{SignalKind, signal};
    let failed = |_| "Cannot handle Ctrl-C".to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failed)?;
    let guard = runtime.enter();
    let mut interrupt = signal(SignalKind::interrupt()).map_err(failed)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
    let mut hangup = signal(SignalKind::hangup()).map_err(failed)?;
    drop(guard);
    std::thread::spawn(move || {
        runtime.block_on(async move {
            let mut next = async || {
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                    _ = hangup.recv() => {}
                }
            };
            next().await;
            stop();
            next().await;
            std::process::exit(130);
        });
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn on_interrupt(_: impl Fn() + Send + 'static) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn listen(control: Arc<AtomicU8>) -> Result<String, String> {
    use crate::{
        agent::speaking,
        speech::{Selection, Settings},
        vocabulary::ProfileFile,
    };
    let mut probe = speaking::Probe::open(&speaking::path()?)?;
    let quitting = || control.load(Ordering::Acquire) == 2;
    if !wait_for_quiet(|| probe.active(), quitting, SETTLE) {
        return Ok(String::new());
    }
    eprintln!("Listening…");
    let profile = Profile::load(&Profile::path()?)?;
    let provider = Selection::load(Settings::path())
        .capture_provider_with_privacy(false, crate::config::load)?;
    let changes = DeviceChangeSignal::new();
    let input = crate::platform::macos::microphone_input(changes.clone());
    hear(input, provider, control, profile, changes, move || {
        probe.active()
    })
}

#[cfg(not(target_os = "macos"))]
fn listen(_: Arc<AtomicU8>) -> Result<String, String> {
    Err("Hands-free conversation requires macOS".into())
}

pub fn run(home: &Path, id: &str) -> Result<(), String> {
    let path = target(home, id)?;
    let voice = Queue::system();
    let control = Arc::new(AtomicU8::new(0));
    let barge = Arc::new(AtomicBool::new(false));
    let (stop, interrupt) = (control.clone(), barge.clone());
    let signalled = control.clone();
    on_interrupt(move || signalled.store(2, Ordering::Release))?;
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("") => interrupt.store(true, Ordering::Release),
                Ok("q" | "quit") | Err(_) => break,
                _ => {}
            }
        }
        stop.store(2, Ordering::Release);
    });
    eprintln!("Codex {id}. Enter interrupts a reply. Type q and Enter to quit.");
    let quitting = || control.load(Ordering::Acquire) == 2;
    let result = conversation(
        &voice,
        || {
            let _ = control.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire);
            if quitting() {
                return Ok(None);
            }
            configured()?;
            let result = listen(control.clone());
            if quitting() {
                return Ok(None);
            }
            result.map(Some)
        },
        |prompt| {
            let mut tail = Tail::open(&path)?;
            barge.store(false, Ordering::Release);
            if !quitting() {
                queue(id, prompt)?;
                eprintln!("Queued. Waiting for Codex…");
            }
            Ok(move || tail.poll())
        },
        || quitting() || barge.load(Ordering::Acquire),
    );
    // Give a stopped reply a moment to delete its private file.
    voice.stop();
    voice.idle_for(Duration::from_secs(1));
    result
}
