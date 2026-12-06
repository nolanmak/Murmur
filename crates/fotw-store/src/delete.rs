//! "Delete this meeting" — one transaction, then the bytes actually leave the
//! file (docs/REQUIREMENTS.md 9.6).

use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::db::Db;
use crate::error::{Result, StoreError};
use crate::ids::now_ms;

/// What a delete actually removed.
///
/// Returned rather than logged because the UI has to be able to say what it
/// could *not* reach — §9.6 is explicit that text already sent to an STT or
/// LLM provider, and anything already pushed to Notion/Slack/Obsidian, is
/// outside this operation's reach, and that implying otherwise is a lie the
/// product must not tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteOutcome {
    /// The meeting that was deleted.
    pub meeting_id: String,
    /// False if there was no such meeting; the tombstone is still written, so
    /// the operation is idempotent.
    pub existed: bool,
    /// Files and directories unlinked under the data root.
    pub removed_media: Vec<PathBuf>,
    /// Relative paths that were recorded in the database but were not found on
    /// disk. Surfaced rather than swallowed: a missing recording is either a
    /// prior partial delete or a bug, and both deserve a log line.
    pub missing_media: Vec<String>,
}

impl Db {
    /// Whether an explicit deletion prevents automatic restoration of a meeting.
    pub fn meeting_was_deleted(&self, meeting_id: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM tombstones WHERE id=?1 AND kind='meeting')",
            [meeting_id],
            |row| row.get(0),
        )?)
    }
    /// Delete a meeting and everything derived from it.
    ///
    /// # What "delete" has to mean here
    ///
    /// A `DELETE FROM meetings` alone is not deletion. It leaves four things
    /// behind, and this method is the list of them:
    ///
    /// 1. **Child rows**, unless `PRAGMA foreign_keys` is on and every child
    ///    edge cascades. Both are true — see the schema and [`Db::open`].
    /// 2. **The provider's raw response.** `media/<yyyy>/<mm>/<id>/raw-<p>.json.zst`
    ///    contains the *entire* transcript and is the single most commonly
    ///    forgotten artifact. It is unlinked with the rest of the meeting's
    ///    media directory.
    /// 3. **Freed pages.** SQLite marks pages free and reuses them later; the
    ///    old bytes stay in the file until then. `PRAGMA secure_delete` (set
    ///    at open) zeroes them, and `PRAGMA incremental_vacuum` returns them
    ///    to the filesystem.
    /// 4. **The write-ahead log.** Every page image that ever held the
    ///    transcript is still in `db.sqlite3-wal` until a checkpoint. The
    ///    trailing `wal_checkpoint(TRUNCATE)` is what makes the WAL zero-length
    ///    again.
    /// 5. **The FTS5 indexes.** Since migration 0002 the transcript is also
    ///    tokenised into `segments_fts`, and an FTS5 retraction is *logical* by
    ///    default: it appends delete markers, and a delete marker carries the
    ///    term it retracts, so retracting a transcript writes a second copy of
    ///    its words rather than removing the first. Migration 0002 turns
    ///    FTS5's `'secure-delete'` on for all four indexes, which makes the
    ///    retraction rewrite the affected leaf pages instead. Nothing extra
    ///    happens here — but the pages it frees are why steps 3 and 4 have to
    ///    run *after* the delete rather than being a separate maintenance job.
    ///
    /// A tombstone carrying id, kind and timestamp — and nothing else, no
    /// title, no snippet, no path — is written in the same transaction, so a
    /// future sync can tell "deleted" from "never seen".
    ///
    /// # Not yet reachable
    ///
    /// §9.6 also calls for deleting cached exports and cancelling queued
    /// integration runs. Neither subsystem has tables or directories in
    /// migration 0001, so there is nothing here to delete yet; when they land
    /// they belong inside this transaction, not beside it.
    pub fn delete_meeting(&mut self, meeting_id: &str) -> Result<DeleteOutcome> {
        let root = self.path().and_then(Path::parent).map(Path::to_path_buf);
        let outcome = delete_meeting_in(self.conn_mut(), root.as_deref(), meeting_id)?;
        Ok(outcome)
    }
}

/// The engine-level half, split out so it can also be exercised against an
/// unencrypted database (see the tests at the bottom of this file).
pub(crate) fn delete_meeting_in(
    conn: &mut Connection,
    root: Option<&Path>,
    meeting_id: &str,
) -> Result<DeleteOutcome> {
    if meeting_id.is_empty()
        || meeting_id == "."
        || meeting_id == ".."
        || meeting_id.contains(['/', '\\', ':'])
    {
        return Err(StoreError::InvalidArgument(
            "invalid meeting identity".into(),
        ));
    }

    let existed;
    let rel_paths;
    let sessions;
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        rel_paths = media_rel_paths(&tx, meeting_id)?;
        let mut statement =
            tx.prepare("SELECT session_id FROM session_note_links WHERE meeting_id=?1")?;
        let linked = statement
            .query_map([meeting_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        let mut captured: std::collections::BTreeSet<String> = linked.into_iter().collect();
        captured.extend(crate::session_notes::deleted_capture_sessions(
            &tx, meeting_id,
        )?);
        captured.extend(claimed_captures(root, meeting_id)?);
        sessions = captured.into_iter().collect::<Vec<_>>();

        let origin: Option<String> = tx
            .query_row(
                "SELECT origin_device_id FROM meetings WHERE id = ?1",
                params![meeting_id],
                |r| r.get(0),
            )
            .optional()?;
        existed = origin.is_some();

        for session in &sessions {
            let key = crate::session_notes::capture_tombstone_id(session, meeting_id)?;
            tx.execute(
                "INSERT OR IGNORE INTO tombstones(id,kind,deleted_at,origin_device_id,lamport)
                VALUES(?1,'capture_session',?2,?3,0)",
                params![key, now_ms(), origin.as_deref().unwrap_or("unknown")],
            )?;
            tx.execute("DELETE FROM session_notes WHERE session_id=?1", [session])?;
        }

        // Everything else hangs off this by ON DELETE CASCADE. Listing the
        // child tables here instead would be a maintenance trap: a table added
        // in a later migration would be silently missed, whereas a missing
        // cascade is caught by tests/delete.rs.
        tx.execute("DELETE FROM meetings WHERE id = ?1", params![meeting_id])?;
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            [format!("{}{meeting_id}", crate::CAPTURE_REVIEW_PREFIX)],
        )?;
        // The enrichment pass token (#335) is keyed by id in `app_meta`, which
        // no cascade reaches.
        tx.execute(
            "DELETE FROM app_meta WHERE key = ?1",
            params![format!("{}{meeting_id}", crate::repo::ENRICH_PASS_PREFIX)],
        )?;

        // Identity only. If a title or a path ever appears in this statement,
        // the byte-scan acceptance test below is what will catch it.
        tx.execute(
            "INSERT OR REPLACE INTO tombstones (id, kind, deleted_at, origin_device_id, lamport)
             VALUES (?1, 'meeting', ?2, ?3, 0)",
            params![
                meeting_id,
                now_ms(),
                origin.unwrap_or_else(|| "unknown".to_owned())
            ],
        )?;

        tx.commit()?;
    }

    // Remove source paths first. A publisher that already opened a source
    // creates its destination before copying; the following media sweep removes
    // that destination too. A later source open fails.
    let mut removed_media = unlink_captures(root, &sessions)?;
    let (media, missing_media) = unlink_media(root, meeting_id, &rel_paths)?;
    removed_media.extend(media);

    // The FTS5 indexes need no step of their own here: `'secure-delete'` (set
    // in migration 0002) means the triggers above already rewrote the affected
    // leaf pages rather than appending delete markers. `reclaim` is what makes
    // the pages they freed leave the file, which is why it comes last.
    //
    // The alternative — leaving the retraction logical and running
    // `INSERT INTO t(t) VALUES('optimize')` here — also works and is what an
    // earlier draft of this did. It was dropped because `optimize` rewrites the
    // whole index, so deleting one meeting from a 20,000-meeting library would
    // cost time proportional to the library rather than to the meeting.
    reclaim(conn)?;

    Ok(DeleteOutcome {
        meeting_id: meeting_id.to_owned(),
        existed,
        removed_media,
        missing_media,
    })
}

fn unlink_captures(root: Option<&Path>, sessions: &[String]) -> Result<Vec<PathBuf>> {
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let directory = root.join("sessions");
    match std::fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(StoreError::io(
                "inspecting capture storage",
                &directory,
                error,
            ));
        }
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(StoreError::InvalidArgument(
                "capture storage is not an ordinary directory".into(),
            ));
        }
        Ok(_) => {}
    }
    let mut removed = Vec::new();
    for name in sessions
        .iter()
        .flat_map(|session| [session.clone(), format!("{session}.retired")])
    {
        // Every session was validated before the database delete committed.
        let path = directory.join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(StoreError::io("inspecting capture data", &path, error)),
        };
        let result = if metadata.file_type().is_symlink() || !metadata.is_dir() {
            std::fs::remove_file(&path)
        } else {
            std::fs::remove_dir_all(&path)
        };
        if let Err(error) = result {
            if error.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            return Err(StoreError::io("unlinking capture data", &path, error));
        }
        removed.push(path);
    }
    Ok(removed)
}

fn claimed_captures(root: Option<&Path>, meeting: &str) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Identity {
        claim: Option<Claim>,
    }
    #[derive(serde::Deserialize)]
    struct Claim {
        meeting_id: String,
    }
    use std::io::Read;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let directory = root.join("sessions");
    let metadata = match std::fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(StoreError::io(
                "inspecting capture storage",
                &directory,
                error,
            ));
        }
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(StoreError::InvalidArgument(
            "capture storage is not an ordinary directory".into(),
        ));
    }
    let entries = std::fs::read_dir(&directory)
        .map_err(|e| StoreError::io("listing capture storage", &directory, e))?;
    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| StoreError::io("listing capture storage", &directory, e))?;
        let kind = entry
            .file_type()
            .map_err(|e| StoreError::io("inspecting capture entry", entry.path(), e))?;
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let Some(session) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let session = session.strip_suffix(".retired").unwrap_or(&session);
        let path = entry.path().join("manifest.json");
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let identity: Identity = match serde_json::from_reader(file.take(4 * 1024 * 1024)) {
            Ok(identity) => identity,
            Err(_) => continue, // DB aliases still cover damaged current captures.
        };
        if identity
            .claim
            .is_some_and(|claim| claim.meeting_id == meeting)
        {
            crate::session_notes::capture_tombstone_id(session, meeting)?;
            sessions.push(session.to_owned());
        }
    }
    Ok(sessions)
}

/// Zero and release the pages the delete freed, then empty the WAL.
///
/// The checkpoint *before* the vacuum matters: `incremental_vacuum` can only
/// return pages that the main database file knows are free, and after a busy
/// meeting most of those frames are still sitting in the WAL. The checkpoint
/// *after* matters more: the vacuum's own writes — including the zeroed pages
/// `secure_delete` produced — land in the WAL first, so without it the
/// transcript would still be sitting in `db.sqlite3-wal` in plain form.
pub(crate) fn reclaim(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    conn.execute_batch("PRAGMA incremental_vacuum;")?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// Every data-root-relative path this meeting recorded.
fn media_rel_paths(conn: &Connection, meeting_id: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();

    let mut stmt = conn.prepare("SELECT rel_path FROM recordings WHERE meeting_id = ?1")?;
    for row in stmt.query_map(params![meeting_id], |r| r.get::<_, String>(0))? {
        out.push(row?);
    }

    let mut stmt = conn.prepare(
        "SELECT raw_response_rel_path FROM transcripts
         WHERE meeting_id = ?1 AND raw_response_rel_path IS NOT NULL",
    )?;
    for row in stmt.query_map(params![meeting_id], |r| r.get::<_, String>(0))? {
        out.push(row?);
    }

    Ok(out)
}

/// Unlink the meeting's media directory and any stray recorded files.
fn unlink_media(
    root: Option<&Path>,
    meeting_id: &str,
    rel_paths: &[String],
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let mut removed = Vec::new();
    let mut missing = Vec::new();

    let Some(root) = root else {
        // An in-memory library has no media on disk.
        return Ok((removed, missing));
    };

    // Directories first: `media/<yyyy>/<mm>/<meeting_id>/` is the canonical
    // home, and removing it recursively catches artifacts nothing recorded a
    // row for — cached exports, half-written Opus pages, the provider's raw
    // response if its row was lost to a crash.
    for dir in meeting_media_dirs(root, meeting_id) {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::io("unlinking meeting media", &dir, e)),
        }
    }

    // Then anything recorded outside that directory.
    for rel in rel_paths {
        let Some(abs) = resolve_under_root(root, rel) else {
            // §9.7 invariant 5: absolute paths and `..` are forbidden in the
            // database. Refusing to follow one is the difference between a
            // corrupt row and a `remove_dir_all` outside the data root.
            missing.push(rel.clone());
            continue;
        };
        if removed.iter().any(|d| abs.starts_with(d)) {
            continue;
        }
        match std::fs::remove_file(&abs) {
            Ok(()) => removed.push(abs),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(rel.clone()),
            Err(e) => return Err(StoreError::io("unlinking recording", &abs, e)),
        }
    }

    Ok((removed, missing))
}

/// Find `<root>/media/<yyyy>/<mm>/<meeting_id>` without needing a date
/// library: the layout is exactly two levels deep, so a shallow scan is both
/// cheaper and more honest than recomputing the year and month from
/// `started_at_ms` — which would find nothing if the meeting straddled
/// midnight on New Year's Eve in a timezone we no longer know.
fn meeting_media_dirs(root: &Path, meeting_id: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let media = root.join("media");
    let Ok(years) = std::fs::read_dir(&media) else {
        return hits;
    };
    for year in years.flatten() {
        let Ok(months) = std::fs::read_dir(year.path()) else {
            continue;
        };
        for month in months.flatten() {
            let candidate = month.path().join(meeting_id);
            if candidate.is_dir() {
                hits.push(candidate);
            }
        }
    }
    hits
}

/// Join a stored relative path onto the data root, rejecting anything that
/// could escape it.
fn resolve_under_root(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    if rel.is_absolute() {
        return None;
    }
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::Prefix(_) | Component::RootDir
        )
    }) {
        return None;
    }
    Some(root.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::new_id;

    const PHRASE: &str = "zarquon-fizzbin-quantum-hedgehog";

    /// A second needle, and the two reasons it looks the way it does.
    ///
    /// First, [`PHRASE`] is four tokens to the tokenizer, so it never appears
    /// as one contiguous byte run inside an FTS5 index; scanning for it says
    /// nothing about whether the index kept the transcript. This one is a
    /// single token, so it is stored verbatim in `segments_fts_data` for as
    /// long as the index holds it.
    ///
    /// Second, it deliberately shares no prefix with any other word in the
    /// fixture. FTS5 stores terms prefix-compressed against their predecessor
    /// on the page, so `zarquonfizzbinquantumhedgehog` sitting after `zarquon`
    /// is written as "reuse 7 bytes, then `fizzbin…`" and the full token never
    /// appears in the file at all — a byte scan for it would then pass against
    /// an index that had kept every word.
    const TOKEN: &str = "vorpalsnickersnack";
    const RECEIPT_PHRASE: &str = "original-inference-must-also-disappear";

    /// Build an *unencrypted* library, seed it, delete the meeting, and scan
    /// the raw file bytes.
    ///
    /// # Why unencrypted
    ///
    /// §9.6's acceptance test is "grep the DB file for a distinctive phrase
    /// from the transcript — zero hits". Run against a SQLCipher database that
    /// assertion is *vacuous*: the phrase is never in the file in plaintext
    /// even before the delete, so the test would pass against an
    /// implementation that deleted nothing at all. The property actually worth
    /// proving is that `secure_delete` + `incremental_vacuum` +
    /// `wal_checkpoint(TRUNCATE)` remove the bytes, and that is only
    /// observable with the cipher out of the way. `tests/delete.rs` runs the
    /// same scenario encrypted, which is what proves the shipped
    /// configuration.
    fn seed_and_delete(dir: &Path) -> (PathBuf, DeleteOutcome) {
        let path = dir.join("db.sqlite3");
        let mut db = Db::open_plaintext(&path).unwrap();

        let meeting_id = new_id();
        let transcript_id = new_id();
        {
            let c = db.conn();
            c.execute(
                "INSERT INTO meetings (id, title, started_at_ms, tz, state, created_at, updated_at, origin_device_id)
                 VALUES (?1, 'Board sync', 0, 'UTC', 'ready', 0, 0, 'dev-1')",
                params![meeting_id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO transcripts (id, meeting_id, provider, model, created_at, updated_at, origin_device_id)
                 VALUES (?1, ?2, 'deepgram', 'nova-3', 0, 0, 'dev-1')",
                params![transcript_id, meeting_id],
            )
            .unwrap();
            // Enough rows that the transcript spans many pages: a single short
            // row could survive inside one page that never gets freed, and the
            // scan would then be measuring luck.
            let mut stmt = c
                .prepare(
                    "INSERT INTO segments (id, transcript_id, meeting_id, idx, start_ms, end_ms, channel, text)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'mic', ?7)",
                )
                .unwrap();
            for i in 0..400i64 {
                stmt.execute(params![
                    new_id(),
                    transcript_id,
                    meeting_id,
                    i,
                    i * 1000,
                    i * 1000 + 900,
                    format!("segment {i}: {PHRASE} {TOKEN} and more words to fill the page"),
                ])
                .unwrap();
            }
            c.execute("INSERT INTO speech_epochs(id,meeting_id,transcript_id,session_id,source,epoch,from_sample,provider,model,capabilities_json) VALUES('fixture-epoch',?1,?2,'fixture-session','system',0,0,'fixture','fixture','{}')",params![meeting_id,transcript_id]).unwrap();
            let payload =
                serde_json::to_string(&serde_json::json!({"original": RECEIPT_PHRASE.repeat(300)}))
                    .unwrap();
            c.execute("INSERT INTO speech_receipts(id,meeting_id,transcript_id,epoch_id,from_sample,through_sample,payload_json) VALUES('fixture-receipt',?1,?2,'fixture-epoch',0,16000,?3)",params![meeting_id,transcript_id,payload]).unwrap();
        }
        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        // Sanity: both needles really are in the file before the delete, so a
        // zero-hit result afterwards means something.
        for needle in [PHRASE, TOKEN, RECEIPT_PHRASE] {
            assert!(
                file_contains(&path, needle.as_bytes()),
                "fixture is broken: `{needle}` should be in the plaintext file before deletion"
            );
        }
        // And specifically that the single token reached the FTS index, which
        // is the artifact the second assertion in the test below is about.
        assert!(
            fts_data_holds(&db, TOKEN),
            "fixture is broken: the token should be in segments_fts_data before deletion"
        );

        let outcome = db.delete_meeting(&meeting_id).unwrap();
        (path, outcome)
    }

    /// True while the raw bytes of `needle` are sitting in the FTS index's
    /// `%_data` shadow blobs.
    ///
    /// Deliberately a byte scan of the shadow table rather than a `MATCH`: a
    /// query stops returning a retracted row immediately, so `MATCH` would go
    /// quiet long before the words left the file.
    fn fts_data_holds(db: &Db, needle: &str) -> bool {
        db.conn()
            .query_row(
                "SELECT count(*) FROM segments_fts_data WHERE instr(CAST(block AS TEXT), ?1) > 0",
                params![needle],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }

    fn file_contains(path: &Path, needle: &[u8]) -> bool {
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        bytes.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn deleting_a_meeting_removes_the_transcript_bytes_from_the_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let (path, outcome) = seed_and_delete(dir.path());
        assert!(outcome.existed);

        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", path.display()));
            for needle in [PHRASE, TOKEN, RECEIPT_PHRASE] {
                assert!(
                    !file_contains(&p, needle.as_bytes()),
                    "`{needle}` survived deletion in {}",
                    p.display()
                );
            }
        }
    }

    /// The half of §9.6 that migration 0002 made non-vacuous.
    ///
    /// Before there was an FTS index, "no fragment of the transcript survives"
    /// was true because there was nowhere for a fragment to survive. There is
    /// now, and it is a place the source-table scan above cannot see into: an
    /// FTS5 retraction appends *delete markers*, and a delete marker carries
    /// the term it retracts — so a delete that fires every trigger correctly
    /// still leaves two copies of every word in `segments_fts_data` until
    /// something compacts them.
    ///
    /// Split out from the scan above so that a failure names the cause. A
    /// missing `optimize` and a missing trigger both fail the file scan; only
    /// this one distinguishes them.
    #[test]
    fn deleting_a_meeting_compacts_its_words_out_of_the_fts_shadow_tables() {
        let dir = tempfile::TempDir::new().unwrap();
        let (path, outcome) = seed_and_delete(dir.path());
        assert!(outcome.existed);

        // Reopened rather than kept: the point is what is on disk afterwards.
        let db = Db::open_plaintext(&path).unwrap();

        assert!(
            !fts_data_holds(&db, TOKEN),
            "the FTS index still holds the deleted transcript's words; \
             the delete triggers fired but nothing collapsed the delete markers"
        );
        let indexed: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM segments_fts_docsize", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(indexed, 0, "segments_fts still has indexed documents");
    }

    #[test]
    fn a_relative_path_resolves_and_an_escaping_one_does_not() {
        let root = Path::new("/data/root");
        assert_eq!(
            resolve_under_root(root, "media/2026/08/abc/mic.opus.age"),
            Some(root.join("media/2026/08/abc/mic.opus.age"))
        );
        assert_eq!(resolve_under_root(root, "../../etc/passwd"), None);
        assert_eq!(resolve_under_root(root, "/etc/passwd"), None);
    }
}
