ALTER TABLE jobs ADD COLUMN selected_count BIGINT CHECK (selected_count >= 0);
