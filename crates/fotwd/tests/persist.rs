//! A finished session becomes a queryable meeting.
//!
//! Until this exists a transcript lives only in `stt.jsonl` beside the audio,
//! which is fine for recovery and useless for search, summarisation or the UI.
//! This is the step that makes the recording a *library entry*.

use fotw_store::{Db, DbKey};
use fotw_stt::{Source, TimestampSource, TranscriptSegment, Word};
use fotwd::persist;
use fotwd::session::{LegBuffers, SessionOutcome};

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("fotwd-persist-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn db_at(dir: &std::path::Path) -> Db {
    // A fixed test key: this exercises the real encrypted path without
    // needing a keychain, which CI does not have.
    let key = DbKey::from_bytes([0xab; 32]);
    Db::open(dir.join("db.sqlite3"), &key).unwrap()
}

fn seg(
    idx: u64,
    text: &str,
    start: u64,
    source: Source,
    speaker: Option<&str>,
) -> TranscriptSegment {
    TranscriptSegment {
        id: format!("seg-{idx}"),
        session_id: "test-session".into(),
        source,
        speaker: speaker.map(str::to_string),
        text: text.into(),
        start_ms: start,
        end_ms: start + 1_000,
        words: vec![Word {
            text: text.split_whitespace().next().unwrap_or("x").into(),
            start_ms: start,
            end_ms: start + 200,
            confidence: Some(0.94),
            speaker: speaker.map(str::to_string),
        }],
        confidence: Some(0.93),
        language: Some("en".into()),
        is_final: true,
        revision: 0,
        provider: "deepgram".into(),
        model: "nova-3".into(),
        timestamp_source: TimestampSource::Provider,
    }
}

fn outcome(dir: &std::path::Path, segments: Vec<TranscriptSegment>) -> SessionOutcome {
    SessionOutcome {
        dir: dir.to_path_buf(),
        started_at_ms: 0,
        capture_ended_at_ms: None,
        system_samples: 480_000,
        mic_samples: 240_000,
        system_buffers: LegBuffers {
            silent: 2,
            total: 400,
        },
        mic_buffers: Some(LegBuffers {
            silent: 0,
            total: 400,
        }),
        system_dropped_samples: 0,
        mic_dropped_samples: 0,
        capture_warnings: None,
        segments,
        stt_errors: Vec::new(),
        capture_lease: Default::default(),
    }
}

#[test]
fn live_capture_preserves_silent_audio_from_either_leg_and_notes_without_audio() {
    let root = tmpdir("live-content");
    let mut db = db_at(&root);
    let silent = LegBuffers {
        silent: 1,
        total: 1,
    };
    for (session, system_buffers, mic_buffers) in [
        ("system-only", silent, None),
        ("mic-only", LegBuffers::default(), Some(silent)),
        ("notes-only", LegBuffers::default(), None),
    ] {
        let dir = root.join(session);
        std::fs::create_dir(&dir).unwrap();
        let outcome = SessionOutcome {
            dir,
            started_at_ms: 1000,
            capture_ended_at_ms: Some(2000),
            system_buffers,
            mic_buffers,
            ..Default::default()
        };
        if session == "notes-only" {
            db.save_session_note(
                &fotw_store::SessionNoteDocument {
                    session_id: session.into(),
                    started_at_ms: 1000,
                    note: fotw_store::NoteDocument {
                        revision: 0,
                        body_md: "Keep this draft.".into(),
                        anchors: vec![],
                    },
                },
                1000,
            )
            .unwrap();
        }

        let id = persist::persist_live_session(&mut db, &outcome, "Partial capture", || None)
            .unwrap()
            .expect("partial capture has content");
        assert_eq!(
            db.session_note_meeting(session).unwrap().as_deref(),
            Some(id.as_str())
        );
        if session == "notes-only" {
            assert_eq!(db.note_document(&id).unwrap().body_md, "Keep this draft.");
        }
    }
}

#[test]
fn a_session_becomes_a_queryable_meeting_with_its_transcript() {
    let dir = tmpdir("basic");
    let mut db = db_at(&dir);

    let segments = vec![
        seg(
            0,
            "The quarterly numbers came in above target.",
            0,
            Source::System,
            Some("S0"),
        ),
        seg(
            1,
            "Priya will follow up with infra by Friday.",
            1_000,
            Source::System,
            Some("S1"),
        ),
        seg(2, "Sounds good to me.", 2_000, Source::Mic, Some("me")),
    ];
    let id = persist::persist_session(&mut db, &outcome(&dir, segments), "Weekly sync").unwrap();

    let m = db.meetings().get(&id).unwrap();
    assert_eq!(m.title, "Weekly sync");
    assert_eq!(
        m.state, "ready",
        "a persisted session is finished, not still recording"
    );
    assert!(m.ended_at_ms.is_some(), "ended_at must be stamped");

    // The transcript is queryable in order.
    let tid = persist::primary_transcript_id(&mut db, &id).unwrap();
    let text = db.meetings().transcript_text(&tid).unwrap();
    assert_eq!(text.len(), 3);
    assert!(text[0].1.contains("quarterly"));
    assert!(text[2].1.contains("Sounds good"));
    assert!(
        text[0].0 <= text[1].0 && text[1].0 <= text[2].0,
        "segments must come back in time order"
    );
}

/// The two legs must stay distinguishable all the way into storage. Losing
/// the channel here would turn "me vs them" — which capture gets for free by
/// running two devices — back into a diarisation problem.
#[test]
fn the_channel_survives_into_the_database() {
    let dir = tmpdir("channel");
    let mut db = db_at(&dir);

    let segments = vec![
        seg(0, "Them speaking.", 0, Source::System, Some("S0")),
        seg(1, "Me speaking.", 1_000, Source::Mic, Some("me")),
    ];
    let id = persist::persist_session(&mut db, &outcome(&dir, segments), "Two legs").unwrap();
    let tid = persist::primary_transcript_id(&mut db, &id).unwrap();

    let channels: Vec<String> = db
        .conn()
        .prepare("SELECT channel FROM segments WHERE transcript_id = ?1 ORDER BY idx")
        .unwrap()
        .query_map([&tid], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(channels, vec!["system", "mic"]);
}

#[test]
fn a_session_with_no_transcript_still_becomes_a_meeting() {
    // Recording without a provider configured is a supported, normal state —
    // the audio is still on disk. It must still show up in the library rather
    // than vanishing.
    let dir = tmpdir("notranscript");
    let mut db = db_at(&dir);

    let id = persist::persist_session(&mut db, &outcome(&dir, Vec::new()), "Silent one").unwrap();
    let m = db.meetings().get(&id).unwrap();
    assert_eq!(m.title, "Silent one");
    assert!(
        persist::primary_transcript_id(&mut db, &id).is_none(),
        "no segments means no transcript row, not an empty one"
    );
}

#[test]
fn word_level_timings_round_trip_through_the_blob() {
    let dir = tmpdir("words");
    let mut db = db_at(&dir);

    let segments = vec![seg(0, "hello world", 0, Source::System, Some("S0"))];
    let id = persist::persist_session(&mut db, &outcome(&dir, segments), "Words").unwrap();
    let tid = persist::primary_transcript_id(&mut db, &id).unwrap();

    let blob: Option<Vec<u8>> = db
        .conn()
        .query_row(
            "SELECT words FROM segments WHERE transcript_id = ?1 AND idx = 0",
            [&tid],
            |r| r.get(0),
        )
        .unwrap();
    let blob = blob.expect("word timings must be stored");
    assert!(!blob.is_empty());

    let decoded = persist::decode_words(&blob).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].text, "hello");
    assert_eq!(decoded[0].confidence, Some(0.94));
}

#[test]
fn persisting_twice_creates_two_meetings_not_a_duplicate_transcript() {
    // Legacy imports without a capture clock have no durable capture identity.
    // Preserve their independent-import behavior; real captures retry by WAL ID.
    let dir = tmpdir("twice");
    let mut db = db_at(&dir);
    let o = outcome(&dir, vec![seg(0, "one", 0, Source::System, None)]);

    let a = persist::persist_session(&mut db, &o, "First").unwrap();
    let b = persist::persist_session(&mut db, &o, "Second").unwrap();
    assert_ne!(a, b);
    assert_eq!(db.meetings().list(10, 0).unwrap().len(), 2);
}

/// A meeting's duration comes from when capture began, not from when it was
/// written to the library. Those differ by the whole length of the meeting,
/// and stamping the later one makes every recording read as zero seconds —
/// which is exactly what the first version of this did.
#[test]
fn the_duration_reflects_the_recording_not_the_write() {
    let dir = tmpdir("duration");
    let mut db = db_at(&dir);

    let mut o = outcome(&dir, vec![seg(0, "hello", 0, Source::System, None)]);
    o.started_at_ms = (fotw_store::now_ms() as u64).saturating_sub(90_000);

    let id = persist::persist_session(&mut db, &o, "Ninety seconds").unwrap();
    let m = db.meetings().get(&id).unwrap();
    let secs = m.duration_ms.unwrap_or(0) / 1000;
    assert!(
        (85..=95).contains(&secs),
        "expected roughly 90s, got {secs}s"
    );
}

#[test]
fn persistence_does_not_count_transcription_drain_as_recording_time() {
    let dir = tmpdir("capture-end");
    let mut db = db_at(&dir);
    let mut o = outcome(&dir, vec![]);
    o.started_at_ms = 1_000;
    o.capture_ended_at_ms = Some(2_250);
    let id = persist::persist_session(&mut db, &o, "Short fixture").unwrap();
    let meeting = db.meetings().get(&id).unwrap();
    assert_eq!(meeting.started_at_ms, 1_000);
    assert_eq!(meeting.ended_at_ms, Some(2_250));
    assert_eq!(meeting.duration_ms, Some(1_250));
}

#[test]
fn invalid_capture_clocks_do_not_create_partial_meetings() {
    let dir = tmpdir("invalid-capture-end");
    let mut db = db_at(&dir);
    for ended in [999, u64::MAX] {
        let mut o = outcome(&dir, vec![]);
        o.started_at_ms = 1_000;
        o.capture_ended_at_ms = Some(ended);
        assert!(persist::persist_session(&mut db, &o, "Invalid fixture").is_err());
        assert!(db.meetings().list(10, 0).unwrap().is_empty());
    }
}

#[test]
fn finalization_transfers_live_notes_once_and_late_saves_follow_the_meeting() {
    use fotw_store::{NoteAnchor, NoteDocument, SessionNoteDocument};
    let dir = tmpdir("notes-handoff");
    let mut db = db_at(&dir);
    let mut o = outcome(
        &dir.join("session-fixture"),
        vec![seg(0, "fixture words", 0, Source::Mic, None)],
    );
    o.started_at_ms = 1_000;
    o.capture_ended_at_ms = Some(2_000);
    let mut draft = SessionNoteDocument {
        session_id: "session-fixture".into(),
        started_at_ms: 1_000,
        note: NoteDocument {
            revision: 0,
            body_md: "decision".into(),
            anchors: vec![NoteAnchor::new(0, "decision", 250)],
        },
    };
    draft.note.revision = db.save_session_note(&draft, 500).unwrap();
    let id = persist::persist_session(&mut db, &o, "Fixture").unwrap();
    assert_eq!(db.note_document(&id).unwrap(), draft.note);
    assert_eq!(
        db.session_note_meeting("session-fixture").unwrap(),
        Some(id.clone())
    );
    assert_eq!(persist::persist_session(&mut db, &o, "Retry").unwrap(), id);
    assert_eq!(db.meetings().list(10, 0).unwrap().len(), 1);
    draft.note.body_md = "decision updated".into();
    draft.note.anchors[0].block_text = "decision updated".into();
    draft.note.revision = db.save_session_note(&draft, 1_000).unwrap();
    assert_eq!(db.note_document(&id).unwrap(), draft.note);
    assert_eq!(
        persist::persist_session(&mut db, &o, "Retry after edit").unwrap(),
        id
    );
    assert_eq!(db.note_document(&id).unwrap(), draft.note);
    o.capture_ended_at_ms = Some(3_000);
    assert!(persist::persist_session(&mut db, &o, "Wrong clock").is_err());
    assert_eq!(db.meetings().list(10, 0).unwrap().len(), 1);
    assert_eq!(db.note_document(&id).unwrap(), draft.note);
}

#[test]
fn failed_note_handoff_rolls_back_meeting_and_transcript_then_retries() {
    use fotw_store::{NoteDocument, SessionNoteDocument};
    let dir = tmpdir("notes-handoff-rollback");
    let mut db = db_at(&dir);
    let mut o = outcome(
        &dir.join("session-rollback"),
        vec![seg(0, "fixture words", 0, Source::Mic, None)],
    );
    o.started_at_ms = 1_000;
    o.capture_ended_at_ms = Some(2_000);
    let mut draft = SessionNoteDocument {
        session_id: "session-rollback".into(),
        started_at_ms: 1_000,
        note: NoteDocument {
            revision: 0,
            body_md: "retain this fixture".into(),
            anchors: vec![],
        },
    };
    draft.note.revision = db.save_session_note(&draft, 500).unwrap();
    db.conn().execute_batch("CREATE TRIGGER fail_link BEFORE INSERT ON session_note_links BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(persist::persist_session(&mut db, &o, "Fixture").is_err());
    assert!(db.meetings().list(10, 0).unwrap().is_empty());
    for table in ["transcripts", "segments", "notes", "session_note_links"] {
        let count: i64 = db
            .conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert_eq!(
        db.session_note("session-rollback").unwrap(),
        Some(draft.clone())
    );
    db.conn().execute_batch("DROP TRIGGER fail_link").unwrap();
    let id = persist::persist_session(&mut db, &o, "Fixture").unwrap();
    assert_eq!(db.note_document(&id).unwrap(), draft.note);
}

#[test]
fn capture_diagnostics_survive_reopen_and_export() {
    let root = tmpdir("capture-diagnostics");
    let dir = root.join("meeting");
    std::fs::create_dir(&dir).unwrap();
    let mut db = db_at(&root);
    let mut capture = outcome(&dir, vec![]);
    capture.started_at_ms = 1000;
    capture.capture_ended_at_ms = Some(2000);
    capture.mic_buffers = Some(LegBuffers {
        silent: 0,
        total: 0,
    });
    capture.system_dropped_samples = 42;
    capture.capture_warnings = Some(vec![
        "capture (mic): the source delivered no audio".into(),
        "capture (system): 42 samples were dropped at a full ring".into(),
        "capture (mic): drain deadline expired".into(),
        "capture: the audio device did not close within 3s".into(),
    ]);
    capture.stt_errors = capture.capture_warnings.clone().unwrap();
    capture.stt_errors.push("provider disconnected".into());
    let id = persist::persist_live_session(&mut db, &capture, "Weekly sync", || None)
        .unwrap()
        .unwrap();
    // Recovery can revisit the same meeting without its in-memory diagnostics.
    let replay = SessionOutcome {
        dir,
        started_at_ms: 1000,
        capture_ended_at_ms: Some(2000),
        ..Default::default()
    };
    assert_eq!(
        persist::persist_session(&mut db, &replay, "Retry").unwrap(),
        id
    );
    drop(db);

    let db = db_at(&root);
    let doc = db.export_meeting(&id).unwrap();
    let json: serde_json::Value = serde_json::from_str(&doc.to_json_pretty()).unwrap();
    assert_eq!(json["meeting"]["capture_status"], "degraded");
    let detail = json["meeting"]["capture_detail"].as_str().unwrap();
    assert!(detail.contains("capture (mic): the source delivered no audio"));
    assert!(detail.contains("capture (system): 42 samples"));
    assert!(detail.contains("drain deadline expired"));
    assert!(detail.contains("the audio device did not close"));
    assert!(!detail.contains("provider disconnected"));
    let markdown = doc.to_markdown();
    assert!(markdown.contains("## Capture diagnostics"));
    assert!(markdown.contains(r"capture \(system\): 42 samples"));
    assert!(doc.to_plain_text().contains(detail));

    use fotw_web::MeetingSource;
    let dashboard = fotw_web::StoreSource::new(db).detail(&id).unwrap().unwrap();
    assert_eq!(dashboard.capture_status.as_deref(), Some("degraded"));
    assert_eq!(dashboard.capture_detail.as_deref(), Some(detail));
}
