//! Opt-in, transcript-only recovery. No destination is stored with an entry.
use crate::core::CompletionEffect;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const RETENTION_SECONDS: u64 = 24 * 60 * 60;
pub const UNAVAILABLE: &str = "Local transcript history unavailable";
const MAX_ENTRIES: usize = 100;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct History {
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    id: String,
    created_at: u64,
    text: String,
}

impl Entry {
    pub fn id(&self) -> &str {
        &self.id
    }
}

pub trait Store {
    fn discard_interrupted(&mut self) -> io::Result<()>;
    fn load(&self) -> io::Result<Option<History>>;
    fn save(&mut self, history: &History) -> io::Result<()>;
}

impl History {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn select(&self, id: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.text.as_str())
    }

    pub fn recover(store: &mut impl Store, now: u64) -> io::Result<Option<Self>> {
        store.discard_interrupted()?;
        let Some(mut history) = store.load()? else {
            return Ok(None);
        };
        let count = history.entries.len();
        history.entries.retain(|entry| {
            now.checked_sub(entry.created_at)
                .is_some_and(|age| age < RETENTION_SECONDS)
        });
        if history.entries.len() != count {
            store.save(&history)?;
        }
        Ok(Some(history))
    }

    pub fn remember(
        store: &mut impl Store,
        now: u64,
        effect: Option<&CompletionEffect>,
    ) -> io::Result<()> {
        let Some(CompletionEffect::Transcript(text)) = effect else {
            return Ok(());
        };
        let Some(mut history) = Self::recover(store, now)? else {
            return Ok(());
        };
        history.entries.push(Entry {
            id: ulid::Ulid::new().to_string(),
            created_at: now,
            text: text.clone(),
        });
        let excess = history.entries.len().saturating_sub(MAX_ENTRIES);
        history.entries.drain(..excess);
        store.save(&history)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub struct FileHistory {
    root: PathBuf,
}

impl FileHistory {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn for_app() -> Result<Self, String> {
        let settings = crate::speech::Settings::path()?;
        Ok(Self::new(settings.with_file_name("dictation-history")))
    }

    /// The desktop keeps working if history is unavailable. Diagnostics are content-free.
    pub fn open_for_desktop() -> Option<Self> {
        match Self::for_app() {
            Ok(history) => {
                if history.read(now()).is_err() {
                    eprintln!("{UNAVAILABLE}");
                }
                Some(history)
            }
            Err(_) => {
                eprintln!("{UNAVAILABLE}");
                None
            }
        }
    }

    pub fn record_completion(&self, effect: &CompletionEffect) {
        if self.record(now(), effect).is_err() {
            eprintln!("{UNAVAILABLE}");
        }
    }

    pub fn enable(&self) -> io::Result<()> {
        self.with_store(true, |store| {
            store.discard_interrupted()?;
            if store.load()?.is_none() {
                store.save(&History::default())?;
            }
            Ok(())
        })
    }

    pub fn disable(&self) -> io::Result<()> {
        self.with_store(false, |store| {
            store.discard_interrupted()?;
            remove_if_present(&store.root.join("history.json"))?;
            File::open(store.root)?.sync_all()
        })
    }

    pub fn record(&self, now: u64, effect: &CompletionEffect) -> io::Result<()> {
        self.with_store(false, |store| History::remember(store, now, Some(effect)))
    }

    pub fn read(&self, now: u64) -> io::Result<Option<History>> {
        self.with_store(false, |store| History::recover(store, now))
    }

    pub fn delete(&self, now: u64, id: &str) -> io::Result<bool> {
        self.with_store(false, |store| {
            let Some(mut history) = History::recover(store, now)? else {
                return Ok(false);
            };
            let count = history.entries.len();
            history.entries.retain(|entry| entry.id != id);
            if count == history.entries.len() {
                return Ok(false);
            }
            store.save(&history)?;
            Ok(true)
        })
    }

    pub fn clear(&self, now: u64) -> io::Result<()> {
        self.with_store(false, |store| {
            if History::recover(store, now)?.is_some() {
                store.save(&History::default())?;
            }
            Ok(())
        })
    }

    #[cfg(unix)]
    fn with_store<T: Default>(
        &self,
        create: bool,
        action: impl FnOnce(&mut FileStore<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if create {
            fs::create_dir_all(self.root.parent().ok_or(ErrorKind::InvalidInput)?)?;
            match fs::DirBuilder::new().mode(0o700).create(&self.root) {
                Ok(()) => {
                    File::open(self.root.parent().ok_or(ErrorKind::InvalidInput)?)?.sync_all()?
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        match fs::symlink_metadata(&self.root) {
            Ok(metadata) if metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0 => {}
            Ok(_) => return Err(ErrorKind::PermissionDenied.into()),
            Err(error) if !create && error.kind() == ErrorKind::NotFound => return Ok(T::default()),
            Err(error) => return Err(error),
        }
        let lock = private_file(&self.root.join("lock"), false)?;
        lock.lock()?;
        action(&mut FileStore { root: &self.root })
    }

    #[cfg(not(unix))]
    fn with_store<T: Default>(
        &self,
        _create: bool,
        _action: impl FnOnce(&mut FileStore<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        Err(ErrorKind::Unsupported.into())
    }
}

struct FileStore<'a> {
    root: &'a Path,
}

impl Store for FileStore<'_> {
    fn discard_interrupted(&mut self) -> io::Result<()> {
        remove_if_present(&self.root.join("pending"))
    }

    fn load(&self) -> io::Result<Option<History>> {
        match File::open(self.root.join("history.json")) {
            Ok(file) => serde_json::from_reader(file)
                .map(Some)
                .map_err(io::Error::from),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn save(&mut self, history: &History) -> io::Result<()> {
        let pending = self.root.join("pending");
        let file = private_file(&pending, true)?;
        serde_json::to_writer(&file, history)?;
        file.sync_all()?;
        drop(file);
        fs::rename(pending, self.root.join("history.json"))?;
        File::open(self.root)?.sync_all()
    }
}

fn private_file(path: &Path, exclusive: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
