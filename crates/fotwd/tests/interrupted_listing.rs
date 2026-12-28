//! A stopped recording whose audio was kept but whose transcript is missing or
//! unusable is still listed. Synthetic WALs and a temporary library only.
//!
//! The cases follow the regression tests heyoub published for #121.
use fotw_pipeline::{
    replay::{ReplaySource, ReplayWriter},
    seal,
    wal::SessionWal,
};
use fotw_store::{Db, DbKey, NoteDocument, SessionNoteDocument};
use fotw_web::speech_recovery::{RecoveryPhase, SpeechRecoveryControl};
use fotwd::speech_recovery::SavedSpeechRecovery;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

struct Library {
    root: tempfile::TempDir,
}

impl Library {
    fn new() -> Self {
        let lib = Self {
            root: tempfile::tempdir().unwrap(),
        };
        drop(lib.db());
        lib
    }
    fn db(&self) -> Db {
        let key = DbKey::from_bytes([0x5f; 32]);
        Db::open(self.root.path().join("db.sqlite3"), &key).unwrap()
    }
    fn recovery(&self) -> SavedSpeechRecovery {
        SavedSpeechRecovery::with_parts(
            self.db(),
            self.root.path().to_owned(),
            Arc::new(|_, _| panic!("nothing here may prepare a model")),
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
    }
    /// What a normal start does, transcription pass included.
    fn start(&self) {
        let pass = self.recovery().start_pending().unwrap().unwrap();
        while pass.is_running() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn meeting(&self, dir: &Path) -> Option<String> {
        self.db().session_note_meeting(name(dir)).unwrap()
    }
    fn count(&self) -> usize {
        self.db().meetings().list(100, 0).unwrap().len()
    }
}

fn name(dir: &Path) -> &str {
    dir.file_name().unwrap().to_str().unwrap()
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name().into_string().unwrap(), entry.path()))
        .map(|(name, path)| (name, std::fs::read(path).unwrap_or_default()))
        .collect()
}

fn recording(lib: &Library) -> SessionWal {
    let mut wal = SessionWal::create(lib.root.path().join("sessions"), 16000, 1).unwrap();
    wal.write_system(&vec![0.25; 24000]).unwrap();
    wal.write_mic(&vec![0.1; 24000]).unwrap();
    wal
}

/// The process died after Stop, before or after the WAL was finalized.
fn stopped(lib: &Library, finalized: bool) -> PathBuf {
    let mut wal = recording(lib);
    wal.checkpoint_capture(1500, true).unwrap();
    let dir = wal.dir().to_owned();
    if finalized {
        drop(wal.finalize_keeping_lease().unwrap());
    }
    dir
}

/// Assert `dir` is listed as an interrupted meeting that claims no words.
fn assert_listed(lib: &Library, dir: &Path) -> String {
    let id = lib.meeting(dir).expect("the recording is listed");
    let mut db = lib.db();
    let meeting = db.meetings().get(&id).unwrap();
    assert_eq!(meeting.state, "interrupted");
    let note = meeting.capture_detail.expect("a note about the audio");
    assert!(note.contains("audio was kept"), "{note}");
    assert_eq!(meeting.capture_status.as_deref(), Some("degraded"));
    assert!(db.export_meeting(&id).unwrap().segments.is_empty());
    // Without words there is nothing a background summary could send.
    assert!(db.meetings().needing_summary(10).unwrap().is_empty());
    id
}

#[test]
fn a_stopped_recording_without_a_transcript_is_listed_and_its_files_are_untouched() {
    for finalized in [false, true] {
        let lib = Library::new();
        let dir = stopped(&lib, finalized);
        let before = files(&dir);
        lib.start();
        let id = assert_listed(&lib, &dir);

        let status = lib.recovery().read(&id).unwrap();
        assert_eq!(status.phase, RecoveryPhase::Retained);
        assert!(!status.can_retry && !status.worker_running);
        assert!(status.message.unwrap().contains("audio was kept"));
        assert!(lib.recovery().retry(&id).is_err());

        lib.start();
        assert_eq!(lib.count(), 1, "listed once");
        assert_eq!(files(&dir), before, "finalized: {finalized}");
    }
}

/// The three ways its own speech files can be unusable. The lines confirmed
/// before the end stay with the audio: they are not shown as the transcript of
/// a recording they only cover part of.
#[test]
fn unusable_speech_files_do_not_hide_the_recording() {
    let journal = b"invalid complete record\n".as_slice();
    let line = br#"{"seq":0,"t0_ms":1,"t1_ms":2,"text":"a word","audio_byte_offset":0}"#;
    for (file, bytes) in [
        ("system.stt-coverage.jsonl", journal),
        ("mic.stt-coverage.jsonl", journal),
        ("stt.jsonl", line.as_slice()),
        ("stt.jsonl", b"{broken}\n"),
    ] {
        let lib = Library::new();
        let dir = stopped(&lib, true);
        drop(ReplayWriter::create(&dir, name(&dir), ReplaySource::System, 0).unwrap());
        if file == "stt.jsonl" {
            std::fs::remove_file(dir.join("system.stt16")).unwrap();
        }
        std::fs::write(dir.join(file), bytes).unwrap();
        let before = files(&dir);
        lib.start();
        let id = assert_listed(&lib, &dir);
        assert!(!lib.recovery().read(&id).unwrap().can_retry, "{file}");
        lib.start();
        let mut after = files(&dir);
        after.retain(|name, _| !name.ends_with(".lock") || before.contains_key(name));
        assert_eq!(after, before, "{file}");
    }
}

#[test]
fn notes_written_during_the_recording_are_attached() {
    let lib = Library::new();
    let mut wal = recording(&lib);
    wal.checkpoint_capture(1500, true).unwrap();
    let dir = wal.dir().to_owned();
    let draft = SessionNoteDocument {
        session_id: name(&dir).into(),
        started_at_ms: wal.manifest().started_at_ms as i64,
        note: NoteDocument {
            revision: 0,
            body_md: "synthetic note".into(),
            anchors: vec![],
        },
    };
    drop(wal);
    lib.db().save_session_note(&draft, 1500).unwrap();
    lib.start();
    let id = assert_listed(&lib, &dir);
    assert_eq!(
        lib.db().note_document(&id).unwrap().body_md,
        "synthetic note"
    );
}

#[test]
fn a_listed_recording_is_deleted_like_any_other_meeting() {
    let lib = Library::new();
    let dir = stopped(&lib, true);
    lib.start();
    let id = assert_listed(&lib, &dir);
    lib.db().delete_meeting(&id).unwrap();
    assert!(!dir.exists());
    lib.start();
    assert_eq!(lib.count(), 0);
}

#[test]
fn a_recording_that_is_still_being_finished_is_not_listed() {
    let lib = Library::new();
    let mut wal = recording(&lib);
    wal.checkpoint_capture(1500, true).unwrap();
    let (dir, finisher) = wal.finalize_keeping_lease().unwrap();
    lib.start();
    assert_eq!(lib.count(), 0);
    drop(finisher);
    // One of its speech files is in use instead.
    let speech = ReplayWriter::create(&dir, name(&dir), ReplaySource::Mic, 0).unwrap();
    lib.start();
    assert_eq!(lib.count(), 0);
    drop(speech);
    lib.start();
    assert_listed(&lib, &dir);
}

#[test]
fn an_empty_attempt_is_still_not_a_meeting() {
    let lib = Library::new();
    let mut wal = SessionWal::create(lib.root.path().join("sessions"), 16000, 1).unwrap();
    wal.checkpoint_capture(1500, true).unwrap();
    drop(wal.finalize_keeping_lease().unwrap());
    let marked = stopped(&lib, true);
    std::fs::write(marked.join("no-delivered-audio"), b"").unwrap();
    lib.start();
    assert_eq!(lib.count(), 0);
}

/// An objection made before the crash still discards the recording.
#[test]
fn a_recording_someone_objected_to_is_removed_and_not_listed() {
    let lib = Library::new();
    let dir = stopped(&lib, true);
    std::fs::write(dir.join("discard-on-objection"), b"").unwrap();
    lib.start();
    assert_eq!(lib.count(), 0);
    assert!(!dir.exists());
}

/// Listing a recording gives it the lifetime chosen when it was made. One that
/// is already past it would be deleted by the next sweep, so it is left where
/// it is and not listed: listing must never be what deletes the only copy.
#[test]
fn the_chosen_lifetime_applies_and_a_recording_past_it_is_left_alone() {
    let preflight = |dir: &Path| {
        std::fs::write(
            dir.join("disclosure-preflight.json"),
            br#"{"acknowledged_at_ms":1234,"meeting_days":30}"#,
        )
        .unwrap();
    };
    let lib = Library::new();
    let dir = stopped(&lib, true);
    preflight(&dir);
    lib.start();
    let id = assert_listed(&lib, &dir);
    let deadline = |db: &Db| -> (i64, Option<i64>) {
        db.conn()
            .query_row(
                "SELECT delete_after_ms-started_at_ms,disclosed_at_ms FROM meetings m
                   LEFT JOIN meeting_disclosures d ON d.meeting_id=m.id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(deadline(&lib.db()), (30 * 86_400_000, Some(1234)));
    drop(id);

    let lib = Library::new();
    let dir = stopped(&lib, true);
    preflight(&dir);
    for file in ["manifest.json", "capture-clock.json"] {
        let path = dir.join(file);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["started_at_ms"] = 1_600_000_000_000_u64.into();
        std::fs::write(path, json.to_string()).unwrap();
    }
    let before = files(&dir);
    lib.start();
    assert_eq!(lib.count(), 0);
    assert_eq!(files(&dir), before);
}

/// Once the library knows it, it is encrypted by the hourly pass like a
/// recording that was cut off, and says the same afterwards.
#[test]
fn a_listed_recording_is_encrypted_by_the_hourly_pass() {
    for finalized in [false, true] {
        let lib = Library::new();
        let dir = stopped(&lib, finalized);
        let sweep = || {
            assert!(fotwd::retention::resume_promotions(&mut lib.db(), lib.root.path()).is_empty());
        };
        sweep();
        assert!(!seal::is_sealed(&dir), "nothing could find it again");
        lib.start();
        let id = assert_listed(&lib, &dir);
        let status = lib.recovery().read(&id).unwrap();
        let pcm = std::fs::read(dir.join("system.pcm")).unwrap();
        sweep();
        assert!(seal::is_sealed(&dir), "finalized: {finalized}");
        assert!(!dir.join("system.pcm").exists());
        assert_eq!(lib.recovery().read(&id).unwrap(), status);
        let out = lib.root.path().join("decrypted");
        seal::copy_plain(lib.db().media_key(), &dir, &out).unwrap();
        assert_eq!(std::fs::read(out.join("system.pcm")).unwrap(), pcm);
    }
}
