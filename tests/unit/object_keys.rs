use maxio::storage::StorageError;
use maxio::storage::blob::{validate_key, validate_new_key};

#[test]
fn validate_new_key_accepts_canonical_keys_and_folder_markers() {
    for key in ["a/b", "a.txt", "g/", "a/b/"] {
        assert!(validate_new_key(key).is_ok(), "{key} should be accepted");
    }
}

#[test]
fn validate_new_key_rejects_empty_and_dot_segments() {
    for key in ["a//b", "g//", "a/./b", "./a/b", "a/b/.", "."] {
        assert!(
            matches!(validate_new_key(key), Err(StorageError::InvalidKey(_))),
            "{key} should be rejected"
        );
    }
}

#[test]
fn validate_key_still_accepts_non_canonical_spellings_for_existing_rows() {
    assert!(validate_key("a//b").is_ok());
    assert!(validate_key("g//").is_ok());
}
