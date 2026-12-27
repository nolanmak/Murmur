//! Linux desktop controls. GTK owns the window and clipboard, Rust owns each capture attempt.
pub mod capabilities;
mod insertion;
mod microphone;

use capabilities::{DisplayProbe, Probe, Probes, Session, StartupError, detect};

use crate::capture::{self, InputPreparation, MicrophoneStartup};
use crate::cleanup::Privacy;
use crate::cleanup_config::{NetworkPolicy, Settings as CleanupSettings};
use crate::cleanup_http::Service as CleanupService;
use crate::core::{CompletionEffect, Dictation, Phase};
use crate::space_hotkey::Command as Hotkey;
use crate::vocabulary::ProfileFile as _;
use crate::x11_shortcut::Shortcut;
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SHORTCUT_HEARTBEAT: Duration = Duration::from_millis(500);
const UI_HELP: &str = "Cannot open the Murmur window. Run from a graphical desktop with Python 3, PyGObject and GTK 3 installed.";

#[derive(serde::Serialize)]
struct View<'a> {
    status: &'a str,
    detail: Cow<'a, str>,
    start: bool,
    stop: bool,
    cancel: bool,
    transcript: &'a str,
    copy: bool,
    restore: bool,
    inputs: &'a [microphone::Input],
    /// The chosen microphone's name, empty for the system default.
    input: &'a str,
    choose: bool,
}

#[derive(Default)]
struct Desktop {
    dictation: Dictation,
    microphone: MicrophoneStartup,
    cleanup: CleanupService,
    attempt: Option<Attempt>,
    outcome: Option<(&'static str, String)>,
    transcript: String,
    audio_issue: Option<String>,
    clipboard_ready: bool,
    shortcut: Option<X11Shortcut>,
    shortcut_failed: bool,
    insertion: insertion::Insertion,
    choice: microphone::Choice,
    inputs: Vec<microphone::Input>,
    look: Option<Receiver<AudioLook>>,
}

/// What the audio server offers, and why a dictation could not start.
#[derive(Default)]
struct AudioLook {
    inputs: Vec<microphone::Input>,
    issue: Option<String>,
}

impl AudioLook {
    fn now(choice: &microphone::Choice) -> Self {
        Self {
            inputs: microphone::inputs().unwrap_or_default(),
            issue: microphone::resolve(choice).err(),
        }
    }
}

struct X11Shortcut {
    policy: Shortcut,
    origin: Instant,
    heartbeat: Instant,
    generation: Option<u64>,
}

impl X11Shortcut {
    fn new(now: Instant) -> Self {
        Self {
            policy: Shortcut::default(),
            origin: now,
            heartbeat: now,
            generation: None,
        }
    }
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
        if self.audio_issue.is_some()
            || self.attempt.is_some()
            || self.insertion.busy()
            || self.microphone.state() != Idle
            || !self.dictation.start_manual()
        {
            return;
        }

        self.outcome = None;
        self.transcript.clear();
        // Before the microphone opens, while the field still has focus.
        self.insertion.begin();
        let control = Arc::new(AtomicU8::new(0));
        let receiving = Arc::new(AtomicBool::new(false));
        let startup = self.microphone.clone();
        let cleanup = self.cleanup.clone();
        let choice = self.choice.clone();
        let worker_control = control.clone();
        let worker_receiving = receiving.clone();
        let (send, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("murmur-dictation".into())
            .spawn(move || {
                let result = crate::core::contain_worker(|| {
                    dictate(worker_control, worker_receiving, startup, cleanup, choice)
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
                self.insertion.cancel();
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
                self.insertion.cancel();
                self.outcome = Some(("Cancelled", "No transcript was delivered.".into()));
            }
            "copied"
                if self.clipboard_ready
                    && self.dictation.phase == Phase::Idle
                    && !self.transcript.is_empty() =>
            {
                // The copy replaced the clipboard, so there is nothing to
                // give back.
                self.insertion.cancel();
                self.outcome = Some((
                    "Transcript copied",
                    "Paste into your destination app.".into(),
                ));
            }
            // The list was opened.
            "inputs" => self.look(),
            "restore" => {
                self.insertion.restore();
            }
            _ => {
                if let Some(name) = command.strip_prefix("input ")
                    && self.dictation.phase == Phase::Idle
                {
                    self.choose(name);
                }
            }
        }
    }

    /// Ask the audio server again, off this thread: it can take seconds to
    /// answer, and the shortcut must keep being read.
    fn look(&mut self) {
        let (send, look) = mpsc::sync_channel(1);
        let choice = self.choice.clone();
        let spawned = thread::Builder::new()
            .name("murmur-audio-look".into())
            .spawn(move || {
                let _ = send.send(AudioLook::now(&choice));
            });
        if spawned.is_ok() {
            self.look = Some(look);
        }
    }

    fn choose(&mut self, name: &str) {
        self.choice.microphone = (!name.is_empty()).then(|| name.into());
        // It applies to this run even if it cannot be remembered.
        let saved = microphone::Choice::path().and_then(|path| self.choice.save(&path));
        self.outcome = saved.err().map(|error| {
            (
                "Microphone chosen",
                format!("{error} It is used until Murmur closes."),
            )
        });
        self.look();
    }

    fn shortcut_command(&mut self, command: &str, now: Instant) {
        let Some(shortcut) = &mut self.shortcut else {
            return;
        };
        let clock = now.duration_since(shortcut.origin).as_millis() as u64;
        let action = match command
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["controls", mask, modified @ ("0" | "1")] => {
                let Some(mask) = control_mask(mask) else {
                    return;
                };
                let busy = self.attempt.is_some() || self.dictation.phase != Phase::Idle;
                shortcut
                    .policy
                    .controls(mask, busy || *modified == "1", clock)
            }
            [kind @ ("sample" | "reset"), mask] => {
                let Some(mask) = control_mask(mask) else {
                    return;
                };
                shortcut.heartbeat = now;
                if *kind == "sample" {
                    shortcut.policy.sample(mask, clock)
                } else {
                    shortcut.policy.invalidate(mask)
                }
            }
            ["chord"] => shortcut.policy.other(false, clock),
            ["escape"] => shortcut.policy.other(true, clock),
            ["failed"] => {
                self.shortcut_lost();
                return;
            }
            _ => return,
        };
        let owns_attempt = shortcut.generation == Some(self.dictation.generation());
        match action {
            Some(Hotkey::Start) => {
                let previous = self.dictation.generation();
                self.start();
                let generation = self.dictation.generation();
                if let Some(shortcut) = &mut self.shortcut {
                    shortcut.generation =
                        (previous != generation && self.attempt.is_some()).then_some(generation);
                }
            }
            Some(Hotkey::Finish) if owns_attempt => self.command("stop"),
            Some(Hotkey::Cancel) if owns_attempt => self.command("cancel"),
            _ => {}
        }
    }

    fn shortcut_lost(&mut self) {
        if let Some(shortcut) = self.shortcut.take() {
            self.shortcut_failed = true;
            if shortcut.generation == Some(self.dictation.generation()) {
                self.command("cancel");
            }
        }
    }

    fn review(&mut self) {
        self.outcome = Some((
            "Review transcript",
            if self.clipboard_ready {
                "Select Copy transcript, then paste into your destination app."
            } else {
                "Clipboard unavailable. Read your transcript below."
            }
            .into(),
        ));
    }

    fn delivered(&mut self, outcome: insertion::Outcome) {
        use insertion::Outcome;
        self.outcome = Some(match outcome {
            Outcome::Review => return self.review(),
            Outcome::Sent => (
                "Paste sent",
                "Check that the text arrived. If it did not, copy it from below. Restore clipboard puts back what you had copied before.".into(),
            ),
            Outcome::Unconfirmed => (
                "Delivery not confirmed",
                "The text may already be in your document. Check before copying it from below.".into(),
            ),
            Outcome::Restored => (
                "Clipboard restored",
                "It is kept while Murmur is open.".into(),
            ),
            Outcome::ClipboardChanged => (
                "Clipboard left as it is",
                "Something else was copied since the text was pasted.".into(),
            ),
        });
    }

    fn poll(&mut self) {
        if let Some(outcome) = self.insertion.poll() {
            self.delivered(outcome);
        }
        if let Some(look) = &self.look {
            match look.try_recv() {
                Ok(look) => {
                    self.inputs = look.inputs;
                    self.audio_issue = look.issue;
                    self.look = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.look = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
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
                if self.insertion.finish(&text) {
                    self.outcome = Some(("Inserting…", String::new()));
                } else {
                    self.review();
                }
                self.transcript = text;
            }
            Some(CompletionEffect::Empty) => {
                self.insertion.cancel();
                self.outcome = Some((
                    crate::core::NO_SPEECH,
                    "Check the input level in Sound Settings and try again.".into(),
                ))
            }
            Some(CompletionEffect::Error(error)) => {
                self.insertion.cancel();
                self.error(error);
            }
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
        } else if let Some(detail) = &self.audio_issue {
            ("Microphone unavailable", detail.as_str())
        } else if phase == Phase::Idle {
            self.outcome.as_ref().map_or(
                (
                    activity,
                    if self.shortcut.is_some() && self.insertion.available() {
                        "Hold Control in a text field to dictate into it, or use Start and copy the result here."
                    } else if self.shortcut.is_some() {
                        "Hold Control or use Start to dictate. Review and copy the result here."
                    } else {
                        "Use Start to dictate. Review and copy the result here."
                    },
                ),
                |(status, text)| (*status, text.as_str()),
            )
        } else {
            (activity, "")
        };
        View {
            status,
            detail: if self.shortcut_failed && phase == Phase::Idle {
                format!("{detail}\n\nGlobal Control shortcut unavailable.").into()
            } else {
                detail.into()
            },
            start: phase == Phase::Idle
                && self.attempt.is_none()
                && !self.insertion.busy()
                && mic == Mic::Idle
                && self.audio_issue.is_none(),
            stop: activity == "Recording",
            cancel: phase != Phase::Idle,
            transcript: &self.transcript,
            copy: self.clipboard_ready && !self.transcript.is_empty(),
            restore: phase == Phase::Idle && self.insertion.can_restore(),
            inputs: &self.inputs,
            input: self.choice.microphone.as_deref().unwrap_or_default(),
            choose: phase == Phase::Idle && self.attempt.is_none(),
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
    cleanup: CleanupService,
    choice: microphone::Choice,
) -> Result<String, String> {
    let settings = crate::speech::Selection::load(crate::speech::Settings::path());
    let offline = NetworkPolicy::load(&NetworkPolicy::path()?)?.offline_all;
    let privacy = if offline {
        Privacy::OfflineAll
    } else {
        Privacy::Configured
    };
    let cleanup_settings = CleanupSettings::path().and_then(|path| CleanupSettings::load(&path));
    let profile = crate::vocabulary::Profile::load(&crate::vocabulary::Profile::path()?)?;
    let provider = settings
        .capture_provider_with_privacy(offline, crate::config::load)
        .map_err(|error| {
            format!(
                "{error}\nConfigure speech with murmur speech, or select an installed local engine."
            )
        })?;
    let changes = fotw_audio::device_change::DeviceChangeSignal::new();
    let watched = changes.clone();
    capture::block_on_detached(async {
        let raw = capture::run_provider_raw_with_preparation(
            InputPreparation::new(move || microphone::Microphone::prepare(&choice, watched)),
            provider,
            control.clone(),
            receiving,
            crate::fallback::Progress::default(),
            startup,
            changes,
            profile.clone(),
        )
        .await?;
        let outcome = cleanup
            .run(
                &raw,
                &profile,
                cleanup_settings.as_ref().map_err(String::as_str),
                privacy,
                control,
                crate::config::load_named,
            )
            .await?;
        Ok(outcome.text)
    })?
}

fn control_mask(value: &str) -> Option<u8> {
    value.parse().ok().filter(|mask| *mask <= 3)
}

fn startup_capabilities(
    line: &str,
    audio: impl FnOnce() -> Probe,
) -> Result<capabilities::Capabilities, String> {
    let (display, bus, clipboard, indicator, shortcut) = match line {
        "display-missing" => (
            DisplayProbe::Missing,
            Probe::Missing,
            Probe::Unsupported,
            Probe::Unsupported,
            Probe::Unsupported,
        ),
        _ => match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            [
                "ready",
                backend @ ("x11" | "wayland"),
                bus @ ("ready" | "missing" | "failed"),
                clipboard @ ("ready" | "failed"),
                indicator @ ("ready" | "failed"),
                shortcut,
            ] if matches!(
                (*backend, *shortcut),
                ("x11", "ready" | "failed") | ("wayland", "unsupported")
            ) =>
            {
                (
                    DisplayProbe::Connected(if *backend == "x11" {
                        Session::X11
                    } else {
                        Session::Wayland
                    }),
                    match *bus {
                        "ready" => Probe::Ready,
                        "missing" => Probe::Missing,
                        _ => Probe::Failed,
                    },
                    ready_or_failed(clipboard),
                    ready_or_failed(indicator),
                    match *shortcut {
                        "ready" => Probe::Ready,
                        "failed" => Probe::Failed,
                        _ => Probe::Unsupported,
                    },
                )
            }
            _ => (
                DisplayProbe::Failed,
                Probe::Unsupported,
                Probe::Unsupported,
                Probe::Unsupported,
                Probe::Unsupported,
            ),
        },
    };
    detect(display, || Probes {
        bus,
        audio: audio(),
        clipboard,
        indicator,
        shortcut,
        ..Probes::default()
    })
    .map_err(|error| match error {
        StartupError::Headless => {
            "No graphical Linux session found. Run Murmur in an X11 or Wayland desktop session."
                .into()
        }
        StartupError::DisplayUnavailable => UI_HELP.into(),
    })
}

fn ready_or_failed(status: &str) -> Probe {
    if status == "ready" {
        Probe::Ready
    } else {
        Probe::Failed
    }
}

pub fn run() -> Result<(), String> {
    run_frontend(
        Command::new("python3").args([
            "-u",
            "-c",
            concat!(
                include_str!("linux/x11.py"),
                "\n",
                include_str!("linux/window.py")
            ),
            include_str!("wayland_adapter.py"),
        ]),
        AudioLook::now,
        || {
            insertion::Insertion::x11(|| {
                let mut adapter = Command::new("python3");
                adapter.args(["-I", "-u", "-c", include_str!("x11_insertion.py"), "gui"]);
                adapter
            })
        },
    )
}

fn run_frontend(
    command: &mut Command,
    look: impl FnOnce(&microphone::Choice) -> AudioLook,
    insert: impl FnOnce() -> insertion::Insertion,
) -> Result<(), String> {
    let mut ui = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| UI_HELP.to_string())?;
    let mut input = ui.stdin.take().expect("piped UI input");
    let output = ui.stdout.take().expect("piped UI output");
    let (send, receive) = mpsc::sync_channel(8);
    // Once the receive end is dropped, the reader exits on the next line or
    // EOF. Shutdown does not wait on stdout held open by a descendant.
    let reader = thread::Builder::new()
        .name("murmur-desktop-input".into())
        .spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
    if reader.is_err() {
        let _ = ui.kill();
        let _ = ui.wait();
        return Err("Cannot start the Murmur window input handler.".into());
    }

    let choice = microphone::Choice::path()
        .map(|path| microphone::Choice::load(&path))
        .unwrap_or_default();
    let mut audio = AudioLook::default();
    let startup = match receive.recv_timeout(Duration::from_secs(5)) {
        Ok(line) => startup_capabilities(&line, || {
            audio = look(&choice);
            if audio.issue.is_none() {
                Probe::Ready
            } else {
                Probe::Failed
            }
        }),
        Err(RecvTimeoutError::Timeout) => {
            Err("Timed out checking the Linux graphical desktop.".into())
        }
        Err(RecvTimeoutError::Disconnected) => Err(UI_HELP.into()),
    };
    let mut caps = match startup {
        Ok(caps) => caps,
        Err(error) => {
            drop(receive);
            let _ = ui.kill();
            let _ = ui.wait();
            return Err(error);
        }
    };
    // Wayland has no adapter: it does not let one app paste into another.
    let insertion = if caps.session == Session::X11 {
        insert()
    } else {
        Default::default()
    };
    if insertion.available() {
        caps.insertion = Probe::Ready;
    } else if caps.session == Session::X11 {
        caps.insertion = Probe::Failed;
    }
    let shortcut = if caps.session == Session::Wayland && caps.bus.is_ready() {
        "Enable in window".into()
    } else {
        format!("{:?}", caps.shortcut)
    };
    eprintln!(
        "Linux desktop {:?} | Session bus {:?} | Audio {:?} | Global shortcut {shortcut} | Insertion {:?} | Clipboard {:?} | Window indicator {:?}",
        caps.session, caps.bus, caps.audio, caps.insertion, caps.clipboard, caps.indicator
    );
    let mut desktop = Desktop {
        audio_issue: audio.issue,
        inputs: audio.inputs,
        choice,
        clipboard_ready: caps.clipboard.is_ready(),
        shortcut: caps
            .shortcut
            .is_ready()
            .then(|| X11Shortcut::new(Instant::now())),
        shortcut_failed: caps.shortcut == Probe::Failed,
        insertion,
        ..Desktop::default()
    };
    let mut last = String::new();
    loop {
        if desktop
            .shortcut
            .as_ref()
            .is_some_and(|shortcut| shortcut.heartbeat.elapsed() >= SHORTCUT_HEARTBEAT)
        {
            desktop.shortcut_lost();
        }
        desktop.poll();
        let next = serde_json::to_string(&desktop.view()).expect("serializable desktop view");
        if next != last {
            if writeln!(input, "{next}").is_err() {
                break;
            }
            last = next;
        }
        match receive.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => {
                if let Some(events) = command.strip_prefix("x11 ") {
                    let now = Instant::now();
                    for event in events.split('|') {
                        desktop.shortcut_command(event, now);
                    }
                } else {
                    desktop.command(&command);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(input);
    drop(receive);
    desktop.close();
    // EOF asks GTK to exit. Bound the wait in case the frontend stopped
    // servicing its input, and reap it before returning.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match ui.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(UI_HELP.into()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = ui.kill();
                let _ = ui.wait();
                return Err(UI_HELP.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An adapter that answers each command in turn with the next status in
    /// `replies`, and records what it was sent in `log`.
    fn stub(dir: &std::path::Path, replies: &str) -> insertion::Adapter {
        let script = format!(
            "for status in {replies}; do IFS= read -r line || exit 0; \
             printf '%s\\n' \"$line\" >> \"$1/log\"; \
             [ \"$status\" = die ] && exit 1; \
             [ \"$status\" = hang ] && exec sleep 30; \
             printf '{{\"status\":\"%s\"}}\\n' \"$status\"; done; \
             cat >> \"$1/log\"; : > \"$1/exited\""
        );
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &script, "sh"]).arg(dir);
        insertion::Adapter::spawn(command).unwrap()
    }

    fn sent(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn poll_until(desktop: &mut Desktop, done: impl Fn(&Desktop) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(desktop) {
            assert!(Instant::now() < deadline, "{:?}", desktop.view().status);
            desktop.poll();
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// One dictation of `text` into a field, up to the adapter's outcome.
    fn deliver(dir: &std::path::Path, replies: &str, text: &str) -> Desktop {
        let mut desktop = Desktop {
            clipboard_ready: true,
            insertion: insertion::Insertion::with_adapter(stub(dir, replies)),
            ..Desktop::default()
        };
        desktop.insertion.begin();
        let (send, _) = start_fixture(&mut desktop);
        desktop.command("stop");
        send.send(Ok(text.into())).unwrap();
        poll_until(&mut desktop, |d| {
            d.dictation.phase == Phase::Idle && !d.insertion.busy()
        });
        desktop
    }

    const FIXTURE: &str = "Synthetic café — 東京! '$(x)'";

    #[test]
    fn a_dictation_is_sent_to_the_field_it_started_in_and_never_claimed_as_inserted() {
        let dir = tempfile::tempdir().unwrap();
        let mut desktop = deliver(dir.path(), "ready paste-attempted restored", FIXTURE);
        assert_eq!(
            sent(dir.path()),
            [
                serde_json::json!({"command": "start"}),
                serde_json::json!({"command": "finish", "text": FIXTURE}),
            ]
        );
        let view = desktop.view();
        assert_eq!(view.status, "Paste sent");
        assert!(view.detail.contains("Check"), "{}", view.detail);
        assert_eq!(view.transcript, FIXTURE, "kept until the user has checked");
        assert!(view.copy && view.restore && view.start);

        desktop.command("restore");
        poll_until(&mut desktop, |d| !d.insertion.busy());
        assert_eq!(desktop.view().status, "Clipboard restored");
        assert!(!desktop.view().restore);
        assert_eq!(sent(dir.path())[2]["command"], "restore");
    }

    #[test]
    fn a_field_that_changed_or_cannot_be_trusted_falls_back_to_review() {
        for replies in [
            "ready review",
            "review-only review",
            "ready review-restored",
            "ready review-clipboard-changed",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let desktop = deliver(dir.path(), replies, FIXTURE);
            let view = desktop.view();
            assert_eq!(view.status, "Review transcript", "{replies}");
            assert_eq!(view.transcript, FIXTURE, "{replies}");
            assert!(view.copy && !view.restore, "{replies}");
        }
    }

    #[test]
    fn an_adapter_that_dies_after_it_was_asked_to_paste_leaves_the_outcome_open() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = deliver(dir.path(), "ready die", FIXTURE);
        let view = desktop.view();
        assert_eq!(view.status, "Delivery not confirmed");
        assert!(view.detail.contains("may already"), "{}", view.detail);
        assert_eq!(view.transcript, FIXTURE);
        assert!(view.copy && !view.restore && view.start);
    }

    #[test]
    fn an_adapter_that_stops_answering_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut desktop = Desktop {
            insertion: insertion::Insertion::with_adapter(stub(dir.path(), "ready hang")),
            ..Desktop::default()
        };
        desktop.insertion.reply_deadline = Duration::from_millis(200);
        desktop.insertion.begin();
        let (send, _) = start_fixture(&mut desktop);
        desktop.command("stop");
        send.send(Ok(FIXTURE.into())).unwrap();
        poll_until(&mut desktop, |d| !d.view().transcript.is_empty());
        assert_eq!(desktop.view().status, "Inserting…");
        assert!(!desktop.view().start, "one delivery at a time");
        poll_until(&mut desktop, |d| !d.insertion.busy());
        assert_eq!(desktop.view().status, "Delivery not confirmed");
    }

    #[test]
    fn a_dead_adapter_costs_insertion_and_not_the_dictation() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = deliver(dir.path(), "die", FIXTURE);
        // It never saw the text, so nothing can have been pasted.
        assert_eq!(desktop.view().status, "Review transcript");
        assert_eq!(desktop.view().transcript, FIXTURE);
    }

    #[test]
    fn a_cancelled_dictation_is_never_sent_to_the_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let mut desktop = Desktop {
            insertion: insertion::Insertion::with_adapter(stub(dir.path(), "ready cancelled")),
            ..Desktop::default()
        };
        desktop.insertion.begin();
        let (send, _) = start_fixture(&mut desktop);
        desktop.command("stop");
        desktop.command("cancel");
        send.send(Ok(FIXTURE.into())).unwrap();
        poll_until(&mut desktop, |d| d.attempt.is_none());
        poll_until(&mut desktop, |_| sent(dir.path()).len() == 2);
        assert_eq!(sent(dir.path())[1]["command"], "cancel");
        assert_eq!(desktop.view().status, "Cancelled");
    }

    #[test]
    fn an_empty_or_failed_dictation_releases_the_field() {
        for result in [Ok(String::new()), Err("Synthetic failure".to_string())] {
            let dir = tempfile::tempdir().unwrap();
            let mut desktop = Desktop {
                insertion: insertion::Insertion::with_adapter(stub(dir.path(), "ready cancelled")),
                ..Desktop::default()
            };
            desktop.insertion.begin();
            let (send, _) = start_fixture(&mut desktop);
            desktop.command("stop");
            send.send(result).unwrap();
            poll_until(&mut desktop, |_| sent(dir.path()).len() == 2);
            assert_eq!(sent(dir.path())[1]["command"], "cancel");
        }
    }

    #[test]
    fn copying_or_a_new_dictation_gives_up_the_previous_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let mut desktop = deliver(
            dir.path(),
            "ready paste-attempted clipboard-changed",
            FIXTURE,
        );
        // GTK has already taken the clipboard when it reports a copy.
        desktop.command("copied");
        assert_eq!(desktop.view().status, "Transcript copied");
        assert!(!desktop.view().restore);
        poll_until(&mut desktop, |_| sent(dir.path()).len() == 3);
        assert_eq!(sent(dir.path())[2]["command"], "cancel");
    }

    /// X11 forgets a clipboard when its owner exits.
    #[test]
    fn a_restored_clipboard_outlives_the_next_dictation_until_that_one_pastes() {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // The stub writes this once its input closes, just before it exits.
        let gone = |dir: &tempfile::TempDir| dir.path().join("exited").exists();
        let mut desktop = deliver(first.path(), "ready paste-attempted restored", FIXTURE);
        for (replies, survives) in [("ready review", true), ("ready paste-attempted", false)] {
            desktop.insertion.set_spare(stub(second.path(), replies));
            desktop.insertion.begin();
            let (send, _) = start_fixture(&mut desktop);
            desktop.command("stop");
            send.send(Ok(FIXTURE.into())).unwrap();
            poll_until(&mut desktop, |d| {
                d.dictation.phase == Phase::Idle && !d.insertion.busy()
            });
            if survives {
                thread::sleep(Duration::from_millis(100));
                assert!(!gone(&first), "the user's clipboard was dropped");
            } else {
                poll_until(&mut desktop, |_| gone(&first));
            }
        }
        assert_eq!(sent(first.path())[2]["command"], "restore");
    }

    #[test]
    fn without_an_adapter_every_dictation_is_reviewed() {
        let mut desktop = Desktop::default();
        desktop.insertion.begin();
        let (send, _) = start_fixture(&mut desktop);
        desktop.command("stop");
        send.send(Ok(FIXTURE.into())).unwrap();
        poll_until(&mut desktop, |d| d.attempt.is_none());
        assert_eq!(desktop.view().status, "Review transcript");
        assert!(!desktop.view().restore);
    }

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
    fn startup_handshake_gates_audio_and_reports_partial_support() {
        for (line, message) in [
            ("display-missing", "No graphical Linux session found"),
            ("display-failed", UI_HELP),
            ("ready x11 bogus ready ready ready", UI_HELP),
            ("ready x11 ready ready ready unknown", UI_HELP),
            ("ready x11 ready ready unknown ready", UI_HELP),
            ("ready unknown ready ready ready ready", UI_HELP),
        ] {
            let result = startup_capabilities(line, || panic!("audio probed without a display"));
            assert!(result.err().unwrap().starts_with(message));
        }

        for (line, session, bus, audio, clipboard, shortcut) in [
            (
                "ready x11 missing ready ready ready",
                Session::X11,
                Probe::Missing,
                Probe::Failed,
                Probe::Ready,
                Probe::Ready,
            ),
            (
                "ready wayland failed failed ready unsupported",
                Session::Wayland,
                Probe::Failed,
                Probe::Ready,
                Probe::Failed,
                Probe::Unsupported,
            ),
            (
                "ready x11 ready ready ready failed",
                Session::X11,
                Probe::Ready,
                Probe::Ready,
                Probe::Ready,
                Probe::Failed,
            ),
        ] {
            let caps = startup_capabilities(line, || audio).unwrap();
            assert_eq!(caps.session, session);
            assert_eq!(caps.bus, bus);
            assert_eq!(caps.audio, audio);
            assert_eq!(caps.clipboard, clipboard);
            assert!(caps.indicator.is_ready());
            assert!(!caps.insertion.is_ready());
            assert_eq!(caps.shortcut, shortcut);
        }
    }

    #[test]
    fn indicator_failure_leaves_manual_controls_available() {
        for (backend, session, shortcut) in [
            ("x11", Session::X11, "ready"),
            ("wayland", Session::Wayland, "unsupported"),
        ] {
            let caps = startup_capabilities(
                &format!("ready {backend} failed ready failed {shortcut}"),
                || Probe::Ready,
            )
            .unwrap();
            assert_eq!(caps.session, session);
            assert_eq!(caps.bus, Probe::Failed);
            assert!(caps.audio.is_ready());
            assert!(caps.clipboard.is_ready());
            assert_eq!(caps.indicator, Probe::Failed);
        }
    }

    #[test]
    fn headless_frontend_is_reaped_even_if_it_waits_for_input() {
        let result = run_frontend(
            Command::new("/bin/sh").args(["-c", "printf 'display-missing\\n'; read -r unused"]),
            |_| panic!("audio probed in headless mode"),
            || panic!("insertion probed in headless mode"),
        );
        assert!(
            result
                .unwrap_err()
                .starts_with("No graphical Linux session found")
        );
    }

    #[test]
    fn frontend_that_disconnects_without_exiting_is_reaped() {
        let result = run_frontend(
            Command::new("/bin/sh").args([
                "-c",
                "printf 'ready x11 missing ready ready ready\n'; exec 1>&-; cat >/dev/null; exec sleep 5",
            ]),
            |_| AudioLook::default(),
            insertion::Insertion::default,
        );
        assert_eq!(result.unwrap_err(), UI_HELP);
    }

    #[test]
    fn unavailable_controls_do_not_prevent_window_feedback() {
        let mut desktop = Desktop {
            audio_issue: Some("Synthetic audio probe failure".into()),
            transcript: "Synthetic transcript".into(),
            ..Desktop::default()
        };
        desktop.command("start");
        desktop.command("copied");
        assert!(desktop.attempt.is_none());
        let view = desktop.view();
        assert!(!view.start);
        assert!(!view.copy);
        assert_eq!(view.detail, "Synthetic audio probe failure");
        assert_eq!(view.transcript, "Synthetic transcript");
    }

    #[test]
    fn shortcut_loss_cancels_its_attempt_and_preserves_manual_controls() {
        let now = Instant::now();
        let mut desktop = Desktop {
            shortcut: Some(X11Shortcut::new(now)),
            ..Desktop::default()
        };
        let (send, control) = start_fixture(&mut desktop);
        desktop.shortcut.as_mut().unwrap().generation = Some(desktop.dictation.generation());
        desktop.shortcut_command("failed", now);
        assert_eq!(control.load(Ordering::Acquire), 2);
        send.send(Ok("Late synthetic transcript".into())).unwrap();
        desktop.poll();
        let view = desktop.view();
        assert!(view.start);
        assert!(view.detail.contains("Global Control shortcut unavailable"));
        assert!(view.transcript.is_empty());

        let (_send, manual_control) = start_fixture(&mut desktop);
        desktop.shortcut_command("escape", now);
        assert_eq!(manual_control.load(Ordering::Acquire), 0);
        desktop.command("stop");
        assert_eq!(manual_control.load(Ordering::Acquire), 1);
    }

    #[test]
    fn shortcut_events_cannot_cancel_a_manual_attempt() {
        let now = Instant::now();
        let mut desktop = Desktop {
            shortcut: Some(X11Shortcut::new(now)),
            ..Desktop::default()
        };
        let (_send, control) = start_fixture(&mut desktop);
        desktop.shortcut_command("controls 1 0", now);
        desktop.shortcut_command("sample 1", now + Duration::from_millis(350));
        desktop.shortcut_command("escape", now + Duration::from_millis(360));
        desktop.shortcut_command("controls 0 0", now + Duration::from_millis(370));
        desktop.shortcut_lost();
        assert_eq!(control.load(Ordering::Acquire), 0);
        assert_eq!(desktop.dictation.phase, Phase::Recording);
    }

    #[test]
    fn shutdown_cancels_before_applying_a_ready_shortcut_result() {
        let mut desktop = Desktop {
            shortcut: Some(X11Shortcut::new(Instant::now())),
            ..Desktop::default()
        };
        let (send, control) = start_fixture(&mut desktop);
        desktop.shortcut.as_mut().unwrap().generation = Some(desktop.dictation.generation());
        desktop.command("stop");
        send.send(Ok("Late synthetic transcript".into())).unwrap();
        desktop.close();
        assert_eq!(control.load(Ordering::Acquire), 2);
        assert!(desktop.attempt.is_none());
        assert!(desktop.transcript.is_empty());
    }

    #[test]
    fn manual_stop_review_and_copy_then_cancel_late_completion() {
        let mut desktop = Desktop {
            clipboard_ready: true,
            ..Desktop::default()
        };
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
