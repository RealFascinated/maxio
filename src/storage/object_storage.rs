use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::blob::{
    BlobStorage, publish_part_file, validate_key, validate_upload_id, verify_folder_marker_body,
};
use super::checksum::DeclaredDigests;
use super::lifecycle::{action_cutoff, rule_matches_prefix, rule_prefix};
use super::metadata::{MetadataStore, PutBucketContext};
use super::traits::{ListPage, Storage};
use super::{
    BatchDeleteObject, BucketMeta, ByteStream, ChecksumAlgorithm, CorsRule, DeleteResult,
    LifecycleAction, LifecycleRule, MultipartUploadMeta, ObjectMeta, PartMeta, PutResult,
    StorageError, normalize_object_meta, validate_bucket_name,
};
use crate::db::repos::{BucketLifecycleEntry, ExpiredVersionRef, LifecycleProbe, LifecycleTarget};

const DELETE_BLOB_CONCURRENCY: usize = 32;
const LIFECYCLE_SWEEP_BATCH: i64 = 500;
/// Keys per lock hold when a versioned bucket's lifecycle page is rechecked and deleted.
const LIFECYCLE_VERSIONED_CHUNK: usize = 16;
/// Keys per lock hold when a DeleteObjects batch deletes explicit version ids.
const DELETE_OBJECTS_KEY_CHUNK: usize = 16;
use crate::metrics::MetricsRegistry;

/// Serializes writers of the same object: PUT/delete/version changes and the compression
/// rewrite all swap a payload file and its metadata row, which must not interleave.
/// Keys share a fixed set of stripes, so unrelated keys rarely contend. Collisions only add
/// contention, never deadlock, because `lock_many` takes stripes in order.
pub(super) struct KeyLocks {
    stripes: Vec<tokio::sync::RwLock<()>>,
}

impl KeyLocks {
    const STRIPES: usize = 256;

    fn new() -> Self {
        Self {
            stripes: (0..Self::STRIPES)
                .map(|_| tokio::sync::RwLock::new(()))
                .collect(),
        }
    }

    fn stripe(bucket: &str, key: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bucket.hash(&mut hasher);
        key.hash(&mut hasher);
        hasher.finish() as usize % Self::STRIPES
    }

    /// Exclusive guard for the key's stripe.
    pub(super) async fn lock(
        &self,
        bucket: &str,
        key: &str,
    ) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.stripes[Self::stripe(bucket, key)].write().await
    }

    /// Shared guard for the key's stripe; shared holders never wait on each other.
    pub(super) async fn read(
        &self,
        bucket: &str,
        key: &str,
    ) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.stripes[Self::stripe(bucket, key)].read().await
    }

    /// Locks every key's stripe in ascending order, so concurrent callers cannot deadlock.
    async fn lock_many<'a>(
        &self,
        bucket: &str,
        keys: impl Iterator<Item = &'a str>,
    ) -> Vec<tokio::sync::RwLockWriteGuard<'_, ()>> {
        let mut indexes: Vec<usize> = keys.map(|key| Self::stripe(bucket, key)).collect();
        indexes.sort_unstable();
        indexes.dedup();
        let mut guards = Vec::with_capacity(indexes.len());
        for index in indexes {
            guards.push(self.stripes[index].write().await);
        }
        guards
    }
}

/// Builds a DeleteObjects reply in request order from the outcome of each distinct
/// (key, version id) pair. The last entry for a pair takes the outcome itself; earlier repeats
/// get a copy, so every entry for one pair reports the same result.
fn batch_reply(
    objects: &[BatchDeleteObject],
    mut results: HashMap<(String, Option<String>), Result<DeleteResult, StorageError>>,
) -> Vec<(BatchDeleteObject, Result<DeleteResult, StorageError>)> {
    let mut last_positions: HashMap<(&str, Option<&str>), usize> = HashMap::new();
    for (position, object) in objects.iter().enumerate() {
        last_positions.insert(
            (object.key.as_str(), object.version_id.as_deref()),
            position,
        );
    }
    objects
        .iter()
        .enumerate()
        .map(|(position, object)| {
            let identity = (object.key.clone(), object.version_id.clone());
            let is_last_entry =
                last_positions[&(object.key.as_str(), object.version_id.as_deref())] == position;
            let outcome = if is_last_entry {
                results.remove(&identity)
            } else {
                results.get(&identity).map(copy_outcome)
            };
            let outcome = outcome.unwrap_or_else(|| {
                Ok(DeleteResult {
                    version_id: object.version_id.clone(),
                    is_delete_marker: false,
                })
            });
            (object.clone(), outcome)
        })
        .collect()
}

/// Copies a batch outcome for a repeated entry. `StorageError` cannot be cloned, so a repeated
/// failure carries the original message instead of its error variant.
fn copy_outcome(
    outcome: &Result<DeleteResult, StorageError>,
) -> Result<DeleteResult, StorageError> {
    match outcome {
        Ok(result) => Ok(DeleteResult {
            version_id: result.version_id.clone(),
            is_delete_marker: result.is_delete_marker,
        }),
        Err(error) => Err(StorageError::Io(std::io::Error::other(error.to_string()))),
    }
}

pub struct ObjectStorage {
    pub(super) blobs: BlobStorage,
    pub(super) meta: Arc<dyn MetadataStore>,
    pub(super) key_locks: KeyLocks,
    /// Keyed by upload id. UploadPart takes it shared; Complete and Abort take it exclusive, so a
    /// part's file and row are never seen apart by them. Kept separate from `key_locks` because
    /// Complete also takes a key lock.
    upload_locks: Arc<KeyLocks>,
    /// Keyed by upload id and part number. Serializes swaps of the same part, so two re-uploads of
    /// one part cannot interleave their file and row writes.
    part_locks: Arc<KeyLocks>,
    metrics: Option<Arc<MetricsRegistry>>,
}

impl ObjectStorage {
    pub fn new(blobs: BlobStorage, meta: Arc<dyn MetadataStore>) -> Self {
        Self {
            blobs,
            meta,
            key_locks: KeyLocks::new(),
            upload_locks: Arc::new(KeyLocks::new()),
            part_locks: Arc::new(KeyLocks::new()),
            metrics: None,
        }
    }

    pub fn with_metrics(mut self, metrics: Arc<MetricsRegistry>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    #[inline]
    fn record(&self, op: &str, elapsed: std::time::Duration, bytes: u64) {
        if let Some(ref m) = self.metrics {
            m.record_storage_op(op, elapsed, bytes);
        }
    }

    async fn bucket_owner(&self, bucket: &str) -> Result<(String, String), StorageError> {
        let prep = self.meta.fetch_put_bucket_context(bucket).await?;
        Ok((prep.owner_id, prep.owner_display_name))
    }

    fn now_ts() -> String {
        chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    async fn publish_written_payload(
        &self,
        bucket: &str,
        key: &str,
        written: &super::blob::WrittenPayload,
        size: u64,
    ) -> Result<(), StorageError> {
        let started = crate::perf::start();
        BlobStorage::publish_temp_payload(&written.tmp_path, &written.final_path).await?;
        if let Some(ref m) = self.metrics {
            m.record_drive_write_op();
        }
        self.blobs
            .complete_object_write(bucket, key, &written.final_path, size)
            .await?;
        crate::perf::done_detail("storage_publish_object", started, bucket);
        Ok(())
    }

    async fn finalize_written_object(
        &self,
        bucket: &str,
        key: &str,
        mut object_meta: ObjectMeta,
        written: super::blob::WrittenPayload,
        versioned: bool,
        put_ctx: Option<&PutBucketContext>,
    ) -> Result<PutResult, StorageError> {
        let _key_guard = self.key_locks.lock(bucket, key).await;
        self.publish_written_payload(
            bucket,
            key,
            &written,
            written.compressed_size.unwrap_or(written.size),
        )
        .await?;
        if let Err(e) = self.meta.upsert_object(bucket, &object_meta, put_ctx).await {
            let _ = BlobStorage::remove_published_payload(&written.final_path).await;
            return Err(e);
        }

        if versioned {
            self.meta.insert_version(bucket, &object_meta).await?;
            self.blobs
                .archive_version(
                    bucket,
                    key,
                    object_meta.version_id.as_ref().unwrap(),
                    &written.final_path,
                )
                .await?;
        }

        Ok(PutResult {
            size: written.size,
            etag: object_meta.etag.clone(),
            last_modified: object_meta.last_modified.clone(),
            version_id: object_meta.version_id.take(),
            checksum_algorithm: written.checksum_algorithm,
            checksum_value: written.checksum_value,
        })
    }

    async fn sync_current_blobs_after_version_change(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<(), StorageError> {
        match self.meta.get_object_meta(bucket, key).await {
            Ok(meta) => {
                if meta.is_delete_marker {
                    self.blobs.unlink_object(bucket, key).await?;
                } else if let Some(ref version_id) = meta.version_id {
                    self.blobs
                        .restore_current_from_version(bucket, key, version_id)
                        .await?;
                }
            }
            Err(StorageError::NotFound(_)) => {
                self.blobs.unlink_object(bucket, key).await?;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

// Private async helpers extracted from trait impl methods so timing wrappers
// in the trait impl can delegate to them from an inherent impl block.
impl ObjectStorage {
    async fn put_object_inner(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        content_length: Option<u64>,
        declared: &DeclaredDigests,
    ) -> Result<PutResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;

        if key.ends_with('/') {
            verify_folder_marker_body(body, checksum, declared).await?;
            let prep = self.meta.fetch_put_bucket_context(bucket).await?;
            self.blobs.write_folder_marker(bucket, key).await?;
            let etag = "\"d41d8cd98f00b204e9800998ecf8427e\"".to_string();
            let mut meta = ObjectMeta {
                key: key.to_string(),
                size: 0,
                etag: etag.clone(),
                content_type: "application/x-directory".to_string(),
                last_modified: Self::now_ts(),
                owner_id: prep.owner_id.clone(),
                owner_display_name: prep.owner_display_name.clone(),
                acl: None,
                version_id: None,
                is_delete_marker: false,
                checksum_algorithm: None,
                checksum_value: None,
                tags: None,
                part_sizes: None,
                compressed_size: None,
            };
            normalize_object_meta(&mut meta, &prep.owner_id, &prep.owner_display_name);
            self.meta.upsert_object(bucket, &meta, Some(&prep)).await?;
            return Ok(PutResult {
                size: 0,
                etag,
                last_modified: Self::now_ts(),
                version_id: None,
                checksum_algorithm: None,
                checksum_value: None,
            });
        }

        let prep = self.meta.fetch_put_bucket_context(bucket).await?;
        let version_id = if prep.versioning {
            Some(BlobStorage::generate_version_id())
        } else {
            None
        };

        let written = self
            .blobs
            .write_flat_object_temp(
                bucket,
                key,
                body,
                checksum,
                content_length,
                prep.compression.for_key(key),
                declared,
            )
            .await?;

        let mut object_meta = ObjectMeta {
            key: key.to_string(),
            size: written.size,
            etag: written.etag.clone(),
            content_type: content_type.to_string(),
            last_modified: Self::now_ts(),
            owner_id: prep.owner_id.clone(),
            owner_display_name: prep.owner_display_name.clone(),
            acl: None,
            version_id: version_id.clone(),
            is_delete_marker: false,
            checksum_algorithm: written.checksum_algorithm,
            checksum_value: written.checksum_value.clone(),
            tags: None,
            part_sizes: None,
            compressed_size: written.compressed_size,
        };
        let owner_id = object_meta.owner_id.clone();
        let owner_name = object_meta.owner_display_name.clone();
        normalize_object_meta(&mut object_meta, &owner_id, &owner_name);

        self.finalize_written_object(
            bucket,
            key,
            object_meta,
            written,
            prep.versioning,
            Some(&prep),
        )
        .await
    }

    async fn delete_object_inner(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<DeleteResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let _key_guard = self.key_locks.lock(bucket, key).await;
        self.delete_object_locked(bucket, key).await
    }

    /// Deletes one key for a caller that already holds its key lock, so batch paths can lock a
    /// page once, recheck it, then delete.
    async fn delete_object_locked(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<DeleteResult, StorageError> {
        let versioned = matches!(
            self.meta.get_versioning_state(bucket).await?,
            crate::storage::VersioningState::Enabled
        );
        if versioned {
            let version_id = BlobStorage::generate_version_id();
            let (owner_id, owner_name) = self.bucket_owner(bucket).await?;
            let marker = ObjectMeta {
                key: key.to_string(),
                size: 0,
                etag: String::new(),
                content_type: String::new(),
                last_modified: Self::now_ts(),
                owner_id,
                owner_display_name: owner_name,
                acl: None,
                version_id: Some(version_id.clone()),
                is_delete_marker: true,
                checksum_algorithm: None,
                checksum_value: None,
                tags: None,
                part_sizes: None,
                compressed_size: None,
            };
            self.meta.insert_version(bucket, &marker).await?;
            self.meta.delete_object_meta(bucket, key).await?;
            self.blobs.unlink_object(bucket, key).await?;
            return Ok(DeleteResult {
                version_id: Some(version_id),
                is_delete_marker: true,
            });
        }

        let (meta_result, blob_result) = tokio::join!(
            self.meta.delete_object_meta(bucket, key),
            self.blobs.unlink_object(bucket, key),
        );
        meta_result?;
        blob_result?;
        Ok(DeleteResult {
            version_id: None,
            is_delete_marker: false,
        })
    }

    async fn delete_objects_batch_inner(
        &self,
        bucket: &str,
        objects: &[BatchDeleteObject],
    ) -> Result<Vec<(BatchDeleteObject, Result<DeleteResult, StorageError>)>, StorageError> {
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        validate_bucket_name(bucket)?;
        for obj in objects {
            validate_key(&obj.key)?;
        }
        let prep = self.meta.fetch_put_bucket_context(bucket).await?;
        let (version_objects, marker_objects): (Vec<_>, Vec<_>) = objects
            .iter()
            .cloned()
            .partition(|obj| obj.version_id.is_some());

        if !prep.versioning && version_objects.is_empty() {
            let _key_guards = self
                .key_locks
                .lock_many(bucket, objects.iter().map(|object| object.key.as_str()))
                .await;
            return self
                .delete_objects_batch_locked(bucket, false, objects)
                .await;
        }

        let mut results: HashMap<(String, Option<String>), Result<DeleteResult, StorageError>> =
            HashMap::new();
        // Explicit version ids address object_versions rows in any versioning state, so they take
        // the version path even when versioning is suspended or never enabled. Keys are locked one
        // chunk at a time, and every entry of a key stays in that key's chunk.
        let mut version_keys: Vec<&str> = version_objects
            .iter()
            .map(|object| object.key.as_str())
            .collect();
        version_keys.sort_unstable();
        version_keys.dedup();
        for key_chunk in version_keys.chunks(DELETE_OBJECTS_KEY_CHUNK) {
            let chunk_objects: Vec<BatchDeleteObject> = version_objects
                .iter()
                .filter(|object| key_chunk.binary_search(&object.key.as_str()).is_ok())
                .cloned()
                .collect();
            let _key_guards = self
                .key_locks
                .lock_many(bucket, key_chunk.iter().copied())
                .await;
            for (object, outcome) in self
                .delete_objects_batch_locked(bucket, prep.versioning, &chunk_objects)
                .await?
            {
                results.insert((object.key, object.version_id), outcome);
            }
        }

        // Marker deletes lock one key at a time, so a batch never holds other writers' keys. A key
        // repeated in the batch gets one marker, which every one of its entries reports.
        let mut marker_keys: Vec<&str> = marker_objects
            .iter()
            .map(|object| object.key.as_str())
            .collect();
        marker_keys.sort_unstable();
        marker_keys.dedup();
        for key in marker_keys {
            let _key_guard = self.key_locks.lock(bucket, key).await;
            let outcome = self.delete_object_locked(bucket, key).await;
            results.insert((key.to_string(), None), outcome);
        }

        Ok(batch_reply(objects, results))
    }

    /// Batch delete for a caller that already holds the key locks of every object in `objects`.
    /// `versioning` is the bucket's versioning state, read by the caller under those locks.
    async fn delete_objects_batch_locked(
        &self,
        bucket: &str,
        versioning: bool,
        objects: &[BatchDeleteObject],
    ) -> Result<Vec<(BatchDeleteObject, Result<DeleteResult, StorageError>)>, StorageError> {
        let mut results: HashMap<(String, Option<String>), Result<DeleteResult, StorageError>> =
            HashMap::new();

        // Explicit version ids address object_versions rows in any versioning state, so they
        // take the version path even when versioning is suspended or never enabled.
        if versioning || objects.iter().any(|obj| obj.version_id.is_some()) {
            let mut version_pairs = Vec::new();
            let mut null_keys = Vec::new();
            let mut marker_keys = Vec::new();

            for obj in objects {
                match obj.version_id.as_deref() {
                    Some("null") => null_keys.push(obj.key.clone()),
                    Some(vid) => version_pairs.push((obj.key.clone(), vid.to_string())),
                    None => marker_keys.push(obj.key.clone()),
                }
            }
            null_keys.sort();
            null_keys.dedup();
            marker_keys.sort();
            marker_keys.dedup();

            if !version_pairs.is_empty() || !null_keys.is_empty() {
                if !version_pairs.is_empty() {
                    let deleted = self
                        .meta
                        .delete_object_versions_batch(bucket, &version_pairs)
                        .await?;
                    let deleted_set: HashSet<(String, String)> = deleted
                        .iter()
                        .map(|deleted| (deleted.key.clone(), deleted.version_id.clone()))
                        .collect();

                    let mut current_keys = HashSet::new();
                    let unlink_pairs: Vec<(String, String)> = deleted
                        .iter()
                        .map(|deleted| (deleted.key.clone(), deleted.version_id.clone()))
                        .collect();
                    self.blobs
                        .unlink_version_blobs_batch(bucket, &unlink_pairs, DELETE_BLOB_CONCURRENCY)
                        .await?;
                    for deleted in &deleted {
                        let (key, vid) = (&deleted.key, &deleted.version_id);
                        if deleted.current_changed {
                            current_keys.insert(key.clone());
                        }
                        results.insert(
                            (key.clone(), Some(vid.clone())),
                            Ok(DeleteResult {
                                version_id: Some(vid.clone()),
                                is_delete_marker: false,
                            }),
                        );
                    }
                    for key in current_keys {
                        self.sync_current_blobs_after_version_change(bucket, &key)
                            .await?;
                    }

                    for (key, vid) in &version_pairs {
                        if !deleted_set.contains(&(key.clone(), vid.clone())) {
                            results.insert(
                                (key.clone(), Some(vid.clone())),
                                Err(StorageError::VersionNotFound(vid.clone())),
                            );
                        }
                    }
                }

                for key in &null_keys {
                    let outcome = self.delete_null_version_locked(bucket, key).await;
                    results.insert((key.clone(), Some("null".to_string())), outcome);
                }
            }

            for key in marker_keys {
                let outcome = self.delete_object_locked(bucket, &key).await;
                results.insert((key.clone(), None), outcome);
            }
        } else {
            let keys: Vec<String> = objects.iter().map(|o| o.key.clone()).collect();
            let deleted = self.meta.delete_objects_by_keys(bucket, &keys).await?;
            let deleted_set: HashSet<String> = deleted.into_iter().collect();
            let to_unlink: Vec<String> = deleted_set.iter().cloned().collect();
            self.blobs
                .unlink_objects_batch(bucket, &to_unlink, DELETE_BLOB_CONCURRENCY)
                .await?;

            for obj in objects {
                let existed = deleted_set.contains(&obj.key);
                let outcome = if existed {
                    Ok(DeleteResult {
                        version_id: None,
                        is_delete_marker: false,
                    })
                } else {
                    Ok(DeleteResult {
                        version_id: None,
                        is_delete_marker: false,
                    })
                };
                results.insert((obj.key.clone(), obj.version_id.clone()), outcome);
            }
        }

        Ok(batch_reply(objects, results))
    }

    /// Removes the null version of `key` the way an unversioned delete does. Callers must hold the
    /// key lock. A current object with a real version id is left untouched: S3 removes only the
    /// null version here, and that is not the current object.
    async fn delete_null_version_locked(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<DeleteResult, StorageError> {
        let meta = match self.meta.get_object_meta(bucket, key).await {
            Ok(meta) => meta,
            Err(StorageError::NotFound(_)) => {
                return Ok(DeleteResult {
                    version_id: None,
                    is_delete_marker: false,
                });
            }
            Err(e) => return Err(e),
        };
        if meta
            .version_id
            .as_deref()
            .is_some_and(|version_id| version_id != "null")
        {
            return Ok(DeleteResult {
                version_id: None,
                is_delete_marker: false,
            });
        }
        self.meta.remove_current_object_meta(bucket, key).await?;
        self.blobs.unlink_object(bucket, key).await?;
        self.sync_current_blobs_after_version_change(bucket, key)
            .await?;
        Ok(DeleteResult {
            version_id: meta.version_id,
            is_delete_marker: meta.is_delete_marker,
        })
    }

    async fn upload_part_inner(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        declared: &DeclaredDigests,
    ) -> Result<PartMeta, StorageError> {
        validate_bucket_name(bucket)?;
        validate_upload_id(upload_id)?;
        if part_number == 0 || part_number > 10_000 {
            return Err(StorageError::InvalidKey(
                "part number must be 1..=10000".into(),
            ));
        }

        let upload = self.meta.get_multipart_upload(upload_id).await?;
        if upload.bucket != bucket {
            return Err(StorageError::UploadNotFound(upload_id.to_string()));
        }

        let staged = self
            .blobs
            .stage_part(bucket, body, checksum, declared)
            .await?;
        let part = PartMeta {
            part_number,
            etag: staged.etag.clone(),
            size: staged.size,
            last_modified: Self::now_ts(),
            checksum_algorithm: staged.checksum_algorithm,
            checksum_value: staged.checksum_value.clone(),
        };

        let part_path = self.blobs.part_path(bucket, upload_id, part_number);
        let backup_path = self.blobs.new_temp_path(bucket);
        let meta = Arc::clone(&self.meta);
        let upload_locks = Arc::clone(&self.upload_locks);
        let part_locks = Arc::clone(&self.part_locks);
        let bucket_owned = bucket.to_string();
        let upload_id_owned = upload_id.to_string();
        let part_key = format!("{upload_id}/{part_number}");
        let committed_part = part.clone();
        // Runs in its own task so a dropped request cannot stop the swap between the rename and
        // the row write.
        tokio::spawn(async move {
            let _upload_guard = upload_locks.read(&bucket_owned, &upload_id_owned).await;
            let _part_guard = part_locks.lock(&bucket_owned, &part_key).await;
            meta.get_multipart_upload(&upload_id_owned).await?;
            let published = publish_part_file(part_path, backup_path, staged).await?;
            meta.upsert_part(&upload_id_owned, &committed_part).await?;
            published.commit();
            Ok::<(), StorageError>(())
        })
        .await
        .map_err(|error| StorageError::Io(std::io::Error::other(error)))??;

        Ok(part)
    }

    async fn complete_multipart_upload_inner(
        &self,
        bucket: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<PutResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_upload_id(upload_id)?;
        if parts.is_empty() {
            return Err(StorageError::InvalidKey(
                "at least one part is required to complete upload".into(),
            ));
        }

        let _upload_guard = self.upload_locks.lock(bucket, upload_id).await;
        let (upload_meta, listed_parts) = self.meta.load_multipart_session(upload_id).await?;
        if upload_meta.bucket != bucket {
            return Err(StorageError::UploadNotFound(upload_id.to_string()));
        }

        let all_parts: HashMap<u32, PartMeta> = listed_parts
            .into_iter()
            .map(|p| (p.part_number, p))
            .collect();

        let mut selected = Vec::with_capacity(parts.len());
        for (idx, (part_number, requested_etag)) in parts.iter().enumerate() {
            let meta = all_parts
                .get(part_number)
                .cloned()
                .ok_or_else(|| StorageError::InvalidKey(format!("missing part {}", part_number)))?;
            if meta.etag != *requested_etag {
                return Err(StorageError::InvalidKey(format!(
                    "etag mismatch for part {}",
                    part_number
                )));
            }
            if idx + 1 < parts.len() && meta.size < 5 * 1024 * 1024 {
                return Err(StorageError::InvalidKey("part too small".into()));
            }
            selected.push(meta);
        }

        let prep = self.meta.fetch_put_bucket_context(bucket).await?;
        let version_id = if prep.versioning {
            Some(BlobStorage::generate_version_id())
        } else {
            None
        };

        let mut written = self
            .blobs
            .assemble_multipart_temp(
                bucket,
                &upload_meta.key,
                upload_id,
                &selected,
                prep.compression.for_key(&upload_meta.key),
            )
            .await?;

        let (checksum_algorithm, checksum_value) =
            if let Some(algo) = upload_meta.checksum_algorithm {
                let part_values: Vec<String> = selected
                    .iter()
                    .filter_map(|p| p.checksum_value.clone())
                    .collect();
                (Some(algo), algo.composite_multipart(&part_values))
            } else {
                (None, None)
            };
        written.checksum_algorithm = checksum_algorithm;
        written.checksum_value = checksum_value.clone();

        let part_sizes: Vec<u64> = selected.iter().map(|p| p.size).collect();
        let object_meta = ObjectMeta {
            key: upload_meta.key.clone(),
            size: written.size,
            etag: written.etag.clone(),
            content_type: upload_meta.content_type,
            last_modified: Self::now_ts(),
            owner_id: prep.owner_id.clone(),
            owner_display_name: prep.owner_display_name.clone(),
            acl: None,
            version_id: version_id.clone(),
            is_delete_marker: false,
            checksum_algorithm,
            checksum_value: checksum_value.clone(),
            tags: None,
            part_sizes: Some(part_sizes),
            compressed_size: written.compressed_size,
        };

        let result = self
            .finalize_written_object(
                bucket,
                &upload_meta.key,
                object_meta,
                written,
                prep.versioning,
                Some(&prep),
            )
            .await?;

        self.meta.abort_multipart_upload(upload_id).await?;
        self.blobs.remove_upload_dir(bucket, upload_id).await?;

        Ok(result)
    }

    /// Expires the current objects one rule matches, one keyset page at a time. The cursor
    /// always advances past a page, so keys that fail to delete are not listed again.
    async fn expire_current_objects(
        &self,
        task: &LifecycleTask<'_>,
    ) -> Result<ExpireOutcome, StorageError> {
        let prefix = rule_prefix(task.rule);
        let mut outcome = ExpireOutcome::default();
        let mut start_after: Option<String> = None;
        loop {
            let keys = self
                .meta
                .list_expired_current_objects(
                    task.entry.bucket_id,
                    prefix,
                    task.cutoff,
                    start_after.as_deref(),
                    LIFECYCLE_SWEEP_BATCH,
                )
                .await?;
            let Some(last_key) = keys.last().cloned() else {
                break;
            };
            // An invalid stored key would fail the whole batch, so it is left out here.
            let candidate_keys: Vec<String> = keys
                .into_iter()
                .filter(|key| {
                    if let Err(error) = validate_key(key) {
                        tracing::warn!(
                            bucket = %task.entry.bucket_name,
                            key = %key,
                            "lifecycle: expire object failed: {error}"
                        );
                        return false;
                    }
                    rule_matches_prefix(task.rule, key)
                })
                .collect();
            outcome.absorb(self.expire_objects_page(task, candidate_keys).await);
            start_after = Some(last_key);
        }
        Ok(outcome)
    }

    /// Deletes one page of listed current objects that are still due. An unversioned page is one
    /// set-based batch under one set of key locks. A versioned page is split into chunks, so other
    /// writers wait for at most one chunk.
    async fn expire_objects_page(
        &self,
        task: &LifecycleTask<'_>,
        keys: Vec<String>,
    ) -> ExpireOutcome {
        let chunk_size = if task.entry.versioned {
            LIFECYCLE_VERSIONED_CHUNK
        } else {
            keys.len().max(1)
        };
        let mut outcome = ExpireOutcome::default();
        for chunk in keys.chunks(chunk_size) {
            match self.expire_objects_chunk(task, chunk.to_vec()).await {
                Ok(chunk_outcome) => outcome.absorb(chunk_outcome),
                Err(error) => {
                    tracing::warn!(
                        bucket = %task.entry.bucket_name,
                        "lifecycle: expire object chunk failed: {error}"
                    );
                    outcome.failed = true;
                }
            }
        }
        outcome
    }

    /// Locks one chunk of listed current keys, rechecks them, and deletes the ones still due. The
    /// locks are held from the recheck through the delete, so an overwrite cannot land in between.
    /// Keys overwritten or deleted since listing are skipped and left for the next sweep.
    async fn expire_objects_chunk(
        &self,
        task: &LifecycleTask<'_>,
        keys: Vec<String>,
    ) -> Result<ExpireOutcome, StorageError> {
        let bucket = task.entry.bucket_name.as_str();
        let _key_guards = self
            .key_locks
            .lock_many(bucket, keys.iter().map(String::as_str))
            .await;
        let due_keys = self
            .meta
            .filter_still_due_current_objects(task.entry.bucket_id, task.cutoff, keys)
            .await?;
        let versioning = self.meta.fetch_put_bucket_context(bucket).await?.versioning;
        let objects: Vec<BatchDeleteObject> = due_keys
            .into_iter()
            .map(|key| BatchDeleteObject {
                key,
                version_id: None,
            })
            .collect();
        let outcomes = self
            .delete_objects_batch_locked(bucket, versioning, &objects)
            .await?;
        let mut outcome = ExpireOutcome::default();
        for (object, object_outcome) in outcomes {
            match object_outcome {
                Ok(_) => outcome.expired += 1,
                Err(StorageError::NotFound(_)) => {}
                Err(error) => {
                    outcome.failed = true;
                    tracing::warn!(
                        bucket = %bucket,
                        key = %object.key,
                        "lifecycle: expire object failed: {error}"
                    );
                }
            }
        }
        Ok(outcome)
    }

    /// Expires the noncurrent versions one rule matches, one keyset page at a time. The cursor
    /// advances past every listed version, so one whose delete keeps failing is not listed again.
    async fn expire_noncurrent_versions(
        &self,
        task: &LifecycleTask<'_>,
    ) -> Result<ExpireOutcome, StorageError> {
        let prefix = rule_prefix(task.rule);
        let mut outcome = ExpireOutcome::default();
        let mut start_after: Option<ExpiredVersionRef> = None;
        loop {
            let versions = self
                .meta
                .list_expired_noncurrent_versions(
                    task.entry.bucket_id,
                    prefix,
                    task.cutoff,
                    start_after.as_ref(),
                    LIFECYCLE_SWEEP_BATCH,
                )
                .await?;
            let Some(last_version) = versions.last().cloned() else {
                break;
            };
            let candidate_versions: Vec<ExpiredVersionRef> = versions
                .into_iter()
                .filter(|version| {
                    if let Err(error) = validate_key(&version.key) {
                        tracing::warn!(
                            bucket = %task.entry.bucket_name,
                            key = %version.key,
                            "lifecycle: expire noncurrent version failed: {error}"
                        );
                        return false;
                    }
                    rule_matches_prefix(task.rule, &version.key)
                })
                .collect();
            outcome.absorb(self.expire_noncurrent_page(task, candidate_versions).await);
            start_after = Some(last_version);
        }
        Ok(outcome)
    }

    /// Deletes one page of listed noncurrent versions that are still due, one chunk at a time.
    async fn expire_noncurrent_page(
        &self,
        task: &LifecycleTask<'_>,
        versions: Vec<ExpiredVersionRef>,
    ) -> ExpireOutcome {
        let mut outcome = ExpireOutcome::default();
        for chunk in versions.chunks(LIFECYCLE_VERSIONED_CHUNK) {
            match self.expire_noncurrent_chunk(task, chunk.to_vec()).await {
                Ok(chunk_outcome) => outcome.absorb(chunk_outcome),
                Err(error) => {
                    tracing::warn!(
                        bucket = %task.entry.bucket_name,
                        "lifecycle: expire noncurrent chunk failed: {error}"
                    );
                    outcome.failed = true;
                }
            }
        }
        outcome
    }

    /// Rechecks and deletes one chunk of noncurrent versions with the chunk's key locks held from
    /// the recheck through the delete.
    async fn expire_noncurrent_chunk(
        &self,
        task: &LifecycleTask<'_>,
        versions: Vec<ExpiredVersionRef>,
    ) -> Result<ExpireOutcome, StorageError> {
        let bucket = task.entry.bucket_name.as_str();
        let _key_guards = self
            .key_locks
            .lock_many(bucket, versions.iter().map(|version| version.key.as_str()))
            .await;
        let due_versions = self
            .meta
            .filter_still_due_noncurrent_versions(task.entry.bucket_id, task.cutoff, versions)
            .await?;
        let mut outcome = ExpireOutcome::default();
        for version in due_versions {
            match self
                .delete_object_version_locked(bucket, &version.key, &version.version_id)
                .await
            {
                Ok(_) => outcome.expired += 1,
                Err(StorageError::NotFound(_)) | Err(StorageError::VersionNotFound(_)) => {}
                Err(error) => {
                    outcome.failed = true;
                    tracing::warn!(
                        bucket = %bucket,
                        key = %version.key,
                        version_id = %version.version_id,
                        "lifecycle: expire noncurrent version failed: {error}"
                    );
                }
            }
        }
        Ok(outcome)
    }

    /// Deletes one version for a caller that already holds the key lock.
    async fn delete_object_version_locked(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<DeleteResult, StorageError> {
        if version_id == "null" {
            return self.delete_null_version_locked(bucket, key).await;
        }

        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        let current_changed = self
            .meta
            .delete_object_version_meta(bucket, key, version_id)
            .await?;
        self.blobs
            .unlink_version_blobs(bucket, key, version_id)
            .await?;
        if current_changed {
            self.sync_current_blobs_after_version_change(bucket, key)
                .await?;
        }

        Ok(DeleteResult {
            version_id: Some(version_id.to_string()),
            is_delete_marker: meta.is_delete_marker,
        })
    }
}

/// What one lifecycle rule's pass expired, and whether any delete in it failed. A failed delete
/// leaves its object for a later sweep, and the rule counts as failed in the sweep summary.
#[derive(Default)]
struct ExpireOutcome {
    expired: u64,
    failed: bool,
}

impl ExpireOutcome {
    fn absorb(&mut self, other: ExpireOutcome) {
        self.expired += other.expired;
        self.failed |= other.failed;
    }
}

/// One enabled rule action of one bucket, with the cutoff it expires against.
struct LifecycleTask<'a> {
    entry: &'a BucketLifecycleEntry,
    rule: &'a LifecycleRule,
    cutoff: DateTime<Utc>,
    target: LifecycleTarget,
}

#[async_trait]
impl Storage for ObjectStorage {
    async fn create_bucket(&self, meta: &BucketMeta) -> Result<bool, StorageError> {
        let t = std::time::Instant::now();
        let result = self.meta.create_bucket(meta).await;
        self.record("create_bucket", t.elapsed(), 0);
        result
    }

    async fn head_bucket(&self, name: &str) -> Result<bool, StorageError> {
        self.meta.head_bucket(name).await
    }

    async fn delete_bucket(&self, name: &str) -> Result<bool, StorageError> {
        let t = std::time::Instant::now();
        let result = self.meta.delete_bucket(name).await;
        if matches!(&result, Ok(true)) {
            let _ = self.blobs.remove_bucket_tree(name).await;
        }
        self.record("delete_bucket", t.elapsed(), 0);
        result
    }

    async fn list_buckets(&self) -> Result<Vec<BucketMeta>, StorageError> {
        let t = std::time::Instant::now();
        let result = self.meta.list_buckets().await;
        self.record("list_buckets", t.elapsed(), 0);
        result
    }

    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), StorageError> {
        self.meta.put_bucket_policy(bucket, policy).await
    }

    async fn get_bucket_policy(&self, bucket: &str) -> Result<Option<String>, StorageError> {
        self.meta.get_bucket_policy(bucket).await
    }

    async fn delete_bucket_policy(&self, bucket: &str) -> Result<(), StorageError> {
        self.meta.delete_bucket_policy(bucket).await
    }

    async fn put_bucket_acl(&self, bucket: &str, acl: crate::iam::Acl) -> Result<(), StorageError> {
        self.meta.put_bucket_acl(bucket, acl).await
    }

    async fn get_bucket_acl(&self, bucket: &str) -> Result<crate::iam::Acl, StorageError> {
        self.meta.get_bucket_acl(bucket).await
    }

    async fn put_bucket_cors(
        &self,
        bucket: &str,
        rules: Vec<CorsRule>,
    ) -> Result<(), StorageError> {
        self.meta.put_bucket_cors(bucket, rules).await
    }

    async fn get_bucket_cors(&self, bucket: &str) -> Result<Vec<CorsRule>, StorageError> {
        self.meta.get_bucket_cors(bucket).await
    }

    async fn delete_bucket_cors(&self, bucket: &str) -> Result<(), StorageError> {
        self.meta.delete_bucket_cors(bucket).await
    }

    async fn put_bucket_lifecycle(
        &self,
        bucket: &str,
        rules: Vec<LifecycleRule>,
    ) -> Result<(), StorageError> {
        self.meta.put_bucket_lifecycle(bucket, rules).await
    }

    async fn get_bucket_lifecycle(&self, bucket: &str) -> Result<Vec<LifecycleRule>, StorageError> {
        self.meta.get_bucket_lifecycle(bucket).await
    }

    async fn delete_bucket_lifecycle(&self, bucket: &str) -> Result<(), StorageError> {
        self.meta.delete_bucket_lifecycle(bucket).await
    }

    async fn get_versioning_state(
        &self,
        bucket: &str,
    ) -> Result<crate::storage::VersioningState, StorageError> {
        self.meta.get_versioning_state(bucket).await
    }

    async fn set_versioning_state(
        &self,
        bucket: &str,
        state: crate::storage::VersioningState,
    ) -> Result<(), StorageError> {
        self.meta.set_versioning_state(bucket, state).await
    }

    async fn get_compression(
        &self,
        bucket: &str,
    ) -> Result<crate::storage::compression::Compression, StorageError> {
        self.meta.get_compression(bucket).await
    }

    async fn set_compression(
        &self,
        bucket: &str,
        compression: crate::storage::compression::Compression,
    ) -> Result<(), StorageError> {
        self.meta.set_compression(bucket, compression).await
    }

    async fn estimate_compression(
        &self,
        bucket: &str,
    ) -> Result<crate::storage::compression_job::CompressionEstimate, StorageError> {
        self.estimate_compression_impl(bucket).await
    }

    async fn compress_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<crate::storage::compression_job::CompressOutcome, StorageError> {
        self.compress_object_inner(bucket, key).await
    }

    async fn compress_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<crate::storage::compression_job::CompressOutcome, StorageError> {
        self.compress_version_inner(bucket, key, version_id).await
    }

    async fn get_bucket_auth_info(
        &self,
        bucket: &str,
    ) -> Result<(Option<String>, crate::iam::Acl), StorageError> {
        let snap = self.meta.fetch_bucket_auth_context(bucket).await?;
        let acl = snap
            .acl
            .unwrap_or_else(|| crate::iam::Acl::private(&snap.owner_id, &snap.owner_display_name));
        Ok((snap.policy, acl))
    }

    async fn fetch_bucket_auth_context(
        &self,
        bucket: &str,
    ) -> Result<crate::db::repos::BucketAuthSnapshot, StorageError> {
        self.meta.fetch_bucket_auth_context(bucket).await
    }

    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        content_length: Option<u64>,
        declared: DeclaredDigests,
    ) -> Result<PutResult, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .put_object_inner(
                bucket,
                key,
                content_type,
                body,
                checksum,
                content_length,
                &declared,
            )
            .await;
        let bytes = result.as_ref().map(|r| r.size).unwrap_or(0);
        self.record("put_object", t.elapsed(), bytes);
        result
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<(ByteStream, ObjectMeta), StorageError> {
        let t = std::time::Instant::now();
        let result = async {
            validate_bucket_name(bucket)?;
            validate_key(key)?;
            let meta = self.meta.get_object_for_read(bucket, key).await?;
            if meta.is_delete_marker {
                return Err(StorageError::NotFound(key.to_string()));
            }
            let stream = self.blobs.open_object(bucket, key, &meta).await?;
            Ok((stream, meta))
        }
        .await;
        let bytes = result.as_ref().map(|(_, meta)| meta.size).unwrap_or(0);
        let elapsed = t.elapsed();
        self.record("get_object", elapsed, bytes);
        crate::perf::done_detail("storage_get_object", t, bucket);
        result
    }

    async fn get_object_range(
        &self,
        bucket: &str,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Result<(ByteStream, ObjectMeta), StorageError> {
        let t = std::time::Instant::now();
        let result = async {
            validate_bucket_name(bucket)?;
            validate_key(key)?;
            let meta = self.meta.get_object_for_read(bucket, key).await?;
            if meta.is_delete_marker {
                return Err(StorageError::NotFound(key.to_string()));
            }
            let stream = self
                .blobs
                .open_object_range(bucket, key, &meta, offset, length)
                .await?;
            Ok((stream, meta))
        }
        .await;
        let bytes = if result.is_ok() { length } else { 0 };
        self.record("get_object_range", t.elapsed(), bytes);
        result
    }

    async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError> {
        let t = std::time::Instant::now();
        let result = async {
            validate_bucket_name(bucket)?;
            validate_key(key)?;
            let meta = self.meta.get_object_for_read(bucket, key).await?;
            if meta.is_delete_marker {
                return Err(StorageError::NotFound(key.to_string()));
            }
            Ok(meta)
        }
        .await;
        self.record("head_object", t.elapsed(), 0);
        result
    }

    async fn open_range(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        offset: u64,
        length: u64,
    ) -> Result<ByteStream, StorageError> {
        self.blobs
            .open_object_range(bucket, key, meta, offset, length)
            .await
    }

    async fn get_object_tagging(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<HashMap<String, String>, StorageError> {
        validate_key(key)?;
        self.meta.get_object_tags(bucket, key).await
    }

    async fn put_object_tagging(
        &self,
        bucket: &str,
        key: &str,
        tags: HashMap<String, String>,
    ) -> Result<(), StorageError> {
        validate_key(key)?;
        self.meta.put_object_tags(bucket, key, tags).await
    }

    async fn delete_object_tagging(&self, bucket: &str, key: &str) -> Result<(), StorageError> {
        validate_key(key)?;
        self.meta.delete_object_tags(bucket, key).await
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> Result<DeleteResult, StorageError> {
        let t = std::time::Instant::now();
        let result = self.delete_object_inner(bucket, key).await;
        self.record("delete_object", t.elapsed(), 0);
        result
    }

    async fn delete_objects_batch(
        &self,
        bucket: &str,
        objects: &[BatchDeleteObject],
    ) -> Result<Vec<(BatchDeleteObject, Result<DeleteResult, StorageError>)>, StorageError> {
        let t = std::time::Instant::now();
        let result = self.delete_objects_batch_inner(bucket, objects).await;
        self.record("delete_objects_batch", t.elapsed(), 0);
        result
    }

    async fn list_objects_page(
        &self,
        bucket: &str,
        prefix: &str,
        start_after: Option<&str>,
        max_keys: usize,
        search: Option<&str>,
    ) -> Result<ListPage, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .meta
            .list_objects_page(bucket, prefix, start_after, max_keys, search)
            .await;
        self.record("list_objects", t.elapsed(), 0);
        result
    }

    async fn count_objects_under_prefix(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<(i64, i64), StorageError> {
        self.meta.count_objects_under_prefix(bucket, prefix).await
    }

    async fn list_objects_delimited_page(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
        start_after: Option<&str>,
        max_keys: usize,
        search: Option<&str>,
        sort: crate::db::repos::ConsoleListSort,
        order: crate::db::repos::SortOrder,
    ) -> Result<crate::storage::traits::DelimitedListPage, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .meta
            .list_objects_delimited_page(
                bucket,
                prefix,
                delimiter,
                start_after,
                max_keys,
                search,
                sort,
                order,
            )
            .await;
        self.record("list_objects_delimited", t.elapsed(), 0);
        result
    }

    async fn put_object_acl(
        &self,
        bucket: &str,
        key: &str,
        acl: crate::iam::Acl,
    ) -> Result<(), StorageError> {
        self.meta.put_object_acl(bucket, key, acl).await
    }

    async fn get_object_acl(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<crate::iam::Acl, StorageError> {
        self.meta.get_object_acl(bucket, key).await
    }

    async fn create_multipart_upload(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        checksum_algorithm: Option<ChecksumAlgorithm>,
    ) -> Result<MultipartUploadMeta, StorageError> {
        let t = std::time::Instant::now();
        let result = async {
            validate_bucket_name(bucket)?;
            validate_key(key)?;
            let upload_id = uuid::Uuid::new_v4().to_string();
            self.blobs.ensure_upload_dir(bucket, &upload_id).await?;

            let meta = MultipartUploadMeta {
                upload_id: upload_id.clone(),
                bucket: bucket.to_string(),
                key: key.to_string(),
                content_type: content_type.to_string(),
                initiated: Self::now_ts(),
                checksum_algorithm,
            };
            self.meta.create_multipart_upload(&meta).await?;
            Ok(meta)
        }
        .await;
        self.record("create_multipart_upload", t.elapsed(), 0);
        result
    }

    async fn upload_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        declared: DeclaredDigests,
    ) -> Result<PartMeta, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .upload_part_inner(bucket, upload_id, part_number, body, checksum, &declared)
            .await;
        let bytes = result.as_ref().map(|part| part.size).unwrap_or(0);
        self.record("upload_part", t.elapsed(), bytes);
        result
    }

    async fn complete_multipart_upload(
        &self,
        bucket: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<PutResult, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .complete_multipart_upload_inner(bucket, upload_id, parts)
            .await;
        let bytes = result.as_ref().map(|r| r.size).unwrap_or(0);
        self.record("complete_multipart_upload", t.elapsed(), bytes);
        result
    }

    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<MultipartUploadMeta, StorageError> {
        validate_upload_id(upload_id)?;
        self.meta.get_multipart_upload(upload_id).await
    }

    async fn abort_multipart_upload(
        &self,
        bucket: &str,
        upload_id: &str,
    ) -> Result<(), StorageError> {
        validate_bucket_name(bucket)?;
        validate_upload_id(upload_id)?;
        let _upload_guard = self.upload_locks.lock(bucket, upload_id).await;
        let upload = self.meta.get_multipart_upload(upload_id).await?;
        if upload.bucket != bucket {
            return Err(StorageError::UploadNotFound(upload_id.to_string()));
        }
        self.meta.abort_multipart_upload(upload_id).await?;
        self.blobs.remove_upload_dir(bucket, upload_id).await
    }

    async fn list_parts(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number_marker: Option<u32>,
        max_parts: usize,
    ) -> Result<(Vec<PartMeta>, bool), StorageError> {
        validate_bucket_name(bucket)?;
        validate_upload_id(upload_id)?;
        let upload = self.meta.get_multipart_upload(upload_id).await?;
        if upload.bucket != bucket {
            return Err(StorageError::UploadNotFound(upload_id.to_string()));
        }

        let parts = self.meta.list_parts(upload_id).await?;
        let filtered: Vec<PartMeta> = parts
            .into_iter()
            .filter(|p| part_number_marker.is_none_or(|m| p.part_number > m))
            .collect();
        let is_truncated = filtered.len() > max_parts;
        let page = filtered.into_iter().take(max_parts).collect();
        Ok((page, is_truncated))
    }

    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<MultipartUploadMeta>, StorageError> {
        validate_bucket_name(bucket)?;
        self.meta.list_multipart_uploads(bucket, prefix).await
    }

    async fn get_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(ByteStream, ObjectMeta), StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        if version_id == "null" {
            return self.get_object(bucket, key).await;
        }
        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        let stream = self
            .blobs
            .open_version(bucket, key, version_id, &meta)
            .await?;
        Ok((stream, meta))
    }

    async fn head_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ObjectMeta, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        if version_id == "null" {
            return self.head_object(bucket, key).await;
        }
        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        Ok(meta)
    }

    async fn delete_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<DeleteResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let _key_guard = self.key_locks.lock(bucket, key).await;
        self.delete_object_version_locked(bucket, key, version_id)
            .await
    }

    async fn list_object_versions(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<ObjectMeta>, StorageError> {
        validate_bucket_name(bucket)?;
        self.meta.list_object_versions(bucket, prefix).await
    }

    async fn list_object_versions_page(
        &self,
        bucket: &str,
        prefix: &str,
        key_marker: Option<&str>,
        version_id_marker: Option<&str>,
        max_keys: usize,
    ) -> Result<crate::db::repos::VersionsPage, StorageError> {
        validate_bucket_name(bucket)?;
        self.meta
            .list_object_versions_page(bucket, prefix, key_marker, version_id_marker, max_keys)
            .await
    }

    async fn housekeeping_sweep(&self, stale_after: chrono::Duration) -> (u64, u64) {
        let stale_before = chrono::Utc::now() - stale_after;
        let uploads_removed = self
            .meta
            .cleanup_stale_uploads(stale_before)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("housekeeping: stale upload cleanup failed: {}", e);
                0
            });
        let temp_removed = self.blobs.housekeeping_temp_sweep().await;
        (uploads_removed, temp_removed)
    }

    /// Runs every enabled rule once. Returns `(expired, failed_rules)`: a rule or bucket whose
    /// listing or recheck fails is logged and counted, and the rest of the sweep still runs.
    async fn lifecycle_sweep(&self) -> Result<(u64, u64), StorageError> {
        let now = chrono::Utc::now();
        let entries = self.meta.list_buckets_with_lifecycle().await?;

        let mut tasks = Vec::new();
        for entry in &entries {
            for rule in entry.rules.iter().filter(|rule| rule.enabled) {
                for action in &rule.actions {
                    let Some(cutoff) = action_cutoff(action, now) else {
                        continue;
                    };
                    let target = match action {
                        LifecycleAction::ExpireObjects { .. } => LifecycleTarget::CurrentObjects,
                        LifecycleAction::NoncurrentVersionExpiration { .. } => {
                            if !entry.versioned {
                                continue;
                            }
                            LifecycleTarget::NoncurrentVersions
                        }
                    };
                    tasks.push(LifecycleTask {
                        entry,
                        rule,
                        cutoff,
                        target,
                    });
                }
            }
        }

        let probes: Vec<LifecycleProbe> = tasks
            .iter()
            .map(|task| LifecycleProbe {
                bucket_id: task.entry.bucket_id,
                prefix: rule_prefix(task.rule).to_string(),
                cutoff: task.cutoff,
                target: task.target,
            })
            .collect();
        let due = self.meta.list_due_lifecycle_probes(&probes).await?;

        let mut total = 0u64;
        let mut failed_rules = 0u64;
        for index in due {
            let task = &tasks[index];
            let outcome = match task.target {
                LifecycleTarget::CurrentObjects => self.expire_current_objects(task).await,
                LifecycleTarget::NoncurrentVersions => self.expire_noncurrent_versions(task).await,
            };
            match outcome {
                Ok(rule_outcome) => {
                    total += rule_outcome.expired;
                    if rule_outcome.failed {
                        failed_rules += 1;
                        tracing::warn!(
                            bucket = %task.entry.bucket_name,
                            rule = %task.rule.id,
                            "lifecycle: sweep had failed deletes"
                        );
                    }
                }
                Err(error) => {
                    failed_rules += 1;
                    tracing::warn!(
                        bucket = %task.entry.bucket_name,
                        rule = %task.rule.id,
                        "lifecycle: sweep failed: {error}"
                    );
                }
            }
        }
        Ok((total, failed_rules))
    }
}
