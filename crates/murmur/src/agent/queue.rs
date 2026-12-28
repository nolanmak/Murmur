//! Spoken replies play one at a time, in order, without blocking the caller
//! (nolanmak/murmur-deprecated#123). `stop` ends the current reply and drops the ones waiting.
use super::speech::Playback;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

/// Speaks one reply through the given per-reply playback.
pub type Speak = Box<dyn Fn(&str, Option<f32>, &Playback) -> Result<(), String> + Send>;

struct Item {
    text: String,
    speed: Option<f32>,
    generation: u64,
}

#[derive(Default)]
struct State {
    /// Bumped by `stop`; items from an older generation are dropped.
    generation: AtomicU64,
    failed: AtomicBool,
    current: Mutex<Option<Playback>>,
    pending: Mutex<usize>,
    idle: Condvar,
}

pub struct Queue {
    sender: Mutex<mpsc::Sender<Item>>,
    state: Arc<State>,
}

impl Queue {
    pub fn system() -> Self {
        let voice = super::speech::Voicebox::system();
        Self::new(Box::new(move |text, speed, playback| {
            voice.speak_with(text, speed, playback).map(|_| ())
        }))
    }

    /// Report playback errors without exposing any spoken text.
    pub fn check_playback(&self) -> Result<(), String> {
        if self.state.failed.swap(false, Ordering::AcqRel) {
            Err("Could not play spoken reply".into())
        } else {
            Ok(())
        }
    }

    /// Starts the worker thread that plays queued replies with `speak`.
    pub fn new(speak: Speak) -> Self {
        let (sender, receiver) = mpsc::channel::<Item>();
        let state = Arc::new(State::default());
        let worker = state.clone();
        std::thread::spawn(move || {
            for item in receiver {
                if let Some(playback) = worker.start(item.generation) {
                    // Failures, stops and even panics end only this reply;
                    // text is never logged.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        speak(&item.text, item.speed, &playback)
                    }));
                    if !matches!(result, Ok(Ok(()))) && !playback.stopped() {
                        worker.failed.store(true, Ordering::Release);
                    }
                    *worker.current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                let mut pending = worker.pending.lock().unwrap_or_else(|e| e.into_inner());
                *pending -= 1;
                worker.idle.notify_all();
            }
        });
        Self {
            sender: Mutex::new(sender),
            state,
        }
    }

    /// Queues a reply and returns at once.
    pub fn enqueue(&self, text: String, speed: Option<f32>) {
        *self.state.pending.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let item = Item {
            text,
            speed,
            generation: self.state.generation.load(Ordering::SeqCst),
        };
        if self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(item)
            .is_err()
        {
            *self.state.pending.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        }
    }

    /// Ends the current reply and drops every queued one.
    pub fn stop(&self) {
        // Bump first: the worker checks the generation under `current`'s
        // lock, so it either sees the bump or registers a playback we stop.
        self.state.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(playback) = self
            .state
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            playback.stop();
        }
    }

    pub fn is_idle(&self) -> bool {
        *self.state.pending.lock().unwrap_or_else(|e| e.into_inner()) == 0
    }

    /// Like `idle`, but gives up after `limit`.
    pub fn idle_for(&self, limit: std::time::Duration) {
        let pending = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .state
            .idle
            .wait_timeout_while(pending, limit, |pending| *pending > 0);
    }

    /// Blocks until every queued reply has played or been dropped.
    pub fn idle(&self) {
        let mut pending = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
        while *pending > 0 {
            pending = self
                .state
                .idle
                .wait(pending)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl State {
    /// A fresh playback for an item still current, registered so `stop`
    /// can end it; `None` for an item dropped by a stop.
    fn start(&self, generation: u64) -> Option<Playback> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if generation != self.generation.load(Ordering::SeqCst) {
            return None;
        }
        let playback = Playback::default();
        *current = Some(playback.clone());
        Some(playback)
    }
}
