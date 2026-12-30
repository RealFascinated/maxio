-- Null versions: a noncurrent null version is a 'null' row ordered by when its data was written.
-- Ordering is COALESCE(null_order, version_id), so one expression index serves newest-first lookups.
ALTER TABLE object_versions ADD COLUMN null_order TEXT COLLATE "C";
ALTER TABLE object_versions ADD CONSTRAINT object_versions_null_order_check
  CHECK ((version_id = 'null') = (null_order IS NOT NULL));

-- Repair: a suspended PUT left the old version current while objects holds the null object.
UPDATE object_versions v SET is_current = false, noncurrent_since = COALESCE(v.noncurrent_since, now())
  FROM objects o WHERE o.bucket_id = v.bucket_id AND o.key = v.key
   AND v.is_current AND o.version_id IS DISTINCT FROM v.version_id;
-- Repair: the version objects serves is current, so no expiry rule can delete it.
UPDATE object_versions v SET is_current = true, noncurrent_since = NULL
  FROM objects o WHERE o.bucket_id = v.bucket_id AND o.key = v.key
   AND NOT v.is_delete_marker AND o.version_id = v.version_id
   AND (NOT v.is_current OR v.noncurrent_since IS NOT NULL);

-- Repair: a suspended DELETE left a non-marker current with no objects row; record one null delete
-- marker per key, unless the key already has a current delete marker.
WITH stale AS (
  UPDATE object_versions v SET is_current = false, noncurrent_since = now()
   WHERE v.is_current AND NOT v.is_delete_marker
     AND NOT EXISTS (SELECT 1 FROM objects o WHERE o.bucket_id = v.bucket_id AND o.key = v.key)
  RETURNING v.bucket_id, v.key)
INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified,
  owner_id, owner_display_name, is_delete_marker, is_folder_marker, is_current, null_order)
SELECT DISTINCT ON (s.bucket_id, s.key) s.bucket_id, s.key, 'null', 0, '', '', now(), b.owner_id, b.owner_display_name, true,
  right(s.key, 1) = '/', true,
  lpad((extract(epoch FROM now()) * 1000000)::bigint::text, 16, '0') || '-00000000'
  FROM stale s JOIN buckets b ON b.id = s.bucket_id
 WHERE NOT EXISTS (SELECT 1 FROM object_versions m
   WHERE m.bucket_id = s.bucket_id AND m.key = s.key AND m.is_current AND m.is_delete_marker);

CREATE INDEX object_versions_bucket_key_order_idx ON object_versions
  (bucket_id, key, (COALESCE(null_order, version_id COLLATE "C")));
