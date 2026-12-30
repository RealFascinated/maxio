-- The index held size and compressed_size, so every overwrite that changed size could not be a
-- HOT update and wrote a new entry into every index on objects.
DROP INDEX objects_bucket_stats_idx;
