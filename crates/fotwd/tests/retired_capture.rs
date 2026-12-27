//! A promoted session's leftover directory is finished work, not a capture to
//! recover. In its own binary because the diagnostic journal is process-wide.
use fotw_pipeline::{promote::RETIRED_SUFFIX, wal::SessionWal};
use fotw_store::{Db, DbKey};
use fotwd::speech_recovery::SavedSpeechRecovery;
use std::{sync::Arc, time::Duration};

#[test]
fn a_retired_directory_is_not_reported_as_needing_reconciliation() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join("sessions");
    let mut wal = SessionWal::create(&sessions, 16000, 1).unwrap();
    wal.write_system(&vec![0.25; 16000]).unwrap();
    wal.checkpoint_capture(1000, true).unwrap();
    let dir = wal.finalize().unwrap();
    // Promotion renames the directory, then removes it; a crash between the
    // two leaves only this.
    let name = dir.file_name().unwrap().to_str().unwrap();
    let retired = dir.with_file_name(format!("{name}{RETIRED_SUFFIX}"));
    std::fs::rename(&dir, &retired).unwrap();

    let journal = fotwd::journal::install(&sessions).unwrap();
    let index = || {
        let key = DbKey::from_bytes([0x5f; 32]);
        SavedSpeechRecovery::with_parts(
            Db::open(root.path().join("db.sqlite3"), &key).unwrap(),
            root.path().to_owned(),
            Arc::new(|_, _| Err("no model in this fixture".into())),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .index_captures()
        .unwrap();
        std::fs::read_to_string(journal).unwrap()
    };
    let diagnostics = index();
    assert!(
        !diagnostics.contains("require further reconciliation"),
        "{diagnostics}"
    );
    assert!(retired.is_dir(), "indexing deletes nothing");

    // An unreadable capture that is not retired still gets the warning.
    std::fs::rename(&retired, sessions.join("not-its-own-name")).unwrap();
    let diagnostics = index();
    assert!(
        diagnostics.contains("require further reconciliation"),
        "{diagnostics}"
    );
}
