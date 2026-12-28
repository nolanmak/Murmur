//! One on-device model run at a time, and what it is doing now (#235, #237).
//!
//! The queue of meetings still to summarize is the library itself. This holds
//! only the runs of this process: whoever has the model, and whoever waits for
//! it. Without the wait a second run was refused by the runtime's owner lease,
//! and the meeting it was for was left marked as failed.
use std::sync::{Mutex, MutexGuard, PoisonError};

use fotw_web::summarize::{LocalPhase, LocalRun};

static MODEL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static RUNS: Mutex<Vec<(u64, LocalRun)>> = Mutex::new(Vec::new());

fn runs() -> MutexGuard<'static, Vec<(u64, LocalRun)>> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every run of this process, the one that has the model first.
pub(crate) fn current() -> Vec<LocalRun> {
    runs().iter().map(|(_, run)| run.clone()).collect()
}

/// A place in the line for the model, kept until this drops. Drop it after the
/// model's process has gone.
pub(crate) struct Turn {
    entry: Entry,
    _model: Option<tokio::sync::MutexGuard<'static, ()>>,
}

struct Entry(Option<u64>);

impl Entry {
    fn set(&self, change: impl FnOnce(&mut LocalRun)) {
        if let Some(id) = self.0
            && let Some((_, run)) = runs().iter_mut().find(|(at, _)| *at == id)
        {
            change(run);
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            runs().retain(|(at, _)| *at != id);
        }
    }
}

impl Turn {
    /// Wait for the model. Returns at once for an engine that is not local.
    pub(crate) async fn wait(engine: &crate::engine::Engine, meeting_id: &str) -> Self {
        if !engine.is_local() {
            return Self {
                entry: Entry(None),
                _model: None,
            };
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        runs().push((
            id,
            LocalRun {
                meeting_id: meeting_id.to_owned(),
                phase: LocalPhase::Queued,
                completed: 0,
                total: 0,
            },
        ));
        let entry = Entry(Some(id));
        let model = MODEL.lock().await;
        entry.set(|run| run.phase = LocalPhase::Loading);
        Self {
            entry,
            _model: Some(model),
        }
    }

    /// The model is answering; `total` calls are expected, or 0 if unknown.
    pub(crate) fn step(&self, completed: usize, total: usize) {
        self.entry.set(|run| {
            run.phase = LocalPhase::Summarizing;
            run.completed = completed;
            run.total = total;
        });
    }

    /// The work is over and the model's process is being stopped.
    pub(crate) fn releasing(&self) {
        self.entry.set(|run| run.phase = LocalPhase::Releasing);
    }
}
