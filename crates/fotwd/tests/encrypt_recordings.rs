//! Converting recordings archived before encryption. These are the only copy of
//! a meeting's audio, so every test asks one question: can it still be read?

use std::io::Read as _;
use std::path::{Path, PathBuf};

use fotw_store::{Db, DbKey, NewMeeting, NewRecording};
use fotwd::encrypt_recordings::{Report, run};

struct Library {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: Db,
}

/// More than one 64 KiB age chunk, and different per track.
fn audio(seed: u8) -> Vec<u8> {
    (0..150_000u32).map(|n| (n as u8) ^ seed).collect()
}

impl Library {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let db = Db::open(root.join("db.sqlite3"), &DbKey::from_bytes([7; 32])).unwrap();
        Self {
            _dir: dir,
            root,
            db,
        }
    }

    fn track(&mut self, channel: &str, bytes: &[u8]) -> (String, String) {
        let meeting = self
            .db
            .meetings()
            .create(NewMeeting::new("dev-1", "UTC"))
            .unwrap();
        let rel = format!("media/2026/10/{meeting}/{channel}.opus");
        let path = self.root.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        self.db
            .upsert_recording(
                &meeting,
                &NewRecording {
                    encrypted: false,
                    channel: channel.into(),
                    rel_path: rel.clone(),
                    bytes: bytes.len() as u64,
                    duration_ms: 1_000,
                    sample_rate_hz: 16_000,
                },
            )
            .unwrap();
        (meeting, rel)
    }

    /// `(rel_path, encrypted, bytes, state)` as the library has it now.
    fn row(&self, meeting: &str) -> (String, bool, i64, String) {
        self.db
            .conn()
            .query_row(
                "SELECT rel_path, encrypted, bytes, state FROM recordings WHERE meeting_id = ?1",
                [meeting],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    /// What the app gets when it opens the meeting's track.
    fn read(&self, meeting: &str) -> Vec<u8> {
        let mut out = Vec::new();
        self.db
            .media_key()
            .open(&self.root.join(self.row(meeting).0))
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn apply(&mut self) -> Report {
        let root = self.root.clone();
        run(&mut self.db, &root, true, &mut |_| {}).unwrap()
    }

    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    walk(&entry.path(), out);
                } else {
                    out.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root.join("media"), &mut out);
        out.sort();
        out
    }
}

#[test]
fn a_preview_changes_nothing() {
    let mut lib = Library::new();
    let (meeting, rel) = lib.track("mic", &audio(1));
    let root = lib.root.clone();
    let report = run(&mut lib.db, &root, false, &mut |_| {}).unwrap();
    assert_eq!((report.found, report.encrypted), (1, 0));
    assert_eq!(report.found_bytes, 150_000);
    assert_eq!(lib.row(&meeting).0, rel);
    assert_eq!(lib.files(), ["mic.opus"]);
}

#[test]
fn every_track_reads_the_same_afterwards_and_no_plaintext_stays() {
    let mut lib = Library::new();
    let (one, rel) = lib.track("mic", &audio(1));
    let (two, _) = lib.track("system", &audio(2));
    let report = lib.apply();
    assert_eq!((report.found, report.encrypted), (2, 2));
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!((lib.read(&one), lib.read(&two)), (audio(1), audio(2)));
    let (path, encrypted, bytes, state) = lib.row(&one);
    assert_eq!(
        (path.as_str(), encrypted),
        (format!("{rel}.age").as_str(), true)
    );
    assert_eq!(state, "complete");
    let on_disk = std::fs::metadata(lib.root.join(&path)).unwrap().len();
    assert_eq!(bytes as u64, on_disk, "retention budgets read this");
    assert_eq!(lib.files(), ["mic.opus.age", "system.opus.age"]);
    let again = lib.apply();
    assert_eq!((again.found, again.encrypted), (0, 0));
}

/// A stop between any two steps leaves a readable recording, and the next run
/// finishes the job.
#[test]
fn an_interrupted_run_is_finished_by_the_next_one() {
    let mut lib = Library::new();
    // Stopped while writing, and after publishing but before the row changed.
    let (partial, rel_a) = lib.track("mic", &audio(1));
    std::fs::write(lib.root.join(format!("{rel_a}.age.part")), b"half").unwrap();
    let (published, rel_b) = lib.track("mic", &audio(2));
    std::fs::write(
        lib.root.join(format!("{rel_b}.age")),
        b"from an earlier run",
    )
    .unwrap();
    // Stopped after the row changed but before the original was removed.
    let (indexed, rel_c) = lib.track("mic", &audio(3));
    lib.apply();
    std::fs::write(lib.root.join(&rel_c), audio(3)).unwrap();
    // The row change was lost in a power cut after the original was removed.
    let (rolled_back, rel_d) = lib.track("mic", &audio(4));
    lib.apply();
    lib.db
        .conn()
        .execute(
            "UPDATE recordings SET rel_path = ?1, encrypted = 0 WHERE meeting_id = ?2",
            [&rel_d, &rolled_back],
        )
        .unwrap();
    let report = lib.apply();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    for (meeting, seed) in [(partial, 1), (published, 2), (indexed, 3), (rolled_back, 4)] {
        assert_eq!(lib.read(&meeting), audio(seed), "track {seed}");
        assert!(lib.row(&meeting).1);
    }
    assert_eq!(lib.files(), ["mic.opus.age"; 4]);
}

#[test]
fn a_leftover_that_differs_from_the_encrypted_copy_is_kept_and_reported() {
    let mut lib = Library::new();
    let (meeting, rel) = lib.track("mic", &audio(1));
    lib.apply();
    std::fs::write(lib.root.join(&rel), audio(9)).unwrap();
    let report = lib.apply();
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    assert_eq!(std::fs::read(lib.root.join(&rel)).unwrap(), audio(9));
    assert_eq!(lib.read(&meeting), audio(1));
}

#[test]
fn a_missing_or_unsafe_track_is_reported_and_the_rest_still_convert() {
    let mut lib = Library::new();
    let (gone, rel) = lib.track("mic", &audio(1));
    std::fs::remove_file(lib.root.join(&rel)).unwrap();
    let (outside, _) = lib.track("mic", &audio(2));
    let secret = lib.root.join("not-media.opus");
    std::fs::write(&secret, b"mine").unwrap();
    lib.db
        .conn()
        .execute(
            "UPDATE recordings SET rel_path = 'not-media.opus' WHERE meeting_id = ?1",
            [&outside],
        )
        .unwrap();
    #[cfg(unix)]
    {
        let (_, linked) = lib.track("system", &audio(3));
        std::fs::remove_file(lib.root.join(&linked)).unwrap();
        std::os::unix::fs::symlink(&secret, lib.root.join(&linked)).unwrap();
    }
    let (good, _) = lib.track("mic", &audio(4));
    let report = lib.apply();
    assert_eq!(report.encrypted, 1);
    assert_eq!(report.problems.len(), if cfg!(unix) { 3 } else { 2 });
    assert_eq!(lib.read(&good), audio(4));
    assert_eq!(std::fs::read(&secret).unwrap(), b"mine");
    assert!(!lib.row(&gone).1, "a missing file is not called encrypted");
}

/// Purged rows keep their history; there is nothing on disk to convert.
#[test]
fn a_deleted_recording_is_left_alone() {
    let mut lib = Library::new();
    let (meeting, _) = lib.track("mic", &audio(1));
    lib.db
        .conn()
        .execute("UPDATE recordings SET state = 'deleted'", [])
        .unwrap();
    assert_eq!(lib.apply().found, 0);
    assert_eq!(lib.row(&meeting).3, "deleted");
}

/// The running app could record into, sweep or delete the same files.
#[test]
fn the_command_refuses_while_murmur_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let _murmur = fotwd::instance::InstanceOwner::acquire(&sessions).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_fotwd"))
        .args(["encrypt-recordings", sessions.to_str().unwrap(), "--apply"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("Murmur is running"), "{error}");
    assert!(
        !dir.path().join("db.sqlite3").exists(),
        "refused before opening anything"
    );
}
