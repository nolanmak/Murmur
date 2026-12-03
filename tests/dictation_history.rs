use murmur::core::Dictation;
use murmur::dictation_history::{History, RETENTION_SECONDS, Store};
use murmur::local_delivery::{CopyBoard, CopyFailure, Failure, copy_transcript};

#[derive(Default)]
struct FakeDisk {
    committed: Option<History>,
    interrupted: Option<History>,
}

impl Store for FakeDisk {
    fn discard_interrupted(&mut self) -> std::io::Result<()> {
        self.interrupted = None;
        Ok(())
    }

    fn load(&self) -> std::io::Result<Option<History>> {
        Ok(self.committed.clone())
    }

    fn save(&mut self, history: &History) -> std::io::Result<()> {
        self.committed = Some(history.clone());
        Ok(())
    }
}

fn complete(core: &mut Dictation, text: &str) -> Option<murmur::core::CompletionEffect> {
    assert!(core.start_manual());
    assert!(core.stop());
    core.complete(core.generation(), Ok(text.into()))
}

#[test]
fn default_and_cancelled_attempts_never_write_history() {
    let mut disk = FakeDisk::default();
    let mut core = Dictation::default();
    let effect = complete(&mut core, "private");
    History::remember(&mut disk, 100, effect.as_ref()).unwrap();
    assert!(disk.committed.is_none());

    disk.save(&History::default()).unwrap();
    assert!(core.start_manual());
    assert!(core.stop());
    let cancelled = core.generation();
    assert!(core.cancel());
    assert!(core.start_manual());
    assert!(core.stop());
    let late = core.complete(cancelled, Ok("cancelled secret".into()));
    History::remember(&mut disk, 101, late.as_ref()).unwrap();
    assert!(disk.committed.as_ref().unwrap().entries().is_empty());
    let active = core.complete(core.generation(), Ok("accepted transcript".into()));
    History::remember(&mut disk, 101, active.as_ref()).unwrap();
    let history = disk.committed.unwrap();
    assert_eq!(history.entries().len(), 1);
    assert_eq!(
        history.select(history.entries()[0].id()),
        Some("accepted transcript")
    );
}

#[test]
fn retention_expires_at_boundary_and_restart_ignores_interrupted_snapshot() {
    let mut disk = FakeDisk::default();
    disk.save(&History::default()).unwrap();
    let mut core = Dictation::default();
    let saved = complete(&mut core, "committed");
    History::remember(&mut disk, 10, saved.as_ref()).unwrap();
    let mut uncommitted = FakeDisk {
        committed: disk.committed.clone(),
        interrupted: None,
    };
    let interrupted = complete(&mut core, "interrupted");
    History::remember(&mut uncommitted, 11, interrupted.as_ref()).unwrap();
    disk.interrupted = uncommitted.committed;

    let history = History::recover(&mut disk, 10 + RETENTION_SECONDS - 1)
        .unwrap()
        .unwrap();
    assert!(disk.interrupted.is_none());
    assert_eq!(history.entries().len(), 1);
    assert_eq!(history.select(history.entries()[0].id()), Some("committed"));
    assert!(
        History::recover(&mut disk, 10 + RETENTION_SECONDS)
            .unwrap()
            .unwrap()
            .entries()
            .is_empty()
    );
    assert!(disk.committed.unwrap().entries().is_empty());
}

#[derive(Default)]
struct Clipboard(String);

impl CopyBoard for Clipboard {
    fn overwrite_with_text(&mut self, text: &str) -> Result<(), CopyFailure> {
        self.0 = text.into();
        Ok(())
    }
}

#[test]
fn stale_target_recovery_copies_only_the_selected_transcript() {
    use murmur::insertion::{Target, allowed};

    let original = Target {
        pid: 100,
        element: 1,
        secure: false,
        editable: true,
    };
    let current = Target {
        pid: 200,
        ..original
    };
    assert!(!allowed(&original, &current, "blocked transcript"));
    let mut disk = FakeDisk::default();
    disk.save(&History::default()).unwrap();
    let mut core = Dictation::default();
    for text in ["blocked transcript", "later transcript"] {
        let effect = complete(&mut core, text);
        History::remember(&mut disk, 100, effect.as_ref()).unwrap();
    }
    let history = disk.committed.unwrap();
    let selected = history.entries()[0].id();
    let mut clipboard = Clipboard::default();
    assert!(history.select("missing").is_none());
    copy_transcript(&mut clipboard, false, history.select(selected).unwrap()).unwrap();
    assert_eq!(clipboard.0, "blocked transcript");
    assert!(
        Failure::TargetChanged
            .recovery_message(false)
            .contains("focus changed")
    );
}

#[cfg(unix)]
#[test]
fn file_history_is_opt_in_private_and_deletable() {
    use murmur::dictation_history::FileHistory;
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    let history = FileHistory::new(root.clone());
    let mut core = Dictation::default();
    let effect = complete(&mut core, "first transcript").unwrap();
    history.record(100, &effect).unwrap();
    assert!(!root.exists());

    history.enable().unwrap();
    history.record(100, &effect).unwrap();
    let effect = complete(&mut core, "second transcript").unwrap();
    history.record(100, &effect).unwrap();
    let snapshot = root.join("history.json");
    assert_eq!(
        fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        fs::read_to_string(&snapshot)
            .unwrap()
            .contains("first transcript")
    );

    fs::write(root.join("pending"), "interrupted data").unwrap();
    let entries = history.read(100).unwrap().unwrap();
    assert!(!root.join("pending").exists());
    assert_eq!(entries.entries().len(), 2);
    let selected = entries.entries()[0].id();
    assert!(history.delete(100, selected).unwrap());
    assert!(
        !fs::read_to_string(&snapshot)
            .unwrap()
            .contains("first transcript")
    );
    assert!(
        history
            .read(100)
            .unwrap()
            .unwrap()
            .select(selected)
            .is_none()
    );
    history.clear(100).unwrap();
    assert!(history.read(100).unwrap().unwrap().entries().is_empty());
    history.disable().unwrap();
    history.record(100, &effect).unwrap();
    assert!(!snapshot.exists());
    assert!(history.read(100).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn cli_requires_plaintext_consent_and_an_explicit_retry_id() {
    use murmur::dictation_history::FileHistory;
    use std::process::Command;

    let home = tempfile::tempdir().unwrap();
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_murmur"))
            .env("HOME", home.path())
            .arg("history")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!command(&["on"]).status.success());
    assert!(command(&["on", "--allow-plaintext"]).status.success());

    let history = FileHistory::new(
        home.path()
            .join("Library/Application Support/Murmur/dictation-history"),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let effect = complete(&mut Dictation::default(), "selected text").unwrap();
    history.record(now, &effect).unwrap();
    let id = history.read(now).unwrap().unwrap().entries()[0]
        .id()
        .to_owned();
    let list = command(&["list"]);
    assert!(list.status.success());
    let list = String::from_utf8(list.stdout).unwrap();
    assert!(list.contains(&id));
    assert!(!list.contains("selected text"));
    for args in [&["retry"][..], &["retry", "unknown"]] {
        let result = command(args);
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
    let retry = command(&["retry", &id]);
    assert!(retry.status.success());
    assert_eq!(retry.stdout, b"selected text");
}
