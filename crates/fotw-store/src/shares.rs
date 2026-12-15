//! Share-by-email records (#372 D8, D9): one row per confirmed send, and the
//! ledger of addresses a share was sent to.
//!
//! Device-local, like attendee release: never archived, never read by GitHub
//! export or by release.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Db, Result, StoreError, new_id, now_ms};

/// What a share carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareIncluded {
    /// The "Summary in body" toggle at send.
    pub summary: bool,
    /// Whether the transcript file was attached.
    pub transcript: bool,
    /// Whether the notes file was attached.
    pub notes: bool,
}

/// A share about to be sent.
#[derive(Debug, Clone, Copy)]
pub struct NewShare<'a> {
    /// The meeting shared.
    pub meeting_id: &'a str,
    /// The composer's one-per-opening token.
    pub client_token: &'a str,
    /// Lowercase bare addresses, already validated.
    pub recipients: &'a [String],
    /// The subject sent.
    pub subject: &'a str,
    /// What went in.
    pub included: ShareIncluded,
    /// The summary version the composer last loaded.
    pub summary_id: Option<&'a str>,
}

/// Where a share stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareState {
    /// Handed to the mail transport, no answer yet.
    Sending,
    /// Accepted by the mail provider.
    Sent,
    /// Certainly not sent.
    Failed,
    /// May or may not have been sent.
    Unknown,
}

impl ShareState {
    fn parse(s: &str) -> Self {
        match s {
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            "sending" => Self::Sending,
            _ => Self::Unknown,
        }
    }
}

/// How a send ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareOutcome {
    /// Accepted; the provider's message id when it gave one.
    Sent {
        /// The Gmail message id.
        message_id: Option<String>,
    },
    /// Certainly not sent.
    Failed {
        /// Why, as a code.
        code: String,
    },
    /// May have gone out.
    Unknown {
        /// Why, as a code.
        code: String,
    },
}

/// One stored share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShareRow {
    /// The share id.
    pub id: String,
    /// The meeting shared.
    pub meeting_id: String,
    /// When the send began.
    pub created_ms: i64,
    /// Where it stands.
    pub state: ShareState,
    /// Who it went to.
    pub recipients: Vec<String>,
    /// The subject.
    pub subject: String,
    /// The provider's message id, when sent and known.
    pub gmail_message_id: Option<String>,
    /// Why it failed or is unknown.
    pub error_code: Option<String>,
}

/// What [`Db::begin_share`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareBegin {
    /// A new `sending` row, by id.
    Started(String),
    /// The token was already used for this meeting: that row, unchanged.
    Duplicate(ShareRow),
}

const COLUMNS: &str = "id, meeting_id, created_ms, state, recipients_json, subject, \
                       gmail_message_id, error_code";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ShareRow> {
    let recipients: String = r.get(4)?;
    let state: String = r.get(3)?;
    Ok(ShareRow {
        id: r.get(0)?,
        meeting_id: r.get(1)?,
        created_ms: r.get(2)?,
        state: ShareState::parse(&state),
        recipients: serde_json::from_str(&recipients).unwrap_or_default(),
        subject: r.get(5)?,
        gmail_message_id: r.get(6)?,
        error_code: r.get(7)?,
    })
}

impl Db {
    /// Record a share as `sending`, or return the existing row when this
    /// meeting already used the token.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidArgument`] when the token belongs to another
    /// meeting; SQLite failures.
    pub fn begin_share(&mut self, share: &NewShare<'_>) -> Result<ShareBegin> {
        let tx = self.conn_mut().transaction()?;
        let existing = tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM meeting_shares WHERE client_token = ?1"),
                params![share.client_token],
                row,
            )
            .optional()?;
        if let Some(existing) = existing {
            if existing.meeting_id != share.meeting_id {
                return Err(StoreError::InvalidArgument(
                    "share token belongs to another meeting".into(),
                ));
            }
            return Ok(ShareBegin::Duplicate(existing));
        }
        let id = new_id();
        tx.execute(
            "INSERT INTO meeting_shares (id, meeting_id, client_token, created_ms, state,
                 recipients_json, subject, included_json, summary_id)
             VALUES (?1, ?2, ?3, ?4, 'sending', ?5, ?6, ?7, ?8)",
            params![
                id,
                share.meeting_id,
                share.client_token,
                now_ms(),
                serde_json::to_string(share.recipients).unwrap_or_else(|_| "[]".into()),
                share.subject,
                serde_json::to_string(&share.included).unwrap_or_else(|_| "{}".into()),
                share.summary_id,
            ],
        )?;
        tx.commit()?;
        Ok(ShareBegin::Started(id))
    }

    /// Record how a send ended, only while the row is still `sending`. On
    /// `Sent`, the recipients enter the ledger in the same transaction.
    /// Returns whether the row was updated.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn finish_share(&mut self, id: &str, outcome: &ShareOutcome) -> Result<bool> {
        let (state, message_id, code) = match outcome {
            ShareOutcome::Sent { message_id } => ("sent", message_id.as_deref(), None),
            ShareOutcome::Failed { code } => ("failed", None, Some(code.as_str())),
            ShareOutcome::Unknown { code } => ("unknown", None, Some(code.as_str())),
        };
        let tx = self.conn_mut().transaction()?;
        let changed = tx.execute(
            "UPDATE meeting_shares SET state = ?2, gmail_message_id = ?3, error_code = ?4
              WHERE id = ?1 AND state = 'sending'",
            params![id, state, message_id, code],
        )?;
        if changed == 1 && state == "sent" {
            let recipients: String = tx.query_row(
                "SELECT recipients_json FROM meeting_shares WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            let now = now_ms();
            for address in serde_json::from_str::<Vec<String>>(&recipients).unwrap_or_default() {
                tx.execute(
                    "INSERT INTO share_recipients (address, first_sent_ms, last_sent_ms)
                     VALUES (?1, ?2, ?2)
                     ON CONFLICT(address) DO UPDATE SET last_sent_ms = excluded.last_sent_ms",
                    params![address.to_lowercase(), now],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// The daemon's startup sweep (D9): every `sending` row becomes `unknown`.
    /// Returns how many changed. Must only run in the daemon, never in a CLI
    /// or `fotwd mcp`, which could catch a live send mid-flight.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn sweep_sending_shares(&mut self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE meeting_shares SET state = 'unknown', error_code = 'interrupted'
              WHERE state = 'sending'",
            [],
        )?)
    }

    /// The share a token was used for, if any.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn share_by_token(&self, client_token: &str) -> Result<Option<ShareRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM meeting_shares WHERE client_token = ?1"),
                params![client_token],
                row,
            )
            .optional()?)
    }

    /// A meeting's shares, newest first.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn meeting_shares(&self, meeting_id: &str) -> Result<Vec<ShareRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM meeting_shares WHERE meeting_id = ?1
              ORDER BY created_ms DESC, id DESC"
        ))?;
        let rows = stmt.query_map(params![meeting_id], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Which of `addresses` (compared lowercase) a share was sent to before.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn shared_before(&self, addresses: &[String]) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT 1 FROM share_recipients WHERE address = ?1")?;
        let mut out = HashSet::new();
        for a in addresses {
            let lower = a.to_lowercase();
            if stmt.exists(params![lower])? {
                out.insert(lower);
            }
        }
        Ok(out)
    }

    /// Shared-before addresses containing `query` (case-insensitive), most
    /// recently sent first.
    ///
    /// # Errors
    ///
    /// SQLite failures.
    pub fn recent_share_recipients(&self, query: &str, limit: i64) -> Result<Vec<String>> {
        let pattern = format!(
            "%{}%",
            query
                .to_lowercase()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let mut stmt = self.conn().prepare(
            "SELECT address FROM share_recipients WHERE address LIKE ?1 ESCAPE '\\'
              ORDER BY last_sent_ms DESC, address LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
