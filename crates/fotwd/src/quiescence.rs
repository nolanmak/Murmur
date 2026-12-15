//! One answer to "may this process restart now?" (docs/specs/MURMUR_MERGE.md
//! D11).
//!
//! Dictation runs in the recorder's process and recovers from a stuck
//! microphone by restarting it. That must never cost a meeting, so every
//! restart first asks [`Quiescence::permit_restart`], which says yes only
//! when nothing the user would lose is in flight.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use fotw_web::RecordingState;

use crate::recording::DaemonRecorder;

/// Background work that has no other in-process signal. Each site that does
/// the work holds a [`Running`] for as long as it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    /// A Share email being sent.
    ShareSend,
    /// A GitHub push, one meeting or a whole round.
    GithubPush,
    /// A release send tick.
    ReleaseSend,
}

static SHARE_SENDS: AtomicUsize = AtomicUsize::new(0);
static GITHUB_PUSHES: AtomicUsize = AtomicUsize::new(0);
static RELEASE_SENDS: AtomicUsize = AtomicUsize::new(0);

const fn counter(job: Job) -> &'static AtomicUsize {
    match job {
        Job::ShareSend => &SHARE_SENDS,
        Job::GithubPush => &GITHUB_PUSHES,
        Job::ReleaseSend => &RELEASE_SENDS,
    }
}

/// Held while a [`Job`] runs.
#[derive(Debug)]
pub struct Running(Job);

impl Drop for Running {
    fn drop(&mut self) {
        counter(self.0).fetch_sub(1, Ordering::AcqRel);
    }
}

/// Mark `job` as running until the guard drops. Guards nest.
#[must_use]
pub fn running(job: Job) -> Running {
    counter(job).fetch_add(1, Ordering::AcqRel);
    Running(job)
}

/// Whether any `job` is running in this process.
#[must_use]
pub fn is_running(job: Job) -> bool {
    counter(job).load(Ordering::Acquire) > 0
}

/// Whether the recorder itself is at rest: no session in any phase, and
/// nothing accepted that is still being written to the library.
///
/// The native shell's `Faulted` display is not a recorder state. A capture
/// fault leaves the recorder `Idle`, which is exactly when a restart helps.
#[must_use]
pub fn recorder_at_rest(state: RecordingState, outstanding: usize) -> bool {
    state == RecordingState::Idle && outstanding == 0
}

/// A named reason the process is busy; true means busy.
type Probe = Box<dyn Fn() -> bool + Send + Sync>;

/// Everything a restart has to wait for.
pub struct Quiescence {
    recorder: Arc<DaemonRecorder>,
    probes: Vec<(&'static str, Probe)>,
}

impl std::fmt::Debug for Quiescence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Quiescence")
            .field("busy", &self.busy())
            .finish_non_exhaustive()
    }
}

impl Quiescence {
    /// The work every daemon has: recording and saving, enrichment, Share
    /// sends, GitHub pushes and release sends. Add what only the running
    /// server knows with [`also`](Self::also).
    #[must_use]
    pub fn new(recorder: Arc<DaemonRecorder>) -> Self {
        let probes: Vec<(&'static str, Probe)> = vec![
            ("enrichment", Box::new(crate::enrich::any_in_flight)),
            ("share send", Box::new(|| is_running(Job::ShareSend))),
            ("github push", Box::new(|| is_running(Job::GithubPush))),
            ("release send", Box::new(|| is_running(Job::ReleaseSend))),
        ];
        Self { recorder, probes }
    }

    /// Add a reason to wait. `busy` is called on every question and must
    /// not block.
    #[must_use]
    pub fn also(
        mut self,
        name: &'static str,
        busy: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.probes.push((name, Box::new(busy)));
        self
    }

    /// What is in flight right now, by name. Empty means quiescent.
    #[must_use]
    pub fn busy(&self) -> Vec<&'static str> {
        let mut busy = Vec::new();
        let state = self.recorder.observe().status().state;
        let outstanding = self.recorder.shutdown_status().outstanding;
        if !recorder_at_rest(state, outstanding) {
            busy.push("recording");
        }
        busy.extend(
            self.probes
                .iter()
                .filter(|(_, probe)| probe())
                .map(|(name, _)| *name),
        );
        busy
    }

    /// Nothing the user would lose is in flight.
    #[must_use]
    pub fn quiescent(&self) -> bool {
        self.busy().is_empty()
    }

    /// The gate on a restart. A yes also makes the recorder refuse a new
    /// recording, so nothing can begin between this answer and the exit. A
    /// no lifts that refusal again, for the case where an earlier yes (the
    /// restart notice) was overtaken by new work.
    #[must_use]
    pub fn permit_restart(&self) -> bool {
        let quiescent = self.quiescent();
        self.recorder.set_relaunching(quiescent);
        quiescent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_idle_recorder_with_nothing_left_to_save_is_at_rest() {
        assert!(recorder_at_rest(RecordingState::Idle, 0));
        for state in [
            RecordingState::Preparing,
            RecordingState::Starting,
            RecordingState::Recording,
            RecordingState::Finishing,
        ] {
            assert!(!recorder_at_rest(state, 0), "{state:?}");
        }
        assert!(
            !recorder_at_rest(RecordingState::Idle, 1),
            "idle while a finished meeting is still being saved"
        );
    }

    #[test]
    fn an_enrichment_pass_is_in_flight_while_its_guard_lives() {
        let pass = crate::enrich::mark_in_flight("quiescence-test-meeting");
        assert!(crate::enrich::any_in_flight());
        drop(pass);
        assert!(crate::enrich::enriching_since("quiescence-test-meeting").is_none());
    }

    #[test]
    fn a_job_is_running_exactly_while_a_guard_is_held() {
        // ReleaseSend is used by no other test in this binary.
        assert!(!is_running(Job::ReleaseSend));
        let outer = running(Job::ReleaseSend);
        let inner = running(Job::ReleaseSend);
        assert!(is_running(Job::ReleaseSend));
        drop(outer);
        assert!(is_running(Job::ReleaseSend), "guards nest");
        drop(inner);
        assert!(!is_running(Job::ReleaseSend));
        assert!(!is_running(Job::ShareSend), "jobs are counted apart");
    }
}
