//! Follow only the newly queued turn of an existing Codex session.
use super::{Agent, history, queue::Queue};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};

mod live;
pub use live::{hear, on_interrupt, run, send, wait_for_quiet};

/// Energy VAD on the same 16 kHz mono samples sent to transcription.
/// Require 120 ms above the onset threshold and 800 ms below the lower
/// release threshold. Keep partial frames across microphone drains.
#[derive(Default)]
pub struct Detector {
    samples: usize,
    energy: f32,
    voiced: usize,
    quiet: usize,
}

impl Detector {
    pub fn started(&self) -> bool {
        self.voiced >= 12
    }
    pub fn push(&mut self, pcm: &[f32]) -> bool {
        for sample in pcm {
            self.energy += sample * sample;
            self.samples += 1;
            if self.samples == 160 {
                let power = self.energy / 160.0;
                self.samples = 0;
                self.energy = 0.;
                if !self.started() {
                    self.voiced = if power >= 0.012_f32.powi(2) {
                        self.voiced + 1
                    } else {
                        0
                    };
                } else if power < 0.007_f32.powi(2) {
                    self.quiet += 1;
                    if self.quiet >= 80 {
                        return true;
                    }
                } else {
                    self.quiet = 0
                }
            }
        }
        false
    }
}

#[derive(Default)]
struct Sentences(Vec<u8>);
impl Sentences {
    fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(String)) -> Result<(), String> {
        for &b in bytes {
            if b == b'\n'
                || (b.is_ascii_whitespace() && matches!(self.0.last(), Some(b'.' | b'!' | b'?')))
            {
                self.flush(&mut emit)?;
            } else {
                self.0.push(b);
            }
        }
        Ok(())
    }
    fn flush(&mut self, mut emit: impl FnMut(String)) -> Result<(), String> {
        let text = std::str::from_utf8(&self.0)
            .map_err(|_| "Speech input must be UTF-8")?
            .trim();
        if !text.is_empty() {
            emit(text.to_owned());
        }
        self.0.clear();
        Ok(())
    }
}

pub fn stream(mut input: impl Read, mut emit: impl FnMut(String)) -> Result<(), String> {
    let mut pending = Sentences::default();
    let mut buf = [0; 8192];
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|_| "Cannot read speech input")?;
        if n == 0 {
            return pending.flush(emit);
        }
        pending.push(&buf[..n], &mut emit)?;
    }
}

/// Codex can persist both a streamed event and a final response item.
/// Track the prefix already received so the final snapshot cannot replay it.
pub struct Reply<'a> {
    prompt: &'a str,
    active: bool,
    done: bool,
    deltas: String,
    last: String,
    pending: Sentences,
}

impl<'a> Reply<'a> {
    pub fn new(prompt: &'a str) -> Self {
        Self {
            prompt,
            active: false,
            done: false,
            deltas: String::new(),
            last: String::new(),
            pending: Sentences::default(),
        }
    }
    pub fn done(&self) -> bool {
        self.done
    }
    pub fn accept(&mut self, record: &Value) -> Vec<String> {
        let mut out = vec![];
        if self.done {
            return out;
        }
        let p = &record["payload"];
        let kind = if record["type"] == "event_msg" {
            p["type"].as_str().unwrap_or_default()
        } else {
            ""
        };
        let message = history::message(record, Agent::Codex);
        let user = if kind == "user_message" {
            p["message"].as_str()
        } else {
            message
                .as_ref()
                .filter(|m| m.role == "user")
                .map(|m| m.text.as_str())
        };
        if let Some(text) = user {
            if text.trim() == self.prompt {
                self.active = true
            } else if self.active {
                self.done = true
            }
            return out;
        }
        if !self.active {
            return out;
        }
        let snapshot = match kind {
            "agent_message_delta" => {
                if let Some(delta) = p["delta"].as_str() {
                    self.deltas.push_str(delta);
                    self.pending
                        .push(delta.as_bytes(), |s| out.push(s))
                        .expect("UTF-8 delta");
                }
                return out;
            }
            "agent_message" => p["message"].as_str(),
            "task_complete" => {
                self.done = true;
                p["last_agent_message"].as_str()
            }
            "turn_aborted" | "task_started" => {
                self.done = true;
                return out;
            }
            _ => message
                .as_ref()
                .filter(|m| m.role == "assistant")
                .map(|m| m.text.as_str()),
        };
        if let Some(text) = snapshot
            && text != self.last
        {
            let suffix = text.strip_prefix(&self.deltas).unwrap_or_default();
            self.pending
                .push(suffix.as_bytes(), |s| out.push(s))
                .expect("UTF-8 snapshot");
            self.last = text.to_owned();
        }
        if snapshot.is_some() || self.done {
            self.pending.flush(|s| out.push(s)).expect("UTF-8 message");
            self.deltas.clear();
        }
        out
    }
}

/// Keep the checked descriptor open. A partial record is invisible until
/// newline, and oversized records are skipped without buffering their bodies.
pub struct Tail {
    reader: BufReader<std::fs::File>,
    line: Vec<u8>,
    skipping: bool,
}
impl Tail {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = history::open_owned(path)?.ok_or("Session disappeared")?;
        file.seek(SeekFrom::End(0))
            .map_err(|_| "Cannot follow session")?;
        Ok(Self {
            reader: BufReader::new(file),
            line: vec![],
            skipping: false,
        })
    }
    pub fn poll(&mut self) -> Result<Option<Value>, String> {
        loop {
            let bytes = self
                .reader
                .fill_buf()
                .map_err(|_| "Cannot follow session")?;
            if bytes.is_empty() {
                return Ok(None);
            }
            let end = bytes.iter().position(|b| *b == b'\n');
            let n = end.unwrap_or(bytes.len());
            self.skipping |= self.line.len() + n > history::TAIL_BYTES as usize;
            if !self.skipping {
                self.line.extend_from_slice(&bytes[..n]);
            }
            self.reader.consume(n + usize::from(end.is_some()));
            if end.is_some() {
                let record = if self.skipping {
                    None
                } else {
                    serde_json::from_slice(&self.line).ok()
                };
                self.line.clear();
                self.skipping = false;
                if record.is_some() {
                    return Ok(record);
                }
            }
        }
    }
}

pub fn play_reply(
    prompt: &str,
    queue: &Queue,
    mut poll: impl FnMut() -> Result<Option<Value>, String>,
    mut interrupt: impl FnMut() -> bool,
) -> Result<(), String> {
    let mut reply = Reply::new(prompt);
    let start = Instant::now();
    loop {
        if interrupt() {
            queue.stop();
            return Ok(());
        }
        if reply.done() {
            if queue.is_idle() {
                return queue.check_playback();
            }
        } else if start.elapsed() > Duration::from_secs(600) {
            queue.stop();
            return Err("No complete reply within ten minutes. Check the Codex session.".into());
        } else if let Some(record) = poll().inspect_err(|_| queue.stop())? {
            for sentence in reply.accept(&record) {
                queue.enqueue(sentence, None)
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Capture and playback are mutually exclusive. A cancelled capture ends
/// the conversation, whereas silence simply starts a fresh capture.
pub fn conversation<P: FnMut() -> Result<Option<Value>, String>>(
    voice: &Queue,
    mut listen: impl FnMut() -> Result<Option<String>, String>,
    mut send: impl FnMut(&str) -> Result<P, String>,
    mut interrupt: impl FnMut() -> bool,
) -> Result<(), String> {
    while let Some(text) = listen()? {
        let prompt = text.trim();
        if prompt.is_empty() {
            continue;
        }
        let poll = send(prompt)?;
        play_reply(prompt, voice, poll, &mut interrupt)?;
    }
    Ok(())
}
