-- Which transcript segments each line of a summary cites, as JSON:
-- [{"line": 3, "segments": ["<segments.id>", ...]}, ...]. An empty list is a
-- claim with no citation. NULL means not recorded, which is not the same.
-- JSON because it is only read whole, to draw the summary; never a join target.
ALTER TABLE summaries ADD COLUMN sources TEXT;
