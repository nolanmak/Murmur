ALTER TABLE meetings ADD COLUMN delete_after_ms INTEGER;

CREATE INDEX meetings_delete_after_idx ON meetings(delete_after_ms)
    WHERE delete_after_ms IS NOT NULL;

CREATE TABLE meeting_disclosures (
    id TEXT PRIMARY KEY NOT NULL,
    meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
    channel TEXT NOT NULL CHECK (channel IN ('calendar', 'chat', 'verbal', 'email', 'acknowledgement')),
    notice TEXT NOT NULL CHECK (length(trim(notice)) > 0),
    actor TEXT NOT NULL CHECK (length(trim(actor)) > 0),
    disclosed_at_ms INTEGER NOT NULL CHECK (disclosed_at_ms >= 0),
    recorded_at_ms INTEGER NOT NULL CHECK (recorded_at_ms >= disclosed_at_ms)
) STRICT;

CREATE INDEX meeting_disclosures_meeting_idx
    ON meeting_disclosures(meeting_id, recorded_at_ms, id);

CREATE TRIGGER meeting_disclosures_no_replace BEFORE INSERT ON meeting_disclosures
WHEN EXISTS (SELECT 1 FROM meeting_disclosures WHERE id = NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'disclosure records are append-only');
END;

CREATE TRIGGER meeting_disclosures_no_update BEFORE UPDATE ON meeting_disclosures
BEGIN
    SELECT RAISE(ABORT, 'disclosure records are append-only');
END;

CREATE TRIGGER meeting_disclosures_no_delete BEFORE DELETE ON meeting_disclosures
WHEN EXISTS (SELECT 1 FROM meetings WHERE id = OLD.meeting_id)
BEGIN
    SELECT RAISE(ABORT, 'disclosure records are append-only');
END;

CREATE TRIGGER meeting_disclosures_mark_disclosed AFTER INSERT ON meeting_disclosures
BEGIN
    UPDATE meetings SET disclosed = 1 WHERE id = NEW.meeting_id AND disclosed = 0;
END;
