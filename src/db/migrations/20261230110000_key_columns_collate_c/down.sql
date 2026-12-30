ALTER TABLE multipart_uploads ALTER COLUMN key TYPE TEXT COLLATE "default";
ALTER TABLE object_versions ALTER COLUMN key TYPE TEXT COLLATE "default";
ALTER TABLE objects ALTER COLUMN key TYPE TEXT COLLATE "default";
