use crate::db::DbContext;
use crate::db::schema::{buckets, object_versions, objects};
use crate::storage::StorageError;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;

use super::{db_err, format_ts, get_conn};

/// Where a metadata row's bytes are expected. `last_modified` is the row's stored string, which
/// names a null version's payload file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaBlobSource {
    /// The current object row. `version_id` is `None` for an unversioned object or a current null.
    Current {
        version_id: Option<String>,
        last_modified: String,
    },
    /// A noncurrent version row, either a real version or a null.
    Version {
        version_id: String,
        last_modified: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaBlobRef {
    pub bucket: String,
    pub key: String,
    pub source: MetaBlobSource,
}

/// Lists every row that should have payload bytes on disk. Delete markers have none. Folder
/// markers have no payload file, and a current real version is listed once, as the current row.
pub async fn list_blob_backed_meta(ctx: &DbContext) -> Result<Vec<MetaBlobRef>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;

    let current_rows: Vec<(
        String,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
    )> = objects::table
        .inner_join(buckets::table)
        .filter(objects::is_delete_marker.eq(false))
        .select((
            buckets::name,
            objects::key,
            objects::version_id,
            objects::last_modified,
        ))
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    let version_rows: Vec<(String, String, String, chrono::DateTime<chrono::Utc>)> =
        object_versions::table
            .inner_join(buckets::table)
            .filter(object_versions::is_delete_marker.eq(false))
            .filter(object_versions::is_folder_marker.eq(false))
            .filter(object_versions::is_current.eq(false))
            .select((
                buckets::name,
                object_versions::key,
                object_versions::version_id,
                object_versions::last_modified,
            ))
            .load(&mut conn)
            .await
            .map_err(db_err)?;

    let mut refs = Vec::with_capacity(current_rows.len() + version_rows.len());
    refs.extend(
        current_rows
            .into_iter()
            .map(|(bucket, key, version_id, last_modified)| MetaBlobRef {
                bucket,
                key,
                source: MetaBlobSource::Current {
                    version_id,
                    last_modified: format_ts(last_modified),
                },
            }),
    );
    refs.extend(
        version_rows
            .into_iter()
            .map(|(bucket, key, version_id, last_modified)| MetaBlobRef {
                bucket,
                key,
                source: MetaBlobSource::Version {
                    version_id,
                    last_modified: format_ts(last_modified),
                },
            }),
    );
    Ok(refs)
}
