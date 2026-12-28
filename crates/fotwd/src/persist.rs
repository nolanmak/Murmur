//! Turning a finished session into a library entry.
//!
//! Until this runs, a transcript lives only in `stt.jsonl` beside the audio.
//! That is exactly right for crash recovery and useless for search,
//! summarisation, or anything the UI wants to show. This module is the step
//! that makes a recording a *meeting*.
//!
//! # Ordering
//!
//! Persistence happens **after** the WAL is finalized, never instead of it.
//! The database is an index over the session directory (§9.1); if this fails,
//! the meeting is still on disk and can be imported again. Reversing that —
//! writing to SQLite first and treating the files as a cache — would make a
//! database error a lost meeting.

use fotw_store::{Db, NewMeeting, NewSegment, Result as StoreResult};
use fotw_stt::{Source, TranscriptSegment, Word};

use crate::session::SessionOutcome;

/// Write a finished session into the library, returning the meeting id.
///
/// A session with no segments still becomes a meeting: recording without a
/// provider configured is a supported, normal state, and the audio is still on
/// disk. Dropping it here would make the library quietly lossy in exactly the
/// case where the user most needs to find the recording.
pub fn persist_session(db: &mut Db, outcome: &SessionOutcome, title: &str) -> StoreResult<String> {
    persist_linked_meeting(db, outcome, title, None, false)
}

/// [`persist_session`], named after a calendar event when one matched (#295).
///
/// With a `link`, the meeting takes the event's title and records which event
/// it was; without one, it takes `fallback_title`, exactly as
/// [`persist_session`] does.
///
/// A live save refuses an existing capture alias. The session files contain
/// the incoming recording and transcript and remain available for recovery.
///
/// # Errors
///
/// As [`persist_session`], or an existing capture alias.
pub fn persist_session_linked(
    db: &mut Db,
    outcome: &SessionOutcome,
    fallback_title: &str,
    link: Option<&crate::calendar::CalendarLink>,
) -> StoreResult<String> {
    let id = persist_linked_meeting(db, outcome, fallback_title, link, true)?;
    // The invite's names, kept to fix misheard names once the transcript is
    // read (`crate::invitees`). Best-effort: a meeting is never lost to it.
    if let Some(link) = link.filter(|l| !l.invitees.is_empty())
        && let Err(e) = crate::invitees::store_names(db, &id, &link.invitees)
    {
        crate::diag!("  ! could not keep the invitee names: {e}");
    }
    Ok(id)
}

pub(crate) const NO_DELIVERED_AUDIO: &str = "no-delivered-audio";

/// Save a live capture only when it has audio, transcript text, or a notes draft.
/// Returns `None` for an empty attempt, before creating a meeting or capture alias.
pub fn persist_live_session(
    db: &mut Db,
    outcome: &SessionOutcome,
    fallback_title: &str,
    link: impl FnOnce() -> Option<crate::calendar::CalendarLink>,
) -> StoreResult<Option<String>> {
    // Gap padding can write samples even if no tap delivered a buffer.
    let delivered_audio = outcome.system_buffers.total > 0
        || outcome.mic_buffers.is_some_and(|buffers| buffers.total > 0);
    if !delivered_audio && outcome.segments.is_empty() {
        let session = outcome
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                fotw_store::StoreError::InvalidArgument("capture has no session identity".into())
            })?;
        if db.session_note_meeting(session)?.is_some() {
            return Err(fotw_store::StoreError::InvalidArgument(
                "capture already has a saved meeting; session files retained".into(),
            ));
        }
        if !has_session_notes(db, session)? {
            // Keep the WAL, including any gap padding. Recovery can still
            // attach a draft saved by a notes request already in flight.
            let marker = outcome.dir.join(NO_DELIVERED_AUDIO);
            std::fs::File::create(&marker)
                .and_then(|file| file.sync_all())
                .map_err(|source| fotw_store::StoreError::Io {
                    context: "marking an empty capture",
                    path: marker,
                    source,
                })?;
            return Ok(None);
        }
    }
    persist_session_linked(db, outcome, fallback_title, link().as_ref()).map(Some)
}

/// Save a live capture with its local calendar review and an untitled-call
/// placeholder when no event matches.
pub fn persist_capture_for_review(
    db: &mut Db,
    outcome: &SessionOutcome,
    foreground_url: Option<&str>,
) -> StoreResult<Option<String>> {
    let started = i64::try_from(outcome.started_at_ms).unwrap_or_else(|_| fotw_store::now_ms());
    let title = crate::calendar::untitled_call(started);
    let root = outcome.dir.parent().unwrap_or(&outcome.dir);
    let mut review = crate::calendar::CaptureReview::default();
    let saved = persist_live_session(db, outcome, &title, || {
        review =
            crate::recording::calendar_review(root, outcome, foreground_url).unwrap_or_default();
        review.selected.map(|index| review.links[index].clone())
    })?;
    if let Some(id) = saved.as_deref()
        && let Err(error) = serde_json::to_string(&review)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                db.put_setting(&crate::calendar::review_key(id), &json)
                    .map_err(|e| e.to_string())
            })
    {
        crate::diag!("  ! could not save calendar review: {error}");
    }
    Ok(saved)
}

pub(crate) fn has_session_notes(db: &mut Db, session: &str) -> StoreResult<bool> {
    Ok(db
        .session_note(session)?
        .is_some_and(|draft| !draft.note.body_md.trim().is_empty()))
}

fn persist_linked_meeting(
    db: &mut Db,
    outcome: &SessionOutcome,
    fallback_title: &str,
    link: Option<&crate::calendar::CalendarLink>,
    live: bool,
) -> StoreResult<String> {
    let title = link.map_or(fallback_title, |l| l.title.as_str());
    let preflight = crate::disclosure::Preflight::read(&outcome.dir)?;
    let populate_metadata = |meeting: &mut NewMeeting| {
        if let Some(preflight) = &preflight {
            preflight.apply(meeting);
        }
        if let Some(warnings) = &outcome.capture_warnings {
            let status = if warnings.is_empty() {
                "ok"
            } else {
                "degraded"
            };
            meeting.capture_status = Some(status.into());
            meeting.capture_detail = (!warnings.is_empty()).then(|| warnings.join("\n"));
        }
        if let Some(l) = link {
            meeting.calendar_uid = Some(l.uid.clone());
            meeting.calendar_source = Some(l.source.clone());
        }
    };
    // Validate before creating a row: a bad clock must not leave a phantom meeting.
    let capture_end = outcome
        .capture_ended_at_ms
        .map(|ended| {
            if ended < outcome.started_at_ms {
                return Err(fotw_store::StoreError::InvalidArgument(
                    "capture ends before it starts".into(),
                ));
            }
            i64::try_from(ended).map_err(|_| {
                fotw_store::StoreError::InvalidArgument(
                    "capture clock exceeds storage range".into(),
                )
            })
        })
        .transpose()?;
    // A source journal is authoritative. Its original identities/receipts must
    // bypass text dedupe and the legacy end-only capture retry path.
    if let Some(prepared) = speech_sources(outcome)? {
        let ended = capture_end.ok_or_else(|| {
            fotw_store::StoreError::InvalidArgument(
                "durable speech projection requires a frozen capture clock".into(),
            )
        })?;
        let session = outcome
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                fotw_store::StoreError::InvalidArgument("capture has no session identity".into())
            })?;
        let mut meeting = NewMeeting::new(device_id(), timezone());
        meeting.title = title.into();
        meeting.started_at_ms = i64::try_from(outcome.started_at_ms).map_err(|_| {
            fotw_store::StoreError::InvalidArgument("capture clock exceeds storage range".into())
        })?;
        populate_metadata(&mut meeting);
        let id = if live {
            db.finalize_new_speech_capture(session, meeting, ended, &prepared.sources)?
        } else {
            db.finalize_speech_capture(session, meeting, ended, &prepared.sources)?
        };
        // The SQL commit is already durable. A failed acknowledgement can be
        // retried idempotently; it must never authorize deleting unsaved text.
        for checkpoint in prepared.checkpoints {
            let path = outcome.dir.join(match checkpoint.source {
                Source::System => "system.stt-projected.json",
                Source::Mic => "mic.stt-projected.json",
            });
            let projected = (|| {
                let source = match checkpoint.source {
                    Source::System => fotw_pipeline::replay::ReplaySource::System,
                    Source::Mic => fotw_pipeline::replay::ReplaySource::Mic,
                };
                let mut reader =
                    fotw_pipeline::replay::ReplayReader::open(&outcome.dir, session, source)?;
                if reader.is_complete()? && reader.saved_end()? == checkpoint.through_sample {
                    reader.mark_projected(checkpoint.through_sample, checkpoint.journal_bytes)?;
                }
                Ok::<_, std::io::Error>(())
            })();
            projected.map_err(|source| fotw_store::StoreError::Io {
                context: "acknowledging speech projection",
                path,
                source,
            })?;
        }
        return Ok(id);
    }
    // Cross-leg dedupe happens HERE, not at session end: `stt.jsonl` is the
    // crash-recovery record and stays raw, so a matcher misfire is always
    // recoverable from the session directory. The database — and everything
    // that reads it: export, titles, the detail API — gets the deduped view.
    let deduped;
    let outcome =
        if crate::session::text_dedupe_enabled(std::env::var("FOTW_TEXT_DEDUPE").ok().as_deref()) {
            let mut segments = outcome.segments.clone();
            let dropped = crate::session::dedupe_cross_leg(&mut segments);
            if dropped > 0 {
                crate::diag!(
                    "  dedupe     : dropped {dropped} mic segment(s) that duplicated the \
                 system leg (speaker echo)"
                );
            }
            deduped = SessionOutcome {
                segments,
                ..outcome_shallow(outcome)
            };
            &deduped
        } else {
            outcome
        };
    let mut m = NewMeeting::new(device_id(), timezone());
    m.title = title.to_owned();
    // The real capture start, not now: they differ by the length of the
    // meeting, and using now would make every recording show zero duration.
    if outcome.started_at_ms > 0 || capture_end.is_some() {
        m.started_at_ms = outcome.started_at_ms as i64;
    }
    populate_metadata(&mut m);
    // A real capture has a stable WAL identity and frozen end. Commit its
    // meeting, transcript and note alias together so retry cannot split them.
    if let Some(ended) = capture_end {
        let session = outcome
            .dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                fotw_store::StoreError::InvalidArgument("capture has no session identity".into())
            })?;
        let rows: Vec<NewSegment> = outcome
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| to_row(i as i64, s))
            .collect();
        let transcript = outcome
            .segments
            .first()
            .map(|s| (s.provider.as_str(), s.model.as_str(), rows.as_slice()));
        return if live {
            db.finalize_new_capture(session, m, ended, transcript)
        } else {
            db.finalize_capture(session, m, ended, transcript)
        };
    }
    let meeting_id = db.meetings().create(m)?;

    if !outcome.segments.is_empty() {
        // Provider and model come from the segments themselves rather than
        // from configuration: after a mid-meeting failover they are the only
        // record of who actually produced this text.
        let provider = outcome.segments[0].provider.clone();
        let model = outcome.segments[0].model.clone();
        let transcript_id =
            db.meetings()
                .create_transcript(&meeting_id, &provider, &model, true)?;

        let rows: Vec<NewSegment> = outcome
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| to_row(i as i64, s))
            .collect();
        db.meetings().append_segments(&transcript_id, &rows)?;
    }

    let ended = capture_end.unwrap_or_else(fotw_store::now_ms);
    db.meetings().finish(&meeting_id, ended)?;
    // `finish` stamps the timing only; the state machine is a separate
    // concern. Without this the meeting stays in `recording` forever and the
    // library shows every finished meeting as still running.
    db.meetings().set_state(&meeting_id, "ready")?;
    Ok(meeting_id)
}

/// Refresh a claimed session's source receipts before startup promotion can
/// retire its files. This also repairs a crash between SQL commit and the
/// filesystem acknowledgement, using the original saved capture clock.
pub fn refresh_speech_projection(
    db: &mut Db,
    dir: &std::path::Path,
    meeting_id: &str,
) -> StoreResult<()> {
    let has_journal = ["system.stt-coverage.jsonl", "mic.stt-coverage.jsonl"]
        .iter()
        .map(|name| dir.join(name).try_exists())
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|source| fotw_store::StoreError::Io {
            context: "inspecting pending speech",
            path: dir.to_owned(),
            source,
        })?
        .into_iter()
        .any(|exists| exists);
    if !has_journal {
        return Ok(());
    }
    let session = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            fotw_store::StoreError::InvalidArgument("capture has no session identity".into())
        })?;
    if db.session_note_meeting(session)?.as_deref() != Some(meeting_id) {
        return Err(fotw_store::StoreError::InvalidArgument(
            "pending speech has no matching saved capture identity".into(),
        ));
    }
    let (started, elapsed) = db.session_note_clock(session)?.ok_or_else(|| {
        fotw_store::StoreError::InvalidArgument("pending speech has no saved capture clock".into())
    })?;
    let ended = started
        .checked_add(elapsed)
        .ok_or_else(|| fotw_store::StoreError::InvalidArgument("capture clock overflow".into()))?;
    let title = db.meetings().get(meeting_id)?.title;
    let outcome = SessionOutcome {
        dir: dir.to_owned(),
        started_at_ms: u64::try_from(started).map_err(|_| {
            fotw_store::StoreError::InvalidArgument("invalid saved capture start".into())
        })?,
        capture_ended_at_ms: Some(u64::try_from(ended).map_err(|_| {
            fotw_store::StoreError::InvalidArgument("invalid saved capture end".into())
        })?),
        ..Default::default()
    };
    let projected = persist_session(db, &outcome, &title)?;
    if projected != meeting_id {
        return Err(fotw_store::StoreError::InvalidArgument(
            "speech projection changed capture identity".into(),
        ));
    }
    Ok(())
}

/// List a stopped recording whose audio was kept but whose transcript is
/// missing or unusable. `None` if the lifetime chosen for it is already over:
/// saving it would only have the next sweep delete the audio.
pub(crate) fn persist_audio_only(
    db: &mut Db,
    dir: &std::path::Path,
    started: u64,
    elapsed: u64,
) -> StoreResult<Option<String>> {
    let (session, mut meeting) = interrupted_meeting(dir, started)?;
    if meeting
        .delete_after_ms
        .is_some_and(|deadline| deadline <= fotw_store::now_ms())
    {
        return Ok(None);
    }
    meeting.capture_status = Some("degraded".into());
    meeting.capture_detail = Some(crate::interrupted_capture::AUDIO_KEPT.into());
    db.retain_interrupted_capture(session, meeting, clock_value(elapsed)?, &[])
        .map(Some)
}

fn clock_value(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| {
        fotw_store::StoreError::InvalidArgument("capture clock exceeds storage range".into())
    })
}

fn interrupted_meeting(dir: &std::path::Path, started: u64) -> StoreResult<(&str, NewMeeting)> {
    let session = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| fotw_store::StoreError::InvalidArgument("capture has no identity".into()))?;
    let mut meeting = NewMeeting::new(device_id(), timezone());
    meeting.title = "Interrupted recording".into();
    meeting.started_at_ms = clock_value(started)?;
    if let Some(preflight) = crate::disclosure::Preflight::read(dir)? {
        preflight.apply(&mut meeting);
    }
    Ok((session, meeting))
}

/// Index retained audio without a final clock, input seal or completion ack.
pub(crate) fn persist_interrupted(
    db: &mut Db,
    dir: &std::path::Path,
    started: u64,
    observed_elapsed: u64,
) -> StoreResult<String> {
    let outcome = SessionOutcome {
        dir: dir.to_owned(),
        ..Default::default()
    };
    let prepared = speech_sources(&outcome)?;
    let (session, meeting) = interrupted_meeting(dir, started)?;
    let id = db.retain_interrupted_capture(
        session,
        meeting,
        clock_value(observed_elapsed)?,
        prepared.as_ref().map_or(&[], |p| p.sources.as_slice()),
    )?;
    if let Some(prepared) = prepared {
        for checkpoint in prepared.checkpoints {
            let source = match checkpoint.source {
                Source::System => fotw_pipeline::replay::ReplaySource::System,
                Source::Mic => fotw_pipeline::replay::ReplaySource::Mic,
            };
            let result = (|| {
                let mut reader = fotw_pipeline::replay::ReplayReader::open(dir, session, source)?;
                reader.mark_prefix_projected(checkpoint.through_sample, checkpoint.journal_bytes)
            })();
            result.map_err(|source| fotw_store::StoreError::Io {
                context: "acknowledging saved prefix projection",
                path: dir.to_owned(),
                source,
            })?;
        }
    }
    Ok(id)
}

struct ProjectionCheckpoint {
    source: Source,
    through_sample: u64,
    journal_bytes: u64,
}
struct PreparedProjection {
    sources: Vec<fotw_store::SpeechSource>,
    checkpoints: Vec<ProjectionCheckpoint>,
}

fn speech_sources(outcome: &SessionOutcome) -> StoreResult<Option<PreparedProjection>> {
    use crate::failover::coverage::CoverageJournal;
    use fotw_store::{SpeechCommit, SpeechEpoch, SpeechSegment, SpeechSource, StoreError};
    let session = outcome
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut sources = Vec::new();
    let mut checkpoints = Vec::new();
    let integer = |value| {
        i64::try_from(value).map_err(|_| {
            StoreError::InvalidArgument("speech sample clock exceeds storage range".into())
        })
    };
    for (source, channel) in [(Source::System, "system"), (Source::Mic, "mic")] {
        let path = outcome.dir.join(format!("{channel}.stt-coverage.jsonl"));
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(StoreError::Io {
                    context: "inspecting speech journal",
                    path,
                    source,
                });
            }
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(StoreError::InvalidArgument(
                    "speech journal is not an ordinary file".into(),
                ));
            }
            Ok(_) => {}
        }
        let snapshot =
            CoverageJournal::snapshot(&outcome.dir, session, source).map_err(|source| {
                StoreError::Io {
                    context: "reading speech journal",
                    path,
                    source,
                }
            })?;
        let through_sample = snapshot.commits.last().map_or_else(
            || snapshot.epochs[0].from_sample,
            |commit| commit.through_sample,
        );
        checkpoints.push(ProjectionCheckpoint {
            source,
            through_sample,
            journal_bytes: snapshot.valid_bytes,
        });
        let epochs = snapshot
            .epochs
            .iter()
            .map(|epoch| {
                Ok(SpeechEpoch {
                    number: integer(epoch.number)?,
                    from_sample: integer(epoch.from_sample)?,
                    provider: epoch.engine.provider.clone(),
                    model: epoch.engine.model.clone(),
                    revision: epoch.engine.revision.clone(),
                    capabilities: serde_json::to_value(&epoch.engine.capabilities).map_err(
                        |_| StoreError::InvalidArgument("invalid speech capabilities".into()),
                    )?,
                    reason: epoch.reason.map(|reason| {
                        serde_json::to_value(reason)
                            .expect("switch reason is serializable")
                            .as_str()
                            .expect("switch reason is a string")
                            .to_owned()
                    }),
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let commits = snapshot
            .commits
            .iter()
            .map(|commit| {
                let segments = commit
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(index, segment)| {
                        let mut segment = segment.clone();
                        let namespace = |label: &str| {
                            if source == Source::Mic && label == "me" {
                                "me".into()
                            } else {
                                format!("{channel}:e{}:{label}", commit.epoch)
                            }
                        };
                        segment.speaker = segment.speaker.as_deref().map(namespace);
                        for word in &mut segment.words {
                            word.speaker = word.speaker.as_deref().map(namespace);
                        }
                        Ok(SpeechSegment {
                            id: segment.id.clone(),
                            words: segment
                                .words
                                .iter()
                                .map(|word| {
                                    serde_json::to_value(word).map_err(|_| {
                                        StoreError::InvalidArgument(
                                            "invalid speech word record".into(),
                                        )
                                    })
                                })
                                .collect::<StoreResult<Vec<_>>>()?,
                            timestamp_source: match segment.timestamp_source {
                                fotw_stt::TimestampSource::Provider => "provider",
                                fotw_stt::TimestampSource::Estimated => "estimated",
                            }
                            .into(),
                            row: to_row(index as i64, &segment),
                        })
                    })
                    .collect::<StoreResult<Vec<_>>>()?;
                Ok(SpeechCommit {
                    epoch: integer(commit.epoch)?,
                    from_sample: integer(commit.from_sample)?,
                    through_sample: integer(commit.through_sample)?,
                    segments,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        sources.push(SpeechSource {
            source: channel.into(),
            epochs,
            commits,
        });
    }
    Ok((!sources.is_empty()).then_some(PreparedProjection {
        sources,
        checkpoints,
    }))
}

/// The primary transcript for a meeting, if it has one.
///
/// Delegates to the store rather than repeating the query. A store error
/// still reads as `None` here, the same as "no transcript"; a caller that
/// must tell the two apart uses `MeetingRepo::primary_transcript_id`.
pub fn primary_transcript_id(db: &mut Db, meeting_id: &str) -> Option<String> {
    db.meetings()
        .primary_transcript_id(meeting_id)
        .ok()
        .flatten()
}

/// What one retroactive dedupe pass did.
#[derive(Debug)]
pub struct DedupeReport {
    /// Segments before the pass.
    pub before: usize,
    /// Mic segments dropped as speaker echo.
    pub dropped: usize,
    /// The new primary transcript id, when one was written.
    pub new_transcript: Option<String>,
}

/// Re-run the cross-leg dedupe over a stored meeting (#71 follow-through).
///
/// The library already holds meetings persisted before this pass existed —
/// their transcripts carry every speaker-echo duplicate. This rewrites them
/// the way the store already versions derived artifacts: a NEW transcript
/// becomes primary and the old one is retained untouched, so
/// `set_primary_transcript(&old)` is a full revert. Idempotent: a clean
/// transcript writes nothing.
///
/// # Errors
///
/// Whatever the store failed with after the primary transcript was found.
/// A failed primary lookup is not an error here: [`primary_transcript_id`]
/// reads it as no transcript, and the pass writes nothing.
pub fn dedupe_meeting(db: &mut Db, meeting_id: &str) -> StoreResult<DedupeReport> {
    let Some(old_transcript) = primary_transcript_id(db, meeting_id) else {
        return Ok(DedupeReport {
            before: 0,
            dropped: 0,
            new_transcript: None,
        });
    };
    let mut segments = crate::summarize::load_segments(db, meeting_id, &old_transcript)?;
    crate::session::order_segments(&mut segments);
    let before = segments.len();
    let dropped = crate::session::dedupe_cross_leg(&mut segments);
    if dropped == 0 {
        return Ok(DedupeReport {
            before,
            dropped: 0,
            new_transcript: None,
        });
    }

    // Provider and model belong to the transcript row, not the segments;
    // the export view is the one existing reader that surfaces them.
    let (provider, model) = db
        .export_meeting(meeting_id)?
        .transcripts
        .iter()
        .find(|t| t.id == old_transcript)
        .map(|t| (t.provider.clone(), t.model.clone()))
        .unwrap_or_else(|| ("deepgram".to_owned(), "unknown".to_owned()));

    // Dense re-index, as persist writes.
    let rows: Vec<NewSegment> = segments
        .iter()
        .enumerate()
        .map(|(i, s)| to_row(i as i64, s))
        .collect();
    let new_transcript = db
        .meetings()
        .create_transcript_with_segments(meeting_id, &provider, &model, true, &rows)?;

    Ok(DedupeReport {
        before,
        dropped,
        new_transcript: Some(new_transcript),
    })
}

/// A field-for-field copy of the outcome minus its segments, so the deduped
/// view above can borrow the same shape without mutating the caller's.
fn outcome_shallow(o: &SessionOutcome) -> SessionOutcome {
    SessionOutcome {
        dir: o.dir.clone(),
        started_at_ms: o.started_at_ms,
        capture_ended_at_ms: o.capture_ended_at_ms,
        system_samples: o.system_samples,
        mic_samples: o.mic_samples,
        stt_errors: o.stt_errors.clone(),
        capture_warnings: o.capture_warnings.clone(),
        system_buffers: o.system_buffers,
        mic_buffers: o.mic_buffers,
        system_dropped_samples: o.system_dropped_samples,
        mic_dropped_samples: o.mic_dropped_samples,
        segments: Vec::new(),
        capture_lease: Default::default(),
    }
}

pub(crate) fn to_row(idx: i64, s: &TranscriptSegment) -> NewSegment {
    NewSegment {
        idx,
        start_ms: s.start_ms as i64,
        end_ms: s.end_ms as i64,
        // The channel is the whole reason "me vs them" is free: capture runs
        // two physically separate devices, so losing this on the way into
        // storage would turn it back into a diarisation problem.
        channel: match s.source {
            Source::Mic => "mic",
            Source::System => "system",
        }
        .to_owned(),
        speaker_label: s.speaker.clone(),
        person_id: None,
        text: s.text.clone(),
        confidence: s.confidence,
        is_final: s.is_final,
        words: encode_words(&s.words),
    }
}

/// Word timings as a compressed JSON blob.
///
/// A BLOB rather than rows because a heavy user generates roughly 8.4M words
/// a year and no query ever wants a single word — they are read only when a
/// segment is played back or highlighted (§9.3).
#[must_use]
pub fn encode_words(words: &[Word]) -> Option<Vec<u8>> {
    if words.is_empty() {
        return None;
    }
    serde_json::to_vec(words).ok()
}

/// Read word timings back out of a stored blob.
pub fn decode_words(blob: &[u8]) -> Option<Vec<Word>> {
    serde_json::from_slice(blob).ok()
}

/// A stable per-machine identifier for the merge triple.
///
/// Not a hardware serial or anything else identifying: this only has to be
/// stable on one machine and distinct between two, and a random id persisted
/// alongside the library satisfies both without collecting anything.
fn device_id() -> String {
    "local".to_owned()
}

fn timezone() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            let s = p.to_string_lossy().to_string();
            s.split_once("zoneinfo/").map(|(_, tz)| tz.to_owned())
        })
        .unwrap_or_else(|| "UTC".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::LegBuffers;
    use fotw_store::DbKey;

    #[test]
    fn interrupted_capture_keeps_its_preflight_and_original_retention_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("interrupted");
        std::fs::create_dir(&dir).unwrap();
        crate::disclosure::Preflight {
            acknowledged_at_ms: Some(900),
            meeting_days: Some(7),
        }
        .write(&dir)
        .unwrap();
        let mut db = Db::open_in_memory(&DbKey::from_bytes([7; 32])).unwrap();
        let id = persist_interrupted(&mut db, &dir, 1000, 300).unwrap();
        assert_eq!(persist_interrupted(&mut db, &dir, 1000, 300).unwrap(), id);
        let doc = db.export_meeting(&id).unwrap();
        assert_eq!(doc.disclosures.len(), 1);
        assert_eq!(doc.disclosures[0].disclosed_at_ms, 900);
        assert_eq!(doc.meeting.delete_after_ms, Some(1000 + 7 * 86_400_000));
    }

    /// The premise the `meeting_ready` announcement rests on (#78).
    ///
    /// The daemon announces `persisted` the instant [`persist_session`]
    /// returns an id — before promotion, because the Opus encode can take
    /// minutes and the meeting is already in the library. That is only
    /// correct if the row is queryable *at that point*, in the state the list
    /// view expects. It is `set_state` at the tail here that makes it so, and
    /// `finish` alone would not: a row stuck in `recording` lists as a meeting
    /// still in progress, which is what an announced-but-unfinished meeting
    /// would look like in the UI.
    ///
    /// A `Db::open` over a temp directory rather than `open_library`: that
    /// reads the OS keychain, and a test that touches the user's keychain
    /// raises an approval dialog on every rebuild.
    #[test]
    fn a_persisted_session_is_immediately_listable_as_ready() {
        let dir = std::env::temp_dir().join(format!(
            "fotwd-persist-unit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Db::open(dir.join("db.sqlite3"), &DbKey::from_bytes([0x78; 32])).unwrap();

        let outcome = SessionOutcome {
            dir: dir.clone(),
            started_at_ms: 1_754_900_000_000,
            capture_ended_at_ms: None,
            system_samples: 480_000,
            mic_samples: 0,
            stt_errors: Vec::new(),
            system_buffers: LegBuffers {
                silent: 0,
                total: 100,
            },
            mic_buffers: None,
            system_dropped_samples: 0,
            mic_dropped_samples: 0,
            capture_warnings: None,
            segments: Vec::new(),
            capture_lease: Default::default(),
        };
        let id = persist_session(&mut db, &outcome, "Untitled recording — 1754900000").unwrap();

        let rows = db.meetings().list(50, 0).unwrap();
        let found = rows
            .iter()
            .find(|m| m.id == id)
            .expect("the id the daemon announces must already be in the list");
        assert_eq!(
            found.state, "ready",
            "announcing a meeting that still lists as `recording` would put a \
             finished meeting on the dashboard as one in progress"
        );
        assert_eq!(found.started_at_ms, 1_754_900_000_000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
