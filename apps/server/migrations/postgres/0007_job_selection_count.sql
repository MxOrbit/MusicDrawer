ALTER TABLE jobs ADD COLUMN selected_count BIGINT CHECK (selected_count >= 0);
UPDATE jobs SET selected_count = jsonb_array_length(selection::jsonb -> 'paths')
WHERE selection IS NOT NULL AND selection::jsonb ->> 'mode' = 'paths';
UPDATE jobs SET selected_count = (
    SELECT NULLIF(COUNT(*), 0) FROM job_inventory_inputs i WHERE i.job_id = jobs.id
) WHERE kind = 'refine' AND selected_count IS NULL;
