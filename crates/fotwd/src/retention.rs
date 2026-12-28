//! Where the retention engine is actually connected (§9.5, issue #41).
//!
//! Three separate things existed and none of them met: `fotw-pipeline`'s
//! sweeper knew what to delete but was never called, `fotw-pipeline`'s Opus
//! encoder knew how to archive a session but nothing moved the result into
//! `media/`, and `fotw-store`'s `recordings` table had been in the schema
//! since migration 0001 with nothing writing a row to it. So audio accumulated
//! in `sessions/` forever, `media/` was never created, and the feature that
//! was supposed to stop a daily recorder filling their disk had never once
//! run.
//!
//! This module is the wiring, and it is deliberately thin: every decision
//! worth testing lives upstream in a pure function.
//!
//! # Promotion
//!
//! [`promote_session`] publishes the audio, writes the `recordings` rows,
//! and then attempts retirement. If the rows cannot be written, the stamped
//! directory lets [`resume_promotions`] find the published tracks and retry.
//!
//! # Sweeping
//!
//! [`sweep`] turns the library into `Vec<MeetingAudio>`, hands it to
//! [`plan_sweep`], and — only in [`SweepMode::Apply`] — unlinks. The plan is
//! reported either way, because deleting a user's meeting audio is
//! irreversible and "here is what would happen" has to be available before it
//! does.
//!
//! # Scheduling
//!
//! [`Schedule`] is a pure state machine over `(now, is_recording)`, so "does
//! it run at startup, hourly, and never during a capture" is three assertions
//! rather than a test that sleeps for an hour. **It never sweeps while a
//! recording is in flight**: competing for disk I/O with a live capture is how
//! buffers get dropped, and the sweep can always wait.

use std::path::{Path, PathBuf};
use std::time::Duration;

use fotw_pipeline::promote::{self, Promotion};
use fotw_pipeline::retention::{
    DiskUsage, MeetingAudio, RetentionPolicy, RetentionSettings, SweepPlan, SweepWarning,
    TranscriptState, plan_sweep, usage,
};
use fotw_store::{Db, NewRecording};

/// The `settings` key the budget and window live under (§9.3).
pub const SETTINGS_KEY: &str = "retention";
const MEETING_DAYS_KEY: &str = "meeting_retention_days";

/// Read the explicitly configured lifetime for new meetings.
pub fn configured_meeting_days(db: &Db) -> Result<u32, String> {
    db.get_setting(MEETING_DAYS_KEY)
        .map_err(|error| error.to_string())?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|days| *days > 0)
        .ok_or_else(|| {
            "Choose how long to keep meetings in Settings → Meeting retention \
             (or run `fotwd retention --meeting-days <n>`) before recording."
                .into()
        })
}

/// Read the lifetime without treating "not chosen yet" as an error.
fn saved_meeting_days(db: &Db) -> Result<Option<u32>, String> {
    Ok(db
        .get_setting(MEETING_DAYS_KEY)
        .map_err(|error| error.to_string())?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|days| *days > 0))
}

/// The dashboard's meeting-lifetime setting, over the encrypted library.
pub struct MeetingRetentionControl {
    db: std::sync::Mutex<Db>,
}
impl std::fmt::Debug for MeetingRetentionControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MeetingRetentionControl(<redacted>)")
    }
}
impl MeetingRetentionControl {
    /// Wrap an open library.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            db: std::sync::Mutex::new(db),
        }
    }
}
impl fotw_web::retention::RetentionControl for MeetingRetentionControl {
    fn read(&self) -> fotw_web::retention::RetentionSettingsResponse {
        let db = self
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match saved_meeting_days(&db) {
            Ok(meeting_days) => fotw_web::retention::RetentionSettingsResponse {
                meeting_days,
                error: None,
            },
            Err(error) => fotw_web::retention::RetentionSettingsResponse {
                meeting_days: None,
                error: Some(error),
            },
        }
    }
    fn set(&self, doc: fotw_web::retention::RetentionSettingsDoc) -> Result<(), String> {
        set_meeting_days(
            &mut self
                .db
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            doc.meeting_days,
        )
    }
}

/// Save the lifetime to use for future recordings.
pub fn set_meeting_days(db: &mut Db, days: u32) -> Result<(), String> {
    if days == 0 {
        return Err("Meeting retention requires a positive number of days.".into());
    }
    db.put_setting(MEETING_DAYS_KEY, &days.to_string())
        .map_err(|error| error.to_string())
}

/// Issue #41: "background sweeper on app start and hourly".
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(3_600);

/// How long after its last write an unfinalized session stops counting as a
/// live recording.
///
/// A session that crashed never gets its `ended_at_ms`, so "unfinalized" alone
/// would mean one crash disables retention permanently. "Unfinalized *and*
/// written to recently" degrades to the right answer on its own: the pump
/// syncs every two seconds (`wal::SYNC_INTERVAL`), so a minute of silence from
/// a session is thirty missed syncs and not a slow disk.
pub const LIVE_SESSION_WINDOW_MS: u64 = 60_000;

/// Whether a sweep is allowed to delete anything.
///
/// A type rather than a boolean argument because the destructive path should
/// be unmistakable at the call site. The CLI defaults to [`SweepMode::DryRun`]
/// for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepMode {
    /// Decide and report. Nothing is unlinked, no row is touched.
    DryRun,
    /// Decide, report, and carry it out.
    Apply,
}

impl SweepMode {
    /// Whether this mode deletes.
    #[must_use]
    pub const fn deletes(self) -> bool {
        matches!(self, Self::Apply)
    }
}

/// What one sweep decided and, if it was allowed to, did.
#[derive(Debug, Clone)]
pub struct SweepReport {
    /// Whether this run was allowed to delete.
    pub mode: SweepMode,
    /// The clock the plan was made against.
    pub now_ms: u64,
    /// The settings in force.
    pub settings: RetentionSettings,
    /// Complete meetings due for deletion.
    pub expired_meetings: Vec<String>,
    /// Disk accounting before the sweep.
    pub usage: DiskUsage,
    /// What the sweeper decided.
    pub plan: SweepPlan,
    /// Bytes actually reclaimed. Always zero in a dry run.
    pub bytes_reclaimed: u64,
    /// Files actually unlinked. Always zero in a dry run.
    pub files_removed: usize,
    /// Failures, reported rather than raised: one unreadable file must not
    /// leave the rest of the library over budget.
    pub errors: Vec<String>,
}

impl SweepReport {
    /// How many files this plan covers.
    #[must_use]
    pub fn would_delete(&self) -> usize {
        self.plan.evictions.iter().map(|e| e.paths.len()).sum()
    }

    /// A human-readable report, naming every file.
    ///
    /// Loud on purpose. This is irreversible deletion of the one artifact a
    /// user cannot regenerate, so the output says what went, why, how much it
    /// freed, and — the part that is easiest to leave out and most important
    /// to include — what it deliberately did *not* touch.
    #[must_use]
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        let _ = writeln!(
            s,
            "  audio      : {} in {} meetings (budget {}, {:.0}% used)",
            human(self.usage.audio_bytes),
            self.usage.meetings,
            human(self.settings.budget_bytes),
            self.usage.budget_fraction(self.settings.budget_bytes) * 100.0
        );
        let _ = writeln!(s, "  transcripts: {}", human(self.usage.transcript_bytes));
        let _ = writeln!(
            s,
            "  protected  : {} kept forever, {} not yet transcribed",
            human(self.usage.forever_bytes),
            human(self.usage.untranscribed_bytes)
        );
        let _ = writeln!(
            s,
            "  policy     : delete {} days after the transcript is ready",
            self.settings.default_days
        );
        let _ = writeln!(s);

        if !self.expired_meetings.is_empty() {
            let _ = writeln!(s, "  whole meetings due for deletion:");
            for id in &self.expired_meetings {
                let _ = writeln!(s, "    {id}");
            }
        }

        if self.plan.evictions.is_empty() {
            let _ = writeln!(s, "  No separate audio evictions are due.");
        } else {
            let verb = if self.mode.deletes() {
                "deleted"
            } else {
                "would be deleted"
            };
            let _ = writeln!(
                s,
                "  {} meeting(s), {} {verb}:",
                self.plan.evictions.len(),
                human(self.plan.bytes_reclaimed())
            );
            for ev in &self.plan.evictions {
                let _ = writeln!(
                    s,
                    "    {} — {} ({})",
                    ev.meeting_id,
                    reason_text(&ev.reason),
                    human(ev.audio_bytes)
                );
                for p in &ev.paths {
                    let _ = writeln!(s, "      {}", p.display());
                }
            }
        }

        for w in &self.plan.warnings {
            let _ = writeln!(s);
            match w {
                SweepWarning::OnlyForeverRemains {
                    over_by_bytes,
                    forever_bytes,
                } => {
                    let _ = writeln!(
                        s,
                        "  ! {} over budget, and the {} still on disk is \
                         marked Keep forever.",
                        human(*over_by_bytes),
                        human(*forever_bytes)
                    );
                    let _ = writeln!(
                        s,
                        "    Nothing was evicted: `forever` means forever. Raise the \
                         budget or change a meeting's setting."
                    );
                }
                SweepWarning::OnlyUntranscribedRemains {
                    over_by_bytes,
                    untranscribed_bytes,
                } => {
                    let _ = writeln!(
                        s,
                        "  ! {} over budget, and the {} still on disk has \
                         not been transcribed.",
                        human(*over_by_bytes),
                        human(*untranscribed_bytes)
                    );
                    let _ = writeln!(
                        s,
                        "    That audio is the ONLY copy of those meetings, so it was \
                         left alone. Transcribe them, or raise the budget."
                    );
                }
            }
        }

        if !self.errors.is_empty() {
            let _ = writeln!(s);
            for e in &self.errors {
                let _ = writeln!(s, "  ! {e}");
            }
        }

        let _ = writeln!(s);
        if self.mode.deletes() {
            let _ = writeln!(
                s,
                "  reclaimed  : {} in {} file(s)",
                human(self.bytes_reclaimed),
                self.files_removed
            );
        } else {
            let _ = writeln!(
                s,
                "  dry run — nothing was deleted. Re-run with --apply to carry this out."
            );
        }
        s
    }
}

/// Bytes at a scale a human can read.
///
/// Not always GiB: a report that says "0.00 GiB would be deleted" while four
/// megabytes of a user's meeting goes is technically true and useless, and the
/// entire point of the dry run is that the user can see what is about to
/// happen.
pub(crate) fn human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KIB * KIB * KIB {
        format!("{:.2} GiB", b / (KIB * KIB * KIB))
    } else if b >= KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn reason_text(reason: &fotw_pipeline::retention::SweepReason) -> String {
    use fotw_pipeline::retention::SweepReason as R;
    match reason {
        R::PolicyAge { days } => format!("past its {days}-day retention window"),
        R::Transcribed => "kept only until transcribed".to_owned(),
        R::OverBudget => "oldest audio over the disk budget".to_owned(),
    }
}

// ------------------------------------------------------------------ promotion

/// Promote a finished session into `media/` and record it in the library.
///
/// Files first, rows second: the row points at the file. See the module docs
/// for why the reverse ordering is unrepairable.
///
/// # Errors
///
/// Anything [`fotw_pipeline::promote`] or the store rejects, as a message. The
/// session directory survives every failure.
pub fn promote_session(
    db: &mut Db,
    data_root: &Path,
    session_dir: &Path,
    meeting_id: &str,
    started_at_ms: u64,
) -> Result<Promotion, String> {
    if !meeting_exists(db, meeting_id)? {
        return Err("the meeting no longer exists; refusing to publish its audio".into());
    }
    check_capture_alias(db, session_dir, meeting_id)?;
    promote::claim(session_dir, meeting_id, started_at_ms).map_err(|e| e.to_string())?;
    let promoted = publish_claimed(db, data_root, session_dir, meeting_id)?;
    seal_waiting(db, data_root, meeting_id);
    Ok(promoted)
}

/// The meeting is archived either way, so this only says when it fails. The
/// hourly pass tries again.
fn seal_waiting(db: &mut Db, data_root: &Path, meeting_id: &str) {
    if let Err(error) = crate::speech_recovery::seal_waiting(db, data_root, meeting_id) {
        report_unsealed(meeting_id, &error);
    }
}

fn report_unsealed(meeting_id: &str, error: &str) {
    crate::journal::record(&format!(
        "archive  : could not encrypt the session files kept for {meeting_id}: {error}"
    ));
}

/// Recordings that were cut off have no end and are never archived, so nothing
/// above reaches them. Encrypt those the library knows. Also finish with any
/// encrypted session whose plain files a stopped run had no time to remove.
fn seal_unfinished(db: &mut Db, data_root: &Path) {
    let Ok(entries) = std::fs::read_dir(sessions_dir(data_root)) else {
        return;
    };
    for dir in entries.flatten().map(|entry| entry.path()) {
        let Some(session) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if promote::is_retired(&dir) {
            continue;
        }
        let Ok(Some(meeting)) = db.session_note_meeting(session) else {
            continue;
        };
        // One that was finished but only listed has no final clock either.
        let wanted = fotw_pipeline::seal::is_sealed(&dir)
            || fotw_pipeline::wal::read_manifest(&dir).is_ok_and(|manifest| {
                manifest.seal
                    && (manifest.ended_at_ms.is_none()
                        || matches!(db.session_note_clock(session), Ok(None)))
            });
        if wanted {
            seal_waiting(db, data_root, &meeting);
        }
    }
}

fn meeting_exists(db: &mut Db, meeting_id: &str) -> Result<bool, String> {
    match db.meetings().get(meeting_id) {
        Ok(_) => Ok(true),
        Err(fotw_store::StoreError::NotFound { .. }) => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn check_capture_alias(db: &Db, session_dir: &Path, meeting_id: &str) -> Result<(), String> {
    let session = session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "capture has no session identity".to_owned())?;
    if db
        .session_note_meeting(session)
        .map_err(|e| e.to_string())?
        .is_some_and(|alias| alias != meeting_id)
    {
        return Err("promotion claim does not match the capture's saved meeting".into());
    }
    Ok(())
}

fn publish_claimed(
    db: &mut Db,
    data_root: &Path,
    session_dir: &Path,
    meeting_id: &str,
) -> Result<Promotion, String> {
    // Speech that cannot be read does not keep the audio out of the archive.
    let projected = crate::persist::refresh_speech_projection(db, session_dir, meeting_id);
    let promoted = promote::publish_stamped(db.media_key(), session_dir, data_root, meeting_id)
        .map_err(|e| e.to_string())?;
    if db
        .meeting_was_deleted(meeting_id)
        .map_err(|e| e.to_string())?
        && !meeting_exists(db, meeting_id)?
    {
        db.delete_meeting(meeting_id).map_err(|e| e.to_string())?;
        return Err("the meeting was deleted during archiving".into());
    }
    check_capture_alias(db, session_dir, meeting_id)?;
    let capture_owner =
        promote::verify_before_indexing(db.media_key(), session_dir, data_root, &promoted)
            .map_err(|e| e.to_string())?;
    record(db, &promoted)?;
    drop(capture_owner);
    if let Err(error) = projected {
        if let Err(error) = crate::speech_recovery::seal_damaged(db, data_root, meeting_id) {
            report_unsealed(meeting_id, &error);
        }
        return Err(format!(
            "the audio is archived, but its saved speech could not be read: {error}"
        ));
    }
    promote::retire_finished(db.media_key(), session_dir, data_root, &promoted)
        .map_err(|e| e.to_string())?;
    Ok(promoted)
}

/// Finish every promotion an earlier run left half-done.
///
/// Run at daemon start. Returns one result per session so a single failure is
/// reported rather than aborting the rest.
#[must_use]
pub fn resume_promotions(db: &mut Db, data_root: &Path) -> Vec<Result<Promotion, String>> {
    let sessions = sessions_dir(data_root);
    match std::fs::symlink_metadata(&sessions) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return vec![Err("capture storage is not an ordinary directory".into())];
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => return vec![Err(error.to_string())],
        Ok(_) => {}
    }
    promote::sweep_retired(&sessions);
    let pending = match promote::pending(&sessions) {
        Ok(pending) => pending,
        Err(error) => return vec![Err(error.to_string())],
    };
    let mut outcomes = Vec::new();
    for directory in pending {
        let result = (|| {
            let state =
                fotw_pipeline::wal::SessionState::read(&directory).map_err(|e| e.to_string())?;
            let claim = state
                .manifest
                .claim
                .ok_or_else(|| "capture has no meeting claim".to_owned())?;
            check_capture_alias(db, &directory, &claim.meeting_id)?;
            if !meeting_exists(db, &claim.meeting_id)? {
                if db
                    .meeting_was_deleted(&claim.meeting_id)
                    .map_err(|e| e.to_string())?
                {
                    db.delete_meeting(&claim.meeting_id)
                        .map_err(|e| e.to_string())?;
                    return Ok(None);
                }
                return Err("capture has no saved meeting; source retained for recovery".into());
            }
            let promoted = publish_claimed(db, data_root, &directory, &claim.meeting_id)?;
            seal_waiting(db, data_root, &claim.meeting_id);
            Ok(Some(promoted))
        })();
        match result {
            Ok(None) => {}
            Ok(Some(promotion)) => outcomes.push(Ok(promotion)),
            Err(error) => outcomes.push(Err(error)),
        }
    }
    seal_unfinished(db, data_root);
    outcomes
}

/// Write the `recordings` rows for a promotion.
fn record(db: &mut Db, promoted: &Promotion) -> Result<(), String> {
    let tracks: Vec<_> = promoted
        .tracks
        .iter()
        .map(|track| NewRecording {
            encrypted: true,
            channel: track.channel.clone(),
            rel_path: track.rel_path.clone(),
            bytes: track.bytes,
            duration_ms: track.duration_ms,
            sample_rate_hz: track.sample_rate_hz,
        })
        .collect();
    db.upsert_recordings(&promoted.meeting_id, &tracks)
        .map_err(|e| format!("writing playback rows for {}: {e}", promoted.meeting_id))
}

// ------------------------------------------------------------------- settings

/// Why a stored retention policy is unavailable.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The library could not complete the read.
    #[error(
        "Could not read the retention settings right now. Retry when the library is available ({0})."
    )]
    Unreadable(#[source] fotw_store::StoreError),
    /// The stored policy cannot be decoded.
    #[error(
        "The stored retention settings are damaged. Choose both limits and replace them with \
         `fotwd retention --days 90 --budget-gib 20`, substituting your desired values."
    )]
    Damaged,
}

/// The retention settings in force. Defaults apply to a missing row.
///
/// # Errors
///
/// The saved policy could not be read or decoded.
pub fn settings(db: &Db) -> Result<RetentionSettings, SettingsError> {
    match db.get_setting(SETTINGS_KEY) {
        Ok(None) => Ok(RetentionSettings::default()),
        Ok(Some(value)) => serde_json::from_str(&value).map_err(|_| SettingsError::Damaged),
        Err(fotw_store::StoreError::Sqlite(error))
            if std::error::Error::source(&error)
                .is_some_and(|cause| cause.is::<std::str::Utf8Error>()) =>
        {
            Err(SettingsError::Damaged)
        }
        Err(error) => Err(SettingsError::Unreadable(error)),
    }
}

/// Persist the retention settings.
///
/// # Errors
///
/// Propagates store failures.
pub fn set_settings(db: &mut Db, s: &RetentionSettings) -> Result<(), String> {
    let json = serde_json::to_string(s).map_err(|e| e.to_string())?;
    db.put_setting(SETTINGS_KEY, &json)
        .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------- sweeping

/// The library, as the sweeper sees it.
///
/// `bytes` falls back to a `stat` where the column is NULL — a row written
/// before sizes were recorded, or restored from an archive. Treating an
/// unknown size as zero would make that audio invisible to the budget, which
/// is the failure mode where the disk fills while the settings screen reports
/// plenty of room.
///
/// # Errors
///
/// Propagates store failures.
pub fn inventory(db: &Db, data_root: &Path) -> Result<Vec<MeetingAudio>, String> {
    let rows = db.audio_inventory().map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let mut audio_bytes = 0u64;
            let mut audio_paths = Vec::with_capacity(r.audio.len());
            for f in &r.audio {
                let bytes = f.bytes.or_else(|| {
                    std::fs::metadata(data_root.join(&f.rel_path))
                        .ok()
                        .map(|m| m.len())
                });
                audio_bytes += bytes.unwrap_or(0);
                audio_paths.push(PathBuf::from(&f.rel_path));
            }
            MeetingAudio {
                meeting_id: r.meeting_id,
                started_at_ms: r.started_at_ms.max(0) as u64,
                state: TranscriptState::from_column(&r.state),
                transcript_ready_at_ms: r
                    .transcript_ready_at_ms
                    .and_then(|t| u64::try_from(t).ok()),
                policy: RetentionPolicy::from_columns(
                    &r.retain_audio,
                    r.retain_audio_days.and_then(|d| u32::try_from(d).ok()),
                ),
                audio_bytes,
                transcript_bytes: r.transcript_bytes,
                audio_paths,
            }
        })
        .collect())
}

/// Decide what to delete, report it, and — in [`SweepMode::Apply`] — do it.
///
/// `now_ms` is a parameter rather than a call to the clock so the whole thing
/// is testable at any point in a retention window without waiting for one.
///
/// # Errors
///
/// Propagates store failures. Filesystem failures during the unlink are
/// collected into [`SweepReport::errors`] instead: one unreadable file must
/// not leave the rest of the library over budget.
pub fn sweep(
    db: &mut Db,
    data_root: &Path,
    now_ms: u64,
    mode: SweepMode,
) -> Result<SweepReport, String> {
    let settings = settings(db).map_err(|error| error.to_string())?;
    let expired_meetings = db
        .expired_meetings(i64::try_from(now_ms).unwrap_or(i64::MAX))
        .map_err(|error| error.to_string())?;
    let mut errors = Vec::new();
    if mode.deletes() {
        for id in &expired_meetings {
            if let Err(error) = db.delete_meeting(id) {
                errors.push(format!("deleting expired meeting {id}: {error}"));
            }
        }
    }
    let meetings = inventory(db, data_root)?;
    let usage = usage(&meetings);
    let plan = plan_sweep(now_ms, &meetings, &settings);

    let (mut bytes_reclaimed, mut files_removed) = (0u64, 0usize);
    if mode.deletes() {
        // Apply refreshes the deadline shown in the library.
        for m in &meetings {
            let deadline = m
                .expires_at_ms(settings.default_days)
                .and_then(|d| i64::try_from(d).ok());
            if let Err(e) = db.set_purge_after(&m.meeting_id, deadline) {
                errors.push(format!("recording deadline for {}: {e}", m.meeting_id));
            }
        }
        let (reclaimed, failures) = plan.apply(data_root);
        bytes_reclaimed = reclaimed;
        for (path, e) in failures {
            errors.push(format!("unlinking {}: {e}", path.display()));
        }
        for ev in &plan.evictions {
            files_removed += ev.paths.len();
            // The row outlives the bytes so the library can say "audio was
            // deleted on <date>" rather than pretending the meeting never had
            // any (§9.3's note on `recordings.deleted_at`).
            if let Err(e) =
                db.mark_audio_deleted(&ev.meeting_id, i64::try_from(now_ms).unwrap_or(i64::MAX))
            {
                errors.push(format!("retiring rows for {}: {e}", ev.meeting_id));
            }
        }
        files_removed = files_removed.saturating_sub(
            errors
                .iter()
                .filter(|e| e.starts_with("unlinking "))
                .count(),
        );
    }

    Ok(SweepReport {
        mode,
        now_ms,
        settings,
        expired_meetings,
        usage,
        plan,
        bytes_reclaimed,
        files_removed,
        errors,
    })
}

// ----------------------------------------------------------------- scheduling

/// What a scheduler poll decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Sweep now.
    Run,
    /// Not due yet.
    Waiting {
        /// Milliseconds until it is.
        in_ms: u64,
    },
    /// Due, but a recording is in flight. Deliberately does not consume the
    /// turn — the sweep runs as soon as the recording ends.
    HeldForRecording,
}

/// When to sweep.
///
/// A pure state machine so the policy is testable without a clock: "on start,
/// then hourly, and never during a capture" is three assertions rather than an
/// hour of sleeping.
#[derive(Debug, Clone, Copy)]
pub struct Schedule {
    interval_ms: u64,
    last_run_ms: Option<u64>,
    recorded: bool,
}

impl Schedule {
    /// Issue #41's cadence: at start, then every hour.
    #[must_use]
    pub const fn hourly() -> Self {
        Self::every(SWEEP_INTERVAL)
    }

    /// A custom cadence, for tests and for a user who wants it rarer.
    #[must_use]
    pub const fn every(interval: Duration) -> Self {
        Self {
            interval_ms: interval.as_millis() as u64,
            last_run_ms: None,
            recorded: false,
        }
    }

    /// [`Self::poll`], but a recording that ends brings the next run forward
    /// when `waiting` says something was put off for it.
    pub fn poll_resuming(
        &mut self,
        now_ms: u64,
        recording: bool,
        waiting: impl FnOnce() -> bool,
    ) -> Tick {
        if !recording && std::mem::take(&mut self.recorded) && waiting() {
            self.last_run_ms = None;
        }
        self.recorded |= recording;
        self.poll(now_ms, recording)
    }

    /// Decide, and record the decision.
    ///
    /// `recording` is the veto and it is checked first, before "is it due":
    /// the answer to "may I do disk I/O right now" cannot depend on how long
    /// it has been since the last sweep.
    pub fn poll(&mut self, now_ms: u64, recording: bool) -> Tick {
        if recording {
            return Tick::HeldForRecording;
        }
        match self.last_run_ms {
            None => {
                self.last_run_ms = Some(now_ms);
                Tick::Run
            }
            Some(last) => {
                let elapsed = now_ms.saturating_sub(last);
                if elapsed >= self.interval_ms {
                    self.last_run_ms = Some(now_ms);
                    Tick::Run
                } else {
                    Tick::Waiting {
                        in_ms: self.interval_ms - elapsed,
                    }
                }
            }
        }
    }
}

/// Whether a capture is writing to disk right now.
///
/// Filesystem-derived rather than an in-process flag, so it is honest across
/// the daemon, the CLI, and the shell — three processes that can all be
/// holding the same data root. A session counts as live when it is
/// unfinalized (§5.4: `ended_at_ms` absent) *and* something wrote to it within
/// [`LIVE_SESSION_WINDOW_MS`].
#[must_use]
pub fn recording_in_flight(sessions_root: &Path, now_ms: u64) -> bool {
    in_flight(sessions_root, now_ms, None)
}

/// [`recording_in_flight`] for a caller about to take `own` itself, which it
/// may have written to a moment ago.
pub(crate) fn other_recording_in_flight(sessions_root: &Path, now_ms: u64, own: &Path) -> bool {
    in_flight(sessions_root, now_ms, Some(own))
}

fn in_flight(sessions_root: &Path, now_ms: u64, own: Option<&Path>) -> bool {
    let Ok(entries) = std::fs::read_dir(sessions_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        // A sealed session was given up by its recorder before it was sealed.
        if !dir.is_dir() || own == Some(&dir) || fotw_pipeline::seal::is_sealed(&dir) {
            continue;
        }
        // Cheap and dependency-free: `manifest.json` holding no `ended_at_ms`
        // is the §5.4 recovery signal, and it is a small file.
        let Ok(text) = std::fs::read_to_string(dir.join("manifest.json")) else {
            continue;
        };
        if text.contains("\"ended_at_ms\"") {
            continue;
        }
        if newest_write_ms(&dir).is_some_and(|t| now_ms.saturating_sub(t) <= LIVE_SESSION_WINDOW_MS)
        {
            return true;
        }
    }
    false
}

/// The size of everything under `dir`.
pub(crate) fn directory_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => directory_bytes(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

fn newest_write_ms(dir: &Path) -> Option<u64> {
    let mut newest = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let ms = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        newest = Some(newest.map_or(ms, |n: u64| n.max(ms)));
    }
    newest
}

/// `<root>/sessions`, the live session tree of §9.2.
#[must_use]
pub fn sessions_dir(data_root: &Path) -> PathBuf {
    data_root.join("sessions")
}
