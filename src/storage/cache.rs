use super::disk_cache_state::{CacheStateHandle, DiskCacheState, ObjectKey};
use super::metadata::MetadataStore;
use super::{ObjectMeta, StorageError};
use crate::metrics::{MetricsRegistry, cache_name};
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::fs;
use tokio::sync::Notify;

/// Reads the committed metadata row of an object. The row says which payload length is the
/// committed one, which the cache needs after a restart to tell its own leftovers from data.
#[async_trait]
pub trait PayloadRows: Send + Sync {
    /// Returns `None` when the object has no current row.
    async fn current_row(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectMeta>, StorageError>;
}

/// Answers [`PayloadRows`] from the metadata store's current-object read.
pub struct MetadataPayloadRows {
    meta: Arc<dyn MetadataStore>,
}

impl MetadataPayloadRows {
    pub fn new(meta: Arc<dyn MetadataStore>) -> Self {
        Self { meta }
    }
}

#[async_trait]
impl PayloadRows for MetadataPayloadRows {
    async fn current_row(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectMeta>, StorageError> {
        match self.meta.get_object_meta(bucket, key).await {
            Ok(meta) => Ok(Some(meta)),
            Err(StorageError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

const INDEX_MAGIC: &[u8; 4] = b"MXIO";
const INDEX_VERSION: u8 = 1;
/// Slack before the index save time. Writes stamped just before the snapshot still count as
/// possibly unsaved, since ctime and the snapshot time are read separately.
const INDEX_SAVE_SLACK: Duration = Duration::from_secs(2);

/// Keys whose range reads are tracked for admission. Past this many, the map is cleared, so a
/// scan over many keys cannot grow it without bound.
const RANGE_CREDIT_MAX_KEYS: usize = 10_000;

/// Bytes a partial miss adds to its key's credit at least, about what one hard-disk seek costs.
/// Small ranges therefore cannot earn credit cheaply: each one costs a seek to read.
const RANGE_SEEK_BYTES: u64 = 1 << 20;

/// Credit a partial-miss key must reach before its fill may start: `size / this`. Range reads
/// must cover a quarter of the object, so a few small ranges do not copy the whole object.
const RANGE_CREDIT_SIZE_DIVISOR: u64 = 4;

/// While a whole-object read's fill has no room, the running fills other than the largest one,
/// plus the new fill, may not pass `max_size / this`. Parallel downloads of large objects cannot
/// flush the cache, while the largest copy in flight does not block small reads.
const READ_FILL_SHARE_DIVISOR: u64 = 4;

/// Dirty keys a flush copies at once. Keys go in (bucket, key) order, so a few neighbours share a
/// folder; more than a few in flight would seek a spinning data disk between many folders.
const FLUSH_CONCURRENCY: usize = 4;

const CACHE_FULL_MESSAGE: &str = "cache full and no clean entries to evict";

/// Index contents plus the time the index was saved.
type LoadedIndex = (Vec<(String, String, u64)>, HashSet<ObjectKey>, SystemTime);

pub struct CacheLayer {
    cache_dir: PathBuf,
    buckets_dir: PathBuf,
    data_buckets_dir: PathBuf,
    max_size: u64,
    writeback: bool,
    flush_interval: Duration,
    state: Arc<DiskCacheState>,
    state_handle: CacheStateHandle,
    writeback_halted: AtomicBool,
    scan_complete: AtomicBool,
    scan_ready: Notify,
    dirty_scan_complete: AtomicBool,
    dirty_scan_ready: Notify,
    /// Set when LRU was seeded from .lru-index.bin; tells spawn_scan_task to run
    /// a merge scan (discover/drop) rather than a full replace scan.
    index_loaded: AtomicBool,
    /// Merge scan finished (index-loaded restarts only). Writers use `scan_complete`.
    merge_scan_complete: AtomicBool,
    /// The startup scan has found every unflushed file. Until then (or for good, if the scan
    /// fails) writeback does not save the index and checks clean victims before evicting them.
    unflushed_files_known: AtomicBool,
    /// When this process created the layer. Writes ctime-stamped after this are handled by PUTs.
    started_at: SystemTime,
    /// Save time of the loaded index. Cache writes after it may be missing from the index.
    index_saved_at: Option<SystemTime>,
    /// Hash of the encoded index last written by this process; `None` until a write succeeds.
    saved_index_hash: tokio::sync::Mutex<Option<u64>>,
    metrics: Option<Arc<MetricsRegistry>>,
    write_tracker: std::sync::Mutex<WriteTracker>,
    /// Runs one flush at a time. Two overlapping flushes could copy the same key and race their
    /// renames onto the data disk, leaving an older copy in place.
    flush_lock: tokio::sync::Mutex<()>,
    /// Set once at startup, before the scan can flush. Unset in unit tests, where the flush
    /// then trusts the cache file as it always has.
    payload_rows: OnceLock<Arc<dyn PayloadRows>>,
    /// Notified when a flush install leaves `WriteTracker::installing`. Waiters re-check the set.
    install_ended: Notify,
    /// Test seam: each install waits for a permit from this semaphore before its rename.
    #[cfg(test)]
    install_gate: Option<Arc<tokio::sync::Semaphore>>,
}

/// Publish pins and flush bookkeeping, behind one lock so a flush's "unchanged since the copy"
/// check and its mark-clean are atomic with respect to new pins.
#[derive(Default)]
struct WriteTracker {
    /// Keys whose cache file is being swapped or is waiting for its row. Eviction, flush and
    /// read-path deletion leave these alone.
    publishing: HashSet<ObjectKey>,
    /// Pin sequence taken when an unflushed key was last pinned. A flush copy is only trusted to
    /// mark the key clean if this value is unchanged when the copy finishes.
    pin_sequence: HashMap<ObjectKey, u64>,
    next_pin_sequence: u64,
    /// Read-miss fills that may still link a cache file, keyed by object, with their ids. A
    /// publish pin removes the key's entry, which cancels the fill: its install then finds no
    /// matching id. Concurrent misses cannot both start a fill for the same key.
    active_fills: HashMap<ObjectKey, u64>,
    next_fill_id: u64,
    /// Range-miss credit per key since its last fill started or was restarted. A partial miss
    /// fills only once the credit covers a quarter of the object; see `start_fill`.
    range_credit: HashMap<ObjectKey, RangeCredit>,
    /// Size of each read fill still copying, by fill id. An entry stays until its fill task ends,
    /// even if the fill was cancelled, since the copy keeps using disk until then.
    filling: HashMap<u64, u64>,
    /// Sum of the sizes in `filling`.
    filling_bytes: u64,
    /// Data-disk paths a flush install is renaming onto, from its claim until its clean mark. Keyed
    /// by path, so keys that name the same file wait on each other. See `install_flushed_copy`.
    installing: HashSet<PathBuf>,
}

/// Range-miss credit of one key. `since` is the LRU clock when the credit started, so an entry
/// whose use stamp is below it was last read before the credit was earned.
#[derive(Clone, Copy)]
struct RangeCredit {
    bytes: u64,
    since: u64,
}

impl WriteTracker {
    /// Drops pin sequences for keys that are neither dirty nor publishing, so failed new writes
    /// do not leave entries behind.
    fn prune_pin_sequences(&mut self, dirty: &HashSet<ObjectKey>) {
        let publishing = &self.publishing;
        self.pin_sequence
            .retain(|key, _| dirty.contains(key) || publishing.contains(key));
    }

    /// Adds one partial miss of `requested` bytes to the key's credit, counted as at least a seek.
    /// A key without credit starts one at LRU clock `clock_now`. At the key cap, keys with no more
    /// than a seek of credit are dropped first; the whole map is cleared only if over half the cap
    /// is still left, so keys that earned real credit are not lost to a scan of one-off misses.
    /// Returns the credit after the add.
    fn add_range_credit(
        &mut self,
        object_key: &ObjectKey,
        requested: u64,
        clock_now: u64,
    ) -> RangeCredit {
        if !self.range_credit.contains_key(object_key)
            && self.range_credit.len() >= RANGE_CREDIT_MAX_KEYS
        {
            self.range_credit
                .retain(|_, credit| credit.bytes > RANGE_SEEK_BYTES);
            if self.range_credit.len() > RANGE_CREDIT_MAX_KEYS / 2 {
                self.range_credit.clear();
            }
        }
        let credit = self
            .range_credit
            .entry(object_key.clone())
            .or_insert(RangeCredit {
                bytes: 0,
                since: clock_now,
            });
        credit.bytes = credit.bytes.saturating_add(requested.max(RANGE_SEEK_BYTES));
        *credit
    }
}

/// Holds a publishing pin on one key. Dropping it unpins the key, so a request that is cancelled
/// mid-publish still releases the pin.
pub struct PublishPin {
    layer: Arc<CacheLayer>,
    key: ObjectKey,
}

impl Drop for PublishPin {
    fn drop(&mut self) {
        self.layer
            .write_tracker
            .lock()
            .unwrap()
            .publishing
            .remove(&self.key);
    }
}

/// Ends a read-miss fill when dropped. The fill task holds it, so a task that panics or is
/// aborted still releases the fill's bytes and its key.
struct FillGuard {
    layer: Arc<CacheLayer>,
    object_key: ObjectKey,
    fill_id: u64,
}

impl Drop for FillGuard {
    fn drop(&mut self) {
        self.layer
            .finish_fill(&self.object_key.0, &self.object_key.1, self.fill_id);
    }
}

/// Releases a flush install's data path when dropped, then wakes the waiters. The install's
/// blocking task owns it, so the claim ends however that task does: success, error, panic, or the
/// flush future being dropped first.
struct InstallGuard {
    layer: Arc<CacheLayer>,
    data_path: PathBuf,
}

impl Drop for InstallGuard {
    fn drop(&mut self) {
        self.layer
            .write_tracker
            .lock()
            .unwrap()
            .installing
            .remove(&self.data_path);
        self.layer.install_ended.notify_waiters();
    }
}

/// What a flush did with one dirty key.
enum FlushOutcome {
    /// Copied to the data disk, `size` bytes.
    Copied { size: u64 },
    /// Left dirty on purpose: pinned, superseded, or already gone.
    Skipped,
    /// Left dirty after an error, which makes the flush fail.
    Failed,
}

impl CacheLayer {
    pub async fn new(
        cache_dir: &str,
        data_buckets_dir: PathBuf,
        max_size: u64,
        writeback: bool,
        flush_interval: Duration,
    ) -> Result<Self, anyhow::Error> {
        let cache_dir = PathBuf::from(cache_dir);
        let buckets_dir = cache_dir.join("buckets");
        fs::create_dir_all(&buckets_dir).await?;
        let state = Arc::new(DiskCacheState::new());
        let state_handle = CacheStateHandle::spawn(Arc::clone(&state));
        let mut layer = Self {
            cache_dir,
            buckets_dir,
            data_buckets_dir,
            max_size,
            writeback,
            flush_interval,
            state,
            state_handle,
            writeback_halted: AtomicBool::new(false),
            scan_complete: AtomicBool::new(false),
            scan_ready: Notify::new(),
            dirty_scan_complete: AtomicBool::new(false),
            dirty_scan_ready: Notify::new(),
            index_loaded: AtomicBool::new(false),
            merge_scan_complete: AtomicBool::new(false),
            unflushed_files_known: AtomicBool::new(false),
            started_at: SystemTime::now(),
            index_saved_at: None,
            saved_index_hash: tokio::sync::Mutex::new(None),
            metrics: None,
            write_tracker: std::sync::Mutex::new(WriteTracker::default()),
            flush_lock: tokio::sync::Mutex::new(()),
            payload_rows: OnceLock::new(),
            install_ended: Notify::new(),
            #[cfg(test)]
            install_gate: None,
        };
        if let Some((entries, dirty, saved_at)) = layer.load_index().await? {
            // Trust the on-disk index for eviction sizing and dirty writeback state;
            // reconcile with the filesystem in the background so PUTs and writeback
            // flush are not blocked for minutes on large caches (596k+ entries).
            layer.index_saved_at = Some(saved_at);
            layer.state.apply_bulk(&entries, &dirty);
            layer.index_loaded.store(true, Ordering::Release);
            layer.scan_complete.store(true, Ordering::Release);
            layer.dirty_scan_complete.store(true, Ordering::Release);
            tracing::info!(
                entries = layer.state.entry_count(),
                dirty = layer.state.dirty_count(),
                "cache: loaded LRU index, reconciling with filesystem"
            );
        } else if cfg!(test) {
            let found = layer.scan_lru_entries().await?;
            layer.apply_lru_entries(found).await;
            layer.scan_dirty_entries().await;
            layer.unflushed_files_known.store(true, Ordering::Release);
            layer.scan_complete.store(true, Ordering::Release);
            layer.dirty_scan_complete.store(true, Ordering::Release);
        }
        Ok(layer)
    }

    fn index_path(&self) -> PathBuf {
        self.cache_dir.join(".lru-index.bin")
    }

    async fn load_index(&self) -> Result<Option<LoadedIndex>, anyhow::Error> {
        let path = self.index_path();
        // Stat before reading: a save in between only moves the window's start earlier, which adds checks.
        let saved_at = match fs::metadata(&path).await {
            Ok(metadata) => metadata.modified()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let data = match fs::read(&path).await {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match decode_index(&data) {
            Ok((entries, dirty)) => Ok(Some((entries, dirty, saved_at))),
            Err(e) => {
                tracing::warn!("cache: ignoring corrupt index at {}: {e}", path.display());
                Ok(None)
            }
        }
    }

    /// Saves the LRU index. Does nothing until the startup scan has found the unflushed files:
    /// saving earlier would record them as clean, and the next start would trust that.
    pub async fn save_index(&self) -> Result<(), anyhow::Error> {
        if self.unflushed_scan_pending() {
            return Ok(());
        }
        self.state_handle.drain().await;
        // Held across the write so the hash always describes the file currently on disk.
        let mut saved_index_hash = self.saved_index_hash.lock().await;
        let saved_at = SystemTime::now();
        let publishing: Vec<ObjectKey> = self
            .write_tracker
            .lock()
            .unwrap()
            .publishing
            .iter()
            .cloned()
            .collect();
        let entries = self.state.all_entries();
        let mut dirty = self.state.all_dirty();
        // A publishing key may hold uncommitted bytes, so it reloads as dirty.
        dirty.extend(
            publishing
                .into_iter()
                .filter(|key| self.state.contains_key(key)),
        );

        let path = self.index_path();
        let data = encode_index(&entries, &dirty)?;
        let mut hasher = DefaultHasher::new();
        data.hash(&mut hasher);
        let hash = hasher.finish();
        // Unchanged contents: only advance the mtime, which sets the crash suspect window.
        if *saved_index_hash == Some(hash) && stamp_mtime(&path, saved_at).is_ok() {
            return Ok(());
        }
        // Cleared before writing so a failed write leaves no hash describing the old file.
        *saved_index_hash = None;
        let tmp = path.with_extension("bin.tmp");
        fs::write(&tmp, &data).await?;
        stamp_mtime(&tmp, saved_at)?;
        fs::rename(&tmp, &path).await?;
        *saved_index_hash = Some(hash);
        Ok(())
    }

    async fn wait_until_scan_complete(&self) {
        loop {
            // Created before the flag check: notify_waiters only wakes futures that already exist.
            let notified = self.scan_ready.notified();
            if self.scan_complete.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    async fn wait_until_dirty_scan_complete(&self) {
        loop {
            // Created before the flag check: notify_waiters only wakes futures that already exist.
            let notified = self.dirty_scan_ready.notified();
            if self.dirty_scan_complete.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Walks the cache directory to rebuild or reconcile LRU state.
    ///
    /// - No index: full replace scan. Replaces LRU entirely from filesystem.
    /// - Index loaded: merge scan. Adds unindexed files, drops stale entries.
    ///
    /// In both cases sets `scan_complete` when done so pending operations can proceed.
    pub fn spawn_scan_task(self: Arc<Self>) {
        if self.index_loaded.load(Ordering::Acquire) {
            if self.merge_scan_complete.load(Ordering::Acquire) {
                return;
            }
        } else if self.scan_complete.load(Ordering::Acquire) {
            return;
        }
        tokio::spawn(async move {
            if self.index_loaded.load(Ordering::Acquire) {
                self.run_merge_scan().await;
            } else {
                self.run_fresh_scan().await;
            }
        });
    }

    async fn run_fresh_scan(&self) {
        let start = Instant::now();
        match self.scan_lru_entries().await {
            Ok(found) => {
                self.apply_lru_entries(found).await;
                let entries = self.state.entry_count();
                self.scan_complete.store(true, Ordering::Release);
                self.scan_ready.notify_waiters();
                tracing::info!(
                    entries,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "cache: directory scan complete"
                );
                if self.writeback {
                    let dirty_start = Instant::now();
                    self.scan_dirty_entries().await;
                    self.unflushed_files_known.store(true, Ordering::Release);
                    let dirty_count = self.state.dirty_count();
                    self.dirty_scan_complete.store(true, Ordering::Release);
                    self.dirty_scan_ready.notify_waiters();
                    tracing::debug!(
                        dirty = dirty_count,
                        elapsed_ms = dirty_start.elapsed().as_millis() as u64,
                        "cache: dirty scan complete"
                    );
                    if let Err(e) = self.save_index().await {
                        tracing::warn!("cache index save after dirty scan: {e}");
                    }
                } else {
                    if let Err(e) = self.save_index().await {
                        tracing::warn!("cache index save after scan: {e}");
                    }
                    self.dirty_scan_complete.store(true, Ordering::Release);
                    self.dirty_scan_ready.notify_waiters();
                }
            }
            Err(e) => {
                tracing::error!("cache directory scan failed: {e}");
                self.scan_complete.store(true, Ordering::Release);
                self.scan_ready.notify_waiters();
                self.dirty_scan_complete.store(true, Ordering::Release);
                self.dirty_scan_ready.notify_waiters();
            }
        }
    }

    /// Reconciles the index-seeded LRU against the actual cache filesystem.
    /// Adds unindexed files, drops phantom entries, then sets scan_complete so
    /// reserve_space and the trimmer see accurate total_size before running.
    async fn run_merge_scan(&self) {
        let start = Instant::now();
        // Snapshot LRU keys before the filesystem walk. Entries evicted by
        // concurrent reserve_space calls (shouldn't happen yet since scan_complete
        // is still false at this point) would otherwise be re-added as phantoms.
        let pre_scan_keys = self.state.all_keys();
        let found = match self.scan_lru_entries().await {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("cache: merge scan failed: {e}");
                self.merge_scan_complete.store(true, Ordering::Release);
                self.dirty_scan_complete.store(true, Ordering::Release);
                self.dirty_scan_ready.notify_waiters();
                return;
            }
        };
        let window_keys: Vec<ObjectKey> = if self.writeback {
            found
                .iter()
                .filter(|file| self.in_suspect_window(file.ctime))
                .map(|file| (file.bucket.clone(), file.key.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let on_disk: HashMap<ObjectKey, u64> = found
            .into_iter()
            .map(|file| ((file.bucket, file.key), file.size))
            .collect();
        let (removed, added) = self.state.merge_reconcile(&pre_scan_keys, &on_disk);
        for key in self.mismatched_keys(window_keys).await {
            self.state.mark_existing_dirty_sync(&key.0, &key.1);
        }
        let entries = self.state.entry_count();
        tracing::info!(
            removed,
            added,
            entries,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "cache: merged index with filesystem"
        );
        self.unflushed_files_known.store(true, Ordering::Release);
        if let Err(e) = self.save_index().await {
            tracing::warn!("cache: index save after merge: {e}");
        }
        self.merge_scan_complete.store(true, Ordering::Release);
    }

    /// Sets the row source for flush checks. Only the first call takes effect.
    pub fn set_payload_rows(&self, payload_rows: Arc<dyn PayloadRows>) {
        let _ = self.payload_rows.set(payload_rows);
    }

    pub fn with_metrics(mut self, metrics: Arc<MetricsRegistry>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn buckets_dir(&self) -> &Path {
        &self.buckets_dir
    }

    pub fn writeback(&self) -> bool {
        self.writeback
    }

    /// Whether the index-loaded merge scan has finished, successfully or not.
    pub fn merge_scan_finished(&self) -> bool {
        self.merge_scan_complete.load(Ordering::Acquire)
    }

    /// Drops the bucket's entries. Waits first for installs of its files, so an install cannot
    /// finish after the purge and mark an entry clean again.
    pub async fn purge_bucket(&self, bucket: &str) {
        let bucket_data_dir = self.data_buckets_dir.join(bucket);
        drop(
            self.lock_when_idle(|tracker| {
                tracker
                    .installing
                    .iter()
                    .any(|path| path.starts_with(&bucket_data_dir))
            })
            .await,
        );
        self.state_handle.drain().await;
        self.state.purge_bucket_sync(bucket);
    }

    pub fn object_path(&self, bucket: &str, key: &str) -> PathBuf {
        super::blob::object_path_in(&self.buckets_dir, bucket, key)
    }

    /// The data-disk file a flush installs `key` to. Keys that name the same file, such as `a//b`
    /// and `a/b`, get the same path.
    fn data_path(&self, bucket: &str, key: &str) -> PathBuf {
        super::blob::object_path_in(&self.data_buckets_dir, bucket, key)
    }

    /// Takes the tracker lock once `is_busy` reports no install it cares about. The wakeup is
    /// created and enabled before the check, so an install that ends between the check and the
    /// wait still wakes this caller.
    async fn lock_when_idle(
        &self,
        is_busy: impl Fn(&WriteTracker) -> bool,
    ) -> MutexGuard<'_, WriteTracker> {
        loop {
            let install_ended = self.install_ended.notified();
            tokio::pin!(install_ended);
            install_ended.as_mut().enable();
            {
                let tracker = self.write_tracker.lock().unwrap();
                if !is_busy(&tracker) {
                    return tracker;
                }
            }
            install_ended.await;
        }
    }

    async fn scan_lru_entries(&self) -> Result<Vec<ScannedFile>, anyhow::Error> {
        let buckets_dir = self.buckets_dir.clone();
        tokio::task::spawn_blocking(move || scan_buckets_sync(&buckets_dir))
            .await
            .map_err(|e| anyhow::anyhow!("cache scan task failed: {e}"))?
            .map_err(|e| anyhow::anyhow!(e))
    }

    async fn apply_lru_entries(&self, found: Vec<ScannedFile>) {
        let entries: Vec<(String, String, u64)> = found
            .into_iter()
            .map(|file| (file.bucket, file.key, file.size))
            .collect();
        self.state.apply_bulk(&entries, &HashSet::new());
    }

    /// Whether a cache file with this ctime was written after the loaded index was saved, and
    /// before this process started, so the index may not know about the write.
    fn in_suspect_window(&self, ctime: SystemTime) -> bool {
        let Some(saved_at) = self.index_saved_at else {
            return false;
        };
        let window_start = saved_at
            .checked_sub(INDEX_SAVE_SLACK)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        ctime >= window_start && ctime <= self.started_at
    }

    /// Whether some entries marked clean may still be unflushed writes of an earlier process.
    fn unflushed_scan_pending(&self) -> bool {
        self.writeback && !self.unflushed_files_known.load(Ordering::Acquire)
    }

    /// Whether a clean cache file in the suspect window no longer matches its data file, so it
    /// may hold the only copy of newer bytes.
    fn is_unverified_suspect(&self, key: &ObjectKey) -> bool {
        let cache_path = self.object_path(&key.0, &key.1);
        let Ok(cache_meta) = std::fs::metadata(&cache_path) else {
            return false;
        };
        let data_path = super::blob::object_path_in(&self.data_buckets_dir, &key.0, &key.1);
        self.in_suspect_window(ctime_of(&cache_meta)) && !matches_data_file(&cache_meta, &data_path)
    }

    /// The candidates whose cache file exists and no longer matches its data file. A missing cache
    /// file is not reported: there is nothing to flush.
    async fn mismatched_keys(&self, candidates: Vec<ObjectKey>) -> Vec<ObjectKey> {
        stream::iter(candidates)
            .map(|(bucket, key)| {
                let cache_path = self.object_path(&bucket, &key);
                let data_path = super::blob::object_path_in(&self.data_buckets_dir, &bucket, &key);
                async move {
                    let mismatched = tokio::task::spawn_blocking(move || {
                        std::fs::metadata(&cache_path)
                            .is_ok_and(|cache_meta| !matches_data_file(&cache_meta, &data_path))
                    })
                    .await
                    .unwrap_or(false);
                    mismatched.then_some((bucket, key))
                }
            })
            .buffer_unordered(512)
            .filter_map(|entry| async move { entry })
            .collect()
            .await
    }

    async fn scan_dirty_entries(&self) {
        let candidates: Vec<ObjectKey> = self.state.all_keys().into_iter().collect();
        let mut dirty: HashSet<ObjectKey> =
            self.mismatched_keys(candidates).await.into_iter().collect();
        // A publishing key may hold uncommitted bytes; keep it dirty so eviction cannot drop it.
        dirty.extend(
            self.write_tracker
                .lock()
                .unwrap()
                .publishing
                .iter()
                .cloned(),
        );
        self.state.set_dirty_set(dirty);
    }

    pub async fn record_read_hit(&self, bucket: &str, key: &str, size: u64) {
        if let Some(m) = &self.metrics {
            m.record_cache_hit(cache_name::OBJECT_DISK);
        }
        // An entry bigger than the cache would make every trim evict the rest of the cache.
        if self.is_publishing(bucket, key) || self.exceeds_cache(size) {
            return;
        }
        self.state_handle.record_hit(bucket, key, size);
    }

    /// Pins the key for a publish. Waits first while an install of the key's data file runs, so the
    /// install cannot rename over the file this publish is about to write. Hold the returned guard
    /// across the file swap and the row write.
    pub async fn pin_publishing(self: &Arc<Self>, bucket: &str, key: &str) -> PublishPin {
        let object_key = (bucket.to_string(), key.to_string());
        let data_path = self.data_path(bucket, key);
        let mut tracker = self
            .lock_when_idle(|tracker| tracker.installing.contains(&data_path))
            .await;
        if self.writeback {
            tracker.next_pin_sequence += 1;
            let sequence = tracker.next_pin_sequence;
            tracker.pin_sequence.insert(object_key.clone(), sequence);
        }
        tracker.active_fills.remove(&object_key);
        tracker.publishing.insert(object_key.clone());
        PublishPin {
            layer: Arc::clone(self),
            key: object_key,
        }
    }

    fn is_publishing(&self, bucket: &str, key: &str) -> bool {
        self.write_tracker
            .lock()
            .unwrap()
            .publishing
            .contains(&(bucket.to_string(), key.to_string()))
    }

    /// Drops the key's cache file and entry. Write-through callers use it so a cached copy of the
    /// previous version is never served.
    pub async fn discard_entry(&self, bucket: &str, key: &str) {
        match fs::remove_file(self.object_path(bucket, key)).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(bucket, key, "cache: failed to remove entry file: {e}"),
        }
        self.state_handle.remove(bucket, key).await;
    }

    /// Drops a cache entry whose file no longer matches its row. Dirty entries hold the only copy
    /// of their bytes and publishing entries may hold uncommitted bytes, so both are kept and the
    /// caller reads the data path instead. Returns whether the entry was dropped.
    pub async fn discard_stale_entry(&self, bucket: &str, key: &str) -> bool {
        // Only an alias spelling of the key can be installing this file: the key's own install
        // would have left it dirty, and a dirty key is never dropped here.
        let data_path = self.data_path(bucket, key);
        drop(
            self.lock_when_idle(|tracker| tracker.installing.contains(&data_path))
                .await,
        );
        self.state_handle.drain().await;
        {
            // The lock is held across the check and the delete so a publish cannot pin the key
            // between them and have its new file removed.
            let tracker = self.write_tracker.lock().unwrap();
            if tracker
                .publishing
                .contains(&(bucket.to_string(), key.to_string()))
                || self.state.is_dirty_sync(bucket, key)
            {
                return false;
            }
            match std::fs::remove_file(self.object_path(bucket, key)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(bucket, key, "cache: failed to remove stale file: {e}"),
            }
            // Removed under the lock, not queued: a queued removal could land after a publish's
            // dirty mark and drop the entry that now guards its only copy.
            self.state.remove_sync(bucket, key);
        }
        true
    }

    async fn sync_gauges(&self) {
        let Some(m) = &self.metrics else {
            return;
        };
        m.set_cache_state(
            cache_name::OBJECT_DISK,
            self.state.total_size(),
            self.state.entry_count(),
            self.state.dirty_count(),
            self.state.dirty_bytes(),
        );
        m.set_cache_writeback_halted(
            cache_name::OBJECT_DISK,
            self.writeback_halted.load(Ordering::Relaxed),
        );
    }

    /// Drops the key's entry for an object delete. Also cancels a read-miss fill still copying the
    /// key, so its install cannot bring the deleted bytes back into the cache. Then waits for a
    /// flush install of the key's data file to end, so the caller's data-file unlink runs after it.
    pub async fn remove_entry(&self, bucket: &str, key: &str) {
        self.write_tracker
            .lock()
            .unwrap()
            .active_fills
            .remove(&(bucket.to_string(), key.to_string()));
        self.state_handle.remove(bucket, key).await;
        let data_path = self.data_path(bucket, key);
        drop(
            self.lock_when_idle(|tracker| tracker.installing.contains(&data_path))
                .await,
        );
    }

    /// Marks the entry dirty before returning. Callers do this while still pinned, so a
    /// discard that runs right after the pin is released sees the dirty mark.
    pub async fn mark_dirty(&self, bucket: &str, key: &str, size: u64) {
        self.state_handle.drain().await;
        // Waits out an install of the file: its clean mark runs after its rename and would undo
        // this dirty mark. Callers such as the compression job do not hold a pin, so nothing else
        // stops that install.
        let data_path = self.data_path(bucket, key);
        // Under the tracker lock, so an eviction that is restoring a held pinned entry cannot
        // re-mark it clean after this dirty mark.
        let _tracker = self
            .lock_when_idle(|tracker| tracker.installing.contains(&data_path))
            .await;
        self.state.mark_dirty_sync(bucket, key, size);
    }

    pub async fn mark_clean(&self, bucket: &str, key: &str, size: u64) {
        self.state_handle.drain().await;
        self.state.mark_clean_sync(bucket, key, size);
    }

    /// Whether an object of `size` bytes could ever be held by the cache at once.
    fn exceeds_cache(&self, size: u64) -> bool {
        size > self.max_size
    }

    /// Evicts clean LRU entries to make room for `needed` bytes, counting the bytes that fills
    /// still copying will add. `own_fill_id` is the caller's fill, whose bytes are already in
    /// `needed`. Fails without evicting when `needed` alone exceeds the cache size, or when `needed`
    /// plus the other bytes being filled do: eviction cannot free those fill bytes, so evicting
    /// first would only empty the cache for nothing.
    pub async fn reserve_space(
        self: &Arc<Self>,
        needed: u64,
        own_fill_id: Option<u64>,
    ) -> Result<Vec<PathBuf>, StorageError> {
        if self.exceeds_cache(needed) {
            return Err(StorageError::InvalidKey("object larger than cache".into()));
        }
        self.wait_until_scan_complete().await;
        if self.writeback {
            // A fresh scan marks everything clean until the dirty scan runs; evicting before then
            // could delete the only copy of an unflushed object.
            self.wait_until_dirty_scan_complete().await;
        }
        self.state_handle.drain().await;
        let mut evicted = Vec::new();
        let mut flushed = false;
        loop {
            if self.state.total_size() + self.bytes_being_filled(own_fill_id) + needed
                <= self.max_size
            {
                break;
            }
            // Checked each turn, before evicting: a flush cannot shrink the bytes being filled either.
            if needed + self.bytes_being_filled(own_fill_id) > self.max_size {
                return Err(StorageError::InvalidKey(CACHE_FULL_MESSAGE.into()));
            }
            let Some(path) = self.remove_victim()? else {
                if self.writeback && !flushed && self.state.dirty_count() > 0 {
                    flushed = true;
                    self.flush_dirty().await?;
                    self.state_handle.drain().await;
                    continue;
                }
                return Err(StorageError::InvalidKey(CACHE_FULL_MESSAGE.into()));
            };
            evicted.push(path);
        }
        Ok(evicted)
    }

    /// Copies `data_path` into the cache. An object larger than the cache is left on the data
    /// drive only, so the rest of the cache is untouched.
    pub async fn populate_from_data(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
        data_path: &Path,
        size: u64,
    ) -> Result<(), StorageError> {
        if let Some(m) = &self.metrics {
            m.record_cache_miss(cache_name::OBJECT_DISK);
        }
        if self.exceeds_cache(size) {
            // The data-drive copy is newer than any cached file, so a stale one must not be served.
            self.discard_stale_entry(bucket, key).await;
            return Ok(());
        }
        self.reserve_space(size, None).await?;
        let modified = fs::metadata(data_path).await?.modified()?;
        let cache_path = self.object_path(bucket, key);
        let cache_dir = cache_path.parent().unwrap_or_else(|| Path::new("."));
        super::blob::retry_after_creating_dir(cache_dir, Some(data_path), || {
            fs::copy(data_path, &cache_path)
        })
        .await
        .map_err(StorageError::Io)?;
        // Without the source's mtime a versioned read would take the copy for another version.
        stamp_mtime(&cache_path, modified)?;
        if let Some(m) = &self.metrics {
            m.record_drive_read_op();
        }
        self.state_handle.record_hit(bucket, key, size);
        Ok(())
    }

    /// Fills the cache after a read miss without delaying the response: the caller streams
    /// straight from `data_path` while this copies it into the cache in the background. `requested`
    /// is the number of stored bytes the read asked for and `size` the stored length of the
    /// object's file (compressed or raw); a partial read may be skipped by `start_fill`'s admission
    /// rule.
    pub fn fill_in_background(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
        data_path: PathBuf,
        requested: u64,
        size: u64,
    ) {
        let object_key = (bucket.to_string(), key.to_string());
        let Some(fill_id) = self.start_fill(bucket, key, requested, size) else {
            return;
        };
        let guard = FillGuard {
            layer: Arc::clone(self),
            object_key,
            fill_id,
        };
        tokio::spawn(async move {
            if let Err(e) = guard
                .layer
                .fill_from_data(
                    &guard.object_key.0,
                    &guard.object_key.1,
                    fill_id,
                    &data_path,
                )
                .await
            {
                tracing::warn!(
                    bucket = %guard.object_key.0,
                    key = %guard.object_key.1,
                    "cache fill failed: {e}"
                );
            }
        });
    }

    /// Registers a read-miss fill for the key of `size` bytes and returns its id. Returns `None`
    /// when the fill is skipped:
    /// - the object is larger than the cache, so it could never be held;
    /// - the key is being published or already has a fill, so concurrent misses don't copy the
    ///   same file twice;
    /// - the read is partial and `earn_partial_fill` refuses it;
    /// - the read is of the whole object, the cache has no room for `size`, and
    ///   `read_fill_has_room` refuses it.
    ///
    /// The checks and the insert share one lock, so two misses cannot both start a fill.
    fn start_fill(&self, bucket: &str, key: &str, requested: u64, size: u64) -> Option<u64> {
        if self.exceeds_cache(size) {
            return None;
        }
        let object_key = (bucket.to_string(), key.to_string());
        let mut tracker = self.write_tracker.lock().unwrap();
        if tracker.publishing.contains(&object_key)
            || tracker.active_fills.contains_key(&object_key)
        {
            return None;
        }
        if requested < size {
            tracker = self.earn_partial_fill(tracker, &object_key, requested, size)?;
        } else if self.fill_shortfall(&tracker, size) > 0
            && !self.read_fill_has_room(&tracker, size)
        {
            return None;
        }
        tracker.range_credit.remove(&object_key);
        tracker.next_fill_id += 1;
        let fill_id = tracker.next_fill_id;
        tracker.active_fills.insert(object_key, fill_id);
        tracker.filling.insert(fill_id, size);
        tracker.filling_bytes += size;
        Some(fill_id)
    }

    /// Ends the fill once its task finishes, on success, error, panic or abort alike; `FillGuard`
    /// calls it. The key's entry is removed only if it still holds this fill's id, so a cancelled
    /// fill cannot remove a newer one. The fill's bytes leave the in-progress total either way.
    fn finish_fill(&self, bucket: &str, key: &str, fill_id: u64) {
        let object_key = (bucket.to_string(), key.to_string());
        let mut tracker = self.write_tracker.lock().unwrap();
        if tracker.active_fills.get(&object_key) == Some(&fill_id) {
            tracker.active_fills.remove(&object_key);
        }
        if let Some(size) = tracker.filling.remove(&fill_id) {
            tracker.filling_bytes -= size;
        }
    }

    /// Adds a partial miss to the key's credit and returns the tracker lock if the fill may start,
    /// or `None` if it may not. The credit must reach `size / RANGE_CREDIT_SIZE_DIVISOR`. When the
    /// cache lacks room, the shortfall must come from clean entries last used before the credit
    /// started, i.e. files nobody read while this one earned its place. If those bytes run out,
    /// the credit restarts and the key must earn it again.
    ///
    /// The LRU walk runs with the lock released, so other requests are not held up by it. The
    /// lock is then retaken and the key and shortfall are rechecked, since either may have changed.
    fn earn_partial_fill<'a>(
        &'a self,
        mut tracker: MutexGuard<'a, WriteTracker>,
        object_key: &ObjectKey,
        requested: u64,
        size: u64,
    ) -> Option<MutexGuard<'a, WriteTracker>> {
        let credit = tracker.add_range_credit(object_key, requested, self.state.clock_now());
        if credit.bytes < size / RANGE_CREDIT_SIZE_DIVISOR {
            return None;
        }
        let shortfall = self.fill_shortfall(&tracker, size);
        if shortfall == 0 {
            return Some(tracker);
        }
        drop(tracker);
        let idle_bytes_found = self
            .state
            .has_clean_bytes_used_before(credit.since, shortfall);
        let mut tracker = self.write_tracker.lock().unwrap();
        if !idle_bytes_found {
            tracker.range_credit.insert(
                object_key.clone(),
                RangeCredit {
                    bytes: 0,
                    since: self.state.clock_now(),
                },
            );
            return None;
        }
        // The walk ran unlocked: a publish or another fill may have claimed the key, and a
        // concurrent write may have grown the shortfall. The credit is kept in both cases.
        if tracker.publishing.contains(object_key)
            || tracker.active_fills.contains_key(object_key)
            || self.fill_shortfall(&tracker, size) > shortfall
        {
            return None;
        }
        Some(tracker)
    }

    /// Bytes that adding a fill of `size` bytes would push past the cache size, counting the
    /// bytes that fills still copying will add.
    fn fill_shortfall(&self, tracker: &WriteTracker, size: u64) -> u64 {
        (self.state.total_size() + tracker.filling_bytes + size).saturating_sub(self.max_size)
    }

    /// Whether a whole-object read fill of `size` bytes may start although the cache has no room
    /// for it. It is refused if the bytes being filled would pass the cache size, or if the running
    /// fills other than the largest one, plus this one, pass `max_size / READ_FILL_SHARE_DIVISOR`.
    /// The largest fill is exempt so one big copy does not block small reads. With no fill running
    /// the first one is always allowed, since eviction can make room for any object that fits.
    fn read_fill_has_room(&self, tracker: &WriteTracker, size: u64) -> bool {
        if tracker.filling_bytes + size > self.max_size {
            return false;
        }
        if tracker.filling.is_empty() {
            return true;
        }
        let largest = tracker.filling.values().copied().max().unwrap_or(0);
        tracker.filling_bytes - largest + size <= self.max_size / READ_FILL_SHARE_DIVISOR
    }

    /// Bytes that fills still copying will add to the cache, not counting the caller's own
    /// reservation when it is itself a fill.
    fn bytes_being_filled(&self, own_fill_id: Option<u64>) -> u64 {
        let tracker = self.write_tracker.lock().unwrap();
        let own_size = own_fill_id
            .and_then(|fill_id| tracker.filling.get(&fill_id))
            .copied()
            .unwrap_or(0);
        tracker.filling_bytes - own_size
    }

    /// Links the copied temp file into the cache path, but only while this fill is still the key's
    /// active fill. The check and the link run under the tracker lock, so a publish pin or delete
    /// that cancels the fill cannot interleave between them. Returns `false` when the fill was
    /// cancelled or a cache file already exists.
    fn install_fill(
        &self,
        bucket: &str,
        key: &str,
        fill_id: u64,
        temp_path: &Path,
        cache_path: &Path,
    ) -> io::Result<bool> {
        let object_key = (bucket.to_string(), key.to_string());
        let tracker = self.write_tracker.lock().unwrap();
        if tracker.active_fills.get(&object_key) != Some(&fill_id) {
            return Ok(false);
        }
        let cache_dir = cache_path
            .parent()
            .expect("cache object path always has a parent");
        match super::blob::retry_after_creating_dir_blocking(cache_dir, Some(temp_path), || {
            std::fs::hard_link(temp_path, cache_path)
        }) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Copies via a temp file and links it into place only if the fill is still active, so a
    /// concurrent PUT of the same key (which pins the key and writes the cache file) is never
    /// overwritten with stale bytes. The size is taken from the stat of the copied source, so the
    /// recorded entry matches what was copied. A source that changed during the copy is discarded.
    async fn fill_from_data(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
        fill_id: u64,
        data_path: &Path,
    ) -> Result<(), StorageError> {
        if let Some(m) = &self.metrics {
            m.record_cache_miss(cache_name::OBJECT_DISK);
        }
        let source = fs::metadata(data_path).await.map_err(StorageError::Io)?;
        let size = source.len();
        if self.exceeds_cache(size) {
            return Ok(());
        }
        self.reserve_space(size, Some(fill_id)).await?;
        let cache_path = self.object_path(bucket, key);
        let temp_path = super::blob::temp_payload_path(self.buckets_dir(), bucket);
        let outcome = async {
            super::blob::retry_after_creating_uploads_dir(&temp_path, |path| {
                fs::copy(data_path, path)
            })
            .await?;
            // Keeps the source's mtime so matches_data_file reads the copy as current.
            stamp_mtime(&temp_path, source.modified()?)?;
            let after = fs::metadata(data_path).await?;
            if after.len() != source.len() || after.modified()? != source.modified()? {
                return Ok(false);
            }
            self.install_fill(bucket, key, fill_id, &temp_path, &cache_path)
        }
        .await;
        let _ = fs::remove_file(&temp_path).await;
        if outcome.map_err(StorageError::Io)? {
            if let Some(m) = &self.metrics {
                m.record_drive_read_op();
            }
            self.state_handle.record_hit(bucket, key, size);
            // The caller drops the fill's bytes from the in-progress total next. Counting the entry
            // first keeps the cache from looking emptier than it is and starting another fill.
            self.state_handle.drain().await;
        }
        Ok(())
    }

    /// Reads the key's pin sequence before a flush copy starts, or returns `None` when the key is
    /// publishing. Both checks run under one lock: a publish that pins the key before the copy
    /// must be seen here, or the copy could predate its rename and be marked clean.
    fn flush_pin_sequence(&self, bucket: &str, key: &str) -> Option<Option<u64>> {
        let object_key = (bucket.to_string(), key.to_string());
        let tracker = self.write_tracker.lock().unwrap();
        if tracker.publishing.contains(&object_key) {
            return None;
        }
        Some(tracker.pin_sequence.get(&object_key).copied())
    }

    /// Renames a copied temp file over the data path and marks the key clean. Three steps: the
    /// checks and the claim on the data path under the tracker lock; the rename on the data disk in
    /// `spawn_blocking`, with the lock released; and the clean mark under the lock again, in that
    /// same blocking task. `InstallGuard` releases the claim however that task ends, so a flush
    /// future dropped mid-install leaves no claim behind. A pinned key is skipped: its cache file
    /// may hold uncommitted bytes, and the publish that pinned it marks the key dirty again.
    /// Returns `false` when skipped.
    async fn install_flushed_copy(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
        temp_path: &Path,
        data_path: &Path,
        cache_meta: &std::fs::Metadata,
        pin_sequence: Option<u64>,
    ) -> io::Result<bool> {
        let size = cache_meta.len();
        let object_key = (bucket.to_string(), key.to_string());
        {
            let mut tracker = self
                .lock_when_idle(|tracker| tracker.installing.contains(data_path))
                .await;
            // The dirty check stops a copy after a delete removed the entry: the delete must not
            // have its data file rewritten, and the entry must not come back clean.
            if tracker.publishing.contains(&object_key)
                || tracker.pin_sequence.get(&object_key).copied() != pin_sequence
                || !self.state.is_dirty_sync(bucket, key)
            {
                return Ok(false);
            }
            // The copy must still be of the current cache file. A delete removes that file before
            // the data file, so installing after it would bring the deleted bytes back. The
            // compression job replaces it without a pin, so installing the older copy would mark
            // the newer bytes clean without ever writing them to the data disk.
            let current = ignore_deleted(std::fs::metadata(self.object_path(bucket, key)))?;
            if !current.is_some_and(|current| is_same_file(&current, cache_meta)) {
                return Ok(false);
            }
            tracker.installing.insert(data_path.to_path_buf());
        }

        let install_guard = InstallGuard {
            layer: Arc::clone(self),
            data_path: data_path.to_path_buf(),
        };
        let temp_path = temp_path.to_path_buf();
        let data_path = data_path.to_path_buf();
        let bucket = bucket.to_string();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = &install_guard.layer.install_gate {
                tokio::runtime::Handle::current().block_on(async {
                    let _ = gate.acquire().await;
                });
            }
            let data_dir = data_path.parent().unwrap_or_else(|| Path::new("."));
            super::blob::retry_after_creating_dir_blocking(data_dir, Some(&temp_path), || {
                std::fs::rename(&temp_path, &data_path)
            })?;
            install_guard
                .layer
                .record_flushed_copy(&bucket, &key, size)?;
            Ok(true)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Marks a flushed key clean once its copy is on the data disk. An entry larger than the cache
    /// is removed with its cache file instead. Runs under the tracker lock. The clean mark is
    /// skipped when the key was removed during the install, so the removal is not undone.
    fn record_flushed_copy(&self, bucket: &str, key: &str, size: u64) -> io::Result<()> {
        let object_key = (bucket.to_string(), key.to_string());
        let mut tracker = self.write_tracker.lock().unwrap();
        tracker.pin_sequence.remove(&object_key);
        if self.exceeds_cache(size) {
            // Kept as a clean entry it would sit over the limit and make every trim evict the
            // rest of the cache, so it is dropped once its bytes are on the data drive.
            ignore_deleted(std::fs::remove_file(self.object_path(bucket, key)))?;
            self.state.remove_sync(bucket, key);
        } else if self.state.is_dirty_sync(bucket, key) {
            self.state.mark_clean_sync(bucket, key, size);
        }
        Ok(())
    }

    /// Whether the committed row accepts the data-disk copy but not this cache file, so the cache
    /// file is an overwrite that never committed. Without a row source nothing is superseded.
    async fn is_superseded_by_data_file(
        &self,
        bucket: &str,
        key: &str,
        cache_len: u64,
        data_path: &Path,
    ) -> Result<bool, StorageError> {
        let Some(payload_rows) = self.payload_rows.get() else {
            return Ok(false);
        };
        let Some(row) = payload_rows.current_row(bucket, key).await? else {
            return Ok(false);
        };
        if row.accepts_stored_len(cache_len) {
            return Ok(false);
        }
        let data_len = match fs::metadata(data_path).await {
            Ok(metadata) => metadata.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(StorageError::Io(e)),
        };
        Ok(row.accepts_stored_len(data_len))
    }

    /// Deletes a superseded cache file and its entry under the tracker lock, with the same
    /// publish/pin check as `install_flushed_copy`. A pinned key, or one whose data path is being
    /// installed, is left alone: its publish marks it dirty again, and the running install ends it.
    fn discard_superseded_cache_file(
        &self,
        bucket: &str,
        key: &str,
        cache_path: &Path,
        pin_sequence: Option<u64>,
    ) -> io::Result<()> {
        let object_key = (bucket.to_string(), key.to_string());
        let data_path = self.data_path(bucket, key);
        let mut tracker = self.write_tracker.lock().unwrap();
        if tracker.publishing.contains(&object_key)
            || tracker.pin_sequence.get(&object_key).copied() != pin_sequence
            || tracker.installing.contains(&data_path)
        {
            return Ok(());
        }
        ignore_deleted(std::fs::remove_file(cache_path))?;
        tracker.pin_sequence.remove(&object_key);
        self.state.remove_sync(bucket, key);
        Ok(())
    }

    /// Copies every dirty key to the data disk and marks each one clean. Keys are taken in
    /// (bucket, key) order so one folder's files are copied together, `FLUSH_CONCURRENCY` at a
    /// time. A key that fails stays dirty and makes the flush return an error.
    pub async fn flush_dirty(self: &Arc<Self>) -> Result<(), StorageError> {
        if !self.writeback {
            return Ok(());
        }
        let _flush_guard = self.flush_lock.lock().await;
        self.wait_until_scan_complete().await;
        self.wait_until_dirty_scan_complete().await;
        self.state_handle.drain().await;

        let start = Instant::now();
        let dirty_keys = self.state.all_dirty();
        let dirty_count = dirty_keys.len();
        self.write_tracker
            .lock()
            .unwrap()
            .prune_pin_sequences(&dirty_keys);
        if dirty_count == 0 {
            self.writeback_halted.store(false, Ordering::Relaxed);
            return Ok(());
        }

        let mut ordered_keys: Vec<ObjectKey> = dirty_keys.into_iter().collect();
        ordered_keys.sort_unstable();
        let mut outcomes = stream::iter(ordered_keys)
            .map(|(bucket, key)| async move { self.flush_key(&bucket, &key).await })
            .buffer_unordered(FLUSH_CONCURRENCY);

        let mut had_failure = false;
        let mut flushed_bytes = 0u64;
        let mut flushed_objects = 0u64;
        while let Some(outcome) = outcomes.next().await {
            match outcome {
                FlushOutcome::Copied { size } => {
                    flushed_bytes += size;
                    flushed_objects += 1;
                }
                FlushOutcome::Skipped => {}
                FlushOutcome::Failed => had_failure = true,
            }
        }

        let elapsed = start.elapsed();
        self.writeback_halted.store(had_failure, Ordering::Relaxed);
        if let Some(m) = &self.metrics {
            m.record_cache_flush(
                cache_name::OBJECT_DISK,
                !had_failure,
                flushed_bytes,
                elapsed,
            );
        }
        if had_failure {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::Other,
                "writeback flush failed",
            )));
        }

        tracing::info!(
            flushed_objects,
            flushed_bytes,
            dirty_count,
            elapsed_ms = elapsed.as_millis() as u64,
            "cache: writeback flush complete"
        );
        Ok(())
    }

    /// Copies one dirty key to the data disk. The key's data path is waited on first, so a flush
    /// never acts on a key that an earlier install of the same file is still finishing.
    async fn flush_key(self: &Arc<Self>, bucket: &str, key: &str) -> FlushOutcome {
        let cache_path = self.object_path(bucket, key);
        let data_path = self.data_path(bucket, key);
        drop(
            self.lock_when_idle(|tracker| tracker.installing.contains(&data_path))
                .await,
        );
        // A publishing key's cache file may be uncommitted; its commit marks it dirty again.
        let Some(pin_sequence) = self.flush_pin_sequence(bucket, key) else {
            return FlushOutcome::Skipped;
        };
        let cache_meta = match fs::metadata(&cache_path).await {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.state.remove_sync(bucket, key);
                return FlushOutcome::Skipped;
            }
            Err(e) => {
                tracing::error!(bucket, key, error = %e, "writeback flush: could not stat cache file");
                return FlushOutcome::Failed;
            }
        };
        let size = cache_meta.len();
        if ctime_of(&cache_meta) <= self.started_at {
            match self
                .is_superseded_by_data_file(bucket, key, size, &data_path)
                .await
            {
                Ok(true) => {
                    return match self.discard_superseded_cache_file(
                        bucket,
                        key,
                        &cache_path,
                        pin_sequence,
                    ) {
                        Ok(()) => FlushOutcome::Skipped,
                        Err(e) => {
                            tracing::error!(bucket, key, error = %e, "writeback flush: failed to drop uncommitted cache file");
                            FlushOutcome::Failed
                        }
                    };
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(bucket, key, error = %e, "writeback flush: could not read committed row, key stays dirty");
                    return FlushOutcome::Failed;
                }
            }
        }
        // Copy into a temp file on the data disk first, so a crash never leaves a partial object
        // at the final path.
        let temp_path = super::blob::temp_payload_path(&self.data_buckets_dir, bucket);
        let copied = match cache_meta.modified() {
            Ok(modified) => Self::copy_to_temp_with_mtime(&cache_path, &temp_path, modified).await,
            Err(error) => Err(error),
        };
        let installed = match copied {
            Ok(()) => {
                self.install_flushed_copy(
                    bucket,
                    key,
                    &temp_path,
                    &data_path,
                    &cache_meta,
                    pin_sequence,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if !matches!(installed, Ok(true)) {
            let _ = fs::remove_file(&temp_path).await;
        }
        match installed {
            Ok(true) => {
                if let Some(m) = &self.metrics {
                    m.record_drive_write_op();
                }
                FlushOutcome::Copied { size }
            }
            Ok(false) => FlushOutcome::Skipped,
            Err(e) => {
                tracing::error!(
                    bucket,
                    key,
                    error = %e,
                    "writeback flush: failed to copy object to data dir"
                );
                FlushOutcome::Failed
            }
        }
    }

    /// Copies `cache_path` to `temp_path` and gives the copy `modified` as its mtime, creating the
    /// temp directory first if it is missing. The copy runs on the blocking pool.
    async fn copy_to_temp_with_mtime(
        cache_path: &Path,
        temp_path: &Path,
        modified: SystemTime,
    ) -> io::Result<()> {
        let source = cache_path.to_path_buf();
        super::blob::retry_after_creating_uploads_dir(temp_path, move |destination| {
            let source = source.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    copy_with_mtime(&source, &destination, modified)
                })
                .await
                .map_err(io::Error::other)?
            }
        })
        .await
    }

    /// Publishes cache gauge metrics on a fixed interval so hot paths never scan state.
    pub fn spawn_gauge_task(self: Arc<Self>) {
        if self.metrics.is_none() {
            return;
        }
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                self.sync_gauges().await;
            }
        });
    }

    /// Continuously evicts LRU clean entries when `total_size` exceeds `max_size`.
    pub fn spawn_eviction_task(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut warned_stuck = false;
            loop {
                ticker.tick().await;
                if self.state.total_size() <= self.max_size {
                    warned_stuck = false;
                    continue;
                }
                let size_before = self.state.total_size();
                match self.trim_to_limit().await {
                    Ok(evicted) if evicted > 0 => {
                        warned_stuck = false;
                        let size_after = self.state.total_size();
                        tracing::info!(
                            evicted,
                            freed_gb = size_before.saturating_sub(size_after) as f64 / 1e9,
                            size_gb = size_after as f64 / 1e9,
                            max_gb = self.max_size as f64 / 1e9,
                            "cache: eviction complete"
                        );
                    }
                    Ok(_) if !warned_stuck => {
                        warned_stuck = true;
                        tracing::warn!(
                            size_gb = self.state.total_size() as f64 / 1e9,
                            max_gb = self.max_size as f64 / 1e9,
                            dirty_count = self.state.dirty_count(),
                            dirty_gb = self.state.dirty_bytes() as f64 / 1e9,
                            writeback_halted = self.writeback_halted.load(Ordering::Relaxed),
                            "cache: over limit but cannot evict further"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("cache eviction failed: {e}"),
                }
            }
        });
    }

    /// Evict clean LRU entries until `total_size <= max_size`. Flushes dirty entries
    /// once when writeback is enabled and no clean victims remain.
    async fn trim_to_limit(self: &Arc<Self>) -> Result<u64, StorageError> {
        self.state_handle.drain().await;
        let mut evicted = 0u64;
        let mut flushed = false;
        // Set when a flush fails: clean entries are then evicted even though dirty bytes stay over
        // the limit, since the flush that would free them is not going to succeed.
        let mut flush_failed = false;
        while self.state.total_size() > self.max_size {
            // Evicting every clean entry still leaves the dirty bytes over the limit, so skip
            // eviction and flush them instead.
            let can_reach_limit = self.state.dirty_bytes() <= self.max_size;
            if (can_reach_limit || flush_failed) && self.evict_one_clean().await? {
                evicted += 1;
                if evicted.is_multiple_of(64) {
                    tokio::task::yield_now().await;
                }
                continue;
            }
            if self.writeback && !flushed && self.state.dirty_count() > 0 {
                flushed = true;
                if let Err(error) = self.flush_dirty().await {
                    tracing::warn!("cache: flush before eviction failed: {error}");
                    flush_failed = true;
                }
                self.state_handle.drain().await;
                continue;
            }
            break;
        }
        Ok(evicted)
    }

    async fn evict_one_clean(&self) -> Result<bool, StorageError> {
        self.state_handle.drain().await;
        Ok(self.remove_victim()?.is_some())
    }

    /// Pops the least recently used clean entry that no publish holds and removes its cache file.
    /// The tracker lock covers the pin check and the removal, so a publish cannot pin the key
    /// between them and have its new file deleted. Pinned entries are put back untouched.
    /// Returns the removed path, or `None` when no victim exists.
    fn remove_victim(&self) -> Result<Option<PathBuf>, StorageError> {
        let tracker = self.write_tracker.lock().unwrap();
        let mut held = Vec::new();
        let check_suspects = self.unflushed_scan_pending();
        let victim = loop {
            match self.state.pop_clean_lru() {
                Some((key, size)) if tracker.publishing.contains(&key) => held.push((key, size)),
                // The copy may hold the only new bytes, so it goes back as dirty for a flush to copy.
                Some((key, size)) if check_suspects && self.is_unverified_suspect(&key) => {
                    self.state.mark_dirty_sync(&key.0, &key.1, size);
                }
                other => break other,
            }
        };
        for (key, size) in held {
            self.state.mark_clean_sync(&key.0, &key.1, size);
        }
        let Some((key, _size)) = victim else {
            return Ok(None);
        };
        if let Some(m) = &self.metrics {
            m.record_cache_eviction(cache_name::OBJECT_DISK);
        }
        let path = self.object_path(&key.0, &key.1);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(StorageError::Io(e)),
        }
        Ok(Some(path))
    }

    /// Periodically persists the LRU index so restarts re-discover fewer files.
    pub fn spawn_index_save_task(self: Arc<Self>) {
        tokio::spawn(async move {
            self.wait_until_scan_complete().await;
            let mut ticker = tokio::time::interval(Duration::from_secs(5 * 60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // skip the immediate first tick
            loop {
                ticker.tick().await;
                if let Err(e) = self.save_index().await {
                    tracing::warn!("cache: periodic index save failed: {e}");
                }
            }
        });
    }

    pub fn spawn_flush_task(self: Arc<Self>) {
        if !self.writeback {
            return;
        }
        let interval = self.flush_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if let Err(e) = self.flush_dirty().await {
                    tracing::warn!("cache writeback flush: {}", e);
                }
            }
        });
    }
}

fn path_to_object_key(buckets_dir: &Path, path: &Path) -> Option<(String, String)> {
    let rel = path.strip_prefix(buckets_dir).ok()?;
    let mut components = rel.components();
    let bucket = components
        .next()?
        .as_os_str()
        .to_string_lossy()
        .into_owned();
    let rest: PathBuf = components.collect();
    if rest.ends_with(".folder") {
        let key = format!("{}/", rest.parent()?.display());
        return Some((bucket, key));
    }
    let key = rest.to_string_lossy().into_owned();
    if key.is_empty() {
        return None;
    }
    Some((bucket, key))
}

/// A cache file found by the directory walk.
struct ScannedFile {
    bucket: String,
    key: String,
    size: u64,
    ctime: SystemTime,
}

/// Copies `source` to `destination` and sets the copy's mtime on the open file, so a flush makes
/// one pass over the copy's inode. Blocking: callers run it in `spawn_blocking`.
fn copy_with_mtime(source: &Path, destination: &Path, modified: SystemTime) -> io::Result<()> {
    let mut reader = std::fs::File::open(source)?;
    let mut writer = std::fs::File::create(destination)?;
    io::copy(&mut reader, &mut writer)?;
    writer.set_modified(modified)
}

/// Sets a file's mtime. Copies take their source's mtime so `matches_data_file` can tell a copy
/// from a later write.
pub(super) fn stamp_mtime(path: &Path, modified: SystemTime) -> io::Result<()> {
    std::fs::File::open(path)?.set_modified(modified)
}

/// Whether the data file at `data_path` exists and is a copy of the cache file.
fn matches_data_file(cache_meta: &std::fs::Metadata, data_path: &Path) -> bool {
    std::fs::metadata(data_path).is_ok_and(|data_meta| is_copy(cache_meta, &data_meta))
}

/// Whether the data file is a copy of the cache file: same length and same mtime. Filesystems
/// with coarser timestamps may keep only part of the nanoseconds, so those are accepted too.
pub(super) fn is_copy(cache_meta: &std::fs::Metadata, data_meta: &std::fs::Metadata) -> bool {
    if data_meta.len() != cache_meta.len() || data_meta.mtime() != cache_meta.mtime() {
        return false;
    }
    let cache_nanos = cache_meta.mtime_nsec();
    [
        cache_nanos,
        cache_nanos / 100 * 100,
        cache_nanos / 1_000 * 1_000,
        0,
    ]
    .contains(&data_meta.mtime_nsec())
}

/// Whether two stats of one path are of the same file with the same contents.
fn is_same_file(first: &std::fs::Metadata, second: &std::fs::Metadata) -> bool {
    first.ino() == second.ino()
        && first.len() == second.len()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
}

/// The inode change time. A process cannot set it, so it shows when a file last changed on disk.
fn ctime_of(metadata: &std::fs::Metadata) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32)
}

/// Maps NotFound to `None`: the entry was deleted while the walk ran, so it is not indexed.
/// Other errors still fail the walk.
fn ignore_deleted<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn scan_buckets_sync(buckets_dir: &Path) -> io::Result<Vec<ScannedFile>> {
    let bucket_dirs: Vec<PathBuf> = match std::fs::read_dir(buckets_dir) {
        Ok(read_dir) => read_dir
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|entry| entry.path())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for bucket_dir in bucket_dirs {
            let tx = tx.clone();
            let buckets_dir = buckets_dir.to_path_buf();
            scope.spawn(move || {
                let mut found = Vec::new();
                let walked = walk_bucket_dir(&buckets_dir, &bucket_dir, &mut found).map(|()| found);
                let _ = tx.send(walked);
            });
        }
        drop(tx);
    });

    // One failed walk fails the scan: its files are unknown, so they must not be dropped.
    let mut found = Vec::new();
    for walked in rx {
        found.extend(walked?);
    }
    Ok(found)
}

fn walk_bucket_dir(buckets_dir: &Path, dir: &Path, found: &mut Vec<ScannedFile>) -> io::Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Some(entries) = ignore_deleted(std::fs::read_dir(&dir))? else {
            continue;
        };
        for entry in entries {
            let Some(entry) = ignore_deleted(entry)? else {
                continue;
            };
            let path = entry.path();
            let Some(meta) = ignore_deleted(entry.metadata())? else {
                continue;
            };
            if meta.is_dir() {
                if path
                    .file_name()
                    .is_some_and(|n| n == ".uploads" || n == ".versions")
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if let Some((bucket, key)) = path_to_object_key(buckets_dir, &path) {
                found.push(ScannedFile {
                    bucket,
                    key,
                    size: meta.len(),
                    ctime: ctime_of(&meta),
                });
            }
        }
    }
    Ok(())
}

pub fn encode_index(
    entries: &[(String, String, u64)],
    dirty: &HashSet<ObjectKey>,
) -> io::Result<Vec<u8>> {
    // Sorted so equal contents always encode to identical bytes.
    let mut sorted_dirty: Vec<&ObjectKey> = dirty.iter().collect();
    sorted_dirty.sort_unstable();
    let mut buf = Vec::with_capacity(entries.len() * 48 + dirty.len() * 32 + 32);
    buf.extend_from_slice(INDEX_MAGIC);
    buf.push(INDEX_VERSION);
    buf.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for (bucket, key, size) in entries {
        write_string(&mut buf, bucket.as_bytes(), u16::MAX as usize)?;
        write_string(&mut buf, key.as_bytes(), u32::MAX as usize)?;
        buf.extend_from_slice(&size.to_le_bytes());
    }
    buf.extend_from_slice(&(dirty.len() as u64).to_le_bytes());
    for (bucket, key) in sorted_dirty {
        write_string(&mut buf, bucket.as_bytes(), u16::MAX as usize)?;
        write_string(&mut buf, key.as_bytes(), u32::MAX as usize)?;
    }
    Ok(buf)
}

fn write_string(buf: &mut Vec<u8>, value: &[u8], max_len: usize) -> io::Result<()> {
    if value.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index string too long",
        ));
    }
    let len = value.len();
    if max_len <= u16::MAX as usize {
        buf.extend_from_slice(&(len as u16).to_le_bytes());
    } else {
        buf.extend_from_slice(&(len as u32).to_le_bytes());
    }
    buf.extend_from_slice(value);
    Ok(())
}

type IndexEntries = (Vec<(String, String, u64)>, HashSet<ObjectKey>);

pub fn decode_index(data: &[u8]) -> io::Result<IndexEntries> {
    let mut offset = 0;
    let magic = read_bytes(data, &mut offset, 4)?;
    if magic != INDEX_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index has invalid magic",
        ));
    }
    let version = read_u8(data, &mut offset)?;
    if version != INDEX_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index has unsupported version",
        ));
    }

    let entry_count = read_u64(data, &mut offset)? as usize;
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let bucket = read_string(data, &mut offset, u16::MAX as usize)?;
        let key = read_string(data, &mut offset, u32::MAX as usize)?;
        let size = read_u64(data, &mut offset)?;
        entries.push((bucket, key, size));
    }

    let dirty_count = read_u64(data, &mut offset)? as usize;
    let mut dirty = HashSet::with_capacity(dirty_count);
    for _ in 0..dirty_count {
        let bucket = read_string(data, &mut offset, u16::MAX as usize)?;
        let key = read_string(data, &mut offset, u32::MAX as usize)?;
        dirty.insert((bucket, key));
    }

    if offset != data.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index has trailing bytes",
        ));
    }
    Ok((entries, dirty))
}

fn read_bytes<'a>(data: &'a [u8], offset: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cache index overflow"))?;
    if end > data.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index truncated",
        ));
    }
    let slice = &data[*offset..end];
    *offset = end;
    Ok(slice)
}

fn read_u8(data: &[u8], offset: &mut usize) -> io::Result<u8> {
    Ok(read_bytes(data, offset, 1)?[0])
}

fn read_u64(data: &[u8], offset: &mut usize) -> io::Result<u64> {
    let bytes = read_bytes(data, offset, 8)?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_string(data: &[u8], offset: &mut usize, max_len: usize) -> io::Result<String> {
    let len = if max_len <= u16::MAX as usize {
        let bytes = read_bytes(data, offset, 2)?;
        u16::from_le_bytes(bytes.try_into().unwrap()) as usize
    } else {
        let bytes = read_bytes(data, offset, 4)?;
        u32::from_le_bytes(bytes.try_into().unwrap()) as usize
    };
    let value = read_bytes(data, offset, len)?;
    String::from_utf8(value.to_vec()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "cache index string is not valid UTF-8",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a write-through layer under `root`. Fills only need the read path, so writeback stays off.
    async fn test_layer(root: &Path) -> Arc<CacheLayer> {
        test_layer_with_max_size(root, 1 << 20).await
    }

    /// Like `test_layer`, with a cache of `max_size` bytes.
    async fn test_layer_with_max_size(root: &Path, max_size: u64) -> Arc<CacheLayer> {
        let layer = CacheLayer::new(
            root.join("cache").to_str().unwrap(),
            root.join("data"),
            max_size,
            false,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        Arc::new(layer)
    }

    /// Writes `contents` to `path`, creating its parent directories first.
    async fn write_file(path: &Path, contents: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        fs::write(path, contents).await.unwrap();
    }

    #[tokio::test]
    async fn pin_and_unpin_before_install_leaves_no_cache_file() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let fill_id = layer.start_fill("bucket", "key", 0, 0).unwrap();
        let temp_path = layer.buckets_dir().join("bucket/.uploads/staged");
        write_file(&temp_path, b"old bytes").await;

        drop(layer.pin_publishing("bucket", "key").await);
        let cache_path = layer.object_path("bucket", "key");
        let installed = layer
            .install_fill("bucket", "key", fill_id, &temp_path, &cache_path)
            .unwrap();

        assert!(!installed);
        assert!(!cache_path.exists());
    }

    #[tokio::test]
    async fn flush_skips_copy_whose_cache_file_was_deleted_by_a_delete() {
        let root = tempfile::tempdir().unwrap();
        let layer = Arc::new(
            CacheLayer::new(
                root.path().join("cache").to_str().unwrap(),
                root.path().join("data"),
                1 << 20,
                true,
                Duration::from_secs(60),
            )
            .await
            .unwrap(),
        );
        let cache_path = layer.object_path("bucket", "key");
        write_file(&cache_path, b"new bytes").await;
        layer.mark_dirty("bucket", "key", 9).await;
        let pin_sequence = layer.flush_pin_sequence("bucket", "key").unwrap();
        let temp_path = layer.buckets_dir().join("bucket/.uploads/flushed");
        write_file(&temp_path, b"new bytes").await;

        let copied_meta = fs::metadata(&cache_path).await.unwrap();
        fs::remove_file(&cache_path).await.unwrap();
        let data_path = root.path().join("data/bucket/key");
        let installed = layer
            .install_flushed_copy(
                "bucket",
                "key",
                &temp_path,
                &data_path,
                &copied_meta,
                pin_sequence,
            )
            .await
            .unwrap();

        assert!(!installed);
        assert!(!data_path.exists());
    }

    /// Builds a write-back layer whose flush installs wait on the returned semaphore, after their
    /// checks and before their rename. Each permit lets one install through, so a test can hold an
    /// install in progress for as long as it needs.
    async fn gated_writeback_layer(root: &Path) -> (Arc<CacheLayer>, Arc<tokio::sync::Semaphore>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut layer = CacheLayer::new(
            root.join("cache").to_str().unwrap(),
            root.join("data"),
            1 << 20,
            true,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        layer.install_gate = Some(Arc::clone(&gate));
        (Arc::new(layer), gate)
    }

    /// Writes `contents` as the cache file of `key` and marks it dirty, as a write-back PUT does.
    async fn write_dirty(layer: &CacheLayer, key: &str, contents: &[u8]) {
        write_file(&layer.object_path("bucket", key), contents).await;
        layer.mark_dirty("bucket", key, contents.len() as u64).await;
    }

    fn installing_count(layer: &CacheLayer) -> usize {
        layer.write_tracker.lock().unwrap().installing.len()
    }

    /// Waits until exactly `count` installs are in progress, failing the test if that never happens.
    async fn wait_for_installing(layer: &CacheLayer, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while installing_count(layer) != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("installs did not reach the expected count");
    }

    #[tokio::test]
    async fn install_of_one_key_does_not_block_other_keys() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "held", b"held bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });
        wait_for_installing(&layer, 1).await;

        let other_key_requests = async {
            assert!(!layer.is_publishing("bucket", "other"));
            let pin = layer.pin_publishing("bucket", "other").await;
            layer.mark_dirty("bucket", "other", 1).await;
            drop(pin);
        };
        tokio::time::timeout(Duration::from_secs(2), other_key_requests)
            .await
            .expect("a different key waited on an install");

        gate.add_permits(1);
        flush.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pin_of_installing_key_waits_for_the_install() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "held", b"held bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });
        wait_for_installing(&layer, 1).await;
        let pin_task = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.pin_publishing("bucket", "held").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !pin_task.is_finished(),
            "pin finished while the install was held"
        );

        gate.add_permits(1);
        flush.await.unwrap().unwrap();
        let pin = pin_task.await.unwrap();

        assert_eq!(installing_count(&layer), 0);
        assert!(!layer.state.is_dirty_sync("bucket", "held"));
        // A publish under the pin marks the key dirty again, so the flushed copy is not left as the clean state.
        write_file(&layer.object_path("bucket", "held"), b"newer bytes").await;
        layer.mark_dirty("bucket", "held", 11).await;
        drop(pin);
        assert!(layer.state.is_dirty_sync("bucket", "held"));
        assert_eq!(
            fs::read(root.path().join("data/bucket/held"))
                .await
                .unwrap(),
            b"held bytes"
        );
    }

    #[tokio::test]
    async fn dirty_mark_during_install_survives_the_install() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "held", b"old bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });
        wait_for_installing(&layer, 1).await;
        // A compression publish writes newer bytes and marks them dirty without a pin.
        write_file(&layer.object_path("bucket", "held"), b"newer bytes").await;
        let mark = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.mark_dirty("bucket", "held", 11).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !mark.is_finished(),
            "dirty mark finished while the install was held"
        );

        gate.add_permits(1);
        flush.await.unwrap().unwrap();
        mark.await.unwrap();

        assert!(layer.state.is_dirty_sync("bucket", "held"));
    }

    #[tokio::test]
    async fn copy_of_a_replaced_cache_file_is_not_installed() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        gate.add_permits(1);
        write_dirty(&layer, "key", b"old bytes").await;
        let cache_path = layer.object_path("bucket", "key");
        let copied_meta = fs::metadata(&cache_path).await.unwrap();
        let temp_path = root.path().join("data/bucket/copy.tmp");
        write_file(&temp_path, b"old bytes").await;
        // The compression job swaps in newer bytes and marks them dirty, without a pin.
        let swapped = root.path().join("swapped");
        write_file(&swapped, b"new bytes").await;
        fs::rename(&swapped, &cache_path).await.unwrap();
        layer.mark_dirty("bucket", "key", 9).await;

        let data_path = layer.data_path("bucket", "key");
        let installed = layer
            .install_flushed_copy("bucket", "key", &temp_path, &data_path, &copied_meta, None)
            .await
            .unwrap();

        assert!(!installed);
        assert!(!data_path.exists());
        assert!(layer.state.is_dirty_sync("bucket", "key"));
    }

    #[tokio::test]
    async fn remove_entry_waits_for_install_of_same_key() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "held", b"held bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });
        wait_for_installing(&layer, 1).await;
        let remove = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.remove_entry("bucket", "held").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !remove.is_finished(),
            "remove_entry finished while the install was held"
        );

        gate.add_permits(1);
        remove.await.unwrap();
        flush.await.unwrap().unwrap();

        assert_eq!(installing_count(&layer), 0);
        assert!(
            !layer
                .state
                .contains_key(&("bucket".to_string(), "held".to_string()))
        );
    }

    #[tokio::test]
    async fn dropped_flush_still_releases_its_install() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "held", b"held bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });
        wait_for_installing(&layer, 1).await;

        flush.abort();
        let _ = flush.await;
        assert_eq!(
            installing_count(&layer),
            1,
            "the blocking install should still hold its key"
        );

        gate.add_permits(1);
        wait_for_installing(&layer, 0).await;
        assert_eq!(
            fs::read(root.path().join("data/bucket/held"))
                .await
                .unwrap(),
            b"held bytes"
        );
    }

    #[tokio::test]
    async fn flush_copies_dirty_keys_concurrently() {
        let root = tempfile::tempdir().unwrap();
        let (layer, gate) = gated_writeback_layer(root.path()).await;
        write_dirty(&layer, "one", b"one bytes").await;
        write_dirty(&layer, "two", b"two bytes").await;
        let flush = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.flush_dirty().await }
        });

        // Both installs must be held at once: a flush that copies one key at a time never gets there.
        wait_for_installing(&layer, 2).await;
        gate.add_permits(2);
        flush.await.unwrap().unwrap();

        assert_eq!(
            fs::read(root.path().join("data/bucket/one")).await.unwrap(),
            b"one bytes"
        );
        assert_eq!(
            fs::read(root.path().join("data/bucket/two")).await.unwrap(),
            b"two bytes"
        );
    }

    #[tokio::test]
    async fn fill_cannot_start_while_key_is_pinned() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let pin = layer.pin_publishing("bucket", "key").await;

        assert!(layer.start_fill("bucket", "key", 0, 0).is_none());
        drop(pin);
    }

    #[tokio::test]
    async fn cancelled_fill_does_not_remove_newer_fill_entry() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let cancelled_id = layer.start_fill("bucket", "key", 0, 0).unwrap();
        drop(layer.pin_publishing("bucket", "key").await);
        let newer_id = layer.start_fill("bucket", "key", 0, 0).unwrap();

        layer.finish_fill("bucket", "key", cancelled_id);

        assert!(layer.start_fill("bucket", "key", 0, 0).is_none());
        layer.finish_fill("bucket", "key", newer_id);
    }

    #[tokio::test]
    async fn fill_records_length_of_copied_file() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let data_path = root.path().join("data/bucket/key");
        write_file(&data_path, &[7u8; 4096]).await;
        let fill_id = layer.start_fill("bucket", "key", 0, 0).unwrap();

        layer
            .fill_from_data("bucket", "key", fill_id, &data_path)
            .await
            .unwrap();
        layer.state_handle.drain().await;

        assert_eq!(layer.state.total_size(), 4096);
        assert_eq!(
            fs::metadata(layer.object_path("bucket", "key"))
                .await
                .unwrap()
                .len(),
            4096
        );
    }

    #[tokio::test]
    async fn finished_fill_is_counted_before_it_leaves_the_in_progress_total() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let data_path = root.path().join("data/bucket/key");
        write_file(&data_path, b"contents").await;
        let fill_id = layer.start_fill("bucket", "key", 8, 8).unwrap();

        layer
            .fill_from_data("bucket", "key", fill_id, &data_path)
            .await
            .unwrap();

        assert_eq!(layer.state.total_size(), 8);
    }

    #[tokio::test]
    async fn unchanged_index_save_keeps_file_and_advances_mtime() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        layer.state.record_hit_sync("bucket-a", "k", 10);
        layer.save_index().await.unwrap();
        let path = layer.index_path();
        let first = std::fs::metadata(&path).unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;
        layer.save_index().await.unwrap();
        let second = std::fs::metadata(&path).unwrap();

        assert_eq!(first.ino(), second.ino());
        assert!(second.modified().unwrap() > first.modified().unwrap());
    }

    #[tokio::test]
    async fn changed_index_save_rewrites_file() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        layer.state.mark_dirty_sync("bucket-a", "k", 10);
        layer.save_index().await.unwrap();
        let path = layer.index_path();
        let mut inode = std::fs::metadata(&path).unwrap().ino();

        layer.state.mark_dirty_sync("bucket-a", "k", 20);
        layer.save_index().await.unwrap();
        let size_inode = std::fs::metadata(&path).unwrap().ino();
        assert_ne!(inode, size_inode, "size change must rewrite");
        inode = size_inode;

        layer.state.mark_clean_sync("bucket-a", "k", 20);
        layer.save_index().await.unwrap();
        let dirty_inode = std::fs::metadata(&path).unwrap().ino();
        assert_ne!(inode, dirty_inode, "dirty flag change must rewrite");
        inode = dirty_inode;

        layer.state.record_hit_sync("bucket-a", "other", 5);
        layer.save_index().await.unwrap();
        let entry_inode = std::fs::metadata(&path).unwrap().ino();
        assert_ne!(inode, entry_inode, "new entry must rewrite");
    }

    #[tokio::test]
    async fn deleted_index_file_is_recreated_on_save() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        layer.state.record_hit_sync("bucket-a", "k", 10);
        layer.save_index().await.unwrap();
        let path = layer.index_path();
        std::fs::remove_file(&path).unwrap();

        layer.save_index().await.unwrap();

        assert!(path.exists());
    }

    #[tokio::test]
    async fn small_range_misses_fill_once_credit_reaches_quarter_of_object() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer_with_max_size(root.path(), 128 * RANGE_SEEK_BYTES).await;
        let object_size = 64 * RANGE_SEEK_BYTES;

        // Each 4 KiB miss adds a seek's worth, so 16 misses reach a quarter of the 64 MiB object.
        for _ in 0..15 {
            assert!(
                layer
                    .start_fill("bucket", "key", 4096, object_size)
                    .is_none()
            );
        }
        let fill_id = layer
            .start_fill("bucket", "key", 4096, object_size)
            .unwrap();
        layer.finish_fill("bucket", "key", fill_id);

        assert!(
            layer
                .start_fill("bucket", "key", 4096, object_size)
                .is_none()
        );
    }

    #[tokio::test]
    async fn full_length_read_starts_fill_at_once() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;

        let fill_id = layer.start_fill("bucket", "key", 1000, 1000);

        assert!(fill_id.is_some());
    }

    #[tokio::test]
    async fn partial_miss_fills_full_cache_when_entries_are_idle() {
        let root = tempfile::tempdir().unwrap();
        let cache_size = 16 * RANGE_SEEK_BYTES;
        let layer = test_layer_with_max_size(root.path(), cache_size).await;
        layer.state.mark_clean_sync("bucket", "cached", cache_size);
        let object_size = 8 * RANGE_SEEK_BYTES;

        // Two misses reach the quarter, and nothing was read since the credit started.
        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_none()
        );
        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_some()
        );
    }

    #[tokio::test]
    async fn partial_miss_skips_full_cache_when_entries_are_read_during_credit() {
        let root = tempfile::tempdir().unwrap();
        let cache_size = 16 * RANGE_SEEK_BYTES;
        let layer = test_layer_with_max_size(root.path(), cache_size).await;
        layer.state.mark_clean_sync("bucket", "cached", cache_size);
        let object_size = 8 * RANGE_SEEK_BYTES;

        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_none()
        );
        layer.state.record_hit_sync("bucket", "cached", cache_size);
        // The quarter is reached, but the only entry was read since the credit started. The
        // credit restarts, so the next miss starts from one seek again.
        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_none()
        );
        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_none()
        );
        assert!(
            layer
                .start_fill("bucket", "key", 100, object_size)
                .is_some()
        );
    }

    #[tokio::test]
    async fn partial_miss_fills_run_in_parallel_until_idle_bytes_run_out() {
        let root = tempfile::tempdir().unwrap();
        let object_size = 4 * RANGE_SEEK_BYTES;
        let layer = test_layer_with_max_size(root.path(), 4 * object_size).await;
        for index in 0..4 {
            layer
                .state
                .mark_clean_sync("bucket", &format!("cached-{index}"), object_size);
        }
        // One seek is a quarter of this object, so the first miss decides. Credit starts before
        // the read of `cached-3`, which leaves three idle entries to replace.
        {
            let mut tracker = layer.write_tracker.lock().unwrap();
            let clock_now = layer.state.clock_now();
            for index in 0..4 {
                let key = ("bucket".to_string(), format!("key-{index}"));
                tracker.add_range_credit(&key, 1, clock_now);
            }
        }
        layer
            .state
            .record_hit_sync("bucket", "cached-3", object_size);

        for index in 0..3 {
            assert!(
                layer
                    .start_fill("bucket", &format!("key-{index}"), 1, object_size)
                    .is_some()
            );
        }
        assert!(
            layer
                .start_fill("bucket", "key-3", 1, object_size)
                .is_none()
        );
    }

    #[tokio::test]
    async fn range_credit_map_clears_when_it_reaches_key_cap() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer_with_max_size(root.path(), 128 * RANGE_SEEK_BYTES).await;
        // Each miss adds one seek, below a quarter of this object, so no key fills and keeps credit.
        let object_size = 64 * RANGE_SEEK_BYTES;
        for index in 0..RANGE_CREDIT_MAX_KEYS {
            layer.start_fill("bucket", &format!("key-{index}"), 1, object_size);
        }
        assert_eq!(
            layer.write_tracker.lock().unwrap().range_credit.len(),
            RANGE_CREDIT_MAX_KEYS
        );

        layer.start_fill("bucket", "new-key", 1, object_size);

        assert_eq!(layer.write_tracker.lock().unwrap().range_credit.len(), 1);
    }

    #[tokio::test]
    async fn read_fill_is_skipped_without_room_when_bytes_being_filled_pass_share_of_cache() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let share = layer.max_size / READ_FILL_SHARE_DIVISOR;
        let first_id = layer.start_fill("bucket", "a", share, share).unwrap();

        // The cache has room for `a` but not for another full cache-sized object.
        assert!(
            layer
                .start_fill("bucket", "b", layer.max_size, layer.max_size)
                .is_none()
        );
        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, share);

        layer.finish_fill("bucket", "a", first_id);
        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, 0);
    }

    #[tokio::test]
    async fn full_reads_that_fit_fill_in_parallel() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;

        for index in 0..50 {
            assert!(
                layer
                    .start_fill("bucket", &format!("key-{index}"), 4096, 4096)
                    .is_some()
            );
        }
        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, 50 * 4096);
    }

    #[tokio::test]
    async fn cancelled_fill_leaves_in_progress_total_at_zero() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let fill_id = layer.start_fill("bucket", "key", 100, 100).unwrap();

        drop(layer.pin_publishing("bucket", "key").await);
        layer.finish_fill("bucket", "key", fill_id);

        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, 0);
    }

    #[tokio::test]
    async fn failed_fill_leaves_in_progress_total_at_zero() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let fill_id = layer.start_fill("bucket", "key", 100, 100).unwrap();
        let missing_path = root.path().join("data/bucket/missing");

        assert!(
            layer
                .fill_from_data("bucket", "key", fill_id, &missing_path)
                .await
                .is_err()
        );
        layer.finish_fill("bucket", "key", fill_id);

        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, 0);
    }

    #[tokio::test]
    async fn reserve_space_counts_bytes_being_filled_except_own_fill() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let object_size = 1000 * 1000;
        let fill_id = layer
            .start_fill("bucket", "key", object_size, object_size)
            .unwrap();

        assert!(layer.reserve_space(100_000, None).await.is_err());
        assert!(
            layer
                .reserve_space(object_size, Some(fill_id))
                .await
                .is_ok()
        );

        layer.finish_fill("bucket", "key", fill_id);
    }

    #[tokio::test]
    async fn fill_is_refused_when_object_exceeds_cache() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let object_size = layer.max_size + 1;

        assert!(
            layer
                .start_fill("bucket", "whole", object_size, object_size)
                .is_none()
        );
        assert!(
            layer
                .start_fill("bucket", "partial", 1, object_size)
                .is_none()
        );
        assert_eq!(layer.write_tracker.lock().unwrap().filling_bytes, 0);
    }

    #[tokio::test]
    async fn reserve_space_fails_without_evicting_when_fills_leave_no_room() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let cache_size = layer.max_size;
        layer
            .state
            .mark_clean_sync("bucket", "cached", cache_size / 2);
        let fill_size = cache_size * 3 / 5;
        let fill_id = layer
            .start_fill("bucket", "key", fill_size, fill_size)
            .unwrap();

        // The fill's 3/5 plus this 1/2 overflow the cache, which eviction cannot fix.
        assert!(layer.reserve_space(cache_size / 2, None).await.is_err());
        assert_eq!(layer.state.total_size(), cache_size / 2);

        layer.finish_fill("bucket", "key", fill_id);
    }

    #[tokio::test]
    async fn big_read_fill_does_not_block_small_read_fills() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;
        let cache_size = layer.max_size;
        layer.state.mark_clean_sync("bucket", "cached", cache_size);
        let big_id = layer
            .start_fill("bucket", "big", cache_size / 2, cache_size / 2)
            .unwrap();

        // The big copy is the largest fill, so it is exempt from the share limit.
        let small_id = layer
            .start_fill("bucket", "small", cache_size / 8, cache_size / 8)
            .unwrap();
        // This one is not the largest: with the small fill it passes a quarter of the cache.
        assert!(
            layer
                .start_fill("bucket", "medium", cache_size / 4, cache_size / 4)
                .is_none()
        );

        layer.finish_fill("bucket", "big", big_id);
        layer.finish_fill("bucket", "small", small_id);
    }

    #[tokio::test]
    async fn range_credit_map_keeps_keys_with_real_credit_at_key_cap() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer_with_max_size(root.path(), 128 * RANGE_SEEK_BYTES).await;
        let object_size = 64 * RANGE_SEEK_BYTES;
        let half = RANGE_CREDIT_MAX_KEYS / 2;
        // Two seeks of credit per miss, below a quarter of the object: these keys keep credit.
        for index in 0..half {
            layer.start_fill(
                "bucket",
                &format!("heavy-{index}"),
                2 * RANGE_SEEK_BYTES,
                object_size,
            );
        }
        // One seek per miss is no more than a seek, so the trim drops these.
        for index in 0..half {
            layer.start_fill("bucket", &format!("light-{index}"), 1, object_size);
        }

        layer.start_fill("bucket", "new-key", 1, object_size);

        let tracker = layer.write_tracker.lock().unwrap();
        assert_eq!(tracker.range_credit.len(), half + 1);
        assert!(
            tracker
                .range_credit
                .contains_key(&("bucket".to_string(), "heavy-0".to_string()))
        );
    }

    #[tokio::test]
    async fn range_credit_map_clears_when_most_keys_hold_real_credit() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer_with_max_size(root.path(), 128 * RANGE_SEEK_BYTES).await;
        let object_size = 64 * RANGE_SEEK_BYTES;
        let heavy = RANGE_CREDIT_MAX_KEYS * 3 / 5;
        for index in 0..heavy {
            layer.start_fill(
                "bucket",
                &format!("heavy-{index}"),
                2 * RANGE_SEEK_BYTES,
                object_size,
            );
        }
        for index in 0..RANGE_CREDIT_MAX_KEYS - heavy {
            layer.start_fill("bucket", &format!("light-{index}"), 1, object_size);
        }

        // Over half the cap keeps real credit after the trim, so the whole map is cleared.
        layer.start_fill("bucket", "new-key", 1, object_size);

        assert_eq!(layer.write_tracker.lock().unwrap().range_credit.len(), 1);
    }

    #[tokio::test]
    async fn aborted_or_panicked_fill_task_ends_its_fill() {
        let root = tempfile::tempdir().unwrap();
        let layer = test_layer(root.path()).await;

        let aborted_id = layer.start_fill("bucket", "aborted", 100, 100).unwrap();
        let aborted_guard = FillGuard {
            layer: Arc::clone(&layer),
            object_key: ("bucket".to_string(), "aborted".to_string()),
            fill_id: aborted_id,
        };
        let aborted_task = tokio::spawn(async move {
            let _guard = aborted_guard;
            std::future::pending::<()>().await;
        });
        aborted_task.abort();
        assert!(aborted_task.await.unwrap_err().is_cancelled());

        let panicked_id = layer.start_fill("bucket", "panicked", 100, 100).unwrap();
        let panicked_guard = FillGuard {
            layer: Arc::clone(&layer),
            object_key: ("bucket".to_string(), "panicked".to_string()),
            fill_id: panicked_id,
        };
        let panicked_task = tokio::spawn(async move {
            let _guard = panicked_guard;
            panic!("fill task panicked");
        });
        assert!(panicked_task.await.unwrap_err().is_panic());

        let tracker = layer.write_tracker.lock().unwrap();
        assert_eq!(tracker.filling_bytes, 0);
        assert!(tracker.active_fills.is_empty());
    }
}
