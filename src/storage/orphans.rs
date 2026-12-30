use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use crate::config::MemoryCacheLimits;
use crate::db::repos::{self, MetaBlobRef, MetaBlobSource};
use crate::db::{DbContext, DbPool};

use super::StorageError;
use super::blob::{BlobStorage, object_path_in};
use super::metadata::MetadataStore;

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
        let missing = match &reference.source {
            MetaBlobSource::Current => {
                !blob_exists(
                    blobs,
                    cache_buckets.as_deref(),
                    &reference.bucket,
                    &reference.key,
                )
                .await
            }
            MetaBlobSource::Version(version_id) => {
                !version_blob_exists(blobs, &reference.bucket, &reference.key, version_id).await
            }
        };
        if missing {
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

pub async fn delete_orphaned_meta(
    meta: &dyn MetadataStore,
    orphans: &[MetaBlobRef],
) -> Result<u64, StorageError> {
    let total = orphans.len();
    if total > 0 {
        eprintln!("deleting {total} orphaned metadata row(s)...");
    }
    for (index, entry) in orphans.iter().enumerate() {
        let done = index + 1;
        report_progress("deleting", done, total);
        match &entry.source {
            MetaBlobSource::Current => {
                meta.remove_current_object_meta(&entry.bucket, &entry.key)
                    .await?;
            }
            MetaBlobSource::Version(version_id) => {
                meta.delete_object_version_meta(&entry.bucket, &entry.key, version_id)
                    .await?;
            }
        }
    }
    Ok(total as u64)
}

async fn blob_exists(
    blobs: &BlobStorage,
    cache_buckets: Option<&Path>,
    bucket: &str,
    key: &str,
) -> bool {
    if let Some(cache_buckets) = cache_buckets {
        let cache_path = object_path_in(cache_buckets, bucket, key);
        if tokio::fs::try_exists(&cache_path).await.unwrap_or(false) {
            return true;
        }
    }
    tokio::fs::try_exists(blobs.object_path(bucket, key))
        .await
        .unwrap_or(false)
}

async fn version_blob_exists(
    blobs: &BlobStorage,
    bucket: &str,
    key: &str,
    version_id: &str,
) -> bool {
    tokio::fs::try_exists(blobs.version_data_path(bucket, key, version_id))
        .await
        .unwrap_or(false)
}
