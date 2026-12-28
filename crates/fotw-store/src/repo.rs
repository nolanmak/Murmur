//! `MeetingRepo` — the typed handlers everything above the store goes through.
//!
//! §9.1's rejected pattern is "expose raw SQL to the caller". This is the
//! replacement: every multi-statement operation that has to be atomic is one
//! method here, wrapped in one transaction, so a caller cannot forget the
//! second half.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::db::Db;
use crate::error::{Result, StoreError};
use crate::ids::{new_id, now_ms};
use crate::models::{
    Meeting, NewMeeting, NewSegment, NewSummary, NoteAnchor, StoredSegment, Summary,
};
use crate::post_pass::HOLDS_ENRICHMENT;

/// `WHERE` clause over `segments` for transcript `?1`: its rows that also
/// belong to the transcript's own meeting (#336).
const OWN_SEGMENTS: &str = "WHERE transcript_id = ?1
       AND meeting_id = (SELECT t.meeting_id FROM transcripts t WHERE t.id = ?1)";

/// What "still awaiting enrichment" means, as a `WHERE` clause over `meetings
/// m` — the one definition [`MeetingRepo::needing_summary`] and
/// [`MeetingRepo::count_needing_summary`] both read.
///
/// A meeting qualifies when it has something to summarise, has no current
/// summary, and has not already had an engine run and fail on it. That last
/// exclusion is the one worth stating twice: retrying a usage limit hourly is
/// how a laptop burns a subscription in a loop, so `failed` waits for a person
/// and is not part of the backlog a background pass is measured against.
const AWAITING_ENRICHMENT: &str = "EXISTS (SELECT 1 FROM segments s WHERE s.meeting_id = m.id)
     AND NOT EXISTS (
           SELECT 1 FROM summaries su
            WHERE su.meeting_id = m.id AND su.is_current = 1)
     AND (m.enrich_status IS NULL
          OR m.enrich_status IN ('no_engine', 'engine_unresolvable', 'deferred'))";

/// The `summaries.provider` an agent session's `save_summary` writes (#372
/// D11). Generated output never replaces a current summary with this
/// provider; see [`MeetingRepo::insert_summary_if_setting`].
pub const AGENT_SESSION_PROVIDER: &str = "agent-session";

/// The `app_meta` namespace holding each meeting's newest enrichment pass
/// token (#335). Local concurrency state: archive export skips it and import
/// drops it, the same as `summary_input_epoch:`.
pub(crate) const ENRICH_PASS_PREFIX: &str = "enrich_pass:";

/// One pass's claim on a meeting's enrichment status, from
/// [`MeetingRepo::begin_enrich_pass`]. Opaque: it only compares equal to the
/// token the library still holds, or it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrichPass {
    token: String,
}

/// Meeting-scoped reads and writes.
///
/// Obtained from [`Db::meetings`]. Holds the connection mutably because most
/// of what it does is transactional.
pub struct MeetingRepo<'a> {
    db: &'a mut Db,
}

impl Db {
    /// Insert one derived capture with its transcript and tracks. The caller
    /// commits both parts and the split receipt under one write transaction.
    ///
    /// # Errors
    /// The caller has no write transaction, or a library write fails.
    pub fn insert_capture_part(
        &self,
        meeting: NewMeeting,
        ended_at_ms: i64,
        transcript: Option<(&str, &str, &[NewSegment])>,
        tracks: &[crate::NewRecording],
    ) -> Result<String> {
        let conn = self.conn();
        if conn.is_autocommit() {
            return Err(StoreError::InvalidArgument(
                "capture split requires a transaction".into(),
            ));
        }
        let id = insert_meeting(conn, meeting)?;
        conn.execute(
            "UPDATE meetings SET ended_at_ms = ?2, duration_ms = ?2 - started_at_ms WHERE id = ?1",
            params![id, ended_at_ms],
        )?;
        if let Some((provider, model, segments)) = transcript {
            let transcript_id = insert_transcript(conn, &id, provider, model, true)?;
            insert_segments(conn, &transcript_id, segments)?;
        }
        for track in tracks {
            crate::media::upsert_recording(conn, &id, track)?;
        }
        Ok(id)
    }

    /// The primary transcript id, distinguishing absence from a failed read.
    ///
    /// # Errors
    ///
    /// Propagates store failures.
    pub fn primary_transcript_id(&self, meeting_id: &str) -> Result<Option<String>> {
        self.conn()
            .query_row(
                "SELECT id FROM transcripts WHERE meeting_id = ?1 AND is_primary = 1",
                params![meeting_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Meeting-scoped reads and writes.
    pub fn meetings(&mut self) -> MeetingRepo<'_> {
        MeetingRepo { db: self }
    }
}

impl MeetingRepo<'_> {
    /// Save a generated title only while its settings observation is current.
    pub fn set_title_if_setting(
        &mut self,
        meeting_id: &str,
        title: &str,
        version: &crate::SettingVersion,
    ) -> Result<()> {
        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        version.ensure_for_meeting(&tx, meeting_id)?;
        let count = tx.execute(
            "UPDATE meetings SET title=?2,updated_at=?3,lamport=lamport+1 WHERE id=?1",
            params![meeting_id, title, now_ms()],
        )?;
        if count == 0 {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.into(),
            });
        }
        tx.commit()?;
        Ok(())
    }

    /// Append a generated summary only while its settings are current.
    ///
    /// Refuses with [`StoreError::SupersededByAgent`] when the current summary
    /// was written by an agent session ([`AGENT_SESSION_PROVIDER`]). The check
    /// runs inside the write's transaction, so a generation that started
    /// before the steered save and finished after it cannot demote it.
    pub fn insert_summary_if_setting(
        &mut self,
        meeting_id: &str,
        summary: NewSummary,
        version: &crate::SettingVersion,
    ) -> Result<Summary> {
        self.insert_summary_checked(meeting_id, summary, Some(version), true)
    }

    /// [`Self::insert_summary_if_setting`] for an explicit, human-started
    /// regeneration (`fotwd summarize <id>`), which may supersede a summary
    /// steered in an agent session.
    pub fn insert_summary_if_setting_over_agent(
        &mut self,
        meeting_id: &str,
        summary: NewSummary,
        version: &crate::SettingVersion,
    ) -> Result<Summary> {
        self.insert_summary_checked(meeting_id, summary, Some(version), false)
    }

    // ------------------------------------------------------------ meetings

    /// Insert a meeting and return its id.
    pub fn create(&mut self, m: NewMeeting) -> Result<String> {
        let tx = self.db.conn_mut().transaction()?;
        let id = insert_meeting(&tx, m)?;
        tx.commit()?;
        Ok(id)
    }

    /// Fetch one meeting.
    pub fn get(&self, id: &str) -> Result<Meeting> {
        let sql = format!("SELECT {} FROM meetings WHERE id = ?1", Meeting::COLUMNS);
        self.db
            .conn()
            .query_row(&sql, params![id], |r| Ok(Meeting::from_row(r)))
            .optional()?
            .transpose()?
            .ok_or_else(|| StoreError::NotFound {
                kind: "meeting",
                id: id.to_owned(),
            })
    }

    /// Most recent meetings first.
    ///
    /// Ordered by `started_at_ms DESC`, which `meetings_started_idx` serves
    /// directly — the list view is the app's home screen and must not
    /// table-scan a library with ten thousand meetings in it.
    pub fn list(&self, limit: i64, offset: i64) -> Result<Vec<Meeting>> {
        let sql = format!(
            "SELECT {} FROM meetings ORDER BY started_at_ms DESC, id DESC LIMIT ?1 OFFSET ?2",
            Meeting::COLUMNS
        );
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit, offset], |r| Ok(Meeting::from_row(r)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Move a meeting through the `recording -> transcribing -> ready` states,
    /// bumping `updated_at` and `lamport` the way every mutation must.
    /// Replace the meeting's title.
    ///
    /// Exists for #67: every meeting is created under a timestamp fallback,
    /// and the real title arrives only after an engine has read the
    /// transcript. Touches nothing but the one column.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when there is no such meeting — a silent
    /// no-op here would let an enrichment step believe it renamed something.
    pub fn set_title(&mut self, meeting_id: &str, title: &str) -> Result<()> {
        // The same updated_at/lamport discipline as set_state: a rename is an
        // edit, and an edit that does not bump the clock is invisible to sync.
        let n = self.db.conn().execute(
            "UPDATE meetings SET title = ?2, updated_at = ?3, lamport = lamport + 1
             WHERE id = ?1",
            params![meeting_id, title, now_ms()],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Move the meeting to a new lifecycle state.
    pub fn set_state(&mut self, meeting_id: &str, state: &str) -> Result<()> {
        let n = self.db.conn().execute(
            "UPDATE meetings SET state = ?2, updated_at = ?3, lamport = lamport + 1
             WHERE id = ?1",
            params![meeting_id, state, now_ms()],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Stamp the end of a meeting and denormalise its duration.
    pub fn finish(&mut self, meeting_id: &str, ended_at_ms: i64) -> Result<()> {
        let n = self.db.conn().execute(
            "UPDATE meetings
                SET ended_at_ms = ?2,
                    duration_ms = ?2 - started_at_ms,
                    updated_at = ?3,
                    lamport = lamport + 1
              WHERE id = ?1",
            params![meeting_id, ended_at_ms, now_ms()],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Record what the last enrichment pass found (#74).
    ///
    /// `status` is one of `ok`, `no_engine`, `engine_unresolvable`, `failed`;
    /// `detail` is the reason for the two that have one, and is cleared on the
    /// ones that do not — a healthy status beside a stale reason is worse than
    /// no reason at all.
    ///
    /// # The one mutation here that does not bump the merge triple
    ///
    /// [`Self::set_title`], [`Self::set_state`] and [`Self::finish`] all bump
    /// `updated_at` and `lamport`, and say why: an edit that does not move the
    /// clock is invisible to sync (§9.7 invariant 2). This one deliberately
    /// does not, because it is not an edit to the meeting — it is *this
    /// device's* diagnosis of *this device's* daemon. Whether a `claude` binary
    /// resolves on this laptop says nothing about the user's other one, so
    /// letting it win a merge would overwrite the other machine's real,
    /// possibly successful report with a local failure. The column is derived
    /// state that happens to live on the row.
    ///
    /// This update leaves both the indexed title and the rowid intact, so the
    /// amended `meetings_fts_au` trigger skips reindexing.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when there is no such meeting.
    pub fn set_enrich_report(
        &mut self,
        meeting_id: &str,
        status: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        let n = self.db.conn().execute(
            "UPDATE meetings SET enrich_status = ?2, enrich_detail = ?3 WHERE id = ?1",
            params![meeting_id, status, detail],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Claim the meeting's enrichment status for a pass that is starting now
    /// (#335).
    ///
    /// Every pass that will write `enrich_status` — the daemon's own and the
    /// manual `fotwd summarize` — calls this before its engine runs, and gets
    /// back a fresh opaque token. Claiming replaces whatever token a pass
    /// that started earlier holds, so from this moment on only this pass may
    /// record the meeting's result through
    /// [`set_enrich_report_if_newest`](Self::set_enrich_report_if_newest).
    ///
    /// The token lives in `app_meta` under `enrich_pass:<meeting id>`: local
    /// concurrency state like `summary_input_epoch:`, never exported or
    /// imported, and no migration needed.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when there is no such meeting; SQLite failures.
    pub fn begin_enrich_pass(&mut self, meeting_id: &str) -> Result<EnrichPass> {
        let tx = self.db.conn_mut().transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM meetings WHERE id = ?1)",
            params![meeting_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            });
        }
        let token: String = tx.query_row(
            "INSERT INTO app_meta(key, value, updated_at)
                  VALUES (?1, lower(hex(randomblob(16))), ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value,
                                            updated_at = excluded.updated_at
             RETURNING value",
            params![format!("{ENRICH_PASS_PREFIX}{meeting_id}"), now_ms()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(EnrichPass { token })
    }

    /// [`set_enrich_report`](Self::set_enrich_report), but only while `pass`
    /// is still the newest pass to have claimed this meeting (#335).
    ///
    /// One statement, so the check and the write cannot be split by another
    /// connection. `Ok(false)` means a newer pass started (and perhaps
    /// finished) after this one and owns the status now: the write was
    /// dropped, and the caller should say so rather than treat it as an
    /// error.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when there is no such meeting; SQLite failures.
    pub fn set_enrich_report_if_newest(
        &mut self,
        meeting_id: &str,
        pass: &EnrichPass,
        status: &str,
        detail: Option<&str>,
    ) -> Result<bool> {
        let n = self.db.conn().execute(
            "UPDATE meetings SET enrich_status = ?2, enrich_detail = ?3
              WHERE id = ?1
                AND (SELECT value FROM app_meta WHERE key = ?4) = ?5",
            params![
                meeting_id,
                status,
                detail,
                format!("{ENRICH_PASS_PREFIX}{meeting_id}"),
                pass.token
            ],
        )?;
        if n == 1 {
            return Ok(true);
        }
        let exists: bool = self.db.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM meetings WHERE id = ?1)",
            params![meeting_id],
            |row| row.get(0),
        )?;
        if exists {
            Ok(false)
        } else {
            Err(StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            })
        }
    }

    /// Meetings that have something to summarise and no summary, oldest first.
    ///
    /// The predicate is shared with
    /// [`count_needing_summary`](Self::count_needing_summary) rather than
    /// written twice: a count that drifts from the queue is a number that
    /// reassures while the queue stalls.
    ///
    /// The backfill sweeper's query (#74). `insert_summary` has one production
    /// caller, so a meeting that missed its single enrichment window — the
    /// daemon was restarting, the engine was not installed yet — stayed
    /// unsummarised forever; 33 of them did.
    ///
    /// `failed` is excluded. A meeting whose engine ran and errored would
    /// otherwise be retried on every pass, which is how an hourly sweeper burns
    /// a subscription in a loop against a usage limit that is not going away.
    /// `fotwd summarize <id>` stays the manual retry for those.
    ///
    /// # Errors
    ///
    /// Propagates SQLite failures.
    pub fn needing_summary(&self, limit: i64) -> Result<Vec<String>> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT m.id FROM meetings m
              WHERE {AWAITING_ENRICHMENT}
                AND NOT {HOLDS_ENRICHMENT}
              ORDER BY m.started_at_ms ASC, m.id ASC
              LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![limit], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Whether an on-device summary gave way to something and still waits.
    ///
    /// # Errors
    ///
    /// Propagates SQLite failures.
    pub fn any_deferred_summary(&self) -> Result<bool> {
        Ok(self.db.conn().query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM meetings m WHERE {AWAITING_ENRICHMENT}
                 AND m.enrich_status = 'deferred')"
            ),
            [],
            |r| r.get(0),
        )?)
    }

    /// How many meetings [`needing_summary`](Self::needing_summary) would
    /// offer if it had no cap.
    ///
    /// The number the daemon's log answers "how much is still waiting" with
    /// (#101). The cap on the queue is what makes it necessary: a pass that
    /// takes three meetings and reports "3 selected" cannot distinguish a
    /// library with three left from one with thirty — and thirty was the real
    /// case, drained three an hour while nobody could see the depth.
    ///
    /// # Errors
    ///
    /// Propagates SQLite failures.
    pub fn count_needing_summary(&self) -> Result<i64> {
        let conn = self.db.conn();
        Ok(conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM meetings m WHERE {AWAITING_ENRICHMENT}
                AND NOT {HOLDS_ENRICHMENT}"
            ),
            [],
            |r| r.get(0),
        )?)
    }

    // ---------------------------------------------------------- transcripts

    /// Create a transcript for a meeting.
    ///
    /// `make_primary` demotes whatever was primary first, in the same
    /// transaction. Doing the two statements separately would transiently
    /// violate `transcripts_primary_uidx` and fail — which is the index doing
    /// its job, and the reason this is one method rather than two.
    pub fn create_transcript(
        &mut self,
        meeting_id: &str,
        provider: &str,
        model: &str,
        make_primary: bool,
    ) -> Result<String> {
        let tx = self.db.conn_mut().transaction()?;
        let id = insert_transcript(&tx, meeting_id, provider, model, make_primary)?;
        tx.commit()?;
        Ok(id)
    }

    /// Create a transcript and insert its segments in one transaction.
    /// When `make_primary` is set, the primary switch commits with the segments.
    /// Either everything supplied commits or nothing does; an empty
    /// `segments` creates a transcript with no segments.
    pub fn create_transcript_with_segments(
        &mut self,
        meeting_id: &str,
        provider: &str,
        model: &str,
        make_primary: bool,
        segments: &[NewSegment],
    ) -> Result<String> {
        let tx = self.db.conn_mut().transaction()?;
        let id = insert_transcript(&tx, meeting_id, provider, model, make_primary)?;
        insert_segments(&tx, &id, segments)?;
        tx.commit()?;
        Ok(id)
    }

    /// The primary transcript for a meeting, if it has one.
    ///
    /// `Ok(None)` means no transcript of the meeting is marked primary. Usually
    /// it has none yet — a normal state, since recording without a provider
    /// configured is supported — but either `create_transcript` or
    /// `create_transcript_with_segments` with `make_primary = false` can leave it with
    /// transcripts and no primary, and then search finds none of them.
    /// A real SQLite failure stays an `Err`: two callers previously hand-rolled
    /// this query with `.ok()`, which rendered a database error as "no
    /// transcript" and would have shown an empty meeting instead of a fault.
    pub fn primary_transcript_id(&self, meeting_id: &str) -> Result<Option<String>> {
        self.db.primary_transcript_id(meeting_id)
    }

    /// Promote a transcript to primary, demoting the incumbent atomically.
    pub fn set_primary_transcript(&mut self, transcript_id: &str) -> Result<()> {
        let now = now_ms();
        let meeting_id: String = self
            .db
            .conn()
            .query_row(
                "SELECT meeting_id FROM transcripts WHERE id = ?1",
                params![transcript_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound {
                kind: "transcript",
                id: transcript_id.to_owned(),
            })?;

        let tx = self.db.conn_mut().transaction()?;
        tx.execute(
            "UPDATE transcripts SET is_primary = 0, updated_at = ?2, lamport = lamport + 1
             WHERE meeting_id = ?1 AND is_primary = 1",
            params![meeting_id, now],
        )?;
        tx.execute(
            "UPDATE transcripts SET is_primary = 1, updated_at = ?2, lamport = lamport + 1
             WHERE id = ?1",
            params![transcript_id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Append segments to a transcript in one transaction.
    ///
    /// One transaction for the whole batch, not one per segment: the STT layer
    /// delivers finals in bursts, and a per-row commit in WAL mode is an fsync
    /// each, which is the difference between a meeting that keeps up and one
    /// that does not.
    ///
    /// `meeting_id` is copied onto every segment from the transcript rather
    /// than trusted from the caller, so the denormalised column cannot drift
    /// away from the join it exists to avoid.
    pub fn append_segments(&mut self, transcript_id: &str, segments: &[NewSegment]) -> Result<()> {
        let tx = self.db.conn_mut().transaction()?;
        insert_segments(&tx, transcript_id, segments)?;
        tx.commit()?;
        Ok(())
    }

    /// Every segment of a transcript, in order, as `(idx, text)`.
    ///
    /// Only segments whose own `meeting_id` is the transcript's meeting
    /// (#336): the schema does not yet enforce that pairing, and a row that
    /// names another meeting must never be read as part of this one.
    pub fn transcript_text(&self, transcript_id: &str) -> Result<Vec<(i64, String)>> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT idx, text FROM segments {OWN_SEGMENTS} ORDER BY idx"
        ))?;
        let rows = stmt.query_map(params![transcript_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The transcript with everything a reader needs, not just the words.
    ///
    /// [`Self::transcript_text`] exists for the summariser, which wants a flat
    /// wall of text and nothing else. Rendering a transcript for a *human* is a
    /// different problem: without a speaker label you cannot tell a question
    /// from its answer, and without an offset you cannot find the moment
    /// something was said. Both columns were already being written — we ask
    /// Deepgram for `diarize=true` and pay for it — and were simply never read
    /// back, so the UI showed an anonymous monologue.
    pub fn transcript_segments(&self, transcript_id: &str) -> Result<Vec<StoredSegment>> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT idx, start_ms, end_ms, speaker_label, text, confidence, channel
                   FROM segments {OWN_SEGMENTS} ORDER BY idx"
        ))?;
        let rows = stmt.query_map(params![transcript_id], |r| {
            Ok(StoredSegment {
                idx: r.get(0)?,
                start_ms: r.get(1)?,
                end_ms: r.get(2)?,
                speaker: r.get(3)?,
                text: r.get(4)?,
                confidence: r.get(5)?,
                channel: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// `segments.id` to position, for resolving what a summary's
    /// [`LineSource`](crate::LineSource) cites.
    pub fn segment_positions(
        &self,
        transcript_id: &str,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&format!("SELECT id, idx FROM segments {OWN_SEGMENTS}"))?;
        let rows = stmt.query_map(params![transcript_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // --------------------------------------------------------------- notes

    /// Create or replace the meeting's note document and its anchors.
    ///
    /// The anchors are replaced wholesale rather than diffed. A block's
    /// `typed_at_ms` is only meaningful together with the `block_text` it was
    /// captured against, so a half-updated anchor set is worse than none: it
    /// would point the augmentation prompt at the wrong span of transcript and
    /// produce a confidently wrong expansion. Both halves land in one
    /// transaction for the same reason.
    ///
    /// Returns the note id.
    pub fn upsert_note(
        &mut self,
        meeting_id: &str,
        body_md: &str,
        anchors: &[NoteAnchor],
    ) -> Result<String> {
        let now = now_ms();
        let origin = self.origin_device_of(meeting_id)?;
        let existing: Option<String> = self
            .db
            .conn()
            .query_row(
                "SELECT id FROM notes WHERE meeting_id = ?1",
                params![meeting_id],
                |r| r.get(0),
            )
            .optional()?;

        let note_id = existing.clone().unwrap_or_else(new_id);

        let tx = self.db.conn_mut().transaction()?;
        crate::notes::validate_existing_anchors(&tx, meeting_id, anchors)?;
        if existing.is_some() {
            tx.execute(
                "UPDATE notes SET body_md = ?2, updated_at = ?3, lamport = lamport + 1
                 WHERE id = ?1",
                params![note_id, body_md, now],
            )?;
        } else {
            tx.execute(
                "INSERT INTO notes (id, meeting_id, body_md, created_at, updated_at, lamport, origin_device_id)
                 VALUES (?1, ?2, ?3, ?4, ?4, 0, ?5)",
                params![note_id, meeting_id, body_md, now, origin],
            )?;
        }

        tx.execute(
            "DELETE FROM note_anchors WHERE note_id = ?1",
            params![note_id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO note_anchors (id, note_id, meeting_id, block_idx, block_text, typed_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for a in anchors {
                stmt.execute(params![
                    a.id,
                    note_id,
                    meeting_id,
                    a.block_idx,
                    a.block_text,
                    a.typed_at_ms,
                ])?;
            }
        }
        tx.commit()?;
        Ok(note_id)
    }

    /// The note body and its anchors, in block order.
    pub fn note(&self, meeting_id: &str) -> Result<Option<(String, Vec<NoteAnchor>)>> {
        let conn = self.db.conn();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT id, body_md FROM notes WHERE meeting_id = ?1",
                params![meeting_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((note_id, body_md)) = row else {
            return Ok(None);
        };

        let mut stmt = conn.prepare(
            "SELECT block_idx, block_text, typed_at_ms, id FROM note_anchors
             WHERE note_id = ?1 ORDER BY block_idx",
        )?;
        let rows = stmt.query_map(params![note_id], |r| {
            Ok(NoteAnchor {
                block_idx: r.get(0)?,
                block_text: r.get(1)?,
                typed_at_ms: r.get(2)?,
                id: r.get(3)?,
            })
        })?;
        let mut anchors = Vec::new();
        for row in rows {
            anchors.push(row?);
        }
        Ok(Some((body_md, anchors)))
    }

    // ----------------------------------------------------------- summaries

    /// Append a new summary version and make it the current one.
    ///
    /// Version is `MAX(version) + 1` read inside the transaction, and the
    /// incumbent `is_current` row is demoted in the same transaction. Both
    /// halves are forced by database constraints — `UNIQUE (meeting_id,
    /// version)` and `summaries_current_uidx` — rather than by convention, so
    /// a caller that reimplemented this badly would get an error instead of
    /// two current summaries.
    pub fn insert_summary(&mut self, meeting_id: &str, s: NewSummary) -> Result<Summary> {
        self.insert_summary_checked(meeting_id, s, None, false)
    }

    fn insert_summary_checked(
        &mut self,
        meeting_id: &str,
        s: NewSummary,
        version: Option<&crate::SettingVersion>,
        yield_to_agent: bool,
    ) -> Result<Summary> {
        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(version) = version {
            version.ensure_for_meeting(&tx, meeting_id)?;
        }
        ensure_summary_meeting(&tx, meeting_id)?;
        if yield_to_agent {
            let steered: bool = tx
                .query_row(
                    "SELECT 1 FROM summaries
                      WHERE meeting_id = ?1 AND is_current = 1 AND provider = ?2",
                    params![meeting_id, AGENT_SESSION_PROVIDER],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if steered {
                return Err(StoreError::SupersededByAgent);
            }
        }
        let out = append_summary(&tx, meeting_id, s)?;
        tx.commit()?;
        Ok(out)
    }

    /// Append a correction when the current summary's body changes.
    ///
    /// A no-op only reads. A possible append acquires the writer before
    /// rereading the current summary and reapplies the transform if the body
    /// changed. The transform must be deterministic and have no side effects.
    pub fn correct_current_summary(
        &mut self,
        meeting_id: &str,
        mut correct: impl FnMut(&str) -> String,
    ) -> Result<()> {
        let conn = self.db.conn();
        ensure_summary_meeting(conn, meeting_id)?;
        let Some(observed) = read_current_summary(conn, meeting_id)? else {
            return Ok(());
        };
        let corrected = correct(&observed.body_md);
        if corrected == observed.body_md {
            return Ok(());
        }

        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_summary_meeting(&tx, meeting_id)?;
        if let Some(current) = read_current_summary(&tx, meeting_id)? {
            let body_md = if current.body_md == observed.body_md {
                corrected
            } else {
                correct(&current.body_md)
            };
            // Sources are by line, so they hold while the lines do.
            let sources = current
                .sources
                .filter(|_| body_md.matches('\n').count() == current.body_md.matches('\n').count())
                .map(|sources| recount(sources, &current.body_md, &body_md));
            if body_md != current.body_md {
                append_summary(
                    &tx,
                    meeting_id,
                    NewSummary {
                        body_md,
                        origin_device_id: "local".into(),
                        provider: current.provider,
                        model: current.model,
                        prompt_hash: current.prompt_hash,
                        map_reduced: current.map_reduced,
                        template_id: current.template_id,
                        transcript_id: current.transcript_id,
                        coverage: current.coverage,
                        input_tokens: None,
                        output_tokens: None,
                        cost_micros: None,
                        sources,
                    },
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The summary the UI should show, if there is one.
    pub fn current_summary(&self, meeting_id: &str) -> Result<Option<Summary>> {
        read_current_summary(self.db.conn(), meeting_id)
    }

    /// Millionths of a USD recorded for a meeting: every version of its summary
    /// and [`Db::record_model_spend`]. `None` when nothing recorded a cost.
    pub fn cost_micros(&self, meeting_id: &str) -> Result<Option<i64>> {
        Ok(self.db.conn().query_row(
            "SELECT SUM(cost_micros) FROM (
                 SELECT cost_micros FROM summaries WHERE meeting_id = ?1
                 UNION ALL
                 SELECT cost_micros FROM meeting_model_spend WHERE meeting_id = ?1)",
            params![meeting_id],
            |r| r.get(0),
        )?)
    }

    /// Every summary version, newest first. The history is the point of the
    /// append-only design; nothing is allowed to hide it.
    pub fn summary_versions(&self, meeting_id: &str) -> Result<Vec<Summary>> {
        let sql = format!(
            "SELECT {} FROM summaries WHERE meeting_id = ?1 ORDER BY version DESC",
            Summary::COLUMNS
        );
        let conn = self.db.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![meeting_id], |r| Ok(Summary::from_row(r)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    // --------------------------------------------------------------- inner

    /// The device that owns a meeting. Child rows inherit it so that a row's
    /// origin always matches the meeting it belongs to, which is what makes
    /// `(lamport, origin_device_id)` a total order per meeting.
    fn origin_device_of(&self, meeting_id: &str) -> Result<String> {
        self.db
            .conn()
            .query_row(
                "SELECT origin_device_id FROM meetings WHERE id = ?1",
                params![meeting_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound {
                kind: "meeting",
                id: meeting_id.to_owned(),
            })
    }
}

/// Forget how many of a line's words are the user's own when a correction has
/// changed how many words it has. The count is of leading words, so it would
/// then credit them with the model's, or the other way round.
fn recount(
    mut sources: Vec<crate::LineSource>,
    before: &str,
    after: &str,
) -> Vec<crate::LineSource> {
    let words = |body: &str| -> Vec<usize> {
        body.split('\n')
            .map(|line| line.split_whitespace().count())
            .collect()
    };
    let (before, after) = (words(before), words(after));
    for source in &mut sources {
        if before.get(source.line) != after.get(source.line) {
            source.user_words = 0;
        }
    }
    sources
}

fn ensure_summary_meeting(conn: &Connection, meeting_id: &str) -> Result<()> {
    // Guard explicitly: a summary for a nonexistent meeting would
    // otherwise surface as an opaque FK violation.
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM meetings WHERE id = ?1",
            params![meeting_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !exists {
        return Err(StoreError::NotFound {
            kind: "meeting",
            id: meeting_id.to_owned(),
        });
    }

    Ok(())
}

fn append_summary(conn: &Transaction<'_>, meeting_id: &str, s: NewSummary) -> Result<Summary> {
    let origin = s.origin_device_id.clone();
    let id = new_id();
    let now = now_ms();
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM summaries WHERE meeting_id = ?1",
        params![meeting_id],
        |r| r.get(0),
    )?;

    conn.execute(
        "UPDATE summaries SET is_current = 0 WHERE meeting_id = ?1 AND is_current = 1",
        params![meeting_id],
    )?;

    conn.execute(
        "INSERT INTO summaries (
                 id, meeting_id, version, template_id, transcript_id,
                 provider, model, prompt_hash, body_md, coverage,
                 input_tokens, output_tokens, cost_micros,
                 is_current, created_at, origin_device_id, map_reduced, sources
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 1, ?14, ?15, ?16, ?17)",
        params![
            id,
            meeting_id,
            version,
            s.template_id,
            s.transcript_id,
            s.provider,
            s.model,
            s.prompt_hash,
            s.body_md,
            s.coverage,
            s.input_tokens,
            s.output_tokens,
            s.cost_micros,
            now,
            s.origin_device_id,
            s.map_reduced,
            s.sources
                .map(|sources| serde_json::to_string(&sources))
                .transpose()
                .map_err(|e| StoreError::InvalidArgument(e.to_string()))?,
        ],
    )?;

    if let Some(cost) = s.cost_micros {
        add_month_spend(conn, cost, now, &origin)?;
    }

    let sql = format!("SELECT {} FROM summaries WHERE id = ?1", Summary::COLUMNS);
    conn.query_row(&sql, params![id], |r| Ok(Summary::from_row(r)))?
}

/// The setting that totals a UTC month's model spending. Only the month and
/// the amount are kept, so deleting a meeting neither lowers what was spent nor
/// leaves a trace of when that meeting was summarized.
fn spend_key(conn: &Connection, at_ms: i64) -> Result<String> {
    Ok(conn.query_row(
        "SELECT strftime('summary_spend.%Y-%m', ?1 / 1000, 'unixepoch')",
        [at_ms],
        |r| r.get(0),
    )?)
}

fn add_month_spend(conn: &Connection, cost_micros: i64, at_ms: i64, origin: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value, updated_at, lamport, origin_device_id)
         VALUES (?1, CAST(?2 AS TEXT), ?3, 0, ?4)
         ON CONFLICT (key) DO UPDATE SET
             value = CAST(CAST(settings.value AS INTEGER) + ?2 AS TEXT),
             updated_at = excluded.updated_at,
             lamport = settings.lamport + 1",
        params![spend_key(conn, at_ms)?, cost_micros, at_ms, origin],
    )?;
    Ok(())
}

impl Db {
    /// Count what a model call cost when no saved summary carries it: a title,
    /// a document, or a summary run that was billed and then failed. A meeting
    /// deleted while the call ran still counts toward the month.
    pub fn record_model_spend(&mut self, meeting_id: &str, cost_micros: i64) -> Result<()> {
        let tx = self.conn_mut().transaction()?;
        tx.execute(
            "INSERT INTO meeting_model_spend (meeting_id, cost_micros)
             SELECT id, ?2 FROM meetings WHERE id = ?1
             ON CONFLICT (meeting_id) DO UPDATE SET
                 cost_micros = meeting_model_spend.cost_micros + excluded.cost_micros",
            params![meeting_id, cost_micros],
        )?;
        add_month_spend(&tx, cost_micros, now_ms(), "local")?;
        tx.commit()?;
        Ok(())
    }

    /// Tokens the last few summaries by `model` wrote, on average.
    pub fn typical_summary_output(&self, model: &str) -> Result<Option<usize>> {
        let average: Option<f64> = self.conn().query_row(
            "SELECT avg(output_tokens) FROM (
                 SELECT output_tokens FROM summaries
                  WHERE model = ?1 AND output_tokens > 0
                  ORDER BY created_at DESC LIMIT 20)",
            [model],
            |r| r.get(0),
        )?;
        Ok(average.map(|tokens| tokens.round() as usize))
    }

    /// Millionths of a USD recorded for model calls this UTC month, including
    /// those of meetings deleted since.
    pub fn model_spend_this_month(&self) -> Result<i64> {
        let key = spend_key(self.conn(), now_ms())?;
        Ok(self
            .get_setting(&key)?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0))
    }
}

fn read_current_summary(conn: &Connection, meeting_id: &str) -> Result<Option<Summary>> {
    let sql = format!(
        "SELECT {} FROM summaries WHERE meeting_id = ?1 AND is_current = 1",
        Summary::COLUMNS
    );
    conn.query_row(&sql, params![meeting_id], |r| Ok(Summary::from_row(r)))
        .optional()?
        .transpose()
}

pub(crate) fn insert_meeting(conn: &rusqlite::Connection, m: NewMeeting) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    conn.execute(
        "INSERT INTO meetings (
                 id, title, started_at_ms, tz, folder_id, template_id,
                 calendar_uid, calendar_source, meeting_url, app_hint,
                 state, language, disclosed,
                 created_at, updated_at, lamport, origin_device_id, capture_status, capture_detail, delete_after_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, 0, ?15, ?16, ?17, ?18)",
        params![
            id,
            m.title,
            m.started_at_ms,
            m.tz,
            m.folder_id,
            m.template_id,
            m.calendar_uid,
            m.calendar_source,
            m.meeting_url,
            m.app_hint,
            m.state,
            m.language,
            i64::from(m.disclosed),
            now,
            m.origin_device_id,
            m.capture_status,
            m.capture_detail,
            m.delete_after_ms,
        ],
    )?;
    if let Some(at) = m.disclosure_acknowledged_at_ms {
        crate::disclosure::record_acknowledgement(conn, &id, &m.origin_device_id, at)?;
    }
    Ok(id)
}

pub(crate) fn insert_transcript(
    tx: &Connection,
    meeting_id: &str,
    provider: &str,
    model: &str,
    make_primary: bool,
) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    let origin: String = tx
        .query_row(
            "SELECT origin_device_id FROM meetings WHERE id=?1",
            [meeting_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "meeting",
            id: meeting_id.into(),
        })?;

    if make_primary {
        tx.execute(
            "UPDATE transcripts SET is_primary = 0, updated_at = ?2, lamport = lamport + 1
                 WHERE meeting_id = ?1 AND is_primary = 1",
            params![meeting_id, now],
        )?;
    }
    tx.execute(
        "INSERT INTO transcripts (
                 id, meeting_id, provider, model, is_primary,
                 created_at, updated_at, lamport, origin_device_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 0, ?7)",
        params![
            id,
            meeting_id,
            provider,
            model,
            i64::from(make_primary),
            now,
            origin
        ],
    )?;
    Ok(id)
}

pub(crate) fn insert_segments(
    tx: &Connection,
    transcript_id: &str,
    segments: &[NewSegment],
) -> Result<()> {
    if segments.is_empty() {
        return Ok(());
    }
    let meeting_id: String = tx
        .query_row(
            "SELECT meeting_id FROM transcripts WHERE id = ?1",
            params![transcript_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "transcript",
            id: transcript_id.to_owned(),
        })?;

    {
        let mut stmt = tx.prepare(
            "INSERT INTO segments (
                     id, transcript_id, meeting_id, idx, start_ms, end_ms,
                     channel, speaker_label, person_id, text, confidence,
                     is_final, words
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        for s in segments {
            stmt.execute(params![
                new_id(),
                transcript_id,
                meeting_id,
                s.idx,
                s.start_ms,
                s.end_ms,
                s.channel,
                s.speaker_label,
                s.person_id,
                s.text,
                s.confidence,
                i64::from(s.is_final),
                s.words,
            ])?;
        }
    }
    Ok(())
}
