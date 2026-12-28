//! Partial local-summary answers, kept until the summary they belong to is
//! saved. The library file is encrypted, and deleting a meeting deletes them.

use rusqlite::{OptionalExtension, params};

use crate::{Db, Result, now_ms};

/// Answers kept for one meeting. A two-hour meeting needs a few dozen; the
/// oldest go first, which costs a repeated call and nothing else.
pub const MAX_SUMMARY_CHECKPOINTS: i64 = 512;

impl Db {
    /// The saved answer for `key`, if this meeting has one.
    pub fn summary_checkpoint(&self, meeting_id: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT response FROM summary_checkpoints WHERE meeting_id = ?1 AND key = ?2",
                params![meeting_id, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Save an answer. Fails if the meeting is gone.
    pub fn put_summary_checkpoint(
        &mut self,
        meeting_id: &str,
        key: &str,
        response: &str,
    ) -> Result<()> {
        let tx = self.conn_mut().transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO summary_checkpoints (meeting_id, key, response, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![meeting_id, key, response, now_ms()],
        )?;
        tx.execute(
            "DELETE FROM summary_checkpoints WHERE meeting_id = ?1 AND key NOT IN (
                 SELECT key FROM summary_checkpoints WHERE meeting_id = ?1
                  ORDER BY created_at DESC, key LIMIT ?2)",
            params![meeting_id, MAX_SUMMARY_CHECKPOINTS],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Drop the answers whose key starts with `prefix`; all of them for `""`.
    pub fn clear_summary_checkpoints(&mut self, meeting_id: &str, prefix: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM summary_checkpoints
              WHERE meeting_id = ?1 AND substr(key, 1, length(?2)) = ?2",
            params![meeting_id, prefix],
        )?;
        Ok(())
    }
}
