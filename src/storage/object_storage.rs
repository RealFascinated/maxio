use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio_util::task::TaskTracker;

use super::ObjectSideRows;
use super::blob::{
    BlobStorage, TempPathGuard, TempSweepScope, canonical_key, is_canonical_key, key_segments,
    publish_file_over_previous, validate_key, validate_new_key, validate_upload_id,
    verify_folder_marker_body,
};
use super::checksum::DeclaredDigests;
use super::lifecycle::{action_cutoff, rule_prefix};
use super::metadata::MetadataStore;
use super::traits::{ListPage, Storage};
use super::upload_locks::UploadLocks;
use super::{
    BatchDeleteObject, BucketMeta, ByteStream, ChecksumAlgorithm, CorsRule, DeleteResult,
    LifecycleAction, LifecycleRule, MultipartUploadMeta, ObjectMeta, PartMeta, PutResult,
    StorageError, VersioningState, validate_bucket_name,
};
use crate::cache::MetricsLruCache;
use crate::db::repos::{
    BucketLifecycleEntry, DeletedVersion, ExpiredVersionRef, KeyWrite, LifecycleProbe,
    LifecycleTarget, PutBucketContext, ReplacedEntries,
};

const DELETE_BLOB_CONCURRENCY: usize = 32;
const LIFECYCLE_SWEEP_BATCH: i64 = 500;
/// How long a failed row write is re-checked before the file swap is undone.
const LOST_REPLY_WINDOW: Duration = Duration::from_secs(2);
const LOST_REPLY_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Keys per lock hold when a versioned bucket's lifecycle page is rechecked and deleted.
const LIFECYCLE_VERSIONED_CHUNK: usize = 16;
/// Keys per lock hold when a DeleteObjects batch deletes explicit version ids or writes delete
/// markers. Each hold costs a fixed number of statements for the whole chunk, not one per key.
const DELETE_OBJECTS_KEY_CHUNK: usize = 256;
use crate::metrics::MetricsRegistry;

/// Serializes writers of the same object: PUT/delete/version changes and the compression
/// rewrite all swap a payload file and its metadata row, which must not interleave.
/// Each key has its own lock, found by hashing its canonical spelling. A table entry exists only
/// while a guard holds or waits for that key's lock, and the table is split into shards so that
/// lookups for unrelated keys rarely contend. `lock_many` takes locks in hash order, so
/// concurrent callers cannot deadlock.
pub(super) struct KeyLocks {
    shards: Vec<std::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Holds one key's lock. Dropping it releases the lock and removes the key's table entry once
/// no other guard or waiter still refers to it.
pub struct KeyGuard {
    table: Arc<KeyLocks>,
    key_hash: u64,
    /// Empty only once dropping has started.
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    /// Empty only while the guard waits for the lock, so a cancelled wait still cleans up.
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// Where a delete's data-dir file removal runs, which decides who holds the key lock while it runs.
enum CurrentFileRemoval {
    /// The removal may finish after the delete returns, so it shares the key's lock. The caller
    /// keeps its own handle until the delete's metadata writes are done.
    Background(Arc<KeyGuard>),
    /// The caller holds the key lock by borrow and waits for the removal before releasing it.
    Inline,
}

impl KeyLocks {
    const SHARDS: usize = 64;

    fn new() -> Self {
        Self {
            shards: (0..Self::SHARDS)
                .map(|_| std::sync::Mutex::new(HashMap::new()))
                .collect(),
        }
    }

    /// Hashes the canonical segments of `key`, so every spelling of one file shares a lock.
    /// Walks the key without allocating.
    fn key_hash(bucket: &str, key: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bucket.hash(&mut hasher);
        for segment in key_segments(key) {
            hasher.write(b"/");
            hasher.write(segment.as_bytes());
        }
        if key.ends_with('/') {
            hasher.write(b"/");
        }
        hasher.finish()
    }

    /// Returns the shard that owns `key_hash`'s table entry.
    fn shard(
        &self,
        key_hash: u64,
    ) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<tokio::sync::Mutex<()>>>> {
        self.shards[key_hash as usize % Self::SHARDS]
            .lock()
            .unwrap()
    }

    /// Exclusive guard for the key. The guard owns its lock, so it can move into a spawned task.
    pub(super) async fn lock(self: &Arc<Self>, bucket: &str, key: &str) -> KeyGuard {
        self.lock_hash(Self::key_hash(bucket, key)).await
    }

    /// Locks every key in hash order, after removing duplicates, so concurrent callers cannot
    /// deadlock.
    async fn lock_many<'a>(
        self: &Arc<Self>,
        bucket: &str,
        keys: impl Iterator<Item = &'a str>,
    ) -> Vec<KeyGuard> {
        let mut key_hashes: Vec<u64> = keys.map(|key| Self::key_hash(bucket, key)).collect();
        key_hashes.sort_unstable();
        key_hashes.dedup();
        let mut guards = Vec::with_capacity(key_hashes.len());
        for key_hash in key_hashes {
            guards.push(self.lock_hash(key_hash).await);
        }
        guards
    }

    async fn lock_hash(self: &Arc<Self>, key_hash: u64) -> KeyGuard {
        let lock = {
            let mut shard = self.shard(key_hash);
            Arc::clone(shard.entry(key_hash).or_default())
        };
        // Built before the wait, so a cancelled wait still cleans up.
        let mut guard = KeyGuard {
            table: Arc::clone(self),
            key_hash,
            lock: Some(Arc::clone(&lock)),
            held: None,
        };
        guard.held = Some(lock.lock_owned().await);
        guard
    }

    /// Number of keys that currently have a table entry.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap().len())
            .sum()
    }
}

impl Drop for KeyGuard {
    /// Releases the lock, then gives up this guard's handle under the shard mutex and removes the
    /// entry if only the table is left. Handles are taken and given up under that mutex, so the
    /// last guard of a key always sees it, even when two drop at once.
    fn drop(&mut self) {
        self.held = None;
        let mut shard = self.table.shard(self.key_hash);
        self.lock = None;
        if shard
            .get(&self.key_hash)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            shard.remove(&self.key_hash);
        }
    }
}

/// Settles a row write that returned an error. The reply may have been lost after the row
/// committed, so `read_back` re-reads the row: if it shows this write, the write counts as
/// committed. Failed reads are retried within `LOST_REPLY_WINDOW`. If the row still cannot be read,
/// or does not show this write, the original error is returned so the caller restores the
/// previous file.
async fn settle_failed_write<Read, ReadFuture>(
    operation: &str,
    error: StorageError,
    read_back: Read,
) -> Result<(), StorageError>
where
    Read: Fn() -> ReadFuture,
    ReadFuture: Future<Output = Result<bool, StorageError>> + Send,
{
    let deadline = tokio::time::Instant::now() + LOST_REPLY_WINDOW;
    loop {
        match read_back().await {
            Ok(true) => {
                tracing::warn!(
                    "{operation} failed but its row was written; treating it as committed: {error}"
                );
                return Ok(());
            }
            Ok(false) => return Err(error),
            Err(read_error) => {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(
                        "{operation} failed and its row could not be read back; restoring the previous file: {read_error}"
                    );
                    return Err(error);
                }
                tokio::time::sleep(LOST_REPLY_RETRY_INTERVAL).await;
            }
        }
    }
}

/// The `last_modified` of a versioned write. A null version is named by its `last_modified`
/// (see `ObjectMeta::version_file_id`), so the new write must come after the existing null, or
/// the two would share one file name.
fn versioned_last_modified(existing_null: Option<&ObjectMeta>) -> String {
    let now = crate::db::repos::format_ts(chrono::Utc::now());
    match existing_null {
        Some(null) if null.last_modified >= now => {
            let bumped = chrono::DateTime::parse_from_rfc3339(&null.last_modified)
                .expect("stored last_modified is RFC 3339")
                + chrono::Duration::milliseconds(1);
            bumped.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
        }
        _ => now,
    }
}

/// Removes the version file a write created for `object_meta`, when it has one. Called only for
/// a write that did not commit, so the file is unreferenced; a failed removal only leaks it.
async fn discard_uncommitted_version(
    blobs: &BlobStorage,
    bucket: &str,
    key: &str,
    object_meta: &ObjectMeta,
) {
    if let Some(version_id) = object_meta.version_id.as_deref() {
        let _ = blobs.unlink_version_blobs(bucket, key, version_id).await;
    }
}

/// Whether a re-read row is the one a write recorded. A missing row means the write did not land.
fn is_same_write(
    read: Result<ObjectMeta, StorageError>,
    written: &ObjectMeta,
) -> Result<bool, StorageError> {
    match read {
        Ok(row) => Ok(row.etag == written.etag
            && row.last_modified == written.last_modified
            && row.version_id == written.version_id),
        Err(StorageError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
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

/// Completed uploads kept so a Complete whose reply was lost can be retried. Bounded, so the
/// oldest results are forgotten first.
const COMPLETED_UPLOAD_CAPACITY: usize = 1_000;
/// Name of the completed-upload cache. Its hits and misses are not recorded, because
/// `ObjectStorage` is built before the metrics registry exists.
const COMPLETED_UPLOAD_CACHE_NAME: &str = "completed_upload";

/// The outcome of a finished Complete, with the request it answered. A repeated Complete must
/// match all of it to get the same result.
#[derive(Clone)]
struct CompletedUpload {
    bucket: String,
    key: String,
    parts: Vec<(u32, String)>,
    result: PutResult,
}

/// Cloning shares all state: the locks, caches and publish tracker are behind `Arc`s, so a clone
/// can move into a publish task.
#[derive(Clone)]
pub struct ObjectStorage {
    pub(super) blobs: Arc<BlobStorage>,
    pub(super) meta: Arc<dyn MetadataStore>,
    /// Shared with the spawned publish tasks, which must outlive the request that started them.
    pub(super) key_locks: Arc<KeyLocks>,
    /// Keyed by upload id. UploadPart takes it shared; Complete and Abort take it exclusive, so a
    /// part's file and row are never seen apart by them. Kept separate from `key_locks` because
    /// Complete also takes a key lock.
    upload_locks: Arc<UploadLocks>,
    /// Keyed by upload id. Holds the results of recently completed uploads for retries.
    completed_uploads: Arc<MetricsLruCache<String, CompletedUpload>>,
    /// Keyed by upload id and part number. Serializes swaps of the same part, so two re-uploads of
    /// one part cannot interleave their file and row writes.
    part_locks: Arc<KeyLocks>,
    /// Publish tasks run detached from their requests; shutdown waits for them before the cache is
    /// flushed.
    publish_tasks: TaskTracker,
    metrics: Option<Arc<MetricsRegistry>>,
}

impl ObjectStorage {
    pub fn new(blobs: BlobStorage, meta: Arc<dyn MetadataStore>) -> Self {
        Self {
            blobs: Arc::new(blobs),
            meta,
            key_locks: Arc::new(KeyLocks::new()),
            upload_locks: Arc::new(UploadLocks::default()),
            completed_uploads: Arc::new(MetricsLruCache::new(
                None,
                COMPLETED_UPLOAD_CACHE_NAME,
                COMPLETED_UPLOAD_CAPACITY,
            )),
            part_locks: Arc::new(KeyLocks::new()),
            publish_tasks: TaskTracker::new(),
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

    /// Whether the bucket has ever been versioned, which makes its current objects' version files
    /// authoritative. Reads the cached bucket entry, so it costs no query on a warm bucket.
    pub(super) async fn bucket_is_versioned(&self, bucket: &str) -> Result<bool, StorageError> {
        Ok(self.meta.get_versioning_state(bucket).await?
            != crate::storage::VersioningState::Unversioned)
    }

    /// Validates the names and reads the current row for a read path. A delete marker reads as
    /// `NotFound`, the same as a missing key.
    async fn readable_meta(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let meta = self.meta.get_object_for_read(bucket, key).await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        Ok(meta)
    }

    /// Re-reads the row after its payload failed to open with `NotFound` or `VersionNotFound`. A
    /// compression swap or a newer write causes that, and a stale row from the object read cache
    /// can be the cause. The re-read bypasses the cache and feeds the caller's single retry.
    ///
    /// Returns `None` when the original `error` should stand: it is not a missing payload, the
    /// fresh row is a delete marker, or `require_same_write` is set and the fresh row is a different
    /// write. Callers with `require_same_write` have already sent headers from `stale`. `version_id`
    /// selects the version row, or the current row when `None`.
    async fn fresh_row_after_missing_payload(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        stale: &ObjectMeta,
        error: &StorageError,
        require_same_write: bool,
    ) -> Result<Option<ObjectMeta>, StorageError> {
        if !matches!(
            error,
            StorageError::NotFound(_) | StorageError::VersionNotFound(_)
        ) {
            return Ok(None);
        }
        self.meta.invalidate_object(bucket, key).await;
        let fresh = match version_id {
            Some(version_id) => {
                self.meta
                    .get_object_version_meta(bucket, key, version_id)
                    .await?
            }
            None => self.meta.get_object_for_read(bucket, key).await?,
        };
        if fresh.is_delete_marker {
            return Ok(None);
        }
        // A current null has version_id None, while a later null row carries Some("null"); the
        // comparison is exact so those two are never taken for the same write.
        let same_write = stale.size == fresh.size
            && stale.etag == fresh.etag
            && stale.last_modified == fresh.last_modified
            && stale.version_id == fresh.version_id;
        if require_same_write && !same_write {
            return Ok(None);
        }
        Ok(Some(fresh))
    }

    /// Publishes a written payload and records its row, keeping the previous file until the row is
    /// written. Runs in its own task so a dropped request cannot stop the swap between the rename
    /// and the row write, nor leave the previous file unrestored. The version id and
    /// `last_modified` are assigned here under the key lock, because they must match the bucket
    /// state and the null version the write replaces.
    pub(super) async fn finalize_written_object(
        &self,
        bucket: &str,
        key: &str,
        mut object_meta: ObjectMeta,
        written: super::blob::WrittenPayload,
        put_ctx: PutBucketContext,
    ) -> Result<PutResult, StorageError> {
        let backup_path = self.blobs.new_object_backup_path(bucket);
        let size = written.compressed_size.unwrap_or(written.size);
        let blobs = Arc::clone(&self.blobs);
        let meta = Arc::clone(&self.meta);
        let key_locks = Arc::clone(&self.key_locks);
        let metrics = self.metrics.clone();
        let publish_tasks = self.publish_tasks.clone();
        let bucket_owned = bucket.to_string();
        let key_owned = key.to_string();
        self.publish_tasks
            .spawn(async move {
                let _key_guard = key_locks.lock(&bucket_owned, &key_owned).await;
                // Pinned until the end of this task: the cache file must survive the row write and
                // the preserved-payload copy, which both read it.
                let _pin = blobs.pin_cached_object(&bucket_owned, &key_owned).await;
                // Removes the temp payload on any early return.
                let payload = TempPathGuard::new(written.tmp_path);
                let versioning = meta.get_versioning_state(&bucket_owned).await?;
                // An unversioned write replaces the object outright, so it skips both lookups.
                let (existing_null, current) = if versioning == VersioningState::Unversioned {
                    (None, None)
                } else {
                    let replaced = meta.get_replaced_entries(&bucket_owned, &key_owned).await?;
                    (replaced.null, replaced.current)
                };
                object_meta.last_modified = versioned_last_modified(existing_null.as_ref());
                object_meta.version_id =
                    (versioning == VersioningState::Enabled).then(BlobStorage::generate_version_id);

                // Keeps the bytes the write is about to replace, before anything changes. A
                // suspended write replaces the current null without keeping it.
                if let Some(current) = current.as_ref()
                    && (versioning == VersioningState::Enabled || current.version_id.is_some())
                {
                    blobs
                        .preserve_current_payload(&bucket_owned, &key_owned, current)
                        .await?;
                }
                // The new version's file links to the temp payload, which the swap below then moves
                // into place, so both names share one inode and nothing is written in place.
                if let Some(version_id) = object_meta.version_id.as_deref() {
                    blobs
                        .archive_version(&bucket_owned, &key_owned, version_id, &payload.path)
                        .await?;
                }

                blobs.discard_cached_object(&bucket_owned, &key_owned).await;
                let started = std::time::Instant::now();
                let published = match publish_file_over_previous(
                    payload,
                    written.final_path.clone(),
                    backup_path,
                )
                .await
                {
                    Ok(published) => published,
                    Err(error) => {
                        discard_uncommitted_version(
                            &blobs,
                            &bucket_owned,
                            &key_owned,
                            &object_meta,
                        )
                        .await;
                        return Err(error);
                    }
                };
                if let Some(ref m) = metrics {
                    m.record_drive_write_op();
                }
                let commit_result = match versioning {
                    VersioningState::Unversioned => {
                        meta.upsert_object(&bucket_owned, &object_meta, &put_ctx)
                            .await
                    }
                    VersioningState::Enabled => meta
                        .commit_key_write(&bucket_owned, KeyWrite::Version(&object_meta))
                        .await
                        .map(|_| ()),
                    VersioningState::Suspended => meta
                        .commit_key_write(&bucket_owned, KeyWrite::NullObject(&object_meta))
                        .await
                        .map(|_| ()),
                };
                if let Err(error) = commit_result {
                    meta.invalidate_object(&bucket_owned, &key_owned).await;
                    let settled =
                        settle_failed_write("write_object", error, || {
                            let meta = Arc::clone(&meta);
                            let bucket = bucket_owned.clone();
                            let key = key_owned.clone();
                            let written = object_meta.clone();
                            async move {
                                is_same_write(meta.get_object_meta(&bucket, &key).await, &written)
                            }
                        })
                        .await;
                    if let Err(error) = settled {
                        // Only a row that is definitely absent means the new version file is
                        // unreferenced. If the row cannot be read, the file stays.
                        if let Ok(false) = is_same_write(
                            meta.get_object_meta(&bucket_owned, &key_owned).await,
                            &object_meta,
                        ) {
                            discard_uncommitted_version(
                                &blobs,
                                &bucket_owned,
                                &key_owned,
                                &object_meta,
                            )
                            .await;
                        }
                        return Err(error);
                    }
                }
                published.commit(&publish_tasks);
                blobs
                    .complete_object_write(&bucket_owned, &key_owned, &written.final_path, size)
                    .await;
                crate::perf::done_detail("storage_publish_object", started, &bucket_owned);

                // The replaced null's file is no longer referenced once a suspended write
                // overwrites it. A non-canonical key shares its version directory with the
                // canonical key, so its files are never removed.
                if let Some(old_null) = existing_null.as_ref()
                    && versioning == VersioningState::Suspended
                    && is_canonical_key(&key_owned)
                {
                    let _ = blobs
                        .unlink_version_blobs(
                            &bucket_owned,
                            &key_owned,
                            &old_null.version_file_id(),
                        )
                        .await;
                }

                Ok(PutResult {
                    size: written.size,
                    etag: object_meta.etag.clone(),
                    last_modified: object_meta.last_modified.clone(),
                    version_id: object_meta.version_id.take(),
                    checksum_algorithm: written.checksum_algorithm,
                    checksum_value: written.checksum_value,
                })
            })
            .await
            .map_err(|error| StorageError::Io(std::io::Error::other(error)))?
    }

    /// Non-canonical keys among `keys` whose canonical spelling has an objects row. Such a key's
    /// current file is that row's file, so removing the key must not unlink or overwrite it. Makes
    /// one metadata query, and none when every key is canonical.
    async fn keys_shadowed_by_canonical<'a>(
        &self,
        bucket: &str,
        keys: impl Iterator<Item = &'a str>,
    ) -> Result<HashSet<String>, StorageError> {
        let (non_canonical_keys, canonical_keys): (Vec<&str>, Vec<String>) = keys
            .filter(|key| !is_canonical_key(key))
            .map(|key| (key, canonical_key(key)))
            .unzip();
        if canonical_keys.is_empty() {
            return Ok(HashSet::new());
        }
        let existing: HashSet<String> = self
            .meta
            .existing_object_keys(bucket, &canonical_keys)
            .await?
            .into_iter()
            .collect();
        Ok(non_canonical_keys
            .into_iter()
            .zip(canonical_keys)
            .filter(|(_, canonical)| existing.contains(canonical))
            .map(|(key, _)| key.to_string())
            .collect())
    }

    /// Unlinks the current file of `key`, unless a canonical key with a row owns that file.
    async fn unlink_current_file(
        &self,
        bucket: &str,
        key: &str,
        removal: CurrentFileRemoval,
    ) -> Result<(), StorageError> {
        if !self
            .keys_shadowed_by_canonical(bucket, std::iter::once(key))
            .await?
            .is_empty()
        {
            return Ok(());
        }
        match removal {
            CurrentFileRemoval::Background(key_guard) => {
                self.blobs
                    .unlink_object_in_background(bucket, key, key_guard)
                    .await
            }
            CurrentFileRemoval::Inline => self.blobs.unlink_object(bucket, key).await,
        }
    }

    async fn sync_current_blobs_after_version_change(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<(), StorageError> {
        // A shadowed key's file belongs to the canonical key; restoring or unlinking it here would
        // overwrite the canonical object.
        if !self
            .keys_shadowed_by_canonical(bucket, std::iter::once(key))
            .await?
            .is_empty()
        {
            return Ok(());
        }
        match self.meta.get_object_meta(bucket, key).await {
            Ok(meta) => {
                if meta.is_delete_marker {
                    self.blobs.unlink_object(bucket, key).await?;
                } else {
                    // A promoted null is repointed as the current null object, which has no version id.
                    self.blobs
                        .restore_current_from_version(bucket, key, &meta.version_file_id())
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

    async fn put_object_inner(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        content_length: Option<u64>,
        declared: &DeclaredDigests,
        side_rows: ObjectSideRows,
    ) -> Result<PutResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_new_key(key)?;

        if key.ends_with('/') {
            verify_folder_marker_body(body, checksum, declared).await?;
            let prep = self.meta.fetch_put_bucket_context(bucket).await?;
            self.blobs.write_folder_marker(bucket, key).await?;
            let etag = "\"d41d8cd98f00b204e9800998ecf8427e\"".to_string();
            let last_modified = crate::db::repos::format_ts(chrono::Utc::now());
            let mut meta = ObjectMeta {
                key: key.to_string(),
                size: 0,
                etag: etag.clone(),
                content_type: "application/x-directory".to_string(),
                last_modified: last_modified.clone(),
                owner_id: prep.owner_id.clone(),
                owner_display_name: prep.owner_display_name.clone(),
                acl: side_rows.acl,
                version_id: None,
                is_delete_marker: false,
                checksum_algorithm: None,
                checksum_value: None,
                tags: side_rows.tags,
                part_sizes: None,
                compressed_size: None,
            };
            let version_id = if prep.versioning == VersioningState::Unversioned {
                self.meta.upsert_object(bucket, &meta, &prep).await?;
                None
            } else {
                // Under the key lock, so the row replaces the key's current entry without a
                // concurrent write slipping in between.
                let _key_guard = self.key_locks.lock(bucket, key).await;
                meta.version_id = (prep.versioning == VersioningState::Enabled)
                    .then(BlobStorage::generate_version_id);
                let write = match meta.version_id {
                    Some(_) => KeyWrite::Version(&meta),
                    None => KeyWrite::NullObject(&meta),
                };
                self.meta.commit_key_write(bucket, write).await?;
                meta.version_id.clone()
            };
            return Ok(PutResult {
                size: 0,
                etag,
                last_modified,
                version_id,
                checksum_algorithm: None,
                checksum_value: None,
            });
        }

        let prep = self.meta.fetch_put_bucket_context(bucket).await?;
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

        // The version id and last_modified are assigned by `finalize_written_object` under the key lock.
        let object_meta = ObjectMeta {
            key: key.to_string(),
            size: written.size,
            etag: written.etag.clone(),
            content_type: content_type.to_string(),
            last_modified: String::new(),
            owner_id: prep.owner_id.clone(),
            owner_display_name: prep.owner_display_name.clone(),
            acl: side_rows.acl,
            version_id: None,
            is_delete_marker: false,
            checksum_algorithm: written.checksum_algorithm,
            checksum_value: written.checksum_value.clone(),
            tags: side_rows.tags,
            part_sizes: None,
            compressed_size: written.compressed_size,
        };

        self.finalize_written_object(bucket, key, object_meta, written, prep)
            .await
    }

    async fn delete_object_inner(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<DeleteResult, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let key_guard = Arc::new(self.key_locks.lock(bucket, key).await);
        let removal = CurrentFileRemoval::Background(Arc::clone(&key_guard));
        self.delete_object_locked(bucket, key, removal).await
    }

    /// Deletes one key for a caller that already holds its key lock, so batch paths can lock a
    /// page once, recheck it, then delete. `removal` says whether a background file removal
    /// shares the key's lock or the caller waits for it.
    async fn delete_object_locked(
        &self,
        bucket: &str,
        key: &str,
        removal: CurrentFileRemoval,
    ) -> Result<DeleteResult, StorageError> {
        match self.meta.get_versioning_state(bucket).await? {
            VersioningState::Unversioned => {
                self.delete_unversioned_locked(bucket, key, removal).await
            }
            versioning => {
                self.delete_versioned_locked(bucket, key, versioning, removal)
                    .await
            }
        }
    }

    /// Writes a delete marker in place of `key` in a versioned bucket. Callers hold the key lock.
    /// The bytes the marker hides are kept first, and nothing is unlinked until the marker is
    /// committed: a failed commit leaves the object as it was.
    async fn delete_versioned_locked(
        &self,
        bucket: &str,
        key: &str,
        versioning: VersioningState,
        removal: CurrentFileRemoval,
    ) -> Result<DeleteResult, StorageError> {
        let replaced = self.meta.get_replaced_entries(bucket, key).await?;
        // An enabled delete leaves the null version alone, so its marker keeps its own timestamp.
        let existing_null = if versioning == VersioningState::Suspended {
            replaced.null
        } else {
            None
        };
        let current = replaced.current;
        if let Some(current) = current.as_ref()
            && (versioning == VersioningState::Enabled || current.version_id.is_some())
        {
            self.blobs
                .preserve_current_payload(bucket, key, current)
                .await?;
        }

        // A suspended delete writes the `null` marker that replaces the null version.
        let version_id = match versioning {
            VersioningState::Suspended => "null".to_string(),
            _ => BlobStorage::generate_version_id(),
        };
        let (owner_id, owner_name) = self.bucket_owner(bucket).await?;
        let marker = ObjectMeta {
            key: key.to_string(),
            size: 0,
            etag: String::new(),
            content_type: String::new(),
            last_modified: versioned_last_modified(existing_null.as_ref()),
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
        let write = if versioning == VersioningState::Suspended {
            KeyWrite::NullDeleteMarker(&marker)
        } else {
            KeyWrite::Version(&marker)
        };
        if let Err(error) = self.meta.commit_key_write(bucket, write).await {
            self.meta.invalidate_object(bucket, key).await;
            return Err(error);
        }
        self.unlink_current_file(bucket, key, removal).await?;

        // The replaced null version's file is unreferenced now. A non-canonical key shares its
        // version directory with the canonical key, so it never removes a file.
        if let Some(old_null) = existing_null.as_ref()
            && is_canonical_key(key)
        {
            let _ = self
                .blobs
                .unlink_version_blobs(bucket, key, &old_null.version_file_id())
                .await;
        }

        Ok(DeleteResult {
            version_id: Some(version_id),
            is_delete_marker: true,
        })
    }

    /// Removes `key` from an unversioned bucket: its row and its file.
    async fn delete_unversioned_locked(
        &self,
        bucket: &str,
        key: &str,
        removal: CurrentFileRemoval,
    ) -> Result<DeleteResult, StorageError> {
        let (meta_result, blob_result) = tokio::join!(
            self.meta.delete_object_meta(bucket, key),
            self.unlink_current_file(bucket, key, removal),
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

        if prep.versioning == VersioningState::Unversioned && version_objects.is_empty() {
            let _key_guards = self
                .key_locks
                .lock_many(bucket, objects.iter().map(|object| object.key.as_str()))
                .await;
            // The state read before the locks is stale if versioning was enabled while this batch
            // waited. The re-read is served from the bucket cache, so the normal path costs no query.
            // If the bucket is now versioned, the marker deletes below take the versioned path.
            if self.meta.get_versioning_state(bucket).await? == VersioningState::Unversioned {
                return self
                    .delete_objects_batch_locked(bucket, false, objects)
                    .await;
            }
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
                .delete_objects_batch_locked(
                    bucket,
                    prep.versioning != VersioningState::Unversioned,
                    &chunk_objects,
                )
                .await?
            {
                results.insert((object.key, object.version_id), outcome);
            }
        }

        // Marker deletes lock one chunk of keys at a time, so a batch never holds more than a chunk
        // of other writers' keys. A key repeated in the batch gets one marker, which every one of
        // its entries reports. Keys the chunk could not settle are deleted one at a time after the
        // chunk's locks are released, each under its own lock, so one failure stays on its key.
        let mut marker_keys: Vec<String> = marker_objects
            .iter()
            .map(|object| object.key.clone())
            .collect();
        marker_keys.sort_unstable();
        marker_keys.dedup();
        for key_chunk in marker_keys.chunks(DELETE_OBJECTS_KEY_CHUNK) {
            let key_guards = self
                .key_locks
                .lock_many(bucket, key_chunk.iter().map(String::as_str))
                .await;
            let (outcomes, deferred_keys) = self.delete_marker_keys_locked(bucket, key_chunk).await;
            drop(key_guards);
            for (key, outcome) in outcomes {
                results.insert((key, None), outcome);
            }
            for key in deferred_keys {
                let key_guard = Arc::new(self.key_locks.lock(bucket, &key).await);
                let removal = CurrentFileRemoval::Background(Arc::clone(&key_guard));
                let outcome = self.delete_object_locked(bucket, &key, removal).await;
                results.insert((key, None), outcome);
            }
        }

        Ok(batch_reply(objects, results))
    }

    /// Batch delete for a caller that already holds the key locks of every object in `objects`.
    /// `versioned` is whether the bucket's versioning state is not Unversioned, read by the caller
    /// under those locks.
    async fn delete_objects_batch_locked(
        &self,
        bucket: &str,
        versioned: bool,
        objects: &[BatchDeleteObject],
    ) -> Result<Vec<(BatchDeleteObject, Result<DeleteResult, StorageError>)>, StorageError> {
        let mut results: HashMap<(String, Option<String>), Result<DeleteResult, StorageError>> =
            HashMap::new();

        // Explicit version ids address object_versions rows in any versioning state, so they
        // take the version path even when versioning is suspended or never enabled.
        if versioned || objects.iter().any(|obj| obj.version_id.is_some()) {
            let mut version_pairs = Vec::new();
            let mut marker_keys = Vec::new();

            for obj in objects {
                match obj.version_id.as_deref() {
                    Some(vid) => version_pairs.push((obj.key.clone(), vid.to_string())),
                    None => marker_keys.push(obj.key.clone()),
                }
            }
            marker_keys.sort();
            marker_keys.dedup();

            if !version_pairs.is_empty() {
                let deleted = self
                    .delete_version_pairs_locked(bucket, &version_pairs)
                    .await?;
                let deleted_markers: HashMap<(&str, &str), bool> = deleted
                    .iter()
                    .map(|deleted| {
                        (
                            (deleted.key.as_str(), deleted.version_id.as_str()),
                            deleted.is_delete_marker,
                        )
                    })
                    .collect();
                for (key, vid) in &version_pairs {
                    let outcome = match deleted_markers.get(&(key.as_str(), vid.as_str())) {
                        Some(is_delete_marker) => Ok(DeleteResult {
                            version_id: Some(vid.clone()),
                            is_delete_marker: *is_delete_marker,
                        }),
                        // Deleting a missing null version succeeds, as it does in S3.
                        None if vid == "null" => Ok(DeleteResult {
                            version_id: Some(vid.clone()),
                            is_delete_marker: false,
                        }),
                        None => Err(StorageError::VersionNotFound(vid.clone())),
                    };
                    results.insert((key.clone(), Some(vid.clone())), outcome);
                }
            }

            let (outcomes, deferred_keys) =
                self.delete_marker_keys_locked(bucket, &marker_keys).await;
            for (key, outcome) in outcomes {
                results.insert((key, None), outcome);
            }
            // The caller holds these keys' locks, so each one is deleted without taking another.
            for key in deferred_keys {
                let outcome = self
                    .delete_object_locked(bucket, &key, CurrentFileRemoval::Inline)
                    .await;
                results.insert((key, None), outcome);
            }
        } else {
            let keys: Vec<String> = objects.iter().map(|o| o.key.clone()).collect();
            self.delete_unversioned_keys_locked(bucket, &keys).await?;
            for obj in objects {
                results.insert(
                    (obj.key.clone(), obj.version_id.clone()),
                    Ok(DeleteResult {
                        version_id: None,
                        is_delete_marker: false,
                    }),
                );
            }
        }

        Ok(batch_reply(objects, results))
    }

    /// Removes `keys` from an unversioned bucket: their rows, then their files, except a file that
    /// a canonical key's row still owns. Callers hold the key locks.
    async fn delete_unversioned_keys_locked(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<(), StorageError> {
        let deleted = self.meta.delete_objects_by_keys(bucket, keys).await?;
        let shadowed = self
            .keys_shadowed_by_canonical(bucket, deleted.iter().map(String::as_str))
            .await?;
        let to_unlink: Vec<String> = deleted
            .into_iter()
            .filter(|key| !shadowed.contains(key))
            .collect();
        self.blobs
            .unlink_objects_batch(bucket, &to_unlink, DELETE_BLOB_CONCURRENCY)
            .await
    }

    /// Deletes `keys` (sorted, unique) that were named without a version id, for a caller that
    /// holds their key locks. The versioning state is read here, under those locks, so a bucket
    /// versioned while the batch waited takes the marker path. Returns each settled key's outcome
    /// and the keys left undone, which the caller deletes one at a time. When the state cannot be
    /// read or the unversioned delete fails, every key is left undone.
    async fn delete_marker_keys_locked(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> (
        Vec<(String, Result<DeleteResult, StorageError>)>,
        Vec<String>,
    ) {
        let versioning = match self.meta.get_versioning_state(bucket).await {
            Ok(versioning) => versioning,
            Err(error) => {
                tracing::warn!(
                    "delete markers: reading versioning state failed, deferring keys: {error}"
                );
                return (Vec::new(), keys.to_vec());
            }
        };
        match versioning {
            VersioningState::Unversioned => {
                if let Err(error) = self.delete_unversioned_keys_locked(bucket, keys).await {
                    tracing::warn!(
                        "delete markers: unversioned delete failed, deferring keys: {error}"
                    );
                    return (Vec::new(), keys.to_vec());
                }
                let outcomes = keys
                    .iter()
                    .map(|key| {
                        (
                            key.clone(),
                            Ok(DeleteResult {
                                version_id: None,
                                is_delete_marker: false,
                            }),
                        )
                    })
                    .collect();
                (outcomes, Vec::new())
            }
            versioning => self.delete_markers_locked(bucket, keys, versioning).await,
        }
    }

    /// Writes one delete marker per key of `keys` (sorted, unique) in one commit, for a caller that
    /// holds their key locks. Each key gets its own outcome, so one key that fails does not fail the
    /// others. Payloads are linked before the commit and files are removed after it. A key whose
    /// payload could not be linked, or whose marker did not land, gets no marker and no unlink here:
    /// it is returned in the second value for the caller to delete on its own.
    async fn delete_markers_locked(
        &self,
        bucket: &str,
        keys: &[String],
        versioning: VersioningState,
    ) -> (
        Vec<(String, Result<DeleteResult, StorageError>)>,
        Vec<String>,
    ) {
        let (owner, mut replaced) = match tokio::join!(
            self.bucket_owner(bucket),
            self.meta.get_replaced_entries_batch(bucket, keys)
        ) {
            (Ok(owner), Ok(replaced)) => (owner, replaced),
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!("delete markers: reading entries failed, deferring keys: {error}");
                return (Vec::new(), keys.to_vec());
            }
        };
        let (owner_id, owner_name) = owner;

        let entries_by_key: Vec<(String, ReplacedEntries)> = keys
            .iter()
            .map(|key| {
                let entries = replaced.remove(key).unwrap_or(ReplacedEntries {
                    current: None,
                    null: None,
                });
                (key.clone(), entries)
            })
            .collect();
        // A current object's payload is kept before the marker hides it: every current object in an
        // enabled bucket, and every real-id object otherwise (a suspended null is replaced, not kept).
        let payloads: Vec<(&str, &ObjectMeta)> = entries_by_key
            .iter()
            .filter_map(|(key, entries)| {
                let current = entries.current.as_ref()?;
                (versioning == VersioningState::Enabled || current.version_id.is_some())
                    .then_some((key.as_str(), current))
            })
            .collect();
        let deferred_payloads = self.link_batch_payloads(bucket, &payloads).await;

        let mut outcomes = Vec::with_capacity(keys.len());
        let mut deferred_keys: Vec<String> = Vec::new();
        let mut markers: Vec<ObjectMeta> = Vec::with_capacity(keys.len());
        let mut replaced_nulls: Vec<Option<ObjectMeta>> = Vec::with_capacity(keys.len());
        for (key, entries) in entries_by_key {
            if deferred_payloads.contains(&key) {
                deferred_keys.push(key);
                continue;
            }
            // Only a suspended delete replaces the null version. An enabled delete leaves it alone,
            // so its marker keeps its own timestamp.
            let replaced_null = match versioning {
                VersioningState::Suspended => entries.null,
                _ => None,
            };
            let version_id = match versioning {
                VersioningState::Suspended => "null".to_string(),
                _ => BlobStorage::generate_version_id(),
            };
            markers.push(ObjectMeta {
                key,
                size: 0,
                etag: String::new(),
                content_type: String::new(),
                last_modified: versioned_last_modified(replaced_null.as_ref()),
                owner_id: owner_id.clone(),
                owner_display_name: owner_name.clone(),
                acl: None,
                version_id: Some(version_id),
                is_delete_marker: true,
                checksum_algorithm: None,
                checksum_value: None,
                tags: None,
                part_sizes: None,
                compressed_size: None,
            });
            replaced_nulls.push(replaced_null);
        }
        if markers.is_empty() {
            return (outcomes, deferred_keys);
        }

        let landed: Vec<bool> = match self
            .meta
            .commit_delete_markers(bucket, &markers, versioning)
            .await
        {
            Ok(()) => vec![true; markers.len()],
            Err(error) => {
                tracing::warn!("delete markers: batch commit failed, settling each key: {error}");
                let mut landed = Vec::with_capacity(markers.len());
                for marker in &markers {
                    // The row may have been written before the error, so the cache is stale.
                    self.meta.invalidate_object(bucket, &marker.key).await;
                    match self.marker_landed(bucket, marker).await {
                        Ok(true) => landed.push(true),
                        Ok(false) => {
                            landed.push(false);
                            deferred_keys.push(marker.key.clone());
                        }
                        Err(read_error) => {
                            landed.push(false);
                            outcomes.push((marker.key.clone(), Err(read_error)));
                        }
                    }
                }
                landed
            }
        };

        let mut committed_keys: Vec<&str> = Vec::new();
        let mut replaced_null_files: Vec<(String, String)> = Vec::new();
        for ((marker, landed), replaced_null) in markers.iter().zip(landed).zip(&replaced_nulls) {
            if !landed {
                continue;
            }
            outcomes.push((
                marker.key.clone(),
                Ok(DeleteResult {
                    version_id: marker.version_id.clone(),
                    is_delete_marker: true,
                }),
            ));
            committed_keys.push(&marker.key);
            if let Some(old_null) = replaced_null
                && is_canonical_key(&marker.key)
            {
                replaced_null_files.push((marker.key.clone(), old_null.version_file_id()));
            }
        }
        self.unlink_committed_markers(bucket, &committed_keys, &replaced_null_files)
            .await;
        (outcomes, deferred_keys)
    }

    /// Hard-links the current payload of each `(key, current)` before a marker commit. Returns the
    /// keys whose payload was not linked, which the caller must leave alone. Canonical keys link
    /// concurrently; a non-canonical key shares its version directory with a canonical one, so it
    /// links alone. Every future is drained, so no link is abandoned half-way.
    async fn link_batch_payloads(
        &self,
        bucket: &str,
        payloads: &[(&str, &ObjectMeta)],
    ) -> HashSet<String> {
        let (canonical, non_canonical): (Vec<_>, Vec<_>) = payloads
            .iter()
            .copied()
            .partition(|(key, _)| is_canonical_key(key));
        let mut deferred = HashSet::new();
        let mut links = FuturesUnordered::new();
        for (key, current) in canonical {
            if links.len() == DELETE_BLOB_CONCURRENCY
                && let Some(outcome) = links.next().await
            {
                deferred.extend(outcome);
            }
            links.push(self.link_payload_or_defer(bucket, key, current));
        }
        while let Some(outcome) = links.next().await {
            deferred.extend(outcome);
        }
        for (key, current) in non_canonical {
            deferred.extend(self.link_payload_or_defer(bucket, key, current).await);
        }
        deferred
    }

    /// Links one payload, returning the key when it was not linked. A link error is logged, and
    /// the key is deferred to the per-key delete, which reports the failure on that key.
    async fn link_payload_or_defer(
        &self,
        bucket: &str,
        key: &str,
        current: &ObjectMeta,
    ) -> Option<String> {
        match self
            .blobs
            .try_link_current_payload(bucket, key, current)
            .await
        {
            Ok(true) => None,
            Ok(false) => Some(key.to_string()),
            Err(error) => {
                tracing::warn!(
                    bucket,
                    key,
                    "payload link failed, deleting key on its own: {error}"
                );
                Some(key.to_string())
            }
        }
    }

    /// Whether the row now stored for `marker`'s key is that marker, which means a batch commit
    /// that reported an error did land (a lost reply). Never writes.
    async fn marker_landed(&self, bucket: &str, marker: &ObjectMeta) -> Result<bool, StorageError> {
        let version_id = marker
            .version_id
            .as_deref()
            .expect("delete markers always carry a version id");
        match self
            .meta
            .get_object_version_meta(bucket, &marker.key, version_id)
            .await
        {
            Err(StorageError::VersionNotFound(_)) => Ok(false),
            read => is_same_write(read, marker),
        }
    }

    /// File work after a marker batch committed: unlinks the flat files the markers hide, and the
    /// null payloads they replaced. A failure here is logged, not returned, because the deletes are
    /// already committed; it can only leave files behind. Shadowed keys keep their file.
    async fn unlink_committed_markers(
        &self,
        bucket: &str,
        keys: &[&str],
        replaced_null_files: &[(String, String)],
    ) {
        match self
            .keys_shadowed_by_canonical(bucket, keys.iter().copied())
            .await
        {
            Ok(shadowed) => {
                let to_unlink: Vec<String> = keys
                    .iter()
                    .filter(|key| !shadowed.contains(**key))
                    .map(|key| key.to_string())
                    .collect();
                if let Err(error) = self
                    .blobs
                    .unlink_objects_batch(bucket, &to_unlink, DELETE_BLOB_CONCURRENCY)
                    .await
                {
                    tracing::warn!("delete markers: unlinking hidden files failed: {error}");
                }
            }
            Err(error) => {
                tracing::warn!("delete markers: skipped unlinking hidden files: {error}");
            }
        }
        if !replaced_null_files.is_empty()
            && let Err(error) = self
                .blobs
                .unlink_version_blobs_batch(bucket, replaced_null_files, DELETE_BLOB_CONCURRENCY)
                .await
        {
            tracing::warn!("delete markers: unlinking replaced null files failed: {error}");
        }
    }

    /// Deletes explicit version pairs for a caller that holds their key locks. A `null` pair names
    /// its payload by the row's `last_modified`, so that row is read before the delete. Payloads go
    /// before the current object is synced, and a promoted version's restore must not be followed
    /// by an unlink of the flat file.
    async fn delete_version_pairs_locked(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<DeletedVersion>, StorageError> {
        let mut null_keys: Vec<String> = pairs
            .iter()
            .filter(|(_, version_id)| version_id == "null")
            .map(|(key, _)| key.clone())
            .collect();
        null_keys.sort_unstable();
        null_keys.dedup();
        let null_file_ids: HashMap<String, String> = if null_keys.is_empty() {
            HashMap::new()
        } else {
            self.meta
                .get_replaced_entries_batch(bucket, &null_keys)
                .await?
                .into_iter()
                .filter_map(|(key, entries)| entries.null.map(|null| (key, null.version_file_id())))
                .collect()
        };

        let deleted = self
            .meta
            .delete_object_versions_batch(bucket, pairs)
            .await?;
        let unlink_pairs: Vec<(String, String)> = deleted
            .iter()
            .filter_map(|deleted_version| {
                if deleted_version.version_id != "null" {
                    return Some((
                        deleted_version.key.clone(),
                        deleted_version.version_id.clone(),
                    ));
                }
                // A non-canonical key shares its null file with the canonical key.
                if !is_canonical_key(&deleted_version.key) {
                    return None;
                }
                // Every deleted null row was read above under the same key lock.
                null_file_ids
                    .get(&deleted_version.key)
                    .map(|file_id| (deleted_version.key.clone(), file_id.clone()))
            })
            .collect();
        self.blobs
            .unlink_version_blobs_batch(bucket, &unlink_pairs, DELETE_BLOB_CONCURRENCY)
            .await?;

        let mut changed_keys: Vec<&str> = deleted
            .iter()
            .filter(|version| version.current_changed)
            .map(|version| version.key.as_str())
            .collect();
        changed_keys.sort_unstable();
        changed_keys.dedup();
        let shadowed_keys = self
            .keys_shadowed_by_canonical(bucket, changed_keys.iter().copied())
            .await?;
        let (canonical_keys, non_canonical_keys): (Vec<&str>, Vec<&str>) = changed_keys
            .into_iter()
            .filter(|key| !shadowed_keys.contains(*key))
            .partition(|key| is_canonical_key(key));

        // Canonical keys are read in one batch. Each one's current file is restored or unlinked as
        // `sync_current_blobs_after_version_change` does for a single key.
        let mut current_entries = if canonical_keys.is_empty() {
            HashMap::new()
        } else {
            let owned_keys: Vec<String> =
                canonical_keys.iter().map(|key| key.to_string()).collect();
            self.meta
                .get_replaced_entries_batch(bucket, &owned_keys)
                .await?
        };
        let mut restores: Vec<(String, String)> = Vec::new();
        let mut unlink_keys: Vec<String> = Vec::new();
        for key in &canonical_keys {
            match current_entries
                .remove(*key)
                .and_then(|entries| entries.current)
            {
                Some(meta) if !meta.is_delete_marker => {
                    restores.push((key.to_string(), meta.version_file_id()));
                }
                _ => unlink_keys.push(key.to_string()),
            }
        }
        // Every restore is awaited before the first error is returned, so none is left in flight.
        let restore_results: Vec<Result<(), StorageError>> = futures::stream::iter(restores)
            .map(|(key, file_id)| async move {
                self.blobs
                    .restore_current_from_version(bucket, &key, &file_id)
                    .await
            })
            .buffer_unordered(DELETE_BLOB_CONCURRENCY)
            .collect()
            .await;
        let unlink_result = self
            .blobs
            .unlink_objects_batch(bucket, &unlink_keys, DELETE_BLOB_CONCURRENCY)
            .await;
        restore_results
            .into_iter()
            .collect::<Result<(), StorageError>>()?;
        unlink_result?;

        for key in &non_canonical_keys {
            self.sync_current_blobs_after_version_change(bucket, key)
                .await?;
        }
        Ok(deleted)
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
            last_modified: crate::db::repos::format_ts(chrono::Utc::now()),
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
        let publish_tasks = self.publish_tasks.clone();
        // Runs in its own task so a dropped request cannot stop the swap between the rename and
        // the row write.
        self.publish_tasks
            .spawn(async move {
                let _upload_guard = upload_locks.read(&upload_id_owned).await;
                let _part_guard = part_locks.lock(&bucket_owned, &part_key).await;
                meta.get_multipart_upload(&upload_id_owned).await?;
                let published =
                    publish_file_over_previous(staged.temp, part_path, backup_path).await?;
                if let Err(error) = meta.upsert_part(&upload_id_owned, &committed_part).await {
                    meta.invalidate_parts(&upload_id_owned).await;
                    settle_failed_write("upsert_part", error, || {
                        let meta = Arc::clone(&meta);
                        let upload_id = upload_id_owned.clone();
                        let written = committed_part.clone();
                        async move {
                            match meta
                                .get_part_uncached(&upload_id, written.part_number)
                                .await
                            {
                                Ok(Some(row)) => Ok(row.etag == written.etag
                                    && row.size == written.size
                                    && row.last_modified == written.last_modified),
                                Ok(None) => Ok(false),
                                Err(error) => Err(error),
                            }
                        }
                    })
                    .await?;
                }
                published.commit(&publish_tasks);
                Ok::<(), StorageError>(())
            })
            .await
            .map_err(|error| StorageError::Io(std::io::Error::other(error)))??;

        Ok(part)
    }

    async fn complete_multipart_upload_inner(
        &self,
        bucket: &str,
        key: &str,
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

        let _upload_guard = self.upload_locks.write(upload_id).await;
        // Checked under the lock, so a Complete that waited behind the first one finds its result.
        if let Some(completed) = self.completed_uploads.lookup(upload_id) {
            if completed.bucket != bucket
                || completed.key != key
                || completed.parts.as_slice() != parts
            {
                return Err(StorageError::UploadNotFound(upload_id.to_string()));
            }
            self.remove_completed_upload_rows(bucket, upload_id).await;
            return Ok(completed.result);
        }
        let (upload_meta, listed_parts) = self.meta.load_multipart_session(upload_id).await?;
        if upload_meta.bucket != bucket || upload_meta.key != key {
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
        let side_rows = upload_meta.side_rows;
        // The version id and last_modified are assigned by `finalize_written_object` under the key lock.
        let object_meta = ObjectMeta {
            key: upload_meta.key.clone(),
            size: written.size,
            etag: written.etag.clone(),
            content_type: upload_meta.content_type,
            last_modified: String::new(),
            owner_id: prep.owner_id.clone(),
            owner_display_name: prep.owner_display_name.clone(),
            acl: side_rows.acl,
            version_id: None,
            is_delete_marker: false,
            checksum_algorithm,
            checksum_value: checksum_value.clone(),
            tags: side_rows.tags,
            part_sizes: Some(part_sizes),
            compressed_size: written.compressed_size,
        };

        let result = self
            .finalize_written_object(bucket, &upload_meta.key, object_meta, written, prep)
            .await?;

        self.completed_uploads.insert(
            upload_id.to_string(),
            CompletedUpload {
                bucket: bucket.to_string(),
                key: key.to_string(),
                parts: parts.to_vec(),
                result: result.clone(),
            },
        );
        self.remove_completed_upload_rows(bucket, upload_id).await;

        Ok(result)
    }

    /// Removes an upload's row and part files once its object is stored. A failure is logged, not
    /// returned, since the object is already stored; a retry runs the removal again.
    async fn remove_completed_upload_rows(&self, bucket: &str, upload_id: &str) {
        match self.meta.abort_multipart_upload(upload_id).await {
            Ok(()) | Err(StorageError::UploadNotFound(_)) => {}
            Err(error) => tracing::warn!("complete: removing upload {upload_id} failed: {error}"),
        }
        if let Err(error) = self.blobs.remove_upload_dir(bucket, upload_id).await {
            tracing::warn!("complete: removing upload directory {upload_id} failed: {error}");
        }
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
                    true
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
        let versioned = self.meta.fetch_put_bucket_context(bucket).await?.versioning
            != VersioningState::Unversioned;
        let objects: Vec<BatchDeleteObject> = due_keys
            .into_iter()
            .map(|key| BatchDeleteObject {
                key,
                version_id: None,
            })
            .collect();
        let outcomes = self
            .delete_objects_batch_locked(bucket, versioned, &objects)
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
                    true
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
            let deleted = self
                .delete_version_pairs_locked(bucket, &[(key.to_string(), version_id.to_string())])
                .await?;
            return Ok(DeleteResult {
                version_id: Some(version_id.to_string()),
                is_delete_marker: deleted
                    .first()
                    .is_some_and(|version| version.is_delete_marker),
            });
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

    async fn repair_orphaned_meta(
        &self,
        cache_dir: Option<&str>,
        orphans: &[crate::db::repos::MetaBlobRef],
    ) -> Result<u64, StorageError> {
        super::orphans::delete_orphaned_meta(self, cache_dir, orphans).await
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

    async fn copy_stored_object(
        &self,
        source_bucket: &str,
        source_key: &str,
        source_version_id: Option<&str>,
        destination_bucket: &str,
        destination_key: &str,
        content_type: Option<&str>,
        requested_checksum: Option<ChecksumAlgorithm>,
        side_rows: ObjectSideRows,
    ) -> Result<Option<PutResult>, StorageError> {
        let t = std::time::Instant::now();
        let result = self
            .copy_stored_object_inner(
                source_bucket,
                source_key,
                source_version_id,
                destination_bucket,
                destination_key,
                content_type,
                requested_checksum,
                side_rows,
            )
            .await;
        if let Ok(Some(put)) = &result {
            self.record("put_object", t.elapsed(), put.size);
        }
        result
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
        side_rows: ObjectSideRows,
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
                side_rows,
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
            let meta = self.readable_meta(bucket, key).await?;
            let versioned = self.bucket_is_versioned(bucket).await?;
            match self.blobs.open_object(bucket, key, &meta, versioned).await {
                Ok(stream) => Ok((stream, meta)),
                Err(error) => {
                    let Some(fresh) = self
                        .fresh_row_after_missing_payload(bucket, key, None, &meta, &error, false)
                        .await?
                    else {
                        return Err(error);
                    };
                    let stream = self
                        .blobs
                        .open_object(bucket, key, &fresh, versioned)
                        .await?;
                    Ok((stream, fresh))
                }
            }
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
            let meta = self.readable_meta(bucket, key).await?;
            let versioned = self.bucket_is_versioned(bucket).await?;
            match self
                .blobs
                .open_object_range(bucket, key, &meta, offset, length, versioned)
                .await
            {
                Ok(stream) => Ok((stream, meta)),
                Err(error) => {
                    let Some(fresh) = self
                        .fresh_row_after_missing_payload(bucket, key, None, &meta, &error, false)
                        .await?
                    else {
                        return Err(error);
                    };
                    let stream = self
                        .blobs
                        .open_object_range(bucket, key, &fresh, offset, length, versioned)
                        .await?;
                    Ok((stream, fresh))
                }
            }
        }
        .await;
        let bytes = if result.is_ok() { length } else { 0 };
        self.record("get_object_range", t.elapsed(), bytes);
        result
    }

    async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError> {
        let t = std::time::Instant::now();
        let result = self.readable_meta(bucket, key).await;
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
        let versioned = self.bucket_is_versioned(bucket).await?;
        match self
            .blobs
            .open_object_range(bucket, key, meta, offset, length, versioned)
            .await
        {
            Ok(stream) => Ok(stream),
            Err(error) => {
                let Some(fresh) = self
                    .fresh_row_after_missing_payload(bucket, key, None, meta, &error, true)
                    .await?
                else {
                    return Err(error);
                };
                self.blobs
                    .open_object_range(bucket, key, &fresh, offset, length, versioned)
                    .await
            }
        }
    }

    async fn get_object_tagging(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<HashMap<String, String>, StorageError> {
        validate_key(key)?;
        self.meta.get_object_tags(bucket, key).await
    }

    async fn get_object_version_tagging(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<HashMap<String, String>, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        Ok(meta.tags.unwrap_or_default())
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
        side_rows: ObjectSideRows,
    ) -> Result<MultipartUploadMeta, StorageError> {
        let t = std::time::Instant::now();
        let result = async {
            validate_bucket_name(bucket)?;
            validate_new_key(key)?;
            let upload_id = uuid::Uuid::new_v4().to_string();
            self.blobs.ensure_upload_dir(bucket, &upload_id).await?;

            let meta = MultipartUploadMeta {
                upload_id: upload_id.clone(),
                bucket: bucket.to_string(),
                key: key.to_string(),
                content_type: content_type.to_string(),
                initiated: crate::db::repos::format_ts(chrono::Utc::now()),
                checksum_algorithm,
                side_rows,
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
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<PutResult, StorageError> {
        let t = std::time::Instant::now();
        // Runs in its own task so a dropped request cannot stop the object swap halfway, as
        // UploadPart does.
        let storage = self.clone();
        let bucket_owned = bucket.to_string();
        let key_owned = key.to_string();
        let upload_id_owned = upload_id.to_string();
        let parts_owned = parts.to_vec();
        let result = match self
            .publish_tasks
            .spawn(async move {
                storage
                    .complete_multipart_upload_inner(
                        &bucket_owned,
                        &key_owned,
                        &upload_id_owned,
                        &parts_owned,
                    )
                    .await
            })
            .await
        {
            Ok(result) => result,
            Err(error) => Err(StorageError::Io(std::io::Error::other(error))),
        };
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
        let _upload_guard = self.upload_locks.write(upload_id).await;
        self.completed_uploads.remove(upload_id);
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
        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        // A current null has no version id, so its bytes are the current object's.
        if meta.version_id.is_none() {
            return self.get_object(bucket, key).await;
        }
        match self
            .blobs
            .open_version(bucket, key, &meta.version_file_id(), &meta)
            .await
        {
            Ok(stream) => Ok((stream, meta)),
            Err(error) => {
                let Some(fresh) = self
                    .fresh_row_after_missing_payload(
                        bucket,
                        key,
                        Some(version_id),
                        &meta,
                        &error,
                        false,
                    )
                    .await?
                else {
                    return Err(error);
                };
                let stream = self
                    .blobs
                    .open_version(bucket, key, &fresh.version_file_id(), &fresh)
                    .await?;
                Ok((stream, fresh))
            }
        }
    }

    async fn open_version_range(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        offset: u64,
        length: u64,
    ) -> Result<ByteStream, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        // A current null has no version id, so its bytes are the current object's.
        let Some(version_id) = meta.version_id.as_deref() else {
            return self.open_range(bucket, key, meta, offset, length).await;
        };
        match self
            .blobs
            .open_version_range(bucket, key, &meta.version_file_id(), meta, offset, length)
            .await
        {
            Ok(stream) => Ok(stream),
            Err(error) => {
                let Some(fresh) = self
                    .fresh_row_after_missing_payload(
                        bucket,
                        key,
                        Some(version_id),
                        meta,
                        &error,
                        true,
                    )
                    .await?
                else {
                    return Err(error);
                };
                self.blobs
                    .open_version_range(
                        bucket,
                        key,
                        &fresh.version_file_id(),
                        &fresh,
                        offset,
                        length,
                    )
                    .await
            }
        }
    }

    async fn head_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ObjectMeta, StorageError> {
        validate_bucket_name(bucket)?;
        validate_key(key)?;
        let meta = self
            .meta
            .get_object_version_meta(bucket, key, version_id)
            .await?;
        if meta.is_delete_marker {
            return Err(StorageError::NotFound(key.to_string()));
        }
        if meta.version_id.is_none() {
            return self.head_object(bucket, key).await;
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

    async fn drain_publish_tasks(&self, timeout: Duration) {
        self.publish_tasks.close();
        if tokio::time::timeout(timeout, self.publish_tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                "shutdown: publish tasks still running after {}s",
                timeout.as_secs()
            );
        }
    }

    async fn housekeeping_sweep(
        &self,
        stale_after: chrono::Duration,
        temp_scope: TempSweepScope,
    ) -> (u64, u64) {
        let stale_before = chrono::Utc::now() - stale_after;
        let stale_uploads = self
            .meta
            .list_stale_uploads(stale_before)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("housekeeping: listing stale uploads failed: {error}");
                Vec::new()
            });
        let mut uploads_removed = 0;
        for (bucket, upload_id) in stale_uploads {
            match self.abort_multipart_upload(&bucket, &upload_id).await {
                Ok(()) => uploads_removed += 1,
                // Finished or removed since the listing; nothing left to do.
                Err(StorageError::UploadNotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(
                        "housekeeping: removing stale upload {bucket}/{upload_id} failed: {error}"
                    );
                }
            }
        }
        // Upload directories with no row are left by older versions. Each is re-checked under the
        // upload's lock, and only a database answer of "no such upload" lets it go.
        let stale_dir_before = std::time::SystemTime::from(stale_before);
        for (bucket, upload_id) in self
            .blobs
            .stale_upload_dir_candidates(stale_dir_before)
            .await
        {
            let _upload_guard = self.upload_locks.write(&upload_id).await;
            match self.meta.get_multipart_upload(&upload_id).await {
                Err(StorageError::UploadNotFound(_)) => {}
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(
                        "housekeeping: looking up upload {upload_id} failed, keeping its directory: {error}"
                    );
                    continue;
                }
            }
            if self
                .blobs
                .remove_stale_upload_dirs(&bucket, &upload_id, stale_dir_before)
                .await
            {
                uploads_removed += 1;
            }
        }
        let temp_removed = self.blobs.housekeeping_temp_sweep(temp_scope).await;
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

#[cfg(test)]
mod delete_unlink_race_tests {
    use super::*;
    use crate::storage::blob::MAX_PENDING_BACKGROUND_UNLINKS;
    use crate::storage::cache::CacheLayer;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    const BUCKET: &str = "bucket-a";
    const KEY: &str = "obj.txt";
    const OLD_BYTES: &[u8] = b"old bytes";
    const NEW_BYTES: &[u8] = b"new bytes uploaded after the delete";

    /// A write-back delete's data-dir unlink must not run after a re-upload of the same key has
    /// been flushed, or the unlink deletes the new object's data-dir copy.
    #[tokio::test]
    async fn reupload_waits_for_the_pending_unlink_of_the_deleted_object() {
        let data_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let data_buckets = data_root.path().join("buckets");
        let cache = Arc::new(
            CacheLayer::new(
                cache_root.path().to_str().unwrap(),
                data_buckets,
                1 << 20,
                true,
                Duration::from_secs(30),
            )
            .await
            .unwrap(),
        );
        cache.clone().spawn_scan_task();
        let gate = Arc::new(Semaphore::new(0));
        let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
            .await
            .unwrap()
            .with_cache(Arc::clone(&cache))
            .with_unlink_gate(Arc::clone(&gate));
        let data_path = blobs.object_path(BUCKET, KEY);
        tokio::fs::create_dir_all(data_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&data_path, OLD_BYTES).await.unwrap();
        let key_locks = Arc::new(KeyLocks::new());

        let delete_guard = Arc::new(key_locks.lock(BUCKET, KEY).await);
        tokio::time::timeout(
            Duration::from_secs(5),
            blobs.unlink_object_in_background(BUCKET, KEY, delete_guard),
        )
        .await
        .expect("delete waited for the data-dir unlink")
        .unwrap();

        let cache_path = cache.object_path(BUCKET, KEY);
        let mut reupload = tokio::spawn({
            let key_locks = Arc::clone(&key_locks);
            let cache = Arc::clone(&cache);
            let cache_path = cache_path.clone();
            async move {
                let _key_guard = key_locks.lock(BUCKET, KEY).await;
                tokio::fs::create_dir_all(cache_path.parent().unwrap())
                    .await
                    .unwrap();
                tokio::fs::write(&cache_path, NEW_BYTES).await.unwrap();
                cache.mark_dirty(BUCKET, KEY, NEW_BYTES.len() as u64).await;
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut reupload)
                .await
                .is_err(),
            "re-upload ran while the delete's data-dir unlink was still pending"
        );

        gate.add_permits(1);
        reupload.await.unwrap();
        cache.flush_dirty().await.unwrap();
        assert_eq!(tokio::fs::read(&data_path).await.unwrap(), NEW_BYTES);
    }

    #[tokio::test]
    async fn queued_background_unlinks_are_bounded() {
        let data_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let cache = Arc::new(
            CacheLayer::new(
                cache_root.path().to_str().unwrap(),
                data_root.path().join("buckets"),
                1 << 20,
                true,
                Duration::from_secs(30),
            )
            .await
            .unwrap(),
        );
        cache.clone().spawn_scan_task();
        let gate = Arc::new(Semaphore::new(0));
        let blobs = Arc::new(
            BlobStorage::new(data_root.path().to_str().unwrap())
                .await
                .unwrap()
                .with_cache(Arc::clone(&cache))
                .with_unlink_gate(Arc::clone(&gate)),
        );
        let key_locks = Arc::new(KeyLocks::new());

        for index in 0..MAX_PENDING_BACKGROUND_UNLINKS {
            let key = format!("pending-{index}");
            let key_guard = Arc::new(key_locks.lock(BUCKET, &key).await);
            tokio::time::timeout(
                Duration::from_secs(5),
                blobs.unlink_object_in_background(BUCKET, &key, key_guard),
            )
            .await
            .expect("an unlink within the bound waited")
            .unwrap();
        }

        let overflow_guard = Arc::new(key_locks.lock(BUCKET, "pending-overflow").await);
        let mut overflow = tokio::spawn({
            let blobs = Arc::clone(&blobs);
            async move {
                blobs
                    .unlink_object_in_background(BUCKET, "pending-overflow", overflow_guard)
                    .await
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut overflow)
                .await
                .is_err(),
            "an unlink beyond the bound was queued while the others were pending"
        );

        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), overflow)
            .await
            .expect("the unlink waited after a pending slot freed")
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod key_lock_tests {
    use super::KeyLocks;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const BUCKET: &str = "bucket-a";

    #[test]
    fn non_canonical_spellings_share_a_lock_with_their_canonical_key() {
        for (spelling, canonical) in [
            ("a//b", "a/b"),
            ("a/./b", "a/b"),
            ("./a/b", "a/b"),
            ("a/b/.", "a/b"),
            ("g//", "g/"),
            ("g/./", "g/"),
        ] {
            assert_eq!(
                KeyLocks::key_hash(BUCKET, spelling),
                KeyLocks::key_hash(BUCKET, canonical),
                "{spelling} should lock with {canonical}"
            );
        }
    }

    #[tokio::test]
    async fn held_key_does_not_block_2000_other_keys() {
        let key_locks = Arc::new(KeyLocks::new());
        let _held = key_locks.lock(BUCKET, "held").await;

        let mut guards = Vec::new();
        let locked_all = tokio::time::timeout(Duration::from_secs(5), async {
            for index in 0..2000 {
                guards.push(key_locks.lock(BUCKET, &format!("other-{index}")).await);
            }
        })
        .await;

        assert!(locked_all.is_ok(), "other keys waited for the held key");
        assert_eq!(guards.len(), 2000);
    }

    #[tokio::test]
    async fn same_key_and_alias_spelling_wait_for_the_holder() {
        let key_locks = Arc::new(KeyLocks::new());
        let _held = key_locks.lock(BUCKET, "a/b").await;

        for spelling in ["a/b", "a//b"] {
            let waited =
                tokio::time::timeout(Duration::from_millis(100), key_locks.lock(BUCKET, spelling))
                    .await;
            assert!(waited.is_err(), "{spelling} locked while a/b was held");
        }
    }

    #[tokio::test]
    async fn table_is_empty_once_guards_drop() {
        let key_locks = Arc::new(KeyLocks::new());
        {
            let _first = key_locks.lock(BUCKET, "a/b").await;
            let _second = key_locks.lock(BUCKET, "c").await;
            assert_eq!(key_locks.len(), 2);
        }

        assert_eq!(key_locks.len(), 0);
    }

    #[tokio::test]
    async fn cancelled_waiter_leaves_no_entry() {
        let key_locks = Arc::new(KeyLocks::new());
        let held = key_locks.lock(BUCKET, "a/b").await;

        let cancelled =
            tokio::time::timeout(Duration::from_millis(50), key_locks.lock(BUCKET, "a//b")).await;
        assert!(cancelled.is_err());
        assert_eq!(key_locks.len(), 1);

        drop(held);
        assert_eq!(key_locks.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn contending_tasks_on_one_key_never_overlap() {
        let key_locks = Arc::new(KeyLocks::new());
        let inside = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..64 {
            let key_locks = Arc::clone(&key_locks);
            let inside = Arc::clone(&inside);
            tasks.push(tokio::spawn(async move {
                let _guard = key_locks.lock(BUCKET, "shared").await;
                assert_eq!(
                    inside.fetch_add(1, Ordering::SeqCst),
                    0,
                    "two holders overlapped"
                );
                tokio::task::yield_now().await;
                inside.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(key_locks.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guards_dropped_at_once_leave_no_entry() {
        let key_locks = Arc::new(KeyLocks::new());
        for _ in 0..20_000 {
            let held = key_locks.lock(BUCKET, "shared").await;
            let waiter = tokio::spawn({
                let key_locks = Arc::clone(&key_locks);
                async move { drop(key_locks.lock(BUCKET, "shared").await) }
            });
            tokio::task::yield_now().await;
            drop(held);
            waiter.await.unwrap();
            assert_eq!(key_locks.len(), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lock_many_with_duplicates_and_opposite_order_does_not_deadlock() {
        let key_locks = Arc::new(KeyLocks::new());
        let mut tasks = Vec::new();
        for _ in 0..50 {
            let forward = Arc::clone(&key_locks);
            tasks.push(tokio::spawn(async move {
                let _guards = forward
                    .lock_many(BUCKET, ["a", "b", "a", "c"].into_iter())
                    .await;
                tokio::task::yield_now().await;
            }));
            let backward = Arc::clone(&key_locks);
            tasks.push(tokio::spawn(async move {
                let _guards = backward
                    .lock_many(BUCKET, ["c", "b", "a", "b"].into_iter())
                    .await;
            }));
        }

        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            for task in tasks {
                task.await.unwrap();
            }
        })
        .await;

        assert!(finished.is_ok(), "lock_many deadlocked");
        assert_eq!(key_locks.len(), 0);
    }
}

#[cfg(test)]
mod settle_failed_write_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn lost_reply_error() -> StorageError {
        StorageError::InvalidKey("reply lost".into())
    }

    #[tokio::test]
    async fn lost_reply_for_a_committed_row_counts_as_committed() {
        let result = settle_failed_write("upsert_object", lost_reply_error(), || async {
            Ok::<bool, StorageError>(true)
        })
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn failed_write_whose_row_is_not_this_write_is_an_error() {
        let result = settle_failed_write("upsert_object", lost_reply_error(), || async {
            Ok::<bool, StorageError>(false)
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn unreadable_row_is_retried_then_restored() {
        let attempts = AtomicU32::new(0);
        let result = settle_failed_write("upsert_object", lost_reply_error(), || {
            attempts.fetch_add(1, Ordering::Relaxed);
            async { Err::<bool, StorageError>(StorageError::InvalidKey("read failed".into())) }
        })
        .await;
        assert!(result.is_err());
        assert!(attempts.load(Ordering::Relaxed) > 1, "read was not retried");
    }
}
