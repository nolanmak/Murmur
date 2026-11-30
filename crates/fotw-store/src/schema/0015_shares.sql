-- Migration 0015 -- Share by email (#372 D8).
--
-- Device-local, like attendee release's tables: never archived, never read by
-- GitHub export, and unrelated to release (a share is a manual email a person
-- addressed and sent; release never reads these tables).

-- One row per confirmed send. The body is not stored.
CREATE TABLE meeting_shares (
  id TEXT PRIMARY KEY,
  meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  -- One per composer opening; a repeat is a double click, never a resend.
  client_token TEXT NOT NULL UNIQUE,
  created_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('sending', 'sent', 'failed', 'unknown')),
  -- Lowercase bare addresses, as a JSON array.
  recipients_json TEXT NOT NULL CHECK(json_valid(recipients_json)),
  subject TEXT NOT NULL,
  -- {"summary":bool,"transcript":bool,"notes":bool}
  included_json TEXT NOT NULL CHECK(json_valid(included_json)),
  -- The summary version the composer last loaded; stored, never validated.
  summary_id TEXT,
  gmail_message_id TEXT,
  error_code TEXT
) STRICT;

CREATE INDEX meeting_shares_meeting_idx ON meeting_shares(meeting_id, created_ms);

-- Every address a share was sent to. Survives meeting deletion: it is what
-- "shared before" suggestions and the new-recipient check read.
CREATE TABLE share_recipients (
  address TEXT PRIMARY KEY CHECK(address = lower(address)),
  first_sent_ms INTEGER NOT NULL,
  last_sent_ms INTEGER NOT NULL
) STRICT;
