use super::{Tail, conversation};
use crate::{
    agent::{Agent, history, queue::Queue, speech},
    cleanup_config::NetworkPolicy,
};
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
        .args(["queue", "--thread", id, "--message", text])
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

#[cfg(target_os = "macos")]
fn listen(control: Arc<AtomicU8>) -> Result<String, String> {
    use crate::{
        capture,
        speech::{Selection, Settings},
        vocabulary::{Profile, ProfileFile},
    };
    let profile = Profile::load(&Profile::path()?)?;
    let provider = Selection::load(Settings::path())
        .capture_provider_with_privacy(false, crate::config::load)?;
    let changes = fotw_audio::device_change::DeviceChangeSignal::new();
    let mut vad = super::Detector::default();
    let ended = Arc::new(AtomicBool::new(false));
    let detected = ended.clone();
    let input = crate::platform::macos::microphone_input(changes.clone()).with_end_of_turn(
        move |samples| {
            let done = vad.push(samples);
            detected.store(done, Ordering::Release);
            done
        },
    );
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
    Ok(if ended.load(Ordering::Acquire) {
        text
    } else {
        String::new()
    })
}

#[cfg(not(target_os = "macos"))]
fn listen(_: Arc<AtomicU8>) -> Result<String, String> {
    Err("Hands-free playback requires macOS".into())
}

pub fn run(home: &Path, id: &str) -> Result<(), String> {
    let path = target(home, id)?;
    let voice = Queue::system();
    let control = Arc::new(AtomicU8::new(0));
    let barge = Arc::new(AtomicBool::new(false));
    let (stop, interrupt) = (control.clone(), barge.clone());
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
    conversation(
        &voice,
        || {
            let _ = control.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire);
            if quitting() {
                return Ok(None);
            }
            configured()?;
            eprintln!("Listening…");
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
    )
}
