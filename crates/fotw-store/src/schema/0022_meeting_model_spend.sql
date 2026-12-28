-- What a meeting's model calls cost on the user's own key, in millionths of a
-- USD, beyond the summary versions that carry their own `cost_micros`: titles,
-- documents, and summary runs that were billed and then not saved. What this
-- device paid, so not part of an export.
CREATE TABLE meeting_model_spend (
  meeting_id TEXT PRIMARY KEY REFERENCES meetings(id) ON DELETE CASCADE,
  cost_micros INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
