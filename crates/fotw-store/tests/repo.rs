//! `MeetingRepo` — the typed handlers, and the invariants they exist to keep
//! (docs/REQUIREMENTS.md 9.1, 9.3).

use fotw_store::{Db, NewMeeting, NewSegment, NewSummary, NoteAnchor, StoreError};

mod common;
use common::test_key;

fn db() -> Db {
    Db::open_in_memory(&test_key()).unwrap()
}

#[test]
fn create_then_get_round_trips_a_meeting() {
    let mut db = db();
    let id = db
        .meetings()
        .create(
            NewMeeting::new("dev-1", "Europe/Berlin")
                .title("Weekly sync")
                .started_at_ms(1_700_000_000_000)
                .disclosed(true),
        )
        .unwrap();

    let m = db.meetings().get(&id).unwrap();
    assert_eq!(m.id, id);
    assert_eq!(m.title, "Weekly sync");
    assert_eq!(m.tz, "Europe/Berlin");
    assert_eq!(m.started_at_ms, 1_700_000_000_000);
    assert_eq!(m.state, "recording", "a new meeting starts recording");
    assert!(m.disclosed, "consent is a first-class field, not a UI flag");
    assert_eq!(
        m.retain_audio, "default",
        "retention falls back to the global policy"
    );
    assert_eq!(m.lamport, 0);
    assert_eq!(m.origin_device_id, "dev-1");
    assert_eq!(m.created_at, m.updated_at);
    assert_eq!(m.ended_at_ms, None);
    assert_eq!(m.duration_ms, None);

    // UUIDv7, not something else that happens to be unique.
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "7");
}

#[test]
fn getting_a_missing_meeting_is_not_found_rather_than_an_empty_row() {
    let mut db = db();
    let err = db.meetings().get("nope").unwrap_err();
    assert!(matches!(
        err,
        StoreError::NotFound {
            kind: "meeting",
            ..
        }
    ));
}

/// The home screen's query. Newest first, and paginated — a library with ten
/// thousand meetings must not be loaded to show twenty.
#[test]
fn list_returns_the_most_recent_meetings_first() {
    let mut db = db();
    for i in 0..5i64 {
        db.meetings()
            .create(
                NewMeeting::new("dev-1", "UTC")
                    .title(format!("m{i}"))
                    .started_at_ms(1_000 + i * 1_000),
            )
            .unwrap();
    }

    let page = db.meetings().list(3, 0).unwrap();
    let titles: Vec<_> = page.iter().map(|m| m.title.as_str()).collect();
    assert_eq!(titles, ["m4", "m3", "m2"]);

    let page = db.meetings().list(3, 3).unwrap();
    let titles: Vec<_> = page.iter().map(|m| m.title.as_str()).collect();
    assert_eq!(titles, ["m1", "m0"]);
}

/// Every mutation bumps `lamport`, because merge order is
/// `(lamport, origin_device_id)` and a mutation that forgot to bump it is a
/// mutation a future sync would silently discard.
#[test]
fn state_changes_bump_the_merge_counter() {
    let mut db = db();
    let id = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    db.meetings().set_state(&id, "transcribing").unwrap();
    assert_eq!(db.meetings().get(&id).unwrap().lamport, 1);

    db.meetings().set_state(&id, "ready").unwrap();
    let m = db.meetings().get(&id).unwrap();
    assert_eq!(m.state, "ready");
    assert_eq!(m.lamport, 2);

    db.meetings()
        .finish(&id, m.started_at_ms + 45 * 60_000)
        .unwrap();
    let m = db.meetings().get(&id).unwrap();
    assert_eq!(m.duration_ms, Some(45 * 60_000));
    assert_eq!(m.lamport, 3);

    assert!(matches!(
        db.meetings().set_state("nope", "ready").unwrap_err(),
        StoreError::NotFound { .. }
    ));
}

/// Re-transcribing with a different provider must not destroy the old
/// transcript, and promoting the new one must be atomic — the partial unique
/// index makes a two-statement version fail rather than corrupt.
#[test]
fn a_meeting_keeps_every_transcript_and_exactly_one_is_primary() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    let deepgram = db
        .meetings()
        .create_transcript(&meeting, "deepgram", "nova-3", true)
        .unwrap();
    let eleven = db
        .meetings()
        .create_transcript(&meeting, "elevenlabs", "scribe-v1", true)
        .unwrap();

    let both: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM transcripts WHERE meeting_id = ?1",
            [&meeting],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(both, 2, "the old transcript must survive re-transcription");

    let primary: String = db
        .conn()
        .query_row(
            "SELECT id FROM transcripts WHERE meeting_id = ?1 AND is_primary = 1",
            [&meeting],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(primary, eleven);

    // And back again.
    db.meetings().set_primary_transcript(&deepgram).unwrap();
    let primaries: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM transcripts WHERE meeting_id = ?1 AND is_primary = 1",
            [&meeting],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(primaries, 1);
    let primary: String = db
        .conn()
        .query_row(
            "SELECT id FROM transcripts WHERE meeting_id = ?1 AND is_primary = 1",
            [&meeting],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(primary, deepgram);
}

/// Segments arrive in bursts and land in one transaction. `meeting_id` is
/// copied from the transcript rather than taken from the caller, so the
/// denormalised column cannot drift from the join it replaces.
#[test]
fn appended_segments_carry_word_blobs_and_inherit_their_meeting() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let transcript = db
        .meetings()
        .create_transcript(&meeting, "deepgram", "nova-3", true)
        .unwrap();

    let words = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01, 0x02];
    db.meetings()
        .append_segments(
            &transcript,
            &[
                NewSegment::new(0, 0, 1_000, "hello there").words(words.clone()),
                NewSegment::new(1, 1_000, 2_400, "general kenobi").channel("system"),
            ],
        )
        .unwrap();

    let text = db.meetings().transcript_text(&transcript).unwrap();
    assert_eq!(
        text,
        vec![
            (0, "hello there".to_owned()),
            (1, "general kenobi".to_owned())
        ]
    );

    let (owner, blob, channel): (String, Option<Vec<u8>>, String) = db
        .conn()
        .query_row(
            "SELECT meeting_id, words, channel FROM segments WHERE transcript_id = ?1 AND idx = 0",
            [&transcript],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(owner, meeting);
    assert_eq!(blob, Some(words), "word timings round-trip as a BLOB");
    assert_eq!(channel, "mic");

    // Empty batches are a no-op, not an error: the STT layer flushes on a
    // timer and most ticks have nothing to write.
    db.meetings().append_segments(&transcript, &[]).unwrap();

    assert!(matches!(
        db.meetings()
            .append_segments("no-such-transcript", &[NewSegment::new(0, 0, 1, "x")])
            .unwrap_err(),
        StoreError::NotFound {
            kind: "transcript",
            ..
        }
    ));
}

/// A block's `typed_at_ms` is only meaningful together with the `block_text`
/// it was captured against, so anchors are replaced wholesale with the body in
/// one transaction. A half-updated anchor set would point the augmentation
/// prompt at the wrong span of transcript and produce a confidently wrong
/// expansion.
#[test]
fn upserting_a_note_replaces_its_anchors_wholesale() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    let note_id = db
        .meetings()
        .upsert_note(
            &meeting,
            "- ship it\n- ask Ada",
            &[
                NoteAnchor::new(0, "- ship it", 12_000),
                NoteAnchor::new(1, "- ask Ada", 47_500),
            ],
        )
        .unwrap();

    let (body, anchors) = db.meetings().note(&meeting).unwrap().unwrap();
    assert_eq!(body, "- ship it\n- ask Ada");
    assert_eq!(anchors.len(), 2);
    assert_eq!(anchors[1].typed_at_ms, 47_500);
    assert_eq!(anchors[1].block_text, "- ask Ada");

    // Editing the document down to one block leaves one anchor, not three.
    let same_id = db
        .meetings()
        .upsert_note(
            &meeting,
            "- ship it today",
            &[NoteAnchor::new(0, "- ship it today", 12_000)],
        )
        .unwrap();
    assert_eq!(same_id, note_id, "one live note document per meeting");

    let (body, anchors) = db.meetings().note(&meeting).unwrap().unwrap();
    assert_eq!(body, "- ship it today");
    assert_eq!(anchors.len(), 1);

    let lamport: i64 = db
        .conn()
        .query_row("SELECT lamport FROM notes WHERE id = ?1", [&note_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(lamport, 1);

    assert!(db.meetings().note("no-such-meeting").unwrap().is_none());
}

/// The acceptance criterion for the append-only summary design: inserting v2
/// leaves exactly one `is_current` row, and v1 is still there to go back to.
#[test]
fn inserting_a_second_summary_version_leaves_exactly_one_current() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    let v1 = db
        .meetings()
        .insert_summary(
            &meeting,
            NewSummary::new("dev-1", "anthropic", "claude-opus-5", "sha-1", "# First")
                .coverage(0.82),
        )
        .unwrap();
    assert_eq!(v1.version, 1);
    assert!(v1.is_current);
    assert_eq!(v1.coverage, Some(0.82));

    let v2 = db
        .meetings()
        .insert_summary(
            &meeting,
            NewSummary::new("dev-1", "anthropic", "claude-opus-5", "sha-2", "# Second"),
        )
        .unwrap();
    assert_eq!(v2.version, 2);
    assert!(v2.is_current);

    let current_rows: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM summaries WHERE meeting_id = ?1 AND is_current = 1",
            [&meeting],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(current_rows, 1, "exactly one summary may be current");

    let current = db.meetings().current_summary(&meeting).unwrap().unwrap();
    assert_eq!(current.id, v2.id);
    assert_eq!(current.body_md, "# Second");

    // v1 is still there. Regenerating must never destroy the previous answer.
    let history = db.meetings().summary_versions(&meeting).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].version, 2);
    assert_eq!(history[1].version, 1);
    assert_eq!(history[1].body_md, "# First");
    assert!(!history[1].is_current);
    assert_eq!(history[1].prompt_hash, "sha-1");
}

#[test]
fn a_summary_for_an_unknown_meeting_is_rejected_by_name() {
    let mut db = db();
    let err = db
        .meetings()
        .insert_summary(
            "nope",
            NewSummary::new("dev-1", "anthropic", "claude", "sha", "body"),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::NotFound {
            kind: "meeting",
            ..
        }
    ));
    assert!(err.to_string().contains("no such meeting"));
}

#[test]
fn a_meeting_with_no_summary_has_none() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    assert!(db.meetings().current_summary(&meeting).unwrap().is_none());
    assert!(db.meetings().summary_versions(&meeting).unwrap().is_empty());
}

/// The channel is written on the way in (§7.5's "me vs them") and must come
/// back out: `transcript_segments` fed a UI that could not tell the user's
/// own lines from the far end's because the SELECT never fetched the column.
#[test]
fn stored_segments_carry_their_channel_back_out() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let transcript = db
        .meetings()
        .create_transcript(&meeting, "deepgram", "nova-3", true)
        .unwrap();
    db.meetings()
        .append_segments(
            &transcript,
            &[
                NewSegment::new(0, 0, 900, "wait, before you start"),
                NewSegment::new(1, 1_000, 2_400, "let me share my screen").channel("system"),
            ],
        )
        .unwrap();

    let rows = db.meetings().transcript_segments(&transcript).unwrap();
    assert_eq!(rows[0].channel, "mic", "NewSegment::new defaults to mic");
    assert_eq!(rows[1].channel, "system");
}

/// #336: a segment that says it is another meeting's is not part of this
/// transcript, even when it names it. Since #343 the schema refuses the
/// pairing and migration 0013 repairs old rows, so the row is forced in with
/// enforcement off: the reader-side filter stays as defence in depth.
#[test]
fn transcript_readers_skip_a_segment_owned_by_another_meeting() {
    let mut db = db();
    let a = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let b = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let a_transcript = db
        .meetings()
        .create_transcript(&a, "deepgram", "nova-3", true)
        .unwrap();
    let b_transcript = db
        .meetings()
        .create_transcript(&b, "deepgram", "nova-3", true)
        .unwrap();
    db.meetings()
        .append_segments(&a_transcript, &[NewSegment::new(0, 0, 900, "meeting a")])
        .unwrap();
    db.meetings()
        .append_segments(&b_transcript, &[NewSegment::new(0, 0, 900, "meeting b")])
        .unwrap();
    db.conn()
        .execute_batch("PRAGMA foreign_keys = OFF")
        .unwrap();
    db.conn()
        .execute(
            "UPDATE segments SET transcript_id = ?1, idx = 1 WHERE meeting_id = ?2",
            [&a_transcript, &b],
        )
        .unwrap();
    db.conn().execute_batch("PRAGMA foreign_keys = ON").unwrap();

    let text = db.meetings().transcript_text(&a_transcript).unwrap();
    assert_eq!(text, vec![(0, "meeting a".to_owned())]);
    let rows = db.meetings().transcript_segments(&a_transcript).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "meeting a");
}

/// Titles start as timestamp fallbacks and get replaced once an engine has
/// read the transcript (#67). The update must not touch anything else.
#[test]
fn a_meeting_title_can_be_set_after_the_fact() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    db.meetings()
        .set_title(&meeting, "Interconnect bandwidth planning")
        .unwrap();

    let row = db.meetings().get(&meeting).unwrap();
    assert_eq!(row.title, "Interconnect bandwidth planning");
}

// ------------------------------------------------------------ enrich report

/// What enrichment found, kept where the API can serve it (#74).
///
/// The deliberate exception to §9.7 invariant 2: this is device-local derived
/// state — what *this* machine's daemon could resolve — so writing it must not
/// bump `lamport`/`updated_at` and win a merge against the other laptop's real
/// edit. Every other `meetings` mutation bumps both; this one is documented
/// beside them for exactly that reason.
#[test]
fn an_enrich_report_round_trips_without_bumping_the_merge_counter() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let before = db.meetings().get(&meeting).unwrap();
    assert_eq!(before.enrich_status, None, "nothing has enriched it yet");
    assert_eq!(before.enrich_detail, None);

    db.meetings()
        .set_enrich_report(&meeting, "engine_unresolvable", Some("claude"))
        .unwrap();

    let after = db.meetings().get(&meeting).unwrap();
    assert_eq!(after.enrich_status.as_deref(), Some("engine_unresolvable"));
    assert_eq!(after.enrich_detail.as_deref(), Some("claude"));
    assert_eq!(
        after.lamport, before.lamport,
        "a device-local diagnostic must not out-rank another device's edit"
    );
    assert_eq!(after.updated_at, before.updated_at);

    // A repair clears the detail rather than leaving a stale reason beside a
    // healthy status.
    db.meetings()
        .set_enrich_report(&meeting, "ok", None)
        .unwrap();
    let repaired = db.meetings().get(&meeting).unwrap();
    assert_eq!(repaired.enrich_status.as_deref(), Some("ok"));
    assert_eq!(repaired.enrich_detail, None);
}

#[test]
fn an_enrich_report_for_an_unknown_meeting_is_not_found() {
    let mut db = db();
    let err = db
        .meetings()
        .set_enrich_report("nope", "ok", None)
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::NotFound {
            kind: "meeting",
            ..
        }
    ));
}

/// #335: only the newest pass to claim a meeting may record its status. An
/// older claim's write is dropped and reported as `false`, never an error, and
/// the claim is local state that deletion cleans up.
#[test]
fn only_the_newest_enrich_pass_records_the_status() {
    let mut db = db();
    let meeting = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();

    let older = db.meetings().begin_enrich_pass(&meeting).unwrap();
    let newer = db.meetings().begin_enrich_pass(&meeting).unwrap();
    assert_ne!(older, newer, "each claim is fresh");

    assert!(
        db.meetings()
            .set_enrich_report_if_newest(&meeting, &newer, "ok", None)
            .unwrap()
    );
    assert!(
        !db.meetings()
            .set_enrich_report_if_newest(&meeting, &older, "failed", Some("late"))
            .unwrap(),
        "a superseded pass's write must be dropped"
    );
    let row = db.meetings().get(&meeting).unwrap();
    assert_eq!(row.enrich_status.as_deref(), Some("ok"));
    assert_eq!(row.enrich_detail, None);

    // The newest pass may write again, and a later claim supersedes it too.
    assert!(
        db.meetings()
            .set_enrich_report_if_newest(&meeting, &newer, "failed", Some("again"))
            .unwrap()
    );
    let newest = db.meetings().begin_enrich_pass(&meeting).unwrap();
    assert!(
        !db.meetings()
            .set_enrich_report_if_newest(&meeting, &newer, "ok", None)
            .unwrap()
    );
    assert_eq!(
        db.meetings()
            .get(&meeting)
            .unwrap()
            .enrich_status
            .as_deref(),
        Some("failed")
    );

    assert!(matches!(
        db.meetings().begin_enrich_pass("nope").unwrap_err(),
        StoreError::NotFound {
            kind: "meeting",
            ..
        }
    ));
    assert!(matches!(
        db.meetings()
            .set_enrich_report_if_newest("nope", &newest, "ok", None)
            .unwrap_err(),
        StoreError::NotFound {
            kind: "meeting",
            ..
        }
    ));

    db.delete_meeting(&meeting).unwrap();
    let left: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM app_meta WHERE key GLOB 'enrich_pass:*'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "deleting the meeting deletes its claim");
}

/// The backfill sweeper's query (#74): 33 meetings in the real library missed
/// their single enrichment window, so "has a transcript but no summary" has to
/// be answerable without a manual command per meeting.
///
/// `failed` is excluded on purpose. A meeting whose engine ran and errored
/// would otherwise be retried every hour, which is how a laptop burns a
/// subscription in a loop; `fotwd summarize <id>` stays the documented manual
/// retry for those.
#[test]
fn needing_summary_offers_the_oldest_unsummarised_meetings_and_never_a_failed_one() {
    let mut db = db();

    // A meeting with a transcript and no summary, in each interesting state.
    let mut with_transcript = |started: i64, status: Option<&str>| {
        let id = db
            .meetings()
            .create(NewMeeting::new("dev-1", "UTC").started_at_ms(started))
            .unwrap();
        let t = db
            .meetings()
            .create_transcript(&id, "deepgram", "nova-3", true)
            .unwrap();
        db.meetings()
            .append_segments(&t, &[NewSegment::new(0, 0, 900, "the ingress cutover")])
            .unwrap();
        if let Some(status) = status {
            db.meetings().set_enrich_report(&id, status, None).unwrap();
        }
        id
    };

    let never_tried = with_transcript(3_000, None);
    let no_engine = with_transcript(1_000, Some("no_engine"));
    let unresolvable = with_transcript(2_000, Some("engine_unresolvable"));
    let failed = with_transcript(500, Some("failed"));
    let already_ok = with_transcript(400, Some("ok"));

    let ids = db.meetings().needing_summary(10).unwrap();
    assert_eq!(
        ids,
        vec![no_engine.clone(), unresolvable.clone(), never_tried.clone()],
        "oldest first, and neither `failed` nor `ok` is retried"
    );
    assert!(!ids.contains(&failed));
    assert!(!ids.contains(&already_ok));

    // A meeting that has a summary drops out, even with a stale status.
    db.meetings()
        .insert_summary(
            &no_engine,
            NewSummary {
                transcript_id: None,
                provider: "claude-cli".to_owned(),
                model: "claude-cli".to_owned(),
                prompt_hash: "h".to_owned(),
                map_reduced: None,
                body_md: "## Decisions".to_owned(),
                coverage: None,
                input_tokens: None,
                output_tokens: None,
                cost_micros: None,
                sources: None,
                template_id: None,
                origin_device_id: "dev-1".to_owned(),
            },
        )
        .unwrap();
    assert_eq!(
        db.meetings().needing_summary(10).unwrap(),
        vec![unresolvable.clone(), never_tried.clone()],
        "a summarised meeting is done, whatever its status column says"
    );

    // The cap holds: one pass must not walk the whole library.
    assert_eq!(
        db.meetings().needing_summary(1).unwrap(),
        vec![unresolvable]
    );

    // A meeting with no transcript at all is not a candidate — silence is a
    // normal state, not a missing summary.
    db.meetings()
        .create(NewMeeting::new("dev-1", "UTC").started_at_ms(100))
        .unwrap();
    assert_eq!(db.meetings().needing_summary(10).unwrap().len(), 2);
}

/// The count and the queue must never disagree. It is the number the daemon's
/// log answers "how much is still waiting" with (#101), and a count derived
/// from a second, drifting copy of the predicate would be a number that
/// reassures while the queue stalls.
#[test]
fn the_count_of_meetings_awaiting_enrichment_is_the_length_of_the_queue() {
    let mut db = db();
    assert_eq!(db.meetings().count_needing_summary().unwrap(), 0);

    let mut with_transcript = |started: i64, status: Option<&str>| {
        let id = db
            .meetings()
            .create(NewMeeting::new("dev-1", "UTC").started_at_ms(started))
            .unwrap();
        let t = db
            .meetings()
            .create_transcript(&id, "deepgram", "nova-3", true)
            .unwrap();
        db.meetings()
            .append_segments(&t, &[NewSegment::new(0, 0, 900, "the ingress cutover")])
            .unwrap();
        if let Some(status) = status {
            db.meetings().set_enrich_report(&id, status, None).unwrap();
        }
        id
    };

    with_transcript(1_000, None);
    with_transcript(2_000, Some("no_engine"));
    with_transcript(3_000, Some("engine_unresolvable"));
    with_transcript(4_000, Some("failed"));
    with_transcript(5_000, Some("ok"));

    assert_eq!(db.meetings().count_needing_summary().unwrap(), 3);
    assert_eq!(
        usize::try_from(db.meetings().count_needing_summary().unwrap()).unwrap(),
        // Asked above any cap a pass would apply, so the two are compared over
        // the whole library rather than over one page of it.
        db.meetings().needing_summary(10_000).unwrap().len()
    );
}

#[test]
fn a_summary_correction_reapplies_to_a_concurrently_superseding_version() {
    let (_dir, path) = common::tmp_db();
    let mut db = Db::open(&path, &test_key()).unwrap();
    let mut concurrent = Db::open(&path, &test_key()).unwrap();
    concurrent
        .conn()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    let id = db
        .meetings()
        .create(NewMeeting::new("fixture", "UTC"))
        .unwrap();
    let transcript = db
        .meetings()
        .create_transcript(&id, "fixture", "fixture", true)
        .unwrap();
    db.meetings()
        .insert_summary(
            &id,
            NewSummary::new(
                "fixture",
                "fixture",
                "fixture",
                "original-prompt",
                "Original spelling",
            ),
        )
        .unwrap();

    let mut newer = NewSummary::new(
        "newer-device",
        "newer-provider",
        "newer-model",
        "newer-prompt",
        "Newer spelling",
    );
    newer.transcript_id = Some(transcript.clone());
    newer.coverage = Some(0.5);
    newer.input_tokens = Some(20);
    newer.output_tokens = Some(10);
    newer.cost_micros = Some(30);
    let mut newer = Some(newer);

    db.meetings()
        .correct_current_summary(&id, |body| {
            if let Some(newer) = newer.take() {
                assert_eq!(body, "Original spelling");
                concurrent.meetings().insert_summary(&id, newer).unwrap();
            }
            body.replace("spelling", "name")
        })
        .unwrap();

    db.meetings()
        .correct_current_summary(&id, str::to_owned)
        .unwrap();
    let versions = db.meetings().summary_versions(&id).unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0].body_md, "Newer name");
    assert_eq!(versions[0].provider, "newer-provider");
    assert_eq!(versions[0].model, "newer-model");
    assert_eq!(versions[0].prompt_hash, "newer-prompt");
    assert_eq!(
        versions[0].transcript_id.as_deref(),
        Some(transcript.as_str())
    );
    assert_eq!(versions[0].coverage, Some(0.5));
    let doc = db.export_meeting(&id).unwrap();
    let exported = doc.current_summary().unwrap();
    assert_eq!(exported.input_tokens, None);
    assert_eq!(exported.output_tokens, None);
    assert_eq!(exported.cost_micros, None);
    assert!(versions[0].is_current);
    assert!(versions[1..].iter().all(|version| !version.is_current));
}

#[test]
fn a_noop_summary_correction_does_not_need_the_writer_slot() {
    let (_dir, path) = common::tmp_db();
    let mut db = Db::open(&path, &test_key()).unwrap();
    let mut concurrent = Db::open(&path, &test_key()).unwrap();
    db.conn().busy_timeout(std::time::Duration::ZERO).unwrap();
    let empty = db
        .meetings()
        .create(NewMeeting::new("fixture", "UTC"))
        .unwrap();
    let id = db
        .meetings()
        .create(NewMeeting::new("fixture", "UTC"))
        .unwrap();
    db.meetings()
        .insert_summary(
            &id,
            NewSummary::new("fixture", "fixture", "fixture", "prompt", "Already correct"),
        )
        .unwrap();

    let writer = concurrent
        .conn_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let empty_result = db.meetings().correct_current_summary(&empty, str::to_owned);
    let unchanged_result = db.meetings().correct_current_summary(&id, str::to_owned);
    writer.rollback().unwrap();

    assert!(empty_result.is_ok(), "{empty_result:?}");
    assert!(unchanged_result.is_ok(), "{unchanged_result:?}");
    assert_eq!(db.meetings().summary_versions(&id).unwrap().len(), 1);
}

#[test]
fn a_failed_summary_correction_leaves_its_source_current() {
    let mut db = db();
    let id = db
        .meetings()
        .create(NewMeeting::new("fixture", "UTC"))
        .unwrap();
    let source = db
        .meetings()
        .insert_summary(
            &id,
            NewSummary::new(
                "fixture",
                "fixture",
                "fixture",
                "prompt",
                "Original spelling",
            ),
        )
        .unwrap();
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_correction BEFORE INSERT ON summaries
         BEGIN SELECT RAISE(ABORT, 'fixture refuses correction'); END;",
        )
        .unwrap();

    let result = db
        .meetings()
        .correct_current_summary(&id, |_| "Corrected name".into());

    assert!(result.is_err());
    let versions = db.meetings().summary_versions(&id).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].id, source.id);
    assert!(versions[0].is_current);
}

/// Correcting a name appends a version of the same document, so what each line
/// cites still holds, unless the correction moved the lines.
#[test]
fn a_correction_keeps_line_citations_while_the_lines_stay_put() {
    use fotw_store::LineSource;
    let mut db = db();
    let id = db
        .meetings()
        .create(NewMeeting::new("dev-1", "UTC"))
        .unwrap();
    let sources = vec![
        LineSource {
            line: 1,
            segments: vec!["seg-a".into(), "seg-b".into()],
            claim: true,
            user_words: 1,
        },
        LineSource {
            line: 0,
            segments: vec![],
            claim: false,
            user_words: 1,
        },
        LineSource {
            line: 2,
            segments: vec![],
            claim: true,
            user_words: 0,
        },
    ];
    let mut summary = NewSummary::new(
        "dev-1",
        "anthropic",
        "m",
        "h",
        "# Notes\nJon agreed.\nOther.",
    );
    summary.sources = Some(sources.clone());
    db.meetings().insert_summary(&id, summary).unwrap();
    db.meetings()
        .correct_current_summary(&id, |body| body.replace("Jon", "John"))
        .unwrap();
    let current = db.meetings().current_summary(&id).unwrap().unwrap();
    assert!(current.body_md.contains("John"));
    assert_eq!(current.sources, Some(sources.clone()));
    // Another number of words, so the count of the user's own no longer fits.
    db.meetings()
        .correct_current_summary(&id, |body| body.replace("John", "John Paul"))
        .unwrap();
    let current = db.meetings().current_summary(&id).unwrap().unwrap().sources;
    let words: Vec<_> = current.unwrap().iter().map(|s| s.user_words).collect();
    assert_eq!(words, [0, 1, 0]);
    db.meetings()
        .correct_current_summary(&id, |body| body.replace("John", "John\nSmith"))
        .unwrap();
    let current = db.meetings().current_summary(&id).unwrap().unwrap();
    assert_eq!(current.sources, None, "wrong lines are worse than none");
}

#[test]
fn spending_outside_a_summary_counts_for_the_meeting_and_the_month() {
    let mut db = db();
    let id = db.meetings().create(NewMeeting::new("dev", "UTC")).unwrap();
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), None);

    // A title, then a document. Neither has a row of its own.
    db.record_model_spend(&id, 1_500).unwrap();
    db.record_model_spend(&id, 2_000).unwrap();
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), Some(3_500));

    let mut summary = NewSummary::new("dev", "anthropic", "m", "p", "text");
    summary.cost_micros = Some(10_000);
    db.meetings().insert_summary(&id, summary).unwrap();
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), Some(13_500));
    assert_eq!(db.model_spend_this_month().unwrap(), 13_500);

    // Money spent on a meeting deleted while the call ran was still spent.
    db.delete_meeting(&id).unwrap();
    db.record_model_spend(&id, 500).unwrap();
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), None);
    assert_eq!(db.model_spend_this_month().unwrap(), 14_000);
}
