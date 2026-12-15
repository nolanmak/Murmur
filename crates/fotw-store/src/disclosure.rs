//! Append-only disclosure evidence and meeting expiry.

use rusqlite::{Connection, params};

use crate::{Db, Result, StoreError, new_id, now_ms};

impl Db {
    /// Append an attestation of notice delivered to participants.
    pub fn record_disclosure(
        &mut self,
        meeting: &str,
        channel: &str,
        notice: &str,
        actor: &str,
        disclosed_at_ms: i64,
    ) -> Result<()> {
        if !matches!(channel, "calendar" | "chat" | "verbal" | "email") {
            return Err(StoreError::InvalidArgument(
                "choose calendar, chat, verbal, or email for the notice channel".into(),
            ));
        }
        let recorded_at_ms = now_ms();
        if notice.trim().is_empty()
            || actor.trim().is_empty()
            || !(0..=recorded_at_ms).contains(&disclosed_at_ms)
        {
            return Err(StoreError::InvalidArgument(
                "supply the notice and who delivered it, with a timestamp at or before now".into(),
            ));
        }
        self.conn().execute(
            "INSERT INTO meeting_disclosures
                (id, meeting_id, channel, notice, actor, disclosed_at_ms, recorded_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                new_id(),
                meeting,
                channel,
                notice,
                actor,
                disclosed_at_ms,
                recorded_at_ms
            ],
        )?;
        Ok(())
    }

    /// Find meetings whose configured lifetime has elapsed.
    pub fn expired_meetings(&self, now_ms: i64) -> Result<Vec<String>> {
        let mut query = self.conn().prepare(
            "SELECT id FROM meetings WHERE delete_after_ms <= ?1 ORDER BY delete_after_ms, id",
        )?;
        Ok(query
            .query_map([now_ms], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

pub(crate) fn record_acknowledgement(
    conn: &Connection,
    meeting: &str,
    actor: &str,
    acknowledged_at_ms: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO meeting_disclosures
            (id, meeting_id, channel, notice, actor, disclosed_at_ms, recorded_at_ms)
         VALUES (?1, ?2, 'acknowledgement', ?3, ?4, ?5, ?5)",
        params![
            new_id(),
            meeting,
            "The recording operator confirmed that everyone agreed to be recorded.",
            actor,
            acknowledged_at_ms,
        ],
    )?;
    Ok(())
}
