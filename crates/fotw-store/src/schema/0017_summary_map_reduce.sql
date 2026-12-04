-- NULL means the generation path was not recorded.
ALTER TABLE summaries ADD COLUMN map_reduced INTEGER CHECK (map_reduced IN (0, 1));
