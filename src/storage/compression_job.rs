//! Background job that compresses a bucket's existing objects, plus the compression estimator.

use serde::{Deserialize, Serialize};

/// Objects smaller than this are never rewritten: LZ4 framing overhead leaves little to save
/// on tiny payloads, so a rewrite would cost I/O for almost no gain.
pub const MIN_REWRITE_SIZE: i64 = 1024;

/// The job first rewrites current objects, then every stored version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompressionPhase {
    #[default]
    Objects,
    Versions,
}

/// Progress and resume cursor of a bucket's compression job, stored as the job's `detail`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressionState {
    pub phase: CompressionPhase,
    /// Last `(key, version_id)` handled in the current phase; resume continues after it.
    pub cursor_key: Option<String>,
    pub cursor_version: Option<String>,
    pub total_bytes: i64,
    pub compressed: i64,
    /// Incompressible, small, or changed by a concurrent write.
    pub skipped: i64,
    pub failed: i64,
    pub bytes_before: i64,
    pub bytes_after: i64,
}

/// An uncompressed object or version still waiting for the job.
#[derive(Debug, Clone)]
pub struct CompressionCandidate {
    pub key: String,
    /// `None` for a current object, `Some` for a stored version.
    pub version_id: Option<String>,
}

/// Result of rewriting one object or version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressOutcome {
    Compressed { before: u64, after: u64 },
    Skipped,
}

/// Projected effect of compressing a bucket's uncompressed objects, from a random sample.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressionEstimate {
    pub sampled_objects: usize,
    pub sampled_bytes: u64,
    /// Sampled bytes divided by their compressed size (1.0 = incompressible).
    pub ratio: f64,
    pub candidate_objects: i64,
    pub candidate_bytes: i64,
    pub estimated_saved_bytes: i64,
}

impl CompressionEstimate {
    pub fn extrapolate(
        sampled_objects: usize,
        sampled_bytes: u64,
        sampled_stored: u64,
        candidate_objects: i64,
        candidate_bytes: i64,
    ) -> Self {
        let (ratio, saved_fraction) = if sampled_stored == 0 {
            (1.0, 0.0)
        } else {
            (
                sampled_bytes as f64 / sampled_stored as f64,
                1.0 - sampled_stored as f64 / sampled_bytes as f64,
            )
        };
        Self {
            sampled_objects,
            sampled_bytes,
            ratio,
            candidate_objects,
            candidate_bytes,
            estimated_saved_bytes: (candidate_bytes as f64 * saved_fraction.max(0.0)) as i64,
        }
    }
}

use futures::StreamExt;
use tokio::io::AsyncReadExt;

use super::blob::{BlobStorage, TempPathGuard, is_canonical_key};
use super::compression;
use super::object_storage::ObjectStorage;
use super::{ObjectMeta, StorageError, validate_bucket_name};

const ESTIMATE_SAMPLE_OBJECTS: i64 = 256;
const ESTIMATE_BYTES_PER_OBJECT: u64 = 1024 * 1024;
const ESTIMATE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const ESTIMATE_CONCURRENCY: usize = 8;

/// Rows with a non-canonical key (`a//b`, from before such keys were refused) are left alone: they
/// share their file with the canonical key, whose writes neither change this row nor take its lock.
fn is_rewritable(meta: &ObjectMeta) -> bool {
    !meta.is_delete_marker
        && is_canonical_key(&meta.key)
        && meta.compressed_size.is_none()
        && meta.size >= MIN_REWRITE_SIZE as u64
        && !meta.key.ends_with('/')
        && !compression::is_already_compressed(&meta.key)
}

/// Keeps a metadata read only if the row can still be rewritten. A row that is gone or no longer
/// rewritable reads as `None`, so the job skips it.
fn rewritable_or_none(
    read: Result<ObjectMeta, StorageError>,
) -> Result<Option<ObjectMeta>, StorageError> {
    match read {
        Ok(meta) if is_rewritable(&meta) => Ok(Some(meta)),
        Ok(_) | Err(StorageError::NotFound(_) | StorageError::VersionNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether `current` is still the row the job started from. Every write that changes the stored
/// file also changes one of these fields.
fn is_same_object(current: &ObjectMeta, original: &ObjectMeta) -> bool {
    current.etag == original.etag
        && current.last_modified == original.last_modified
        && current.size == original.size
        && current.version_id == original.version_id
}

impl ObjectStorage {
    /// Compresses one current object in place. The key lock covers only the metadata read and the
    /// source open, and then the swap: the compression itself runs unlocked, so writers and bulk
    /// deletes on the key never wait for it. The source stays readable through its open handle
    /// even if the file is replaced meanwhile. The swap re-reads the row under the lock and skips
    /// the rewrite if the object changed or went away.
    pub(super) async fn compress_object_inner(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<CompressOutcome, StorageError> {
        let (meta, source) = {
            let _key_guard = self.key_locks.lock(bucket, key).await;
            let Some(meta) = rewritable_or_none(self.meta.get_object_meta(bucket, key).await)?
            else {
                return Ok(CompressOutcome::Skipped);
            };
            let versioned = self.bucket_is_versioned(bucket).await?;
            let source = self
                .blobs
                .open_object(bucket, key, &meta, versioned)
                .await?;
            (meta, source)
        };
        let final_path = self.blobs.object_write_path(bucket, key);
        let temp = match self
            .blobs
            .compress_to_temp(bucket, self.blobs.write_buckets_dir(), source, meta.size)
            .await
        {
            Ok(Some(temp)) => temp,
            Ok(None) => return Ok(CompressOutcome::Skipped),
            Err(error) => {
                // A read can fail because the object was rewritten or deleted under it. Only a
                // still-unchanged object reports the error.
                let _key_guard = self.key_locks.lock(bucket, key).await;
                let current = rewritable_or_none(self.meta.get_object_meta(bucket, key).await)?;
                return match current {
                    Some(current) if is_same_object(&current, &meta) => Err(error),
                    _ => Ok(CompressOutcome::Skipped),
                };
            }
        };
        // Removes the temp file on every return below, including when this task is cancelled
        // while it waits for the key lock. Disarmed once the file has been published.
        let mut temp_guard = TempPathGuard::new(temp.tmp_path.clone());

        let _key_guard = self.key_locks.lock(bucket, key).await;
        let current = rewritable_or_none(self.meta.get_object_meta(bucket, key).await)?;
        if !current.is_some_and(|current| is_same_object(&current, &meta)) {
            return Ok(CompressOutcome::Skipped);
        }
        // The size is recorded first: until the swap lands, readers accept either file length.
        let recorded = self
            .meta
            .set_object_compressed_size(bucket, key, &meta.etag, temp.stored_size)
            .await;
        if !matches!(recorded, Ok(true)) {
            return recorded.map(|_| CompressOutcome::Skipped);
        }
        BlobStorage::publish_temp_payload(&temp.tmp_path, &final_path).await?;
        temp_guard.disarm();
        self.blobs
            .complete_object_write(bucket, key, &final_path, temp.stored_size)
            .await;
        Ok(CompressOutcome::Compressed {
            before: meta.size,
            after: temp.stored_size,
        })
    }

    /// Compresses one stored version in place; the locking and the swap re-check follow
    /// [`Self::compress_object_inner`].
    pub(super) async fn compress_version_inner(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<CompressOutcome, StorageError> {
        let (meta, source) = {
            let _key_guard = self.key_locks.lock(bucket, key).await;
            let Some(meta) = rewritable_or_none(
                self.meta
                    .get_object_version_meta(bucket, key, version_id)
                    .await,
            )?
            else {
                return Ok(CompressOutcome::Skipped);
            };
            // A null that is still the current object has no version file; the object phase owns it.
            if meta.version_id.is_none() {
                return Ok(CompressOutcome::Skipped);
            }
            let source = self
                .blobs
                .open_version(bucket, key, &meta.version_file_id(), &meta)
                .await?;
            (meta, source)
        };
        let final_path = self
            .blobs
            .version_data_path(bucket, key, &meta.version_file_id());
        let temp = match self
            .blobs
            .compress_to_temp(bucket, &self.blobs.buckets_dir, source, meta.size)
            .await
        {
            Ok(Some(temp)) => temp,
            Ok(None) => return Ok(CompressOutcome::Skipped),
            Err(error) => {
                let _key_guard = self.key_locks.lock(bucket, key).await;
                let current = rewritable_or_none(
                    self.meta
                        .get_object_version_meta(bucket, key, version_id)
                        .await,
                )?;
                return match current {
                    Some(current) if is_same_object(&current, &meta) => Err(error),
                    _ => Ok(CompressOutcome::Skipped),
                };
            }
        };
        let mut temp_guard = TempPathGuard::new(temp.tmp_path.clone());

        let _key_guard = self.key_locks.lock(bucket, key).await;
        let current = rewritable_or_none(
            self.meta
                .get_object_version_meta(bucket, key, version_id)
                .await,
        )?;
        if !current.is_some_and(|current| is_same_object(&current, &meta)) {
            return Ok(CompressOutcome::Skipped);
        }
        let recorded = self
            .meta
            .set_version_compressed_size(bucket, key, version_id, &meta.etag, temp.stored_size)
            .await;
        if !matches!(recorded, Ok(true)) {
            return recorded.map(|_| CompressOutcome::Skipped);
        }
        BlobStorage::publish_temp_payload(&temp.tmp_path, &final_path).await?;
        temp_guard.disarm();
        Ok(CompressOutcome::Compressed {
            before: meta.size,
            after: temp.stored_size,
        })
    }

    /// Projects the savings of compressing the bucket by compressing a random sample.
    pub(super) async fn estimate_compression_impl(
        &self,
        bucket: &str,
    ) -> Result<CompressionEstimate, StorageError> {
        validate_bucket_name(bucket)?;
        let (candidate_objects, candidate_bytes) =
            self.meta.count_compression_candidates(bucket).await?;
        let sample = self
            .meta
            .sample_compression_candidates(bucket, ESTIMATE_SAMPLE_OBJECTS)
            .await?;

        let versioned = self.bucket_is_versioned(bucket).await?;
        let measured: Vec<(u64, u64)> = futures::stream::iter(sample)
            .map(|(key, size)| async move {
                let meta = self.meta.get_object_meta(bucket, &key).await.ok()?;
                let length = size.min(ESTIMATE_BYTES_PER_OBJECT);
                let mut stream = self
                    .blobs
                    .open_object_range(bucket, &key, &meta, 0, length, versioned)
                    .await
                    .ok()?;
                let mut data = Vec::with_capacity(length as usize);
                stream.read_to_end(&mut data).await.ok()?;
                tokio::task::spawn_blocking(move || {
                    let stored = compression::compress_buffered(&data)
                        .map_or(data.len(), |compressed| compressed.len());
                    (data.len() as u64, stored as u64)
                })
                .await
                .ok()
            })
            .buffer_unordered(ESTIMATE_CONCURRENCY)
            .filter_map(|measurement| async move { measurement })
            .collect()
            .await;

        let (mut sampled_objects, mut sampled_bytes, mut sampled_stored) = (0, 0, 0);
        for (plain, stored) in measured {
            if sampled_bytes >= ESTIMATE_MAX_BYTES {
                break;
            }
            sampled_objects += 1;
            sampled_bytes += plain;
            sampled_stored += stored;
        }
        Ok(CompressionEstimate::extrapolate(
            sampled_objects,
            sampled_bytes,
            sampled_stored,
            candidate_objects,
            candidate_bytes,
        ))
    }
}
