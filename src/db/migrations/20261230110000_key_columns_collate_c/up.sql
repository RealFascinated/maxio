-- Byte-order collation: SQL ordering, prefix ranges and the Rust byte comparisons used for paging must agree.
ALTER TABLE objects ALTER COLUMN key TYPE TEXT COLLATE "C";
ALTER TABLE object_versions ALTER COLUMN key TYPE TEXT COLLATE "C";
ALTER TABLE multipart_uploads ALTER COLUMN key TYPE TEXT COLLATE "C";
