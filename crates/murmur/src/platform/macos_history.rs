//! Local persistence runs off the AppKit thread, including Keychain prompts.
use crate::{
    core::CompletionEffect,
    recovery::{History, Storage},
};
use chacha20poly1305::aead::Generate;
use fotw_secrets::{KeyStore, OsKeyStore, SecretKey, SecretString, SecretsError};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) enum Action {
    Enable,
    Review,
    Disable,
    Record(CompletionEffect),
}

pub(super) enum Reply {
    Enabled,
    Disabled,
    Review(Vec<String>),
}

pub(super) struct Worker {
    path: PathBuf,
    request: mpsc::SyncSender<(u64, Action)>,
    reply: mpsc::Receiver<(u64, Result<Reply, &'static str>)>,
}

impl Worker {
    pub(super) fn start(path: PathBuf) -> Option<Self> {
        let (request, requests) = mpsc::sync_channel(16);
        let (replies, reply) = mpsc::channel();
        let worker_path = path.clone();
        std::thread::Builder::new()
            .name("murmur-history".into())
            .spawn(move || {
                for (generation, action) in requests {
                    if let Some(result) = run(&worker_path, action).transpose() {
                        let _ = replies.send((generation, result));
                    }
                }
            })
            .ok()?;
        Some(Self {
            path,
            request,
            reply,
        })
    }

    pub(super) fn send(&self, generation: u64, action: Action) -> bool {
        self.request.try_send((generation, action)).is_ok()
    }

    pub(super) fn record(&self, generation: u64, text: &str) -> bool {
        match self.path.try_exists() {
            Ok(true) => self.send(
                generation,
                Action::Record(CompletionEffect::Transcript(text.into())),
            ),
            Ok(false) => true,
            Err(_) => false,
        }
    }

    pub(super) fn receive(&self) -> Option<(u64, Result<Reply, &'static str>)> {
        self.reply.try_recv().ok()
    }
}

const UNAVAILABLE: &str = "Local history unavailable · check Keychain and file access";

fn run(path: &Path, action: Action) -> Result<Option<Reply>, &'static str> {
    let enabling = matches!(action, Action::Enable);
    if !enabling
        && !path.try_exists().map_err(|_| UNAVAILABLE)?
        && !path
            .with_extension("pending")
            .try_exists()
            .map_err(|_| UNAVAILABLE)?
    {
        return Ok(match action {
            Action::Review => Some(Reply::Review(Vec::new())),
            Action::Disable => Some(Reply::Disabled),
            _ => None,
        });
    }
    let mut storage = LockedFile::open(path).map_err(|_| UNAVAILABLE)?;
    if matches!(action, Action::Disable) {
        storage.replace(None).map_err(|_| UNAVAILABLE)?;
        return Ok(Some(Reply::Disabled));
    }
    let exists = path.try_exists().map_err(|_| UNAVAILABLE)?;
    if !exists && !enabling {
        return Ok(match action {
            Action::Review => Some(Reply::Review(Vec::new())),
            _ => None,
        });
    }
    let mut history = History::new(storage, key(enabling && !exists)?);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| UNAVAILABLE)?
        .as_secs();
    match action {
        Action::Enable => history.enable(now).map(|()| Some(Reply::Enabled)),
        Action::Review => history
            .entries(now)
            .map(|entries| Some(Reply::Review(entries))),
        Action::Record(effect) => history.record(now, Some(&effect)).map(|()| None),
        Action::Disable => unreachable!("disable does not require the history key"),
    }
    .map_err(|_| UNAVAILABLE)
}

fn key(create: bool) -> Result<[u8; 32], &'static str> {
    let store = OsKeyStore::new().map_err(|_| UNAVAILABLE)?;
    let account = SecretKey::DictationHistoryKey;
    match store.get(account) {
        Ok(secret) => {
            let mut key = [0; 32];
            let hex = secret.expose();
            if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(UNAVAILABLE);
            }
            for (index, byte) in key.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                    .map_err(|_| UNAVAILABLE)?;
            }
            Ok(key)
        }
        Err(SecretsError::NotFound { .. }) if create => {
            let key = <[u8; 32]>::try_generate().map_err(|_| UNAVAILABLE)?;
            let mut encoded = String::with_capacity(64);
            for byte in key {
                use std::fmt::Write as _;
                write!(encoded, "{byte:02x}").map_err(|_| UNAVAILABLE)?;
            }
            store
                .set(account, &SecretString::new(encoded))
                .map_err(|_| UNAVAILABLE)?;
            Ok(key)
        }
        Err(_) => Err(UNAVAILABLE),
    }
}

/// Hold a separate, stable lock across read/modify/rename, even when disabled.
struct LockedFile<'a> {
    path: &'a Path,
    directory: &'a Path,
    staging: PathBuf,
    lock: File,
}

impl Drop for LockedFile<'_> {
    /// Closing the file is not enough: a process started on another thread
    /// holds a copy of it until it runs its own program.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl<'a> LockedFile<'a> {
    fn open(path: &'a Path) -> io::Result<Self> {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(directory)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_extension("lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let staging = path.with_extension("pending");
        remove_if_present(&staging)?;
        Ok(Self {
            path,
            directory,
            staging,
            lock,
        })
    }
}

impl Storage for LockedFile<'_> {
    fn read(&self) -> io::Result<Option<Vec<u8>>> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        let file = match File::open(self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(bytes))
    }

    fn replace(&mut self, bytes: Option<&[u8]>) -> io::Result<()> {
        if let Some(bytes) = bytes {
            let result = (|| {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&self.staging)?;
                file.write_all(bytes)?;
                file.sync_all()?;
                fs::rename(&self.staging, self.path)
            })();
            if result.is_err() {
                let _ = remove_if_present(&self.staging);
                return result;
            }
        } else {
            remove_if_present(self.path)?;
        }
        File::open(self.directory)?.sync_all()
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_discards_interrupted_staging_and_preserves_the_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.enc");
        let mut storage = LockedFile::open(&path).unwrap();
        storage.replace(Some(b"committed ciphertext")).unwrap();
        assert!(LockedFile::open(&path).is_err());
        let staging = storage.staging.clone();
        fs::write(&staging, b"interrupted ciphertext").unwrap();
        drop(storage);

        let mut reopened = LockedFile::open(&path).unwrap();
        assert!(!staging.exists());
        assert_eq!(reopened.read().unwrap().unwrap(), b"committed ciphertext");
        reopened.replace(None).unwrap();
        assert!(reopened.read().unwrap().is_none());
    }
}
