-- Versions replaced by a delete marker or a version delete were left without a date, so
-- noncurrent-version expiry never saw them. Their real date is unknown: start the clock now.
-- A version the live object still points at is skipped, whatever its flag says.
UPDATE object_versions
SET noncurrent_since = now()
WHERE is_current = FALSE
  AND noncurrent_since IS NULL
  AND NOT EXISTS (
      SELECT 1
      FROM objects
      WHERE objects.bucket_id = object_versions.bucket_id
        AND objects.key = object_versions.key
        AND objects.version_id = object_versions.version_id
  );
