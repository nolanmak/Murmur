//! App-owned local recovery of a saved capture, independent of current ASR policy.
use crate::failover::{
    coverage::{CoverageJournal, LocalPlan},
    stream::{FailoverStream, LocalResumeConfig},
};
use fotw_pipeline::replay::{ReplayReader, ReplaySource, ReplayWriter};
use fotw_store::Db;
use fotw_stt::{RecognizerFactory, Source};
use fotw_web::speech_recovery::{
    RecoveryError, RecoveryPhase, RecoverySource, RecoveryStatus, SpeechRecoveryControl,
};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

type ResolvedModel = Result<Arc<dyn RecognizerFactory>, String>;

/// Synchronous factory resolver for device-free fixtures.
pub type ModelResolver = dyn Fn(&LocalPlan, &Path) -> ResolvedModel + Send + Sync;

type ResolveFuture<'a> = Pin<Box<dyn Future<Output = ResolvedModel> + Send + 'a>>;
/// Called on the owned recovery runtime without a database lock.
type AsyncModelResolver =
    dyn for<'a> Fn(&'a LocalPlan, &'a Path) -> ResolveFuture<'a> + Send + Sync;

/// Lifetime of the bounded, local-only startup pass.
pub struct StartupRecovery {
    owner: SavedSpeechRecovery,
    running: Arc<AtomicBool>,
}
impl StartupRecovery {
    /// Whether the startup pass still owns scheduling work.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}
impl Drop for StartupRecovery {
    fn drop(&mut self) {
        let state = self.owner.state();
        state.startup_stop.store(true, Ordering::Release);
        if let Some(job) = &state.job
            && job.automatic
            && job.status.worker_running
        {
            let _ = job
                .stop
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}
struct StartupRunning(Arc<AtomicBool>);
impl Drop for StartupRunning {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Job {
    meeting: String,
    automatic: bool,
    status: RecoveryStatus,
    entered: Duration,
    stop: Arc<AtomicU8>, // 1: explicit cancellation, 2: deadline
    observed: Option<(Source, crate::failover::stream::StatusReader)>,
}
#[derive(Default)]
struct State {
    job: Option<Job>,
    startup_started: bool,
    startup_stop: Arc<AtomicBool>,
}

/// One saved-audio job at a time; no capture or cloud-credential capability.
#[derive(Clone)]
pub struct SavedSpeechRecovery {
    db: Arc<Mutex<Db>>,
    data_root: PathBuf,
    resolver: Arc<AsyncModelResolver>,
    prepare_timeout: Duration,
    progress_timeout: Duration,
    state: Arc<Mutex<State>>,
    clock: Arc<dyn Fn() -> Duration + Send + Sync>,
    hub: Option<Arc<fotw_web::DeltaHub>>,
}
impl std::fmt::Debug for SavedSpeechRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SavedSpeechRecovery(<redacted>)")
    }
}
struct SavedSource {
    source: Source,
    plan: Option<LocalPlan>,
    pending: bool,
    complete: bool,
    end: u64,
}
struct SavedCapture {
    dir: PathBuf,
    session: String,
    model_path: PathBuf,
    sources: Vec<SavedSource>,
    status: RecoveryStatus,
    capture_owner: Option<fotw_pipeline::capture_clock::CaptureOwner>,
    prefix_only: bool,
    started: u64,
    observed_elapsed: u64,
}
/// What the library knows about a meeting's capture.
struct SavedIdentity {
    session: String,
    started: i64,
    elapsed: i64,
    clock_is_final: bool,
    model_path: PathBuf,
}
impl SavedIdentity {
    fn read(db: &mut Db, data_root: &Path, meeting: &str) -> Result<Self, RecoveryError> {
        db.meetings()
            .get(meeting)
            .map_err(|_| RecoveryError::NotFound)?;
        let mut query = db.conn().prepare("SELECT session_id,started_at_ms,elapsed_ms,clock_is_final FROM session_note_links WHERE meeting_id=?1 LIMIT 2").map_err(|_| RecoveryError::Invalid)?;
        let rows = query
            .query_map([meeting], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })
            .map_err(|_| RecoveryError::Invalid)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RecoveryError::Invalid)?;
        if rows.len() != 1 {
            return Err(RecoveryError::NotFound);
        }
        let (session, started, elapsed, clock_is_final) = rows.into_iter().next().unwrap();
        let model_path = crate::stt::SttSettings::read(db)
            .ok()
            .map(|s| s.model_path(data_root))
            .unwrap_or_default();
        Ok(Self {
            session,
            started,
            elapsed,
            clock_is_final,
            model_path,
        })
    }

    /// The capture's folder, once its name is known to lead nowhere else.
    fn dir(&self, data_root: &Path) -> Result<PathBuf, RecoveryError> {
        let session = &self.session;
        if self.started < 0
            || self.elapsed < 0
            || self.started.checked_add(self.elapsed).is_none()
            || session.is_empty()
            || session.len() > 128
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(RecoveryError::Invalid);
        }
        let sessions = crate::retention::sessions_dir(data_root);
        let dir = sessions.join(session);
        for path in [&sessions, &dir] {
            if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                return Err(RecoveryError::NotFound);
            }
        }
        Ok(dir)
    }

    /// Read the capture itself. A sealed one answers with the state it was
    /// sealed in, and has no sources to work on until it is unsealed.
    fn inspect(
        self,
        data_root: &Path,
        held_capture: Option<&fotw_pipeline::capture_clock::CaptureOwner>,
    ) -> Result<SavedCapture, RecoveryError> {
        let dir = self.dir(data_root)?;
        let Self {
            session,
            started,
            elapsed,
            clock_is_final,
            model_path,
        } = self;
        if !regular(&dir.join("manifest.json")) {
            return Err(RecoveryError::Invalid);
        }
        // The manifest only: the session's speech log is unbounded and says
        // nothing about what is left to recover.
        let manifest =
            fotw_pipeline::wal::read_manifest(&dir).map_err(|_| RecoveryError::Invalid)?;
        if manifest.id != session || manifest.started_at_ms != started as u64 {
            return Err(RecoveryError::Invalid);
        }
        if fotw_pipeline::seal::is_sealed(&dir) {
            let status = fotw_pipeline::seal::note(&dir)
                .ok()
                .and_then(|note| serde_json::from_slice(&note).ok())
                .ok_or(RecoveryError::Invalid)?;
            return Ok(SavedCapture {
                dir,
                session,
                model_path,
                sources: Vec::new(),
                status,
                capture_owner: None,
                prefix_only: !clock_is_final,
                started: started as u64,
                observed_elapsed: elapsed as u64,
            });
        }
        // An unfinished WAL must prove the original Stop. Saved finalized clocks
        // remain authoritative, with modern capture ownership retained through
        // native cleanup too. Legacy indexed captures still use source leases.
        let capture_owner = if !clock_is_final {
            if let Some(owner) = held_capture {
                crate::interrupted_capture::verify_retained(&dir, owner, started as u64)
                    .map_err(|_| RecoveryError::Invalid)?;
                None
            } else {
                Some(
                    crate::interrupted_capture::own_retained(&dir, started as u64).map_err(
                        |e| {
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                RecoveryError::Busy
                            } else {
                                RecoveryError::Invalid
                            }
                        },
                    )?,
                )
            }
        } else if manifest.ended_at_ms.is_some() {
            if held_capture.is_some() {
                None
            } else {
                match std::fs::symlink_metadata(dir.join("capture-owner.lock")) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Ok(m) if m.file_type().is_file() => Some(
                        fotw_pipeline::capture_clock::CaptureOwner::recover(&dir).map_err(|e| {
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                RecoveryError::Busy
                            } else {
                                RecoveryError::Invalid
                            }
                        })?,
                    ),
                    _ => return Err(RecoveryError::Invalid),
                }
            }
        } else if let Some(owner) = held_capture {
            crate::interrupted_capture::verify_stopped(
                &dir,
                owner,
                started as u64,
                (started + elapsed) as u64,
            )
            .map_err(|_| RecoveryError::Invalid)?;
            None
        } else {
            Some(
                crate::interrupted_capture::own_stopped(
                    &dir,
                    started as u64,
                    (started + elapsed) as u64,
                )
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        RecoveryError::Busy
                    } else {
                        RecoveryError::Invalid
                    }
                })?,
            )
        };
        // Its speech files are the ones that could not be used, so they say
        // nothing here and there is nothing to retry.
        if !clock_is_final
            && let Some(owner) = &capture_owner
            && crate::interrupted_capture::is_audio_only(owner)
                .map_err(|_| RecoveryError::Invalid)?
        {
            return Ok(SavedCapture {
                dir,
                session,
                model_path,
                sources: Vec::new(),
                status: RecoveryStatus {
                    can_retry: false,
                    message: Some(crate::interrupted_capture::AUDIO_KEPT.into()),
                    ..initial(RecoveryPhase::Retained)
                },
                capture_owner,
                prefix_only: true,
                started: started as u64,
                observed_elapsed: elapsed as u64,
            });
        }
        let mut sources = Vec::new();
        let mut status = initial(if clock_is_final {
            RecoveryPhase::Complete
        } else {
            RecoveryPhase::Retained
        });
        if !clock_is_final {
            status.can_retry = false;
            status.message=Some("Recording interrupted. The final recording time is unknown. Your audio, notes and any saved transcript are retained.".into());
        }
        for (source, replay, name) in [
            (Source::System, ReplaySource::System, "system"),
            (Source::Mic, ReplaySource::Mic, "mic"),
        ] {
            let journal = dir.join(format!("{name}.stt-coverage.jsonl"));
            if !journal.try_exists().map_err(|_| RecoveryError::Invalid)? {
                continue;
            }
            if !regular(&journal) || !regular(&dir.join(format!("{name}.stt16"))) {
                return Err(RecoveryError::Invalid);
            }
            let snapshot = CoverageJournal::snapshot(&dir, &session, source)
                .map_err(|_| RecoveryError::Invalid)?;
            let plan = snapshot.fallback;
            let reader =
                ReplayReader::open(&dir, &session, replay).map_err(|_| RecoveryError::Invalid)?;
            reader.sealed_end().map_err(|_| RecoveryError::Invalid)?;
            let end = if clock_is_final {
                reader.saved_end()
            } else {
                reader.complete_prefix_end()
            }
            .map_err(|_| RecoveryError::Invalid)?;
            let through = snapshot
                .commits
                .last()
                .map_or(reader.first_sample(), |c| c.through_sample);
            if through > end {
                return Err(RecoveryError::Invalid);
            }
            let complete =
                reader.is_complete().map_err(|_| RecoveryError::Invalid)? && through == end;
            if clock_is_final && through < end && plan.is_none() {
                return Err(RecoveryError::Invalid);
            }
            let engine = plan
                .as_ref()
                .map(|plan| &plan.engine)
                .or_else(|| snapshot.epochs.last().map(|epoch| &epoch.engine))
                .ok_or(RecoveryError::Invalid)?;
            if clock_is_final
                && (!complete || !reader.is_projected().map_err(|_| RecoveryError::Invalid)?)
            {
                status.phase = RecoveryPhase::Incomplete;
                status.can_retry = true;
            } else if !clock_is_final
                && ((through < end && plan.is_some())
                    || !reader
                        .is_prefix_projected(through, snapshot.valid_bytes)
                        .map_err(|_| RecoveryError::Invalid)?)
            {
                status.can_retry = true;
            }
            status.sources.push(RecoverySource {
                source: name.into(),
                model: engine.model.clone(),
                revision: engine.revision.clone(),
                pending_audio_ms: (end - through) / 16,
            });
            sources.push(SavedSource {
                source,
                plan,
                pending: through < end,
                complete,
                end,
            });
        }
        if sources.is_empty() && clock_is_final {
            return Err(RecoveryError::NotFound);
        }
        if !clock_is_final
            && status.can_retry
            && let Some(message) = status.message.as_mut()
        {
            message.push_str(
                " Available saved speech can be recovered locally; other audio remains pending.",
            );
        }
        if !clock_is_final
            && !status.can_retry
            && !sources.is_empty()
            && sources.iter().all(|s| !s.pending)
        {
            status.phase = RecoveryPhase::Partial;
            status.message=Some("Available saved speech is accounted for. The final recording time is unknown and additional original audio is retained.".into());
        }
        Ok(SavedCapture {
            dir,
            session,
            model_path,
            sources,
            status,
            capture_owner,
            prefix_only: !clock_is_final,
            started: started as u64,
            observed_elapsed: elapsed as u64,
        })
    }
}

/// Encrypt what stays of a capture: one that is archived and waits for its
/// speech, one whose saved speech is damaged, or one whose recording was cut
/// off and so is never archived.
///
/// Quiet about a capture there is nothing to seal in: one that is complete and
/// about to go, one still in use, or one recorded before sealing existed. Waits
/// for a later pass while something records, which needs the disk more.
///
/// # Errors
///
/// The capture could not be read or encrypted. It is then still whole.
pub fn seal_waiting(db: &mut Db, data_root: &Path, meeting: &str) -> Result<bool, String> {
    let Ok(saved) = SavedIdentity::read(db, data_root, meeting) else {
        return Ok(false);
    };
    seal_capture(saved, db.media_key(), data_root, Seal::Any)
}

/// [`seal_waiting`], but only a capture whose saved speech cannot be read.
pub(crate) fn seal_damaged(db: &mut Db, data_root: &Path, meeting: &str) -> Result<bool, String> {
    let Ok(saved) = SavedIdentity::read(db, data_root, meeting) else {
        return Ok(false);
    };
    seal_capture(saved, db.media_key(), data_root, Seal::Damaged)
}

/// Which captures a caller wants encrypted now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seal {
    Any,
    /// Not one whose recording was cut off: that waits for the hourly pass.
    Finished,
    /// Only one whose saved speech cannot be read.
    Damaged,
}

/// [`seal_waiting`] without the library, which can take as long as it takes.
fn seal_capture(
    saved: SavedIdentity,
    key: &fotw_media::MediaKey,
    data_root: &Path,
    which: Seal,
) -> Result<bool, String> {
    let sessions = crate::retention::sessions_dir(data_root);
    let seal = if saved.clock_is_final {
        fotw_pipeline::seal::seal
    } else {
        fotw_pipeline::seal::seal_unarchived
    };
    let Ok(dir) = saved.dir(data_root) else {
        return Ok(false);
    };
    let Ok(manifest) = fotw_pipeline::wal::read_manifest(&dir) else {
        return Ok(false);
    };
    // Damaged or not, it has to be this meeting's own capture.
    let own =
        manifest.id == saved.session && i64::try_from(manifest.started_at_ms) == Ok(saved.started);
    if !manifest.seal || !own {
        return Ok(false);
    }
    if fotw_pipeline::seal::is_sealed(&dir) {
        // Only removes plain files that a run cut short had left.
        return seal(key, &dir, &[]).map_err(|e| e.to_string());
    }
    let now = u64::try_from(fotw_store::now_ms()).unwrap_or(0);
    if crate::retention::other_recording_in_flight(&sessions, now, &dir) {
        return Ok(false);
    }
    // Neither is ever archived: one has no end, the other no saved clock.
    let unfinished = manifest.ended_at_ms.is_none() || !saved.clock_is_final;
    if unfinished && which == Seal::Finished {
        return Ok(false);
    }
    // Rebuilding missing input needs the plain files, so it comes first.
    let rebuilt = if unfinished {
        crate::interrupted_capture::reconstruct_saved(&dir, &AtomicBool::new(false))
    } else {
        Ok(())
    };
    let status = match (rebuilt, saved.inspect(data_root, None)) {
        (Err(error), _) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
        // Dropping the capture releases it: sealing takes the ownership itself.
        (Ok(()), Ok(capture)) => capture.status,
        (Err(_), Ok(_)) | (_, Err(RecoveryError::Invalid)) => damaged(),
        (_, Err(_)) => return Ok(false),
    };
    let wanted = match status.phase {
        RecoveryPhase::Failed => true,
        _ if which == Seal::Damaged => false,
        // Finished and complete goes with the next pass.
        phase => unfinished || phase == RecoveryPhase::Incomplete,
    };
    if !wanted {
        return Ok(false);
    }
    let note = serde_json::to_vec(&status).map_err(|e| e.to_string())?;
    check_room(&dir)?;
    seal(key, &dir, &note).map_err(|e| e.to_string())
}

/// What an encrypted capture that could not be read says about itself. Trying
/// again decrypts it and reads it afresh, which a later build may manage.
fn damaged() -> RecoveryStatus {
    RecoveryStatus {
        message: Some(
            "The saved speech of this recording is damaged and could not be read. The files are kept, encrypted."
                .into(),
        ),
        ..initial(RecoveryPhase::Failed)
    }
}

/// Refuse to write a second copy of a session onto a nearly full disk: the next
/// recording needs that space.
fn check_room(dir: &Path) -> Result<(), String> {
    const RESERVE: u64 = 2 << 30;
    let needed = crate::retention::directory_bytes(dir);
    if crate::model_setup::free_space(dir)? < needed.saturating_add(RESERVE) {
        return Err("not enough free disk space".into());
    }
    Ok(())
}

fn initial(phase: RecoveryPhase) -> RecoveryStatus {
    RecoveryStatus {
        phase,
        sources: vec![],
        worker_running: false,
        can_retry: phase != RecoveryPhase::Complete,
        message: None,
    }
}
fn regular(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}
impl SavedSpeechRecovery {
    /// Register manual controls and start the same owned local startup pass.
    pub fn install(
        mut self,
        state: &fotw_web::AppState,
    ) -> std::io::Result<Option<StartupRecovery>> {
        self.hub = Some(state.hub().clone());
        let owner = Arc::new(self);
        state.set_speech_recovery(owner.clone());
        owner.start_pending()
    }
    /// Index retained recordings without scheduling inference. Intended for
    /// inventory and preview callers; normal startup uses `start_pending`.
    /// Proven stopped input may be frozen, but unknown end times remain unknown.
    pub fn index_captures(&self) -> Result<(), RecoveryError> {
        let stop = self.state().startup_stop.clone();
        self.import_stopped_captures(&stop)
    }
    /// Start one local-only pass over saved recordings, off the server runtime.
    pub fn start_pending(&self) -> std::io::Result<Option<StartupRecovery>> {
        let stop = {
            let mut state = self.state();
            if state.startup_started || state.startup_stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            state.startup_started = true;
            state.startup_stop.clone()
        };
        let running = Arc::new(AtomicBool::new(true));
        let completion = StartupRunning(running.clone());
        let owned = self.clone();
        let worker = std::thread::Builder::new()
            .name("startup-speech-recovery".into())
            .spawn(move || {
                let _completion = completion;
                if owned.pending_pass(&stop).is_err() {
                    crate::journal::record(
                        "speech recovery: startup scan could not finish; saved audio retained",
                    );
                }
            });
        if let Err(error) = worker {
            self.state().startup_started = false;
            return Err(error);
        }
        Ok(Some(StartupRecovery {
            owner: self.clone(),
            running,
        }))
    }
    fn pending_pass(&self, stop: &AtomicBool) -> Result<(), RecoveryError> {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        self.import_stopped_captures(stop)?;
        // A fixed upper boundary excludes later sessions, with at most one
        // page of IDs retained. Filesystem and native work never own this SQL lock.
        let upper: Option<String> = self
            .db()
            .conn()
            .query_row("SELECT max(session_id) FROM session_note_links", [], |r| {
                r.get(0)
            })
            .map_err(|_| RecoveryError::Invalid)?;
        let Some(upper) = upper else {
            return Ok(());
        };
        let mut cursor = String::new();
        while !stop.load(Ordering::Acquire) {
            let page = {
                let db = self.db();
                let mut query = db.conn().prepare("SELECT session_id,meeting_id FROM session_note_links WHERE session_id>?1 AND session_id<=?2 ORDER BY session_id LIMIT 32")
                    .map_err(|_| RecoveryError::Invalid)?;
                let rows = query
                    .query_map([&cursor, &upper], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|_| RecoveryError::Invalid)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|_| RecoveryError::Invalid)?
            };
            if page.is_empty() {
                break;
            }
            for (session, meeting) in page {
                cursor = session;
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if !self.load(&meeting).is_ok_and(|capture| {
                    capture.status.phase == RecoveryPhase::Incomplete
                        || (capture.prefix_only
                            && capture.status.can_retry
                            // Damaged: only decrypted when someone asks.
                            && capture.status.phase != RecoveryPhase::Failed)
                }) {
                    continue;
                }
                match self.start_job(&meeting, true) {
                    Ok(_) => {}
                    // Explicit user control owns the pass from here. Never
                    // queue another native owner behind a retained worker.
                    Err(RecoveryError::Busy) => return Ok(()),
                    Err(_) => continue,
                }
                loop {
                    self.check();
                    if stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    if !self
                        .state()
                        .job
                        .as_ref()
                        .is_some_and(|j| j.status.worker_running)
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        Ok(())
    }
    fn import_stopped_captures(&self, stop: &AtomicBool) -> Result<(), RecoveryError> {
        let sessions = crate::retention::sessions_dir(&self.data_root);
        match std::fs::symlink_metadata(&sessions) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Ok(m) if m.file_type().is_dir() => {}
            _ => return Err(RecoveryError::Invalid),
        }
        let entries = std::fs::read_dir(sessions).map_err(|_| RecoveryError::Invalid)?;
        let mut needs_reconciliation = false;
        let mut projection_failed = false;
        for entry in entries {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_ok_and(|m| m.is_dir()) {
                continue;
            }
            // Promotion was interrupted between its rename and its removal.
            // The retention sweep deletes these; nothing in them is pending.
            if fotw_pipeline::promote::is_retired(&entry.path()) {
                continue;
            }
            let session = entry.file_name();
            let Some(session) = session.to_str() else {
                continue;
            };
            let dir = entry.path();
            let objected = self.db().capture_was_objected_to(session);
            match objected {
                // A partial unlink can remove the marker or owner file.
                // The database tombstone survives both.
                Ok(true) => {
                    if crate::disclosure::remove_capture(&dir).is_err() {
                        needs_reconciliation = true;
                    }
                    continue;
                }
                Ok(false) => {}
                Err(_) => {
                    needs_reconciliation = true;
                    continue;
                }
            }
            if dir.join(crate::disclosure::OBJECTION).exists() {
                // Acquire the capture lease before deleting a marked session.
                if let Ok(_owner) = fotw_pipeline::capture_clock::CaptureOwner::recover(&dir)
                    && (self.db().discard_capture_notes(session).is_err()
                        || crate::disclosure::remove_capture(&dir).is_err())
                {
                    needs_reconciliation = true;
                }
                continue;
            }
            let lookup = {
                let db = self.db();
                db.capture_session_was_deleted(session).and_then(|deleted| {
                    db.session_note_meeting(session)
                        .map(|meeting| (deleted, meeting.is_some()))
                })
            };
            // Archived and saved already; it waits for its speech.
            if fotw_pipeline::seal::is_sealed(&dir) && matches!(lookup, Ok((_, true))) {
                continue;
            }
            let Ok((deleted, indexed)) = lookup else {
                needs_reconciliation = true;
                continue;
            };
            if deleted {
                continue;
            }
            if indexed {
                if crate::interrupted_capture::reconstruct_saved(&entry.path(), stop).is_err() {
                    needs_reconciliation = true;
                }
                continue;
            }
            // A library restored from before this meeting was saved.
            let key = self.db().media_key().clone();
            if fotw_pipeline::seal::unseal(&key, &dir).is_err() {
                needs_reconciliation = true;
                continue;
            }
            let prepared = match crate::interrupted_capture::prepare(&dir, stop) {
                Err(error) if crate::interrupted_capture::speech_is_unusable(&error) => {
                    crate::interrupted_capture::kept_audio(&dir)
                }
                prepared => prepared,
            };
            match prepared {
                Ok(Some(capture)) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if !capture.has_recording {
                        match crate::persist::has_session_notes(&mut self.db(), &capture.session) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(_) => {
                                projection_failed = true;
                                continue;
                            }
                        }
                    }
                    let outcome = crate::session::SessionOutcome {
                        dir: capture.dir.clone(),
                        started_at_ms: capture.started,
                        capture_ended_at_ms: capture.ended,
                        ..Default::default()
                    };
                    let newly_indexed = self
                        .db()
                        .session_note_meeting(&capture.session)
                        .is_ok_and(|id| id.is_none());
                    let projected = if capture.audio_only {
                        match crate::persist::persist_audio_only(
                            &mut self.db(),
                            &capture.dir,
                            capture.started,
                            capture.observed_elapsed,
                        ) {
                            Ok(Some(id)) => Ok(id),
                            Ok(None) => {
                                needs_reconciliation = true;
                                continue;
                            }
                            Err(error) => Err(error),
                        }
                    } else if capture.ended.is_some() {
                        crate::persist::persist_session(
                            &mut self.db(),
                            &outcome,
                            "Recovered recording",
                        )
                    } else {
                        crate::persist::persist_interrupted(
                            &mut self.db(),
                            &capture.dir,
                            capture.started,
                            capture.observed_elapsed,
                        )
                    };
                    match projected {
                        Ok(id) if newly_indexed => {
                            if let Some(hub) = &self.hub {
                                // Refresh the library without registering old sessions
                                // in the live capture's bounded replay history.
                                hub.announce_meeting_ready(
                                    &id,
                                    fotw_web::MeetingReadyReason::Persisted,
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(_) => projection_failed = true,
                    }
                }
                Ok(None) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => needs_reconciliation = true,
            }
        }
        if projection_failed {
            crate::journal::record(
                "speech recovery: interrupted capture projection failed; audio retained",
            );
        }
        if needs_reconciliation {
            crate::journal::record(
                "speech recovery: interrupted captures require further reconciliation; original audio retained",
            );
        }
        Ok(())
    }
    /// Production resolver checks the saved revision, never the current provider.
    pub fn new(db: Db, data_root: PathBuf) -> Self {
        let models = data_root.clone();
        Self::with_async_resolver(
            db,
            data_root,
            Arc::new(move |plan, candidate| {
                let models = models.clone();
                Box::pin(
                    async move { crate::stt::saved_local_model(plan, candidate, &models).await },
                )
            }),
            Duration::from_secs(30),
            Duration::from_secs(120),
        )
    }
    /// Injection seam for device-free recovery tests.
    pub fn with_parts(
        db: Db,
        data_root: PathBuf,
        resolver: Arc<ModelResolver>,
        prepare_timeout: Duration,
        progress_timeout: Duration,
    ) -> Self {
        Self::with_async_resolver(
            db,
            data_root,
            Arc::new(move |plan, candidate| {
                let resolver = resolver.clone();
                Box::pin(async move { resolver(plan, candidate) })
            }),
            prepare_timeout,
            progress_timeout,
        )
    }

    fn with_async_resolver(
        db: Db,
        data_root: PathBuf,
        resolver: Arc<AsyncModelResolver>,
        prepare_timeout: Duration,
        progress_timeout: Duration,
    ) -> Self {
        let origin = Instant::now();
        Self {
            db: Arc::new(Mutex::new(db)),
            data_root,
            resolver,
            prepare_timeout,
            progress_timeout,
            state: Arc::new(Mutex::new(State::default())),
            clock: Arc::new(move || origin.elapsed()),
            hub: None,
        }
    }
    /// Inject a monotonic clock before the first job, for deterministic deadline tests.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> Duration + Send + Sync>) -> Self {
        assert!(self.state().job.is_none());
        self.clock = clock;
        self
    }
    fn db(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn load(&self, meeting: &str) -> Result<SavedCapture, RecoveryError> {
        self.load_with_owner(meeting, None)
    }
    fn load_with_owner(
        &self,
        meeting: &str,
        held_capture: Option<&fotw_pipeline::capture_clock::CaptureOwner>,
    ) -> Result<SavedCapture, RecoveryError> {
        // Release SQL ownership before any filesystem or native work.
        let saved = SavedIdentity::read(&mut self.db(), &self.data_root, meeting)?;
        saved.inspect(&self.data_root, held_capture)
    }
    fn start_job(&self, meeting: &str, automatic: bool) -> Result<RecoveryStatus, RecoveryError> {
        if meeting.is_empty() || meeting.len() > 128 {
            return Err(RecoveryError::NotFound);
        }
        let retained: bool = self.db().conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM session_note_links WHERE meeting_id=?1 AND clock_is_final=0)",
            [meeting], |r| r.get(0)).map_err(|_| RecoveryError::Invalid)?;
        if retained && !self.load(meeting)?.status.can_retry {
            return Err(RecoveryError::Invalid);
        }
        {
            let mut state = self.state();
            if automatic {
                if state.startup_stop.load(Ordering::Acquire) {
                    return Err(RecoveryError::Busy);
                }
            } else {
                state.startup_stop.store(true, Ordering::Release);
            }
            if state
                .job
                .as_ref()
                .is_some_and(|job| job.status.worker_running)
            {
                return Err(RecoveryError::Busy);
            }
            state.job = Some(Job {
                meeting: meeting.into(),
                automatic,
                status: RecoveryStatus {
                    worker_running: true,
                    can_retry: false,
                    ..initial(RecoveryPhase::Preparing)
                },
                entered: (self.clock)(),
                stop: Arc::new(AtomicU8::new(0)),
                observed: None,
            });
        }
        let owned = self.clone();
        let id = meeting.to_owned();
        let worker = std::thread::Builder::new()
            .name("saved-speech-recovery".into())
            .spawn(move || {
                let was_sealed = AtomicBool::new(false);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut capture = owned.load(&id)?;
                    if fotw_pipeline::seal::is_sealed(&capture.dir) {
                        was_sealed.store(true, Ordering::Release);
                        check_room(&capture.dir).map_err(|_| {
                            if let Some(job) = owned.state().job.as_mut() {
                                job.status.message = Some("Not enough free disk space to decrypt this recording. Free some space, then retry; audio retained.".into());
                            }
                            RecoveryError::Invalid
                        })?;
                        let key = owned.db().media_key().clone();
                        fotw_pipeline::seal::unseal(&key, &capture.dir).map_err(|e| {
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                RecoveryError::Busy
                            } else {
                                RecoveryError::Invalid
                            }
                        })?;
                        // Startup skipped it while it was encrypted. If it
                        // cannot be done, `load` says what is left to work on.
                        let _ = crate::interrupted_capture::reconstruct_saved(
                            &capture.dir,
                            &AtomicBool::new(false),
                        );
                        capture = owned.load(&id)?;
                    }
                    if capture.status.phase == RecoveryPhase::Retained && !capture.status.can_retry
                    {
                        return Err(RecoveryError::Invalid);
                    }
                    // Declare this BEFORE the runtime: unwinding drops the
                    // runtime and joins blocking cleanup before releasing it.
                    let capture_owner = capture.capture_owner.take();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| RecoveryError::Invalid)?;
                    let result =
                        runtime.block_on(owned.recover(&id, capture, capture_owner.as_ref()));
                    // Runtime drop joins any owned blocking cleanup before admission
                    // is released, including a late constructor or file flush.
                    drop(runtime);
                    drop(capture_owner);
                    result
                }))
                .unwrap_or(Err(RecoveryError::Invalid));
                // Still waiting, so not left in the clear until the next try.
                let saved = {
                    let mut db = owned.db();
                    SavedIdentity::read(&mut db, &owned.data_root, &id)
                        .map(|saved| (saved, db.media_key().clone()))
                };
                let which = if was_sealed.load(Ordering::Acquire) {
                    Seal::Any
                } else {
                    Seal::Finished
                };
                if let Ok((saved, key)) = saved
                    && let Err(error) = seal_capture(saved, &key, &owned.data_root, which)
                {
                    crate::journal::record(&format!(
                        "speech recovery: could not encrypt a waiting session: {error}"
                    ));
                }
                owned.ended(result);
            });
        if worker.is_err() {
            self.ended(Err(RecoveryError::Invalid));
            return Err(RecoveryError::Invalid);
        }
        self.read(meeting)
    }
    fn stage(&self, phase: RecoveryPhase, sources: Option<Vec<RecoverySource>>) {
        if let Some(job) = self.state().job.as_mut() {
            job.entered = (self.clock)();
            job.status.phase = phase;
            if matches!(phase, RecoveryPhase::Preparing | RecoveryPhase::Complete) {
                job.observed = None;
            }
            if let Some(sources) = sources {
                job.status.sources = sources;
            }
        }
    }
    fn check(&self) -> bool {
        let mut state = self.state();
        let Some(job) = state.job.as_mut() else {
            return true;
        };
        if let Some((source, reader)) = job.observed.clone() {
            Self::update_progress(job, source, &reader, (self.clock)());
        }
        let limit = match job.status.phase {
            RecoveryPhase::Preparing => Some(self.prepare_timeout),
            RecoveryPhase::Transcribing => Some(self.progress_timeout),
            _ => None,
        };
        if limit.is_some_and(|limit| (self.clock)().saturating_sub(job.entered) >= limit) {
            let _ = job
                .stop
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
        }
        let stopped = job.stop.load(Ordering::Acquire) != 0;
        if stopped && job.status.worker_running {
            job.status.phase = RecoveryPhase::Stopping;
            job.status.message = Some(
                "Local recovery stopped; waiting for owned work to return. Audio retained.".into(),
            );
        }
        stopped
    }
    fn update_progress(
        job: &mut Job,
        source: Source,
        reader: &crate::failover::stream::StatusReader,
        now: Duration,
    ) {
        let lag = reader.read().lag_samples / 16;
        let name = match source {
            Source::System => "system",
            Source::Mic => "mic",
        };
        if let Some(source) = job.status.sources.iter_mut().find(|s| s.source == name) {
            // Only a durably committed coverage advance renews the stall budget.
            // Status polling, native activity and uncommitted buffers do not.
            if lag < source.pending_audio_ms
                && job.status.phase == RecoveryPhase::Transcribing
                && job.stop.load(Ordering::Acquire) == 0
            {
                job.entered = now;
            }
            source.pending_audio_ms = lag;
        }
    }
    fn progress(&self, source: Source, reader: &crate::failover::stream::StatusReader) {
        if let Some(job) = self.state().job.as_mut() {
            Self::update_progress(job, source, reader, (self.clock)());
        }
    }
    fn complete_confirmed_source(
        &self,
        dir: &Path,
        session: &str,
        source: Source,
    ) -> Result<(), RecoveryError> {
        let replay = match source {
            Source::System => ReplaySource::System,
            Source::Mic => ReplaySource::Mic,
        };
        let mut audio =
            ReplayWriter::resume(dir, session, replay).map_err(|_| RecoveryError::Invalid)?;
        let journal =
            CoverageJournal::open(dir, session, source).map_err(|_| RecoveryError::Invalid)?;
        if journal.committed_through() != audio.end_sample() || self.check() {
            return Err(RecoveryError::Invalid);
        }
        let end = audio.seal().map_err(|_| RecoveryError::Invalid)?;
        let mut reader =
            ReplayReader::open(dir, session, replay).map_err(|_| RecoveryError::Invalid)?;
        reader
            .mark_complete(end)
            .map_err(|_| RecoveryError::Invalid)
    }
    fn ended(&self, result: Result<RecoveryPhase, RecoveryError>) {
        if let Some(job) = self.state().job.as_mut() {
            job.status.worker_running = false;
            job.status.phase = match job.stop.load(Ordering::Acquire) {
                1 => RecoveryPhase::Cancelled,
                2 => RecoveryPhase::Failed,
                _ if result.is_ok() => result.unwrap(),
                _ => RecoveryPhase::Failed,
            };
            job.status.can_retry = !matches!(
                job.status.phase,
                RecoveryPhase::Complete | RecoveryPhase::Partial
            );
            job.status.message = match job.status.phase {
                RecoveryPhase::Complete => Some("Saved speech recovered locally. Existing corrections and recording times preserved.".into()),
                RecoveryPhase::Partial => Some("Available saved speech recovered locally. The final recording time remains unknown and additional original audio is retained.".into()),
                RecoveryPhase::Cancelled => Some("Local recovery cancelled. Audio retained for retry.".into()),
                _ if job.stop.load(Ordering::Acquire) == 2 => Some("Local recovery made no timely preparation or durable transcription progress. Audio retained for retry.".into()),
                _ => job.status.message.take().or_else(|| Some("Local recovery could not finish. Check that the original model revision is installed, then retry; audio retained.".into())),
            };
        }
    }
    async fn watch_preparation<T>(&self, prepare: impl Future<Output = T>) -> T {
        tokio::pin!(prepare);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                biased;
                _ = tick.tick() => { self.check(); }
                result = &mut prepare => return result,
            }
        }
    }

    async fn recover(
        &self,
        meeting: &str,
        capture: SavedCapture,
        held_capture: Option<&fotw_pipeline::capture_clock::CaptureOwner>,
    ) -> Result<RecoveryPhase, RecoveryError> {
        self.stage(RecoveryPhase::Preparing, Some(capture.status.sources));
        for saved in capture.sources {
            if self.check() {
                return Err(RecoveryError::Invalid);
            }
            if saved.complete || (capture.prefix_only && (!saved.pending || saved.plan.is_none())) {
                continue;
            }
            self.stage(RecoveryPhase::Preparing, None);
            if !saved.pending {
                self.complete_confirmed_source(&capture.dir, &capture.session, saved.source)?;
                continue;
            }
            let plan = saved.plan.ok_or(RecoveryError::Invalid)?;
            let factory = self
                .watch_preparation((self.resolver)(&plan, &capture.model_path))
                .await
                .map_err(|message| {
                    if let Some(job) = self.state().job.as_mut() {
                        job.status.message = Some(message);
                    }
                    RecoveryError::Invalid
                })?;
            let stop = self.state().job.as_ref().unwrap().stop.clone();
            let factory = Arc::new(GuardedFactory {
                inner: factory,
                stop,
            }) as Arc<dyn RecognizerFactory>;
            if self.check() {
                return Err(RecoveryError::Invalid);
            }
            let request = LocalResumeConfig {
                session_id: capture.session.clone(),
                source: saved.source,
                local: factory,
                revision: plan.engine.revision,
                stop_timeout: self.progress_timeout,
            };
            // Never abandon a native constructor on cancellation/timeout. Wait
            // for this same admission, then fence its stream before releasing it.
            let prepare = async {
                if capture.prefix_only {
                    FailoverStream::resume_prefix(&capture.dir, request, saved.end).await
                } else {
                    FailoverStream::resume_local(&capture.dir, request).await
                }
            };
            let (stream, _) = self
                .watch_preparation(prepare)
                .await
                .map_err(|_| RecoveryError::Invalid)?;
            let reader = stream.status_reader();
            let complete = if self.check() {
                false
            } else {
                self.stage(RecoveryPhase::Transcribing, None);
                if let Some(job) = self.state().job.as_mut() {
                    job.observed = Some((saved.source, reader.clone()));
                }
                // resume_local freezes input before launch. Its worker drains
                // and completes by itself; finish() would add an unrelated total
                // drain timeout that incorrectly truncates healthy long jobs.
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                loop {
                    self.progress(saved.source, &reader);
                    if self.check() {
                        break false;
                    }
                    let status = reader.read();
                    if !status.worker_running {
                        break status.phase
                            == if capture.prefix_only {
                                crate::failover::stream::Phase::PrefixRecovered
                            } else {
                                crate::failover::stream::Phase::Complete
                            };
                    }
                    tick.tick().await;
                }
            };
            self.progress(saved.source, &reader);
            drop(stream); // Fences late output before returning any timeout/cancel result.
            if reader.read().worker_running {
                self.stage(RecoveryPhase::Stopping, None);
            }
            while reader.read().worker_running {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if !complete || self.check() {
                return Err(RecoveryError::Invalid);
            }
        }
        if self.check() {
            return Err(RecoveryError::Invalid);
        }
        if capture.prefix_only {
            let _projection_leases =
                crate::interrupted_capture::projection_leases(&capture.dir, &capture.session)
                    .map_err(|_| RecoveryError::Invalid)?;
            let mut db = self.db();
            if db
                .session_note_meeting(&capture.session)
                .map_err(|_| RecoveryError::Invalid)?
                .as_deref()
                != Some(meeting)
                || db
                    .session_note_clock(&capture.session)
                    .map_err(|_| RecoveryError::Invalid)?
                    .is_some()
            {
                return Err(RecoveryError::Invalid);
            }
            let projected = crate::persist::persist_interrupted(
                &mut db,
                &capture.dir,
                capture.started,
                capture.observed_elapsed,
            )
            .map_err(|_| RecoveryError::Invalid)?;
            if projected != meeting {
                return Err(RecoveryError::Invalid);
            }
            drop(db);
            let refreshed = self.load_with_owner(meeting, held_capture)?;
            self.stage(RecoveryPhase::Partial, Some(refreshed.status.sources));
            return Ok(RecoveryPhase::Partial);
        }
        // Revalidate the saved alias/deletion/clock and atomically project
        // receipts. No native model or inference wait holds this SQL mutex.
        crate::persist::refresh_speech_projection(&mut self.db(), &capture.dir, meeting)
            .map_err(|_| RecoveryError::Invalid)?;
        let refreshed = self.load_with_owner(meeting, held_capture)?;
        if refreshed.status.phase != RecoveryPhase::Complete {
            return Err(RecoveryError::Invalid);
        }
        self.stage(RecoveryPhase::Complete, Some(refreshed.status.sources));
        Ok(RecoveryPhase::Complete)
    }
}
impl SpeechRecoveryControl for SavedSpeechRecovery {
    fn read(&self, meeting: &str) -> Result<RecoveryStatus, RecoveryError> {
        self.check();
        let mut recovered_prefix = false;
        {
            let state = self.state();
            if let Some(job) = &state.job
                && job.meeting == meeting
            {
                if job.status.worker_running || job.status.phase != RecoveryPhase::Partial {
                    return Ok(job.status.clone());
                }
                recovered_prefix = true;
            }
        }
        let mut status = self.load(meeting)?.status;
        if recovered_prefix && status.phase == RecoveryPhase::Retained {
            status.phase = RecoveryPhase::Partial;
            status.message=Some("Some saved speech has been recovered. The final recording time is unknown and additional original audio remains pending.".into());
        }
        status.can_retry &= !self
            .state()
            .job
            .as_ref()
            .is_some_and(|j| j.status.worker_running);
        Ok(status)
    }
    fn retry(&self, meeting: &str) -> Result<RecoveryStatus, RecoveryError> {
        self.start_job(meeting, false)
    }
    fn cancel(&self, meeting: &str) -> Result<RecoveryStatus, RecoveryError> {
        {
            let state = self.state();
            let job = state
                .job
                .as_ref()
                .filter(|j| j.meeting == meeting)
                .ok_or(RecoveryError::NotFound)?;
            state.startup_stop.store(true, Ordering::Release);
            if job.status.worker_running {
                let _ = job
                    .stop
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
            }
        }
        self.read(meeting)
    }
}
struct GuardedFactory {
    inner: Arc<dyn RecognizerFactory>,
    stop: Arc<AtomicU8>,
}
fn not_cancelled(stop: &AtomicU8) -> Result<(), fotw_stt::SttError> {
    if stop.load(Ordering::Acquire) == 0 {
        Ok(())
    } else {
        Err(fotw_stt::SttError::new(
            fotw_stt::SttErrorClass::Server,
            "local",
            "saved recovery publication revoked; audio retained",
        ))
    }
}
impl RecognizerFactory for GuardedFactory {
    fn model(&self) -> &str {
        self.inner.model()
    }
    fn language(&self) -> Option<&str> {
        self.inner.language()
    }
    fn provider(&self) -> &str {
        self.inner.provider()
    }
    fn create(&self) -> Result<Box<dyn fotw_stt::Recognizer>, fotw_stt::SttError> {
        not_cancelled(&self.stop)?;
        let inner = self.inner.create()?;
        not_cancelled(&self.stop)?;
        Ok(Box::new(GuardedRecognizer {
            inner,
            stop: self.stop.clone(),
        }))
    }
}
struct GuardedRecognizer {
    inner: Box<dyn fotw_stt::Recognizer>,
    stop: Arc<AtomicU8>,
}
impl fotw_stt::Recognizer for GuardedRecognizer {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Vec<fotw_stt::Recognized>, fotw_stt::SttError> {
        not_cancelled(&self.stop)?;
        let result = self.inner.transcribe(pcm)?;
        not_cancelled(&self.stop)?;
        Ok(result)
    }
}
