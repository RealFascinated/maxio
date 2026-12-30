mod conditions;
mod copy;
mod delete;
mod get;
mod post;
mod put;
mod tagging;

pub use conditions::{ConditionalResult, check_conditions, etag_matches};
pub use delete::parse_delete_objects_xml;
pub(crate) use delete::{delete_object, delete_objects};
pub use get::{get_object, head_object};
pub use post::post_object;
pub use put::{put_object, side_rows_from_headers};

use crate::error::S3Error;
use crate::storage::StorageError;

/// Maps a storage failure on an object key to its S3 error. `VersionNotFound` is only
/// `NoSuchVersion` when a specific version was requested; otherwise it is an internal error.
fn object_error(error: StorageError, key: &str, version_id: Option<&str>) -> S3Error {
    match (error, version_id) {
        (StorageError::VersionNotFound(_), Some(version_id)) => {
            S3Error::no_such_version(version_id)
        }
        (StorageError::NotFound(_), _) => S3Error::no_such_key(key),
        (StorageError::InvalidKey(msg), _) => S3Error::invalid_argument(&msg),
        (other_error, _) => S3Error::internal(other_error),
    }
}
