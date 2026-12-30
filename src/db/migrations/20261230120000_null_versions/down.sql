DROP INDEX IF EXISTS object_versions_bucket_key_order_idx;
ALTER TABLE object_versions DROP CONSTRAINT IF EXISTS object_versions_null_order_check;
ALTER TABLE object_versions DROP COLUMN IF EXISTS null_order;
