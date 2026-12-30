-- Changing an object's etag drops its tag, ACL and checksum rows in the same statement, so a write
-- never keeps the previous object's side rows and needs no separate clear. Fires on every etag
-- assignment, even one that keeps the value: an identical overwrite must still clear them.
CREATE FUNCTION objects_clear_side_rows() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM object_tags WHERE object_id = NEW.id;
    DELETE FROM object_acl_grants WHERE object_id = NEW.id;
    DELETE FROM object_checksums WHERE object_id = NEW.id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER objects_clear_side_rows_on_etag_update
AFTER UPDATE OF etag ON objects
FOR EACH ROW EXECUTE FUNCTION objects_clear_side_rows();
