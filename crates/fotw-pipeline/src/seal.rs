//! Encrypting what stays of a session after its meeting is archived (#56).
//!
//! A session directory normally goes once its audio is in `media/`. It stays
//! while some speech is still to be transcribed, and then it held the meeting's
//! raw audio and transcript in the clear for as long as that took. [`seal`]
//! encrypts it under the same key as the archive, and [`unseal`] gives the
//! plain files back to whoever retries the transcription.
//!
//! # What makes it safe to stop anywhere
//!
//! `sealed.json` decides which copy counts. While it is there the `.age` files
//! are the session and any plain file is a leftover; without it the plain files
//! are, and any `.age` file is a leftover. It is written only after every
//! encrypted file has been read back and compared, and removed only after every
//! plain file is back on disk.
//!
//! A recording whose process died has no end in its manifest and is never
//! archived, so its folder holds the only copy of its audio. It is sealed the
//! same way once the library knows it; [`copy_plain`] gets the files out.
//!
//! Only sessions recorded by a build that knows about this are sealed
//! ([`Manifest::seal`](crate::wal::Manifest::seal)); older ones stay as they
//! are. Not encrypted: `manifest.json`, `sealed.json` and the lock files, which
//! hold ids, times and sizes.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use fotw_media::MediaKey;

const MARKER: &str = "sealed.json";
const SUFFIX: &str = "age";
const PART: &str = "sealing";

/// Whether `dir` is sealed.
#[must_use]
pub fn is_sealed(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(MARKER)).is_ok_and(|m| m.is_file())
}

/// What [`seal`] was given to keep beside a sealed session.
///
/// # Errors
///
/// The session is not sealed, or the note cannot be read.
pub fn note(dir: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(dir.join(MARKER))?
        .take(64 * 1024)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Encrypt a session in place that is archived, or that never will be because
/// it has no known end. `note` stays readable, so that the
/// session's state can be shown without decrypting it; it must not hold
/// anything that was said.
///
/// `Ok(false)` when there is nothing to do yet: the session is older than
/// sealing, is still to be archived, or something is still using it.
///
/// # Errors
///
/// A file could not be encrypted or did not read back as it was. The plain
/// session is then still whole.
pub fn seal(key: &MediaKey, dir: &Path, note: &[u8]) -> io::Result<bool> {
    let manifest = crate::wal::read_manifest(dir)?;
    if manifest.ended_at_ms.is_some() && manifest.promoted.is_none() {
        return Ok(false);
    }
    encrypt_session(key, dir, note, &manifest)
}

/// [`seal`], for a session its library will never archive although it has an
/// end: one that was only listed as interrupted.
///
/// # Errors
///
/// As [`seal`].
pub fn seal_unarchived(key: &MediaKey, dir: &Path, note: &[u8]) -> io::Result<bool> {
    encrypt_session(key, dir, note, &crate::wal::read_manifest(dir)?)
}

fn encrypt_session(
    key: &MediaKey,
    dir: &Path,
    note: &[u8],
    manifest: &crate::wal::Manifest,
) -> io::Result<bool> {
    if !manifest.seal {
        return Ok(false);
    }
    let Some(owned) = Owned::acquire(dir)? else {
        return Ok(false);
    };
    // Not archived, so only the recorder's released lease shows that it is gone.
    if manifest.promoted.is_none() && owned.capture.is_none() {
        return Ok(false);
    }
    clear_parts(dir)?;
    if !is_sealed(dir) {
        // Left by a run that stopped after giving the plain files back. The
        // session has moved on since, so they must not come back.
        for path in files(dir, true)? {
            std::fs::remove_file(path)?;
        }
        let plain = files(dir, false)?;
        if let Err(error) = plain.iter().try_for_each(|path| encrypt(key, path)) {
            // Nothing points at them, and they take as much room as the audio.
            for path in files(dir, true)? {
                let _ = std::fs::remove_file(path);
            }
            return Err(error);
        }
        publish(&dir.join(MARKER), |out| out.write_all(note))?;
    }
    // Also what a run that stopped here had left to do.
    for path in files(dir, false)? {
        if sealed_name(&path).is_file() {
            std::fs::remove_file(path)?;
        }
    }
    sync_dir(dir)?;
    Ok(true)
}

/// Put a sealed session's plain files back. Does nothing to a plain one.
///
/// # Errors
///
/// `WouldBlock` while something else owns the session. A wrong key or a damaged
/// file; the session is then still sealed.
pub fn unseal(key: &MediaKey, dir: &Path) -> io::Result<()> {
    if !is_sealed(dir) {
        return Ok(());
    }
    let Some(_owned) = Owned::acquire(dir)? else {
        return Err(io::ErrorKind::WouldBlock.into());
    };
    clear_parts(dir)?;
    let sealed = files(dir, true)?;
    for path in &sealed {
        let mut input = key.decrypt(BufReader::new(File::open(path)?))?;
        publish(&path.with_extension(""), |out| {
            io::copy(&mut input, out).map(|_| ())
        })?;
    }
    sync_dir(dir)?;
    std::fs::remove_file(dir.join(MARKER))?;
    sync_dir(dir)?;
    for path in sealed {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Write a sealed session's files, decrypted, into `to`, a new folder. The
/// session itself stays sealed.
///
/// # Errors
///
/// The session is not sealed or is in use, `to` exists, a wrong key or a
/// damaged file. What was written so far is removed.
pub fn copy_plain(key: &MediaKey, dir: &Path, to: &Path) -> io::Result<()> {
    if !is_sealed(dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session is not encrypted",
        ));
    }
    let Some(_owned) = Owned::acquire(dir)? else {
        return Err(io::ErrorKind::WouldBlock.into());
    };
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(to)?;
    let copied = (|| {
        for path in files(dir, true)? {
            let name = path.strip_prefix(dir).map_err(io::Error::other)?;
            let target = to.join(name.with_extension(""));
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut input = key.decrypt(BufReader::new(File::open(&path)?))?;
            publish(&target, |out| io::copy(&mut input, out).map(|_| ()))?;
        }
        std::fs::copy(dir.join("manifest.json"), to.join("manifest.json"))?;
        sync_dir(to)
    })();
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(to);
    }
    copied
}

/// Everything that may write to a session, held so that nothing does.
struct Owned {
    capture: Option<crate::capture_clock::CaptureOwner>,
    _replay: crate::replay::ReplayRetirementGuard,
}

impl Owned {
    fn acquire(dir: &Path) -> io::Result<Option<Self>> {
        let capture = match crate::wal::archive_owner(dir) {
            Ok(owner) => owner,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(crate::replay::idle_guard(dir)?.map(|replay| Self {
            capture,
            _replay: replay,
        }))
    }
}

/// Half-written files of a run that was killed. They can hold plain audio.
fn clear_parts(dir: &Path) -> io::Result<()> {
    walk(dir)?
        .into_iter()
        .filter(|path| extension(path) == Some(PART))
        .try_for_each(std::fs::remove_file)
}

/// The session's own files, sealed or plain, in it and its archive folders.
fn files(dir: &Path, sealed: bool) -> io::Result<Vec<PathBuf>> {
    let mut found = walk(dir)?;
    found.retain(|path| {
        let kept = *path == dir.join("manifest.json") || *path == dir.join(MARKER);
        !kept
            && !matches!(extension(path), Some("lock" | PART))
            && (extension(path) == Some(SUFFIX)) == sealed
    });
    Ok(found)
}

fn extension(path: &Path) -> Option<&str> {
    path.extension().and_then(|e| e.to_str())
}

fn walk(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            if kind.is_dir() {
                folders.push(path);
                continue;
            }
            // A link could lead anywhere, and following it would delete what
            // it leads to.
            if !kind.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the session holds something that is not a file",
                ));
            }
            found.push(path);
        }
    }
    Ok(found)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

fn sealed_name(path: &Path) -> PathBuf {
    with_suffix(path, SUFFIX)
}

/// Encrypt one file beside itself, and read the copy back against it.
fn encrypt(key: &MediaKey, path: &Path) -> io::Result<()> {
    let to = sealed_name(path);
    publish(&to, |out| {
        let mut out = key.encrypt(out)?;
        io::copy(&mut BufReader::new(File::open(path)?), &mut out)?;
        out.finish().map(|_| ())
    })?;
    let copy = key.decrypt(BufReader::new(File::open(&to)?))?;
    if same(copy, BufReader::new(File::open(path)?))? {
        Ok(())
    } else {
        Err(io::Error::other(
            "the encrypted copy does not match the original",
        ))
    }
}

fn same(mut a: impl Read, mut b: impl Read) -> io::Result<bool> {
    let (mut left, mut right) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right[..1])? == 0);
        }
        match b.read_exact(&mut right[..n]) {
            Ok(()) if left[..n] == right[..n] => {}
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

/// Write a whole file, synced, and only then give it its name.
fn publish(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let part = with_suffix(path, PART);
    let written = (|| {
        let mut out = BufWriter::new(File::create(&part)?);
        write(&mut out)?;
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        std::fs::rename(&part, path)?;
        sync_dir(path.parent().unwrap_or(Path::new(".")))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
