//! Linux desktop controls. GTK owns the window and clipboard, Rust owns each capture attempt.
mod microphone;

use crate::capture::{self, InputPreparation, MicrophoneStartup};
use crate::core::{CompletionEffect, Dictation, Phase};
use crate::vocabulary::ProfileFile as _;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const UI_HELP: &str = "Cannot open the Murmur window. Run from a graphical desktop with Python 3, PyGObject and GTK 3 installed.";

#[derive(serde::Serialize)]
struct View<'a> {
    status: &'a str,
    detail: &'a str,
    start: bool,
    stop: bool,
    cancel: bool,
    transcript: &'a str,
}

#[derive(Default)]
struct Desktop {
    dictation: Dictation,
    microphone: MicrophoneStartup,
    attempt: Option<Attempt>,
    outcome: Option<(&'static str, String)>,
    transcript: String,
}

struct Attempt {
    generation: u64,
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    result: Receiver<Result<String, String>>,
    worker: JoinHandle<()>,
    stopped: Option<Instant>,
}

impl Desktop {
    fn start(&mut self) {
        use capture::MicrophoneState::Idle;
        if self.attempt.is_some()
            || self.microphone.state() != Idle
            || !self.dictation.start_manual()
        {
            return;
        }

        self.outcome = None;
        self.transcript.clear();
        let control = Arc::new(AtomicU8::new(0));
        let receiving = Arc::new(AtomicBool::new(false));
        let startup = self.microphone.clone();
        let worker_control = control.clone();
        let worker_receiving = receiving.clone();
        let (send, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("murmur-dictation".into())
            .spawn(move || {
                let result = crate::core::contain_worker(|| {
                    dictate(worker_control, worker_receiving, startup)
                });
                let _ = send.send(result);
            });
        match worker {
            Ok(worker) => {
                self.attempt = Some(Attempt {
                    generation: self.dictation.generation(),
                    control,
                    receiving,
                    result,
                    worker,
                    stopped: None,
                })
            }
            Err(_) => {
                self.dictation.finish();
                self.error("Cannot start dictation. Close and reopen Murmur, then retry.".into());
            }
        }
    }

    fn error(&mut self, message: String) {
        let detail = if message.to_ascii_lowercase().contains("microphone") {
            format!("{message}\n\n{}", microphone::INPUT_HELP)
        } else {
            message
        };
        self.outcome = Some(("Dictation unavailable", detail));
    }

    fn command(&mut self, command: &str) {
        match command {
            "start" => self.start(),
            "stop" if self.dictation.stop() => {
                let attempt = self.attempt.as_mut().expect("active dictation");
                attempt.stopped = Some(Instant::now());
                attempt.control.store(1, Ordering::Release);
            }
            "cancel" if self.dictation.cancel() => {
                let attempt = self.attempt.as_ref().expect("active dictation");
                attempt.control.store(2, Ordering::Release);
                self.outcome = Some(("Cancelled", "No transcript was delivered.".into()));
            }
            "copied" if self.dictation.phase == Phase::Idle && !self.transcript.is_empty() => {
                self.outcome = Some((
                    "Transcript copied",
                    "Paste into your destination app.".into(),
                ));
            }
            _ => {}
        }
    }

    fn poll(&mut self) {
        let Some(attempt) = &self.attempt else { return };
        let result = match attempt.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Dictation ended unexpectedly. Try again.".into())
            }
            Err(mpsc::TryRecvError::Empty) => {
                if self.dictation.phase == Phase::Processing
                    && attempt
                        .stopped
                        .is_some_and(|at| crate::core::processing_overdue(at.elapsed()))
                {
                    self.command("cancel");
                    self.error("Processing timed out. Try a shorter dictation.".into());
                }
                return;
            }
        };
        // An attempt remains owned until its worker exits. A late result after
        // cancellation has no delivery effect, even if it contains text.
        let attempt = self.attempt.take().expect("completed attempt");
        let _ = attempt.worker.join();
        match self.dictation.complete(attempt.generation, result) {
            Some(CompletionEffect::Transcript(text)) => {
                self.transcript = text;
                self.outcome = Some((
                    "Review transcript",
                    "Select Copy transcript, then paste into your destination app.".into(),
                ));
            }
            Some(CompletionEffect::Empty) => {
                self.outcome = Some((
                    crate::core::NO_SPEECH,
                    "Check the input level in Sound Settings and try again.".into(),
                ))
            }
            Some(CompletionEffect::Error(error)) => self.error(error),
            None => {}
        }
    }

    fn view(&self) -> View<'_> {
        use capture::MicrophoneState as Mic;
        let mic = self.microphone.state();
        let phase = self.dictation.phase;
        let receiving = self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.receiving.load(Ordering::Acquire));
        let activity = crate::indicator::desktop_activity(phase, mic, receiving);
        let (status, detail) = if matches!(mic, Mic::Unconfirmed | Mic::CleanupFailed) {
            (
                "Microphone needs attention",
                "Close and reopen Murmur to recover the microphone.",
            )
        } else if phase == Phase::Idle {
            self.outcome.as_ref().map_or(
                (
                    activity,
                    "Use Start to dictate. Review and copy the result here.",
                ),
                |(status, text)| (*status, text.as_str()),
            )
        } else {
            (activity, "")
        };
        View {
            status,
            detail,
            start: phase == Phase::Idle && self.attempt.is_none() && mic == Mic::Idle,
            stop: activity == "Recording",
            cancel: phase != Phase::Idle,
            transcript: &self.transcript,
        }
    }

    fn close(&mut self) {
        self.command("cancel");
        let deadline = Instant::now() + capture::MIC_START_DEADLINE + capture::MIC_STOP_DEADLINE;
        while (self.attempt.is_some()
            || !matches!(
                self.microphone.state(),
                capture::MicrophoneState::Idle
                    | capture::MicrophoneState::Unconfirmed
                    | capture::MicrophoneState::CleanupFailed
            ))
            && Instant::now() < deadline
        {
            self.poll();
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn dictate(
    control: Arc<AtomicU8>,
    receiving: Arc<AtomicBool>,
    startup: MicrophoneStartup,
) -> Result<String, String> {
    let settings = crate::speech::Selection::load(crate::speech::Settings::path());
    let offline =
        crate::cleanup_config::NetworkPolicy::load(&crate::cleanup_config::NetworkPolicy::path()?)?
            .offline_all;
    let profile = crate::vocabulary::Profile::load(&crate::vocabulary::Profile::path()?)?;
    let provider = settings
        .capture_provider_with_privacy(offline, crate::config::load)
        .map_err(|error| {
            format!(
                "{error}\nConfigure speech with murmur speech, or select an installed local engine."
            )
        })?;
    capture::block_on_detached(capture::run_provider_with_preparation(
        InputPreparation::new(microphone::Microphone::prepare),
        provider,
        control,
        receiving,
        crate::fallback::Progress::default(),
        startup,
        fotw_audio::device_change::DeviceChangeSignal::new(),
        profile,
    ))?
}

pub fn run() -> Result<(), String> {
    let mut ui = Command::new("python3")
        .args(["-u", "-c", include_str!("linux/window.py")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| UI_HELP.to_string())?;
    let mut input = ui.stdin.take().expect("piped UI input");
    let output = ui.stdout.take().expect("piped UI output");
    let (send, receive) = mpsc::sync_channel(8);
    let reader = thread::Builder::new()
        .name("murmur-desktop-input".into())
        .spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
    let Ok(reader) = reader else {
        let _ = ui.kill();
        let _ = ui.wait();
        return Err("Cannot start the Murmur window input handler.".into());
    };

    let mut desktop = Desktop::default();
    let mut last = String::new();
    loop {
        desktop.poll();
        let next = serde_json::to_string(&desktop.view()).expect("serializable desktop view");
        if next != last {
            if writeln!(input, "{next}").is_err() {
                break;
            }
            last = next;
        }
        match receive.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => desktop.command(&command),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(input);
    drop(receive);
    desktop.close();
    let status = ui.wait().map_err(|_| UI_HELP.to_string())?;
    let _ = reader.join();
    if status.success() {
        Ok(())
    } else {
        Err(UI_HELP.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_fixture(
        desktop: &mut Desktop,
    ) -> (mpsc::SyncSender<Result<String, String>>, Arc<AtomicU8>) {
        let (send, result) = mpsc::sync_channel(1);
        let control = Arc::new(AtomicU8::new(0));
        assert!(desktop.dictation.start_manual());
        desktop.attempt = Some(Attempt {
            generation: desktop.dictation.generation(),
            control: control.clone(),
            receiving: Arc::default(),
            result,
            worker: thread::spawn(|| {}),
            stopped: None,
        });
        (send, control)
    }

    #[test]
    fn manual_stop_review_and_copy_then_cancel_late_completion() {
        let mut desktop = Desktop::default();
        assert!(desktop.view().start);
        let (send, control) = start_fixture(&mut desktop);
        assert_eq!(desktop.view().status, "Starting microphone…");
        assert!(!desktop.view().stop);
        assert!(desktop.view().cancel);

        desktop.command("stop");
        assert_eq!(control.load(Ordering::Acquire), 1);
        assert_eq!(desktop.view().status, "Processing…");
        send.send(Ok("Synthetic transcript".into())).unwrap();
        desktop.poll();
        assert_eq!(desktop.view().status, "Review transcript");
        assert_eq!(desktop.view().transcript, "Synthetic transcript");

        desktop.command("copied");
        assert_eq!(desktop.view().status, "Transcript copied");

        desktop.transcript.clear();
        let (send, control) = start_fixture(&mut desktop);
        desktop.command("cancel");
        assert_eq!(control.load(Ordering::Acquire), 2);
        assert!(!desktop.view().start);
        send.send(Ok("Stale synthetic transcript".into())).unwrap();
        desktop.poll();
        assert_eq!(desktop.view().status, "Cancelled");
        assert!(desktop.view().transcript.is_empty());
        assert!(desktop.view().start);
    }
}
