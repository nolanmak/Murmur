//! `fotwd encrypt-recordings`: seal recordings archived before encryption (#56).
//!
//! Each file is the only copy of a meeting's audio, so the order is fixed:
//!
//! 1. encrypt it to `<name>.opus.age.part` and sync that;
//! 2. decrypt the part and compare it with the original;
//! 3. rename the part to `<name>.opus.age`;
//! 4. point the library row at it, synced to disk;
//! 5. only then remove the original.
//!
//! A stop between any two steps leaves the original or a checked copy, and the
//! next run finishes the job. The caller holds the library's
//! [`crate::instance::InstanceOwner`], so no recording, sweep or deletion runs
//! at the same time.
//!
//! Removing a file does not erase it from the disk's free space, a snapshot or
//! an existing backup. Files in `sessions/` are not converted.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use fotw_media::MediaKey;
use fotw_store::Db;
use sha2::{Digest, Sha256};

/// What a run found and did.
#[derive(Debug, Default)]
pub struct Report {
    /// Plaintext recordings on disk before the run.
    pub found: usize,
    /// Their size.
    pub found_bytes: u64,
    /// Recordings now encrypted, counting one whose earlier run was cut short.
    pub encrypted: usize,
    /// `(path, reason)` for each recording left as it was.
    pub problems: Vec<(String, String)>,
}

/// Encrypt every plaintext recording under `data_root`, or with `apply` false
/// only count them. One bad file does not stop the others.
///
/// # Errors
///
/// The library could not be read. Problems with one file are in the report.
pub fn run(
    db: &mut Db,
    data_root: &Path,
    apply: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<Report, String> {
    let mut report = Report::default();
    // The library normally syncs at checkpoints. Here a lost commit would point
    // at an original that is already gone, so every commit has to be durable.
    db.conn()
        .execute_batch("PRAGMA synchronous = FULL")
        .map_err(|e| e.to_string())?;
    let key = db.media_key().clone();

    // Originals an earlier run had no time to remove.
    if apply {
        for (_, rel) in db
            .recordings_by_encryption(true)
            .map_err(|e| e.to_string())?
        {
            if let Some(plain) = rel.strip_suffix(".age")
                && let Err(reason) = remove_leftover(&key, data_root, plain, &rel)
            {
                report.problems.push((plain.to_owned(), reason));
            }
        }
    }

    for (id, rel) in db
        .recordings_by_encryption(false)
        .map_err(|e| e.to_string())?
    {
        report.found += 1;
        let size = std::fs::symlink_metadata(data_root.join(&rel)).map_or(0, |m| m.len());
        report.found_bytes += size;
        if !apply {
            continue;
        }
        progress(&rel);
        match convert(db, &key, data_root, &id, &rel) {
            Ok(()) => report.encrypted += 1,
            Err(reason) => report.problems.push((rel, reason)),
        }
    }
    Ok(report)
}

fn convert(db: &mut Db, key: &MediaKey, root: &Path, id: &str, rel: &str) -> Result<(), String> {
    let from = track_path(root, rel)?;
    let to_rel = format!("{rel}.age");
    let to = root.join(&to_rel);
    match std::fs::symlink_metadata(&from) {
        Ok(meta) if meta.is_file() => seal(key, &from, &to)?,
        Ok(_) => return Err("not a regular file".into()),
        // An earlier run removed the original but lost the row change. The copy
        // was checked before that, so it only has to open now.
        Err(e) if e.kind() == io::ErrorKind::NotFound && to.is_file() => {
            fingerprint(key.open(&to).map_err(text)?).map_err(text)?;
        }
        Err(e) => return Err(text(e)),
    }
    let bytes = std::fs::metadata(&to).map_err(text)?.len();
    let updated = db
        .replace_with_encrypted(id, rel, &to_rel, bytes)
        .map_err(|e| e.to_string())?;
    if !updated {
        let _ = std::fs::remove_file(&to);
        return Err("the library changed while it was being encrypted".into());
    }
    remove(&from)
}

/// Write `to` as the encrypted copy of `from`, visible only once it has been
/// read back and matches.
fn seal(key: &MediaKey, from: &Path, to: &Path) -> Result<(), String> {
    let mut name = to.file_name().unwrap_or_default().to_owned();
    name.push(".part");
    let part = to.with_file_name(name);
    let sealed = (|| {
        let mut input = Fingerprinting::new(File::open(from)?);
        let mut out = key.encrypt(File::create(&part)?)?;
        io::copy(&mut input, &mut out)?;
        out.finish()?.sync_all()?;
        if fingerprint(key.decrypt(File::open(&part)?)?)? != input.finish() {
            return Err(io::Error::other(
                "the encrypted copy does not match the original",
            ));
        }
        std::fs::rename(&part, to)?;
        sync_parent(to)
    })();
    if sealed.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    sealed.map_err(text)
}

fn remove_leftover(key: &MediaKey, root: &Path, plain: &str, sealed: &str) -> Result<(), String> {
    let plain = track_path(root, plain)?;
    match std::fs::symlink_metadata(&plain) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("not a regular file".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(text(e)),
    }
    let copy = fingerprint(key.open(&root.join(sealed)).map_err(text)?).map_err(text)?;
    if copy != fingerprint(File::open(&plain).map_err(text)?).map_err(text)? {
        return Err("differs from its encrypted copy; kept both".into());
    }
    remove(&plain)
}

/// `rel` comes from the library, which an import can write: only a plain
/// `media/…` path is followed.
fn track_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut parts = Path::new(rel).components();
    if parts.next() == Some(Component::Normal("media".as_ref()))
        && parts.all(|part| matches!(part, Component::Normal(_)))
    {
        Ok(root.join(rel))
    } else {
        Err("not in the media folder".into())
    }
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        // An earlier run got this far.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
    .and_then(|()| sync_parent(path))
    .map_err(|e| format!("encrypted, but the original could not be removed: {e}"))
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn text(error: io::Error) -> String {
    error.to_string()
}

type Fingerprint = (u64, [u8; 32]);

/// Length and SHA-256 of what was read, so the copy is compared with the bytes
/// that went into it.
struct Fingerprinting<R> {
    inner: R,
    len: u64,
    hash: Sha256,
}

impl<R: Read> Fingerprinting<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            len: 0,
            hash: Sha256::new(),
        }
    }

    fn finish(self) -> Fingerprint {
        (self.len, self.hash.finalize().into())
    }
}

impl<R: Read> Read for Fingerprinting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.len += n as u64;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

fn fingerprint(input: impl Read) -> io::Result<Fingerprint> {
    let mut input = Fingerprinting::new(input);
    io::copy(&mut input, &mut io::sink().by_ref())?;
    Ok(input.finish())
}
