CREATE TRIGGER meetings_fts_au AFTER UPDATE ON meetings
WHEN old.title IS NOT new.title OR old.rowid IS NOT new.rowid
BEGIN
  INSERT INTO meetings_fts(meetings_fts, rowid, title) VALUES ('delete', old.rowid, old.title);
  INSERT INTO meetings_fts(rowid, title) VALUES (new.rowid, new.title);
END;
