-- Answers a local model has already given for part of a meeting, so a summary
-- cut short resumes there. `key` is a hash of everything that went into the
-- request; a changed transcript, note, template or model has another key and
-- never finds the old answer. Working data: cleared once the summary is saved,
-- and not part of an export.
CREATE TABLE summary_checkpoints (
  meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  response TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (meeting_id, key)
) STRICT, WITHOUT ROWID;
