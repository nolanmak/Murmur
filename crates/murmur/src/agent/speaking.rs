//! Whether any Murmur process is speaking through this Mac's speakers.
//!
//! An agent can call the `speak` tool of its own `murmur mcp` during a
//! hands-free conversation. Without this the conversation would hear that
//! speech as the user's next message, and the two could answer each other
//! forever. Every player holds a shared lock on one empty file while it plays;
//! the system drops the lock if the process dies.
use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

pub fn path() -> Result<PathBuf, String> {
    Ok(crate::config::settings_dir()?.join("agent-speaking.lock"))
}

fn open(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Held while audio plays. `None` when the file cannot be locked: speech
/// still plays, and only the hands-free loop loses this protection.
pub fn mark(path: &Path) -> Option<File> {
    let file = open(path).ok()?;
    file.lock_shared().ok()?;
    Some(file)
}

/// Asks, without playing anything, whether some player holds the lock.
pub struct Probe(File);

impl Probe {
    /// # Errors
    /// When the file cannot be opened. Do not listen without a probe.
    pub fn open(path: &Path) -> Result<Self, String> {
        open(path)
            .map(Self)
            .map_err(|_| "Cannot tell whether Murmur is speaking".into())
    }

    pub fn active(&mut self) -> bool {
        match self.0.try_lock() {
            // Released at once, so a player waits microseconds at most.
            Ok(()) => self.0.unlock().is_err(),
            Err(TryLockError::WouldBlock | TryLockError::Error(_)) => true,
        }
    }
}
