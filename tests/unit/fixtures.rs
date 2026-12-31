use maxio::storage::ObjectMeta;

/// Object metadata shared by unit test fixtures. Callers override the fields their test varies.
pub fn object_meta_fixture(key: &str, size: u64) -> ObjectMeta {
    ObjectMeta {
        key: key.to_string(),
        size,
        etag: "\"abc\"".to_string(),
        content_type: "text/plain".to_string(),
        last_modified: "2025-01-01T00:00:00.000Z".to_string(),
        owner_id: "owner".to_string(),
        owner_display_name: "Owner".to_string(),
        acl: None,
        version_id: None,
        is_delete_marker: false,
        checksum_algorithm: None,
        checksum_value: None,
        tags: None,
        part_sizes: None,
        compressed_size: None,
    }
}
