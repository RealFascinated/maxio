use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::MemoryCacheLimits;
use crate::db::repos::{self, MetaBlobRef, MetaBlobSource};
use crate::db::{DbContext, DbPool};

use super::StorageError;
use super::blob::{BlobStorage, object_path_in};
use super::object_storage::ObjectStorage;
use super::version_payload_name;

fn report_progress(label: &str, done: usize, total: usize) {
    if !should_report_progress(done, total) {
        return;
    }
    let mut err = io::stderr();
    let _ = write!(err, "\r{label}: {done}/{total}");
    if done == total {
        let _ = writeln!(err);
    } else {
        let _ = err.flush();
    }
}

fn should_report_progress(done: usize, total: usize) -> bool {
    done == 1 || done == total || done.is_multiple_of(1000)
}

/// Lists metadata rows whose payload bytes are missing from disk and cache.
pub async fn scan_orphaned_meta(
    pool: Arc<DbPool>,
    blobs: &BlobStorage,
    cache_dir: Option<&str>,
) -> Result<Vec<MetaBlobRef>, StorageError> {
    let ctx = DbContext::new(pool, None, MemoryCacheLimits::default());
    eprintln!("loading metadata from database...");
    let refs = repos::list_blob_backed_meta(&ctx).await?;
    let total = refs.len();
    eprintln!("checking {total} metadata row(s) on disk...");
    let cache_buckets = cache_dir.map(|dir| Path::new(dir).join("buckets"));

    let mut orphans = Vec::new();
    for (index, reference) in refs.into_iter().enumerate() {
        let done = index + 1;
        report_progress("scanning", done, total);
        let paths = payload_paths(blobs, cache_buckets.as_deref(), &reference);
        if !any_path_may_exist(&paths).await {
            ensure_bucket_directory_exists(blobs, &reference.bucket).await?;
            orphans.push(reference);
        }
    }
    Ok(orphans)
}

/// Fails when a bucket directory is gone or unreadable, which usually means the data disk is not
/// mounted. Every row in such a bucket then looks missing, so the scan must stop before any row
/// is reported for deletion.
async fn ensure_bucket_directory_exists(
    blobs: &BlobStorage,
    bucket: &str,
) -> Result<(), StorageError> {
    // BlobStorage keeps its buckets root private; any object path sits directly under the bucket dir.
    let probe_path = blobs.object_path(bucket, "probe");
    let bucket_dir = probe_path
        .parent()
        .expect("object paths are always nested under the bucket directory");
    match tokio::fs::metadata(bucket_dir).await {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        _ => Err(StorageError::Io(std::io::Error::other(format!(
            "bucket directory {} is missing or unreadable; is the data disk mounted?",
            bucket_dir.display()
        )))),
    }
}

/// Deletes the orphaned rows that are still orphaned. Each row is repaired under its key lock,
/// after it is re-read and its payload is re-checked, so a write or version change since the scan
/// keeps the row. Returns how many rows were deleted.
pub async fn delete_orphaned_meta(
    storage: &ObjectStorage,
    cache_dir: Option<&str>,
    orphans: &[MetaBlobRef],
) -> Result<u64, StorageError> {
    let total = orphans.len();
    if total > 0 {
        eprintln!("deleting up to {total} orphaned metadata row(s)...");
    }
    let cache_buckets = cache_dir.map(|dir| Path::new(dir).join("buckets"));
    let mut removed = 0;
    for (index, reference) in orphans.iter().enumerate() {
        report_progress("deleting", index + 1, total);
        if repair_orphan(storage, cache_buckets.as_deref(), reference).await? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Deletes one orphan if it is still an orphan. Returns whether the row was deleted.
async fn repair_orphan(
    storage: &ObjectStorage,
    cache_buckets: Option<&Path>,
    reference: &MetaBlobRef,
) -> Result<bool, StorageError> {
    let bucket = reference.bucket.as_str();
    let key = reference.key.as_str();
    let _key_guard = storage.key_locks.lock(bucket, key).await;

    let current = match storage.meta.get_object_meta(bucket, key).await {
        Ok(meta) => Some(meta),
        Err(StorageError::NotFound(_)) => None,
        Err(error) => return Err(error),
    };

    let pair_version_id = match &reference.source {
        MetaBlobSource::Current {
            version_id,
            last_modified,
        } => {
            let row_unchanged = current.as_ref().is_some_and(|meta| {
                meta.version_id == *version_id && meta.last_modified == *last_modified
            });
            if !row_unchanged {
                return Ok(false);
            }
            version_id.clone().unwrap_or_else(|| "null".to_string())
        }
        MetaBlobSource::Version {
            version_id,
            last_modified,
        } => {
            // A version promoted to current since the scan is owned by the current row now.
            let is_current = current
                .as_ref()
                .is_some_and(|meta| meta.version_id.as_deref() == Some(version_id.as_str()));
            if is_current {
                return Ok(false);
            }
            let version = match storage
                .meta
                .get_object_version_meta(bucket, key, version_id)
                .await
            {
                Ok(meta) => Some(meta),
                Err(StorageError::NotFound(_) | StorageError::VersionNotFound(_)) => None,
                Err(error) => return Err(error),
            };
            let row_unchanged = version.is_some_and(|meta| {
                meta.version_id.as_deref() == Some(version_id.as_str())
                    && meta.last_modified == *last_modified
            });
            if !row_unchanged {
                return Ok(false);
            }
            version_id.clone()
        }
    };

    if any_path_may_exist(&payload_paths(&storage.blobs, cache_buckets, reference)).await {
        return Ok(false);
    }
    // Checked again here: the disk may have been unmounted since the scan.
    ensure_bucket_directory_exists(&storage.blobs, bucket).await?;
    let deleted = storage
        .meta
        .delete_object_versions_batch(bucket, &[(reference.key.clone(), pair_version_id)])
        .await?;
    Ok(!deleted.is_empty())
}

/// Every path where the bytes of `reference` may live. A current row can be stored as its version
/// file (versioned buckets), its cache file or its flat data file. A version row is stored only as
/// its version file. Folder keys have no version files.
fn payload_paths(
    blobs: &BlobStorage,
    cache_buckets: Option<&Path>,
    reference: &MetaBlobRef,
) -> Vec<PathBuf> {
    let bucket = reference.bucket.as_str();
    let key = reference.key.as_str();
    match &reference.source {
        MetaBlobSource::Current {
            version_id,
            last_modified,
        } => {
            let mut paths = Vec::with_capacity(3);
            if !key.ends_with('/') {
                let name = version_payload_name(version_id.as_deref(), last_modified);
                paths.push(blobs.version_data_path(bucket, key, &name));
            }
            if let Some(cache_buckets) = cache_buckets {
                paths.push(object_path_in(cache_buckets, bucket, key));
            }
            paths.push(blobs.object_path(bucket, key));
            paths
        }
        MetaBlobSource::Version {
            version_id,
            last_modified,
        } => {
            let name = version_payload_name(Some(version_id.as_str()), last_modified);
            vec![blobs.version_data_path(bucket, key, &name)]
        }
    }
}

/// Whether any of `paths` may hold the bytes. Only a definite NotFound counts as absent. Any
/// other I/O error counts as present, because a failed check must never delete metadata.
async fn any_path_may_exist(paths: &[PathBuf]) -> bool {
    for path in paths {
        match tokio::fs::try_exists(path).await {
            Ok(false) => {}
            Ok(true) | Err(_) => return true,
        }
    }
    false
}
