//! Pre-flight evidence travels with the capture for interrupted-session recovery.

use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub(crate) const OBJECTION: &str = "discard-on-objection";

/// Fence recovery while the recorder still owns the capture.
/// The marker contains no meeting content.
pub(crate) fn mark_objection(dir: &Path) -> io::Result<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(OBJECTION))
    {
        Ok(file) => file.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    std::fs::File::open(dir)?.sync_all()
}

pub(crate) fn remove_capture(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

const PREFLIGHT: &str = "disclosure-preflight.json";

/// Load the disclosure language for an existing library without initializing one.
pub fn kit_for_library(root: &Path) -> crate::consent::DisclosureKit {
    let kit = crate::consent::DisclosureKit::default();
    if root.parent().unwrap_or(root).join("db.sqlite3").is_file()
        && let Ok(db) = crate::open_library(root)
        && let Ok(days) = crate::retention::configured_meeting_days(&db)
    {
        return kit.with_meeting_days(days);
    }
    kit
}

/// The consent assertion and local retention choice frozen before capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preflight {
    /// When the local operator confirmed consent, if they did.
    pub acknowledged_at_ms: Option<i64>,
    /// Explicit whole-meeting lifetime in days.
    pub meeting_days: Option<u32>,
}

impl Preflight {
    pub(crate) fn apply(&self, meeting: &mut fotw_store::NewMeeting) {
        meeting.disclosure_acknowledged_at_ms = self.acknowledged_at_ms;
        meeting.delete_after_ms = self.meeting_days.map(|days| {
            meeting
                .started_at_ms
                .saturating_add(i64::from(days) * 86_400_000)
        });
    }

    pub(crate) fn write(&self, dir: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(PREFLIGHT))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::File::open(dir)?.sync_all()
    }

    pub(crate) fn read(dir: &Path) -> fotw_store::Result<Option<Self>> {
        let path = dir.join(PREFLIGHT);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
                fotw_store::StoreError::InvalidArgument(format!(
                    "invalid recording pre-flight: {error}"
                ))
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(fotw_store::StoreError::Io {
                context: "reading recording pre-flight",
                path,
                source,
            }),
        }
    }
}
