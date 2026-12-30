-- Tags and ACL a multipart upload was created with, applied to the object when it completes.
ALTER TABLE multipart_uploads ADD COLUMN side_rows JSONB NOT NULL DEFAULT '{}'::jsonb;
