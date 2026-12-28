//! Sealing what stays of an archived session (#56).
//!
//! Each step of a run that was killed is set up on disk by hand, and the next
//! run has to end with every byte the session had.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fotw_media::MediaKey;
use fotw_pipeline::replay::{ReplaySource, ReplayWriter};
use fotw_pipeline::wal::SessionWal;
use fotw_pipeline::{promote, seal};

const NOTE: &[u8] = b"{\"state\":\"waiting\"}";

fn key() -> MediaKey {
    MediaKey::derive(&[7; 32])
}

struct Session {
    root: tempfile::TempDir,
    dir: PathBuf,
    id: String,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

/// An archived session that stays because its speech is not transcribed yet.
fn waiting() -> Session {
    let root = tempfile::tempdir().unwrap();
    let mut wal = SessionWal::create(root.path().join("sessions"), 16_000, 1).unwrap();
    wal.write_system(&[0.25; 32_000]).unwrap();
    let id = wal.manifest().id.clone();
    let dir = wal.finalize().unwrap();
    let mut audio = ReplayWriter::create(&dir, &id, ReplaySource::System, 0).unwrap();
    audio.append(&[321; 32_000]).unwrap();
    drop(audio);
    promote::claim(&dir, "meeting", 1_786_579_200_000).unwrap();
    promote::promote(&key(), &dir, root.path()).unwrap();
    assert!(dir.exists(), "its speech is still pending");
    let files = plain(&dir);
    assert!(files.contains_key(Path::new("system.stt16")));
    Session {
        root,
        dir,
        id,
        files,
    }
}

/// Every file but the ones that say nothing about the meeting.
fn plain(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(top: &Path, dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let extension = path.extension().and_then(|e| e.to_str());
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() {
                walk(top, &path, found);
            } else if extension != Some("lock") && !matches!(name, "manifest.json" | "sealed.json")
            {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path.strip_prefix(top).unwrap().to_owned(), bytes);
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(dir, dir, &mut found);
    found
}

fn age(dir: &Path, name: &Path) -> PathBuf {
    let mut file = dir.join(name).into_os_string();
    file.push(".age");
    file.into()
}

#[test]
fn a_sealed_session_holds_no_plain_audio_and_comes_back_byte_for_byte() {
    let s = waiting();
    assert!(seal::seal(&key(), &s.dir, NOTE).unwrap());
    assert!(seal::is_sealed(&s.dir));
    assert_eq!(seal::note(&s.dir).unwrap(), NOTE);
    let left = plain(&s.dir);
    assert_eq!(left.len(), s.files.len());
    for (name, bytes) in &left {
        assert_eq!(name.extension().unwrap(), "age", "{}", name.display());
        assert!(bytes.starts_with(b"age-encryption.org/v1"));
    }
    // Still the same session to anyone listing it, and not one to archive.
    assert_eq!(fotw_pipeline::wal::read_manifest(&s.dir).unwrap().id, s.id);
    let sessions = s.root.path().join("sessions");
    assert!(promote::pending(&sessions).unwrap().is_empty());

    seal::unseal(&key(), &s.dir).unwrap();
    assert!(!seal::is_sealed(&s.dir));
    assert_eq!(plain(&s.dir), s.files);
    assert_eq!(
        promote::pending(&sessions).unwrap(),
        std::slice::from_ref(&s.dir)
    );
    // Twice is the same as once, either way.
    seal::unseal(&key(), &s.dir).unwrap();
    assert!(seal::seal(&key(), &s.dir, NOTE).unwrap());
    assert!(seal::seal(&key(), &s.dir, NOTE).unwrap());
    seal::unseal(&key(), &s.dir).unwrap();
    assert_eq!(plain(&s.dir), s.files);
}

#[test]
fn a_run_killed_at_any_step_loses_nothing() {
    let name = Path::new("system.stt16");
    let seal_again = |s: &Session| {
        assert!(seal::seal(&key(), &s.dir, NOTE).unwrap());
        assert!(
            plain(&s.dir)
                .keys()
                .all(|n| n.extension().unwrap() == "age")
        );
        seal::unseal(&key(), &s.dir).unwrap();
        assert_eq!(plain(&s.dir), s.files);
    };

    // While encrypting: some copies, half a file, no marker.
    let s = waiting();
    std::fs::write(age(&s.dir, name), b"half").unwrap();
    std::fs::write(s.dir.join("system.stt16.age.sealing"), b"half").unwrap();
    seal_again(&s);

    // After the marker, before the plain files went.
    let s = waiting();
    seal::seal(&key(), &s.dir, NOTE).unwrap();
    std::fs::write(s.dir.join(name), &s.files[name]).unwrap();
    seal_again(&s);

    // While decrypting: one plain file is back and another is half back.
    let s = waiting();
    seal::seal(&key(), &s.dir, NOTE).unwrap();
    std::fs::write(s.dir.join(name), &s.files[name]).unwrap();
    std::fs::write(s.dir.join("mic.opus.sealing"), b"half").unwrap();
    seal::unseal(&key(), &s.dir).unwrap();
    assert_eq!(plain(&s.dir), s.files);

    // After the plain files came back, before the encrypted ones went. The
    // session is written to since, and a file is gone: neither may come back.
    let mut s = waiting();
    seal::seal(&key(), &s.dir, NOTE).unwrap();
    let old = std::fs::read(age(&s.dir, name)).unwrap();
    seal::unseal(&key(), &s.dir).unwrap();
    std::fs::write(age(&s.dir, name), old).unwrap();
    std::fs::write(age(&s.dir, Path::new("gone.json")), b"stale").unwrap();
    let mut audio = ReplayWriter::resume(&s.dir, &s.id, ReplaySource::System).unwrap();
    audio.append(&[99; 1_600]).unwrap();
    drop(audio);
    s.files
        .insert(name.to_owned(), std::fs::read(s.dir.join(name)).unwrap());
    seal_again(&s);
}

#[test]
fn a_session_in_use_unarchived_or_from_an_older_build_is_left_alone() {
    let s = waiting();
    let writer = ReplayWriter::resume(&s.dir, &s.id, ReplaySource::System).unwrap();
    assert!(!seal::seal(&key(), &s.dir, NOTE).unwrap());
    drop(writer);

    let manifest = s.dir.join("manifest.json");
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    for field in ["seal", "promoted"] {
        let mut older = original.clone();
        older.as_object_mut().unwrap().remove(field).unwrap();
        std::fs::write(&manifest, older.to_string()).unwrap();
        assert!(!seal::seal(&key(), &s.dir, NOTE).unwrap(), "{field}");
        assert_eq!(plain(&s.dir), s.files);
    }
}

#[test]
fn a_wrong_key_or_damage_keeps_the_session_sealed() {
    let s = waiting();
    seal::seal(&key(), &s.dir, NOTE).unwrap();
    let sealed = plain(&s.dir);
    assert!(seal::unseal(&MediaKey::derive(&[8; 32]), &s.dir).is_err());
    assert!(seal::is_sealed(&s.dir));
    assert_eq!(plain(&s.dir), sealed);

    let audio = age(&s.dir, Path::new("system.stt16"));
    let mut bytes = std::fs::read(&audio).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&audio, bytes).unwrap();
    assert!(seal::unseal(&key(), &s.dir).is_err());
    assert!(seal::is_sealed(&s.dir));
}

#[cfg(unix)]
#[test]
fn a_link_in_the_session_stops_it_before_anything_is_removed() {
    let s = waiting();
    let outside = s.root.path().join("outside");
    std::fs::write(&outside, b"someone else's").unwrap();
    std::os::unix::fs::symlink(&outside, s.dir.join("notes.txt")).unwrap();
    assert!(seal::seal(&key(), &s.dir, NOTE).is_err());
    assert!(!seal::is_sealed(&s.dir));
    assert_eq!(
        std::fs::read(s.dir.join("system.stt16")).unwrap(),
        s.files[Path::new("system.stt16")]
    );
    assert!(outside.exists());
}
