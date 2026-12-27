//! Delivery of a finished dictation into the X11 field it was started in,
//! through the `x11_insertion.py` adapter (docs/dictation/x11-insertion.md).
//!
//! One adapter process serves one utterance: it notes the focused field when
//! the dictation starts and pastes only if that field still has focus. The next
//! process is started ahead of time, so noting the field does not wait for
//! Python. A sent paste cannot be confirmed, and nothing here says it was.
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// The adapter bounds each of its own steps to about a second, and a paste
/// takes several.
const REPLY_DEADLINE: Duration = Duration::from_secs(8);
/// How long an adapter has to give the clipboard back once its input closes.
const EXIT_DEADLINE: Duration = Duration::from_secs(1);

/// What happened to a transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The paste shortcut was sent. Whether the field took it is unknown.
    Sent,
    /// Nothing was pasted; the user copies it.
    Review,
    /// The adapter went away after it had the text.
    Unconfirmed,
    Restored,
    /// Something else was copied since, and was left alone.
    ClipboardChanged,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Start,
    Finish,
    Restore,
    Cancel,
}

/// A running adapter.
pub struct Adapter {
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<String>,
}

impl Adapter {
    pub fn spawn(mut command: Command) -> Option<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let input = child.stdin.take();
        let output = child.stdout.take()?;
        let (send, replies) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("murmur-x11-insertion".into())
            .spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    let status = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|reply| Some(reply.get("status")?.as_str()?.to_owned()));
                    if send.send(status.unwrap_or_default()).is_err() {
                        break;
                    }
                }
            });
        let adapter = Self {
            child,
            input,
            replies,
        };
        reader.ok().map(|_| adapter)
    }

    fn send(&mut self, request: &serde_json::Value) -> bool {
        self.input
            .as_mut()
            .is_some_and(|input| writeln!(input, "{request}").is_ok())
    }
}

impl Drop for Adapter {
    /// Closing its input makes the adapter restore a clipboard it still owns,
    /// so it gets a moment to do that before it is killed.
    fn drop(&mut self) {
        self.input = None;
        let deadline = Instant::now() + EXIT_DEADLINE;
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Active {
    adapter: Adapter,
    asked: VecDeque<Asked>,
    /// When the oldest request the window is waiting on was sent.
    waiting: Option<Instant>,
    /// It owns the clipboard, with the transcript on it.
    lease: bool,
    /// It owns the clipboard, with what the user had copied on it.
    serving: bool,
}

/// The adapter for this dictation, and the next one's.
pub struct Insertion {
    launch: Option<Box<dyn Fn() -> Command>>,
    spare: Option<Adapter>,
    active: Option<Active>,
    /// An earlier dictation's adapter, still serving the clipboard it gave
    /// back. X11 clipboard contents last only as long as their owner, so it
    /// stays until a later paste has taken them over.
    holder: Option<Adapter>,
    pub reply_deadline: Duration,
}

impl Default for Insertion {
    /// No insertion: every transcript is reviewed.
    fn default() -> Self {
        Self {
            launch: None,
            spare: None,
            active: None,
            holder: None,
            reply_deadline: REPLY_DEADLINE,
        }
    }
}

impl Insertion {
    /// Insertion on an X11 desktop, if its adapter runs there. Waits for the
    /// first adapter to say so.
    pub fn x11(launch: impl Fn() -> Command + 'static) -> Self {
        let mut adapter = Adapter::spawn(launch());
        let ready = adapter.as_mut().is_some_and(|adapter| {
            adapter.send(&serde_json::json!({"command": "probe"}))
                && adapter
                    .replies
                    .recv_timeout(Duration::from_secs(3))
                    .is_ok_and(|status| status == "available")
        });
        if !ready {
            return Self::default();
        }
        Self {
            launch: Some(Box::new(launch)),
            spare: adapter,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_adapter(adapter: Adapter) -> Self {
        Self {
            spare: Some(adapter),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn set_spare(&mut self, adapter: Adapter) {
        self.spare = Some(adapter);
    }

    pub fn available(&self) -> bool {
        self.launch.is_some()
    }

    /// Note the focused field. The previous dictation's clipboard goes back
    /// first if its adapter still owns it.
    pub fn begin(&mut self) {
        if let Some(mut active) = self.active.take() {
            if active.lease {
                active.serving = active
                    .adapter
                    .send(&serde_json::json!({"command": "restore"}));
            }
            let replaced = if active.serving {
                self.holder.replace(active.adapter)
            } else {
                Some(active.adapter)
            };
            retire(replaced);
        }
        let adapter = self.spare.take();
        self.spare = self.launch.as_ref().and_then(|l| Adapter::spawn(l()));
        let Some(mut adapter) = adapter else { return };
        if adapter.send(&serde_json::json!({"command": "start"})) {
            self.active = Some(Active {
                adapter,
                asked: VecDeque::from([Asked::Start]),
                waiting: None,
                lease: false,
                serving: false,
            });
        }
    }

    /// Hand over the finished text. False when it can only be reviewed.
    pub fn finish(&mut self, text: &str) -> bool {
        self.ask(
            Asked::Finish,
            serde_json::json!({"command": "finish", "text": text}),
        )
    }

    pub fn restore(&mut self) -> bool {
        self.can_restore() && self.ask(Asked::Restore, serde_json::json!({"command": "restore"}))
    }

    /// Forget this dictation's field and text.
    pub fn cancel(&mut self) {
        if let Some(active) = &mut self.active {
            active.lease = false;
            active.waiting = None;
            active.asked.push_back(Asked::Cancel);
            if !active
                .adapter
                .send(&serde_json::json!({"command": "cancel"}))
            {
                retire(self.active.take().map(|a| a.adapter));
            }
        }
    }

    fn ask(&mut self, asked: Asked, request: serde_json::Value) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        if !active.adapter.send(&request) {
            retire(self.active.take().map(|a| a.adapter));
            return false;
        }
        active.asked.push_back(asked);
        active.waiting = Some(Instant::now());
        true
    }

    /// Whether the window is waiting for the adapter.
    pub fn busy(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.waiting.is_some())
    }

    pub fn can_restore(&self) -> bool {
        !self.busy() && self.active.as_ref().is_some_and(|a| a.lease)
    }

    /// The outcome of the last request, once.
    pub fn poll(&mut self) -> Option<Outcome> {
        let deadline = self.reply_deadline;
        loop {
            let active = self.active.as_mut()?;
            let status = match active.adapter.replies.try_recv() {
                Ok(status) => status,
                Err(TryRecvError::Empty)
                    if active.waiting.is_none_or(|at| at.elapsed() < deadline) =>
                {
                    return None;
                }
                Err(_) => return self.lost(),
            };
            let outcome = match active.asked.pop_front() {
                // A start that found no usable field answers the finish with
                // a review, which says all there is to say.
                Some(Asked::Start) => continue,
                Some(Asked::Finish) if status == "paste-attempted" => Outcome::Sent,
                Some(Asked::Finish) => Outcome::Review,
                Some(Asked::Restore) if status == "restored" => Outcome::Restored,
                Some(Asked::Restore) => Outcome::ClipboardChanged,
                Some(Asked::Cancel) | None => {
                    retire(self.active.take().map(|a| a.adapter));
                    return None;
                }
            };
            active.lease = outcome == Outcome::Sent;
            active.serving = outcome == Outcome::Restored;
            if active.lease {
                retire(self.holder.take());
            }
            // Cancelled since it was asked for.
            if active.waiting.take().is_some() {
                return Some(outcome);
            }
        }
    }

    /// The adapter is gone or silent. Only one that had already answered
    /// `start` can have acted on the text.
    fn lost(&mut self) -> Option<Outcome> {
        let active = self.active.as_ref()?;
        let outcome = active.waiting.map(|_| match active.asked.front() {
            Some(Asked::Finish) => Outcome::Unconfirmed,
            Some(Asked::Restore) => Outcome::ClipboardChanged,
            _ => Outcome::Review,
        });
        retire(self.active.take().map(|a| a.adapter));
        outcome
    }
}

/// End an adapter without holding up the window: it may be giving the
/// clipboard back.
fn retire(adapter: Option<Adapter>) {
    if let Some(adapter) = adapter {
        let _ = thread::Builder::new()
            .name("murmur-x11-insertion-exit".into())
            .spawn(move || drop(adapter));
    }
}
