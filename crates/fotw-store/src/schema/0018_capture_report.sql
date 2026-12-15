-- Final capture health. NULL status means no report was recorded.
ALTER TABLE meetings ADD COLUMN capture_status TEXT;
ALTER TABLE meetings ADD COLUMN capture_detail TEXT;
