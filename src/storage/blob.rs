use super::cache::{CacheLayer, PublishPin, is_copy, stamp_mtime};
use super::compression::{self, Compression, PayloadEncoder};
use super::hashing::EtagMd5;
use super::object_storage::KeyGuard;
use super::{ByteStream, ChecksumAlgorithm, ObjectMeta, PartMeta, StorageError};
use crate::metrics::MetricsRegistry;
use crate::storage::checksum::{
    ChecksumHasher, DeclaredDigests, trailer_checksum_value, truncated_body_error,
};
use base64::Engine;
use rand::RngExt;
use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

pub const IO_BUFFER_SIZE: usize = 256 * 1024;
pub(crate) const SMALL_OBJECT_THRESHOLD: u64 = 256 * 1024;
const SMALL_WRITE_READ_CHUNK: usize = 8192;
/// Temp files not modified for this long are crash leftovers; younger ones may belong to a write in progress.
pub const TEMP_SWEEP_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Which directories a temp sweep lists. Bucket roots are only read at startup: they can hold
/// millions of entries, and current temps live in `.uploads`, so the hourly sweep skips them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempSweepScope {
    /// Bucket roots and their `.uploads`, to catch leftovers from older versions.
    BucketRootsAndUploads,
    /// Only each bucket's `.uploads`.
    UploadsOnly,
}

/// Background data-dir unlinks that may be queued at once. Deletes wait for a slot beyond this.
pub(super) const MAX_PENDING_BACKGROUND_UNLINKS: usize = 1024;
/// Background data-dir unlinks that may run at once, so a bulk delete cannot flood the slow disk.
const MAX_RUNNING_BACKGROUND_UNLINKS: usize = 16;

pub struct BlobStorage {
    pub(crate) buckets_dir: PathBuf,
    cache: Option<Arc<CacheLayer>>,
    metrics: Option<Arc<MetricsRegistry>>,
    /// One permit per queued background unlink, held until its task ends.
    pending_unlinks: Arc<Semaphore>,
    /// One permit per running background unlink.
    running_unlinks: Arc<Semaphore>,
    /// Test seam: the detached data-dir removal waits for a permit from this semaphore.
    #[cfg(test)]
    unlink_gate: Option<Arc<Semaphore>>,
}

/// A compressed copy of an existing payload, waiting to be swapped in.
pub struct CompressedTemp {
    pub tmp_path: PathBuf,
    pub stored_size: u64,
}

pub struct WrittenPayload {
    pub size: u64,
    pub etag: String,
    pub checksum_algorithm: Option<ChecksumAlgorithm>,
    pub checksum_value: Option<String>,
    /// Stored file size when the payload was LZ4-compressed; `None` when stored raw.
    pub compressed_size: Option<u64>,
    pub tmp_path: PathBuf,
    pub final_path: PathBuf,
}

/// Returns the cache fill's `(requested, size)` for a read of `requested` logical bytes of `meta`.
/// The cache holds the payload file as stored, so both values are in stored bytes: the size is
/// the stored length and the request is scaled to it. A full read gives exactly the stored length,
/// and a zero-size object counts as a full read.
fn fill_extent(meta: &ObjectMeta, requested: u64) -> (u64, u64) {
    let stored_size = meta.compressed_size.unwrap_or(meta.size);
    if meta.size == 0 {
        return (stored_size, stored_size);
    }
    let stored_requested =
        (u128::from(requested) * u128::from(stored_size) / u128::from(meta.size)) as u64;
    (stored_requested, stored_size)
}

pub fn validate_key(key: &str) -> Result<(), StorageError> {
    if key.is_empty() {
        return Err(StorageError::InvalidKey("Key must not be empty".into()));
    }
    if key.len() > 1024 {
        return Err(StorageError::InvalidKey(
            "Key must not exceed 1024 bytes".into(),
        ));
    }
    let path = Path::new(key);
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(StorageError::InvalidKey(
                    "Key must not contain '..' path components".into(),
                ));
            }
            Component::RootDir => {
                return Err(StorageError::InvalidKey(
                    "Key must not be an absolute path".into(),
                ));
            }
            Component::Normal(seg) => {
                let name = seg.to_string_lossy();
                if is_reserved_segment(&name) {
                    return Err(StorageError::InvalidKey(format!(
                        "Key segment '{}' collides with an internal storage name",
                        name
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Like `validate_key`, but also rejects spellings that name a file another key already names:
/// empty segments (`a//b`, `g//`) and `.` segments (`./a`, `a/./b`, `a/b/.`). Only keys that
/// create data use this; reads and deletes keep `validate_key` so older rows stay reachable.
pub fn validate_new_key(key: &str) -> Result<(), StorageError> {
    validate_key(key)?;
    if !is_canonical_key(key) {
        return Err(StorageError::InvalidKey(
            "Key must not contain empty or '.' path segments".into(),
        ));
    }
    Ok(())
}

/// The path segments of `key` that name its file: empty and `.` segments dropped. A folder
/// key's trailing `/` is not a segment; callers check it with `ends_with('/')`.
pub(crate) fn key_segments(key: &str) -> impl Iterator<Item = &str> {
    key.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
}

/// Whether `key` is already the spelling `canonical_key` would return, so no other key maps to
/// the same file.
pub(crate) fn is_canonical_key(key: &str) -> bool {
    let body = key.strip_suffix('/').unwrap_or(key);
    body.split('/')
        .all(|segment| !segment.is_empty() && segment != ".")
}

/// The spelling of `key` that names its file, as `key_segments` joined by `/` with a folder
/// key's trailing `/` kept. Allocates, so call it only for keys that fail `is_canonical_key`.
pub(crate) fn canonical_key(key: &str) -> String {
    let mut canonical = key_segments(key).collect::<Vec<_>>().join("/");
    if key.ends_with('/') {
        canonical.push('/');
    }
    canonical
}

fn is_reserved_segment(name: &str) -> bool {
    name.ends_with(".meta.json")
        || name == ".bucket.json"
        || name == ".uploads"
        || name == ".versions"
        || name == ".folder"
        || name.starts_with(".maxio-tmp-")
}

pub fn validate_upload_id(upload_id: &str) -> Result<(), StorageError> {
    if upload_id.is_empty() {
        return Err(StorageError::UploadNotFound(upload_id.to_string()));
    }
    if upload_id.contains('/') || upload_id.contains('\\') || upload_id.contains("..") {
        return Err(StorageError::UploadNotFound(upload_id.to_string()));
    }
    Ok(())
}

pub(crate) fn object_path_in(buckets_dir: &Path, bucket: &str, key: &str) -> PathBuf {
    if key.ends_with('/') {
        let dir = key.trim_end_matches('/');
        buckets_dir.join(bucket).join(dir).join(".folder")
    } else {
        buckets_dir.join(bucket).join(key)
    }
}

impl BlobStorage {
    pub async fn new(data_dir: &str) -> Result<Self, anyhow::Error> {
        let buckets_dir = Path::new(data_dir).join("buckets");
        fs::create_dir_all(&buckets_dir).await?;
        Ok(Self {
            buckets_dir,
            cache: None,
            metrics: None,
            pending_unlinks: Arc::new(Semaphore::new(MAX_PENDING_BACKGROUND_UNLINKS)),
            running_unlinks: Arc::new(Semaphore::new(MAX_RUNNING_BACKGROUND_UNLINKS)),
            #[cfg(test)]
            unlink_gate: None,
        })
    }

    pub fn with_metrics(mut self, metrics: Arc<MetricsRegistry>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_unlink_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.unlink_gate = Some(gate);
        self
    }

    pub fn with_cache(mut self, cache: Arc<CacheLayer>) -> Self {
        self.cache = Some(cache);
        self
    }

    #[inline]
    fn record_drive_read(&self) {
        if let Some(ref m) = self.metrics {
            m.record_drive_read_op();
        }
    }

    #[inline]
    fn record_drive_write(&self) {
        if let Some(ref m) = self.metrics {
            m.record_drive_write_op();
        }
    }

    fn staging_buckets_dir(&self) -> &Path {
        self.cache
            .as_ref()
            .map(|c| c.buckets_dir())
            .unwrap_or(&self.buckets_dir)
    }

    pub(crate) fn write_buckets_dir(&self) -> &Path {
        if let Some(cache) = &self.cache {
            if cache.writeback() {
                return cache.buckets_dir();
            }
        }
        &self.buckets_dir
    }

    /// Pins the key's cache entry for a publish, when a cache is configured. Hold the guard until
    /// the row is written and any version archive has read the payload.
    pub async fn pin_cached_object(&self, bucket: &str, key: &str) -> Option<PublishPin> {
        match &self.cache {
            Some(cache) => Some(cache.pin_publishing(bucket, key).await),
            None => None,
        }
    }

    /// Drops the key's cached copy before a write-through publish, so a GET during the write
    /// cannot serve or refill the previous version. Writeback keeps its cache file as the only
    /// copy until flush, so it is left alone.
    pub async fn discard_cached_object(&self, bucket: &str, key: &str) {
        let Some(cache) = &self.cache else {
            return;
        };
        if !cache.writeback() {
            cache.discard_entry(bucket, key).await;
        }
    }

    /// Records a committed write in the cache. Writeback marks the file dirty for the next flush;
    /// write-through replaces the cached copy. A failed populate only costs a future cache miss.
    pub async fn complete_object_write(
        &self,
        bucket: &str,
        key: &str,
        final_path: &Path,
        size: u64,
    ) {
        let Some(cache) = &self.cache else {
            return;
        };
        if cache.writeback() {
            cache.mark_dirty(bucket, key, size).await;
            return;
        }
        if final_path.starts_with(&self.buckets_dir) {
            cache.discard_entry(bucket, key).await;
            if let Err(error) = cache
                .populate_from_data(bucket, key, final_path, size)
                .await
            {
                tracing::warn!(bucket, key, "cache populate after write failed: {error}");
            }
        }
    }

    /// Opens the payload file and returns it with its length on disk. The length is read from the
    /// open handle, so it always describes the bytes that will be read. In a versioned bucket
    /// the object's version file wins over the cache and the flat file: it is never rewritten,
    /// while a crash can leave the flat file holding bytes from a write that never committed.
    /// `requested` is the number of bytes the read asks for, which decides whether a miss fills.
    async fn resolve_read_path(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        versioned: bool,
        requested: u64,
    ) -> Result<(fs::File, u64), StorageError> {
        if versioned && !key.ends_with('/') {
            let version_path = self.version_data_path(bucket, key, &meta.version_file_id());
            if let Some((file, m)) = open_file_if_present(&version_path).await? {
                if meta.accepts_stored_len(m.len()) {
                    return Ok(self
                        .resolve_version_read_path(bucket, key, meta, file, &m, requested)
                        .await);
                }
            }
        }

        if let Some(cache) = &self.cache {
            let cache_path = cache.object_path(bucket, key);
            match open_file_if_present(&cache_path).await {
                Ok(Some((file, m))) if meta.accepts_stored_len(m.len()) => {
                    cache.record_read_hit(bucket, key, m.len()).await;
                    return Ok((file, m.len()));
                }
                Ok(Some(_)) => {
                    // Partial/stale cache file from an interrupted write. Dirty and publishing
                    // files may hold the only copy of their bytes, so they are kept.
                    cache.discard_stale_entry(bucket, key).await;
                }
                Ok(None) => {
                    // Not `remove_entry`: a write may have published this key since the lookup,
                    // and its queued removal could drop that write's dirty mark.
                    cache.discard_stale_entry(bucket, key).await;
                }
                Err(_) => {}
            }
        }

        let data_path = self.object_path(bucket, key);
        let (file, len) = match open_file_if_present(&data_path).await? {
            Some((file, m)) if meta.accepts_stored_len(m.len()) => (file, m.len()),
            _ => return Err(StorageError::NotFound(key.to_string())),
        };

        if let Some(cache) = &self.cache {
            let (stored_requested, stored_size) = fill_extent(meta, requested);
            cache.fill_in_background(bucket, key, data_path, stored_requested, stored_size);
        }

        Ok((file, len))
    }

    /// Serves a versioned object from its cache file when that file is a copy of the version
    /// file (same length and mtime). Otherwise the version file is served.
    ///
    /// The cache holds the key's current object, and `meta` may already have been replaced by a
    /// newer write. So the cache is only refilled from the object file, and only while that file
    /// is a copy of this version. Filling from the version file could cache old bytes under a
    /// newer null object of the same size, whose reads check nothing but the length.
    async fn resolve_version_read_path(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        version_file: fs::File,
        version_meta: &std::fs::Metadata,
        requested: u64,
    ) -> (fs::File, u64) {
        let version_len = version_meta.len();
        let Some(cache) = &self.cache else {
            return (version_file, version_len);
        };
        let cache_path = cache.object_path(bucket, key);
        match open_file_if_present(&cache_path).await {
            Ok(Some((cache_file, cache_meta)))
                if meta.accepts_stored_len(cache_meta.len())
                    && is_copy(&cache_meta, version_meta) =>
            {
                cache.record_read_hit(bucket, key, cache_meta.len()).await;
                return (cache_file, cache_meta.len());
            }
            // Other open or stat errors leave the cache alone. A missing or mismatched entry is
            // dropped unless dirty or publishing, and only a dropped entry is refilled.
            Err(_) => {}
            Ok(_) => {
                let object_path = self.object_path(bucket, key);
                let is_current = fs::metadata(&object_path)
                    .await
                    .is_ok_and(|object_meta| is_copy(&object_meta, version_meta));
                if is_current && cache.discard_stale_entry(bucket, key).await {
                    let (stored_requested, stored_size) = fill_extent(meta, requested);
                    cache.fill_in_background(
                        bucket,
                        key,
                        object_path,
                        stored_requested,
                        stored_size,
                    );
                }
            }
        }
        (version_file, version_len)
    }

    pub fn object_path(&self, bucket: &str, key: &str) -> PathBuf {
        object_path_in(&self.buckets_dir, bucket, key)
    }

    pub fn uploads_dir(&self, bucket: &str) -> PathBuf {
        self.staging_buckets_dir().join(bucket).join(".uploads")
    }

    pub fn upload_dir(&self, bucket: &str, upload_id: &str) -> PathBuf {
        self.uploads_dir(bucket).join(upload_id)
    }

    pub fn part_path(&self, bucket: &str, upload_id: &str, part_number: u32) -> PathBuf {
        self.upload_dir(bucket, upload_id)
            .join(part_number.to_string())
    }

    pub fn versions_dir(&self, bucket: &str, key: &str) -> PathBuf {
        let key_path = Path::new(key);
        let parent = key_path.parent().unwrap_or(Path::new(""));
        let name = key_path.file_name().unwrap_or(std::ffi::OsStr::new(key));
        self.buckets_dir
            .join(bucket)
            .join(parent)
            .join(".versions")
            .join(name)
    }

    pub fn version_data_path(&self, bucket: &str, key: &str, version_id: &str) -> PathBuf {
        self.versions_dir(bucket, key)
            .join(format!("{}.data", version_id))
    }

    pub async fn ensure_upload_dir(
        &self,
        bucket: &str,
        upload_id: &str,
    ) -> Result<(), StorageError> {
        fs::create_dir_all(self.upload_dir(bucket, upload_id)).await?;
        Ok(())
    }

    pub async fn write_folder_marker(&self, bucket: &str, key: &str) -> Result<(), StorageError> {
        let folder_dir = self
            .buckets_dir
            .join(bucket)
            .join(key.trim_end_matches('/'));
        let marker_path = folder_dir.join(".folder");
        retry_after_creating_dir(&folder_dir, None, || fs::write(&marker_path, b"")).await?;
        Ok(())
    }

    pub async fn write_flat_object_temp(
        &self,
        bucket: &str,
        key: &str,
        mut body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        content_length: Option<u64>,
        compression: Compression,
        declared: &DeclaredDigests,
    ) -> Result<WrittenPayload, StorageError> {
        let write_base = self.write_buckets_dir();
        let obj_path = object_path_in(write_base, bucket, key);
        let write_path = temp_payload_path(write_base, bucket);

        let data = match content_length {
            Some(size) if size > SMALL_OBJECT_THRESHOLD => {
                return self
                    .write_flat_object_temp_streaming(
                        bucket,
                        obj_path,
                        write_path,
                        Vec::new(),
                        body,
                        checksum,
                        compression,
                        declared,
                    )
                    .await;
            }
            Some(size) => {
                let mut data = Vec::with_capacity(size as usize);
                body.read_to_end(&mut data)
                    .await
                    .map_err(StorageError::Io)?;
                data
            }
            None => {
                let mut chunk = [0u8; SMALL_WRITE_READ_CHUNK];
                let mut prefix = Vec::with_capacity(SMALL_WRITE_READ_CHUNK);
                loop {
                    let n = body.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    prefix.extend_from_slice(&chunk[..n]);
                    if prefix.len() as u64 > SMALL_OBJECT_THRESHOLD {
                        return self
                            .write_flat_object_temp_streaming(
                                bucket,
                                obj_path,
                                write_path,
                                prefix,
                                body,
                                checksum,
                                compression,
                                declared,
                            )
                            .await;
                    }
                }
                prefix
            }
        };

        self.write_flat_object_temp_buffered(
            bucket,
            obj_path,
            write_path,
            data,
            checksum,
            compression,
            declared,
        )
        .await
    }

    async fn write_flat_object_temp_buffered(
        &self,
        bucket: &str,
        obj_path: PathBuf,
        write_path: PathBuf,
        data: Vec<u8>,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        compression: Compression,
        declared: &DeclaredDigests,
    ) -> Result<WrittenPayload, StorageError> {
        let size = data.len() as u64;
        let started = Instant::now();
        let (etag, checksum_algorithm, checksum_value) =
            digest_flat_write(&data, checksum, declared)?;

        let mut tmp_guard = TempPathGuard::new(write_path.clone());
        let compressed = (compression == Compression::Lz4)
            .then(|| compression::compress_buffered(&data))
            .flatten();
        let payload = compressed.as_deref().unwrap_or(&data);
        retry_after_creating_uploads_dir(&write_path, |path| fs::write(path, payload))
            .await
            .map_err(StorageError::Io)?;

        tmp_guard.disarm();
        self.record_drive_write();
        crate::perf::done_detail("storage_write_object", started, bucket);

        Ok(WrittenPayload {
            size,
            etag,
            checksum_algorithm,
            checksum_value,
            compressed_size: compressed.map(|c| c.len() as u64),
            tmp_path: write_path,
            final_path: obj_path,
        })
    }

    async fn write_flat_object_temp_streaming(
        &self,
        bucket: &str,
        obj_path: PathBuf,
        write_path: PathBuf,
        mut prefix: Vec<u8>,
        mut body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        compression: Compression,
        declared: &DeclaredDigests,
    ) -> Result<WrittenPayload, StorageError> {
        let mut tmp_guard = TempPathGuard::new(write_path.clone());

        let write_started = Instant::now();
        let file =
            retry_after_creating_uploads_dir(&write_path, |path| fs::File::create(path)).await?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_SIZE, file);
        let mut hasher = EtagMd5::new();
        let mut checksum_hasher = checksum
            .as_ref()
            .map(|(algo, _)| ChecksumHasher::new(*algo));
        let mut size: u64 = 0;
        let mut buf = vec![0u8; IO_BUFFER_SIZE];
        let mut encoder = PayloadEncoder::new(compression);
        let mut write_elapsed = write_started.elapsed();

        let mut update = |slice: &[u8]| {
            hasher.update(slice);
            if let Some(ref mut ch) = checksum_hasher {
                ch.update(slice);
            }
            size += slice.len() as u64;
        };

        {
            let t = Instant::now();
            encoder
                .write_while(&mut writer, &prefix, || update(&prefix))
                .await?;
            write_elapsed += t.elapsed();
        }
        prefix.clear();

        loop {
            let n = body.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let t = Instant::now();
            encoder
                .write_while(&mut writer, &buf[..n], || update(&buf[..n]))
                .await?;
            write_elapsed += t.elapsed();
        }
        let compressed_size;
        {
            let t = Instant::now();
            compressed_size = encoder.finish(&mut writer).await?;
            writer.flush().await?;
            write_elapsed += t.elapsed();
        }

        let hash_started = Instant::now();
        let (etag, checksum_algorithm, checksum_value) =
            finalize_flat_write_hashes(hasher, checksum_hasher, checksum, declared)?;
        write_elapsed += hash_started.elapsed();

        tmp_guard.disarm();
        self.record_drive_write();
        crate::perf::log("storage_write_object", write_elapsed, bucket);

        Ok(WrittenPayload {
            size,
            etag,
            checksum_algorithm,
            checksum_value,
            compressed_size,
            tmp_path: write_path,
            final_path: obj_path,
        })
    }

    pub async fn publish_temp_payload(
        tmp_payload: &Path,
        final_payload: &Path,
    ) -> Result<(), StorageError> {
        // POSIX rename is atomic: atomically replaces any existing file at final_payload.
        let final_dir = final_payload.parent().unwrap_or_else(|| Path::new("."));
        retry_after_creating_dir(final_dir, Some(tmp_payload), || {
            fs::rename(tmp_payload, final_payload)
        })
        .await
        .map_err(StorageError::Io)
    }

    /// Where a current object's payload is written (the cache dir when write-back is on).
    pub fn object_write_path(&self, bucket: &str, key: &str) -> PathBuf {
        object_path_in(self.write_buckets_dir(), bucket, key)
    }

    /// Streams `source` (`plain_size` bytes) through the LZ4 encoder into a temp file in the
    /// bucket's `.uploads` under `buckets_base`, which must be the base directory the final object
    /// lives under so the later rename stays on one filesystem. Returns `None` (and leaves
    /// nothing behind) when compression would not make the file smaller.
    pub async fn compress_to_temp(
        &self,
        bucket: &str,
        buckets_base: &Path,
        mut source: ByteStream,
        plain_size: u64,
    ) -> Result<Option<CompressedTemp>, StorageError> {
        let tmp_path = temp_payload_path(buckets_base, bucket);
        let mut tmp_guard = TempPathGuard::new(tmp_path.clone());
        let file =
            retry_after_creating_uploads_dir(&tmp_path, |path| fs::File::create(path)).await?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_SIZE, file);
        let mut encoder = PayloadEncoder::new(Compression::Lz4);
        let mut buf = vec![0u8; IO_BUFFER_SIZE];
        let mut read_total = 0u64;
        loop {
            let n = source.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            read_total += n as u64;
            encoder.write(&mut writer, &buf[..n]).await?;
        }
        if read_total != plain_size {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("read {read_total} bytes, expected {plain_size}"),
            )));
        }
        let stored_size = encoder.finish(&mut writer).await?.unwrap_or(plain_size);
        writer.flush().await?;
        self.record_drive_write();
        if stored_size >= plain_size {
            return Ok(None);
        }
        tmp_guard.disarm();
        Ok(Some(CompressedTemp {
            tmp_path,
            stored_size,
        }))
    }

    /// Opens the current object's bytes. `versioned` is true when the bucket is not Unversioned,
    /// which makes the object's version file its authoritative payload.
    pub async fn open_object(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        versioned: bool,
    ) -> Result<ByteStream, StorageError> {
        let (file, len) = self
            .resolve_read_path(bucket, key, meta, versioned, meta.size)
            .await?;
        self.record_drive_read();
        if meta.is_compressed_len(len) {
            return compression::open_range(file, len, meta.size, 0, meta.size).await;
        }
        if meta.size <= SMALL_OBJECT_THRESHOLD {
            // One blocking call for the whole file: async reads would each make their own.
            let mut file = file.into_std().await;
            let data = tokio::task::spawn_blocking(move || {
                let mut data = vec![0u8; len as usize];
                std::io::Read::read_exact(&mut file, &mut data)?;
                Ok::<_, std::io::Error>(data)
            })
            .await
            .map_err(|error| StorageError::Io(std::io::Error::other(error)))?
            .map_err(StorageError::Io)?;
            return Ok(Box::pin(std::io::Cursor::new(data)));
        }
        Ok(Box::pin(BufReader::with_capacity(IO_BUFFER_SIZE, file)))
    }

    /// Range variant of `open_object`; `versioned` has the same meaning.
    pub async fn open_object_range(
        &self,
        bucket: &str,
        key: &str,
        meta: &ObjectMeta,
        offset: u64,
        length: u64,
        versioned: bool,
    ) -> Result<ByteStream, StorageError> {
        let (mut file, len) = self
            .resolve_read_path(bucket, key, meta, versioned, length)
            .await?;
        self.record_drive_read();
        if meta.is_compressed_len(len) {
            return compression::open_range(file, len, meta.size, offset, length).await;
        }
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(StorageError::Io)?;
        if length <= SMALL_OBJECT_THRESHOLD {
            let mut data = vec![0u8; length as usize];
            file.read_exact(&mut data).await.map_err(StorageError::Io)?;
            return Ok(Box::pin(std::io::Cursor::new(data)));
        }
        let limited = file.take(length);
        Ok(Box::pin(BufReader::with_capacity(IO_BUFFER_SIZE, limited)))
    }

    /// Removes the key's current file and cache entry, waiting for the data-dir removal. Callers
    /// that hold the key lock by borrow use this; a delete that returns early uses
    /// `unlink_object_in_background`.
    pub async fn unlink_object(&self, bucket: &str, key: &str) -> Result<(), StorageError> {
        self.remove_cache_entry(bucket, key).await;
        let obj_path = self.object_path(bucket, key);
        remove_file_if_exists(&obj_path).await?;
        self.record_drive_write();
        remove_empty_parents(&obj_path, &self.buckets_dir.join(bucket)).await;
        Ok(())
    }

    /// Removes the key's current file, returning before a write-back removal finishes. That removal
    /// shares `key_guard`, so the key stays locked until its data-dir file is gone: a re-upload
    /// flushed before the removal would otherwise lose its new copy to the old file's unlink.
    /// A pending slot is taken before the removal is queued, so deletes wait once
    /// `MAX_PENDING_BACKGROUND_UNLINKS` removals are queued.
    pub async fn unlink_object_in_background(
        &self,
        bucket: &str,
        key: &str,
        key_guard: Arc<KeyGuard>,
    ) -> Result<(), StorageError> {
        let writeback = self.cache.as_ref().is_some_and(|c| c.writeback());
        if !writeback {
            return self.unlink_object(bucket, key).await;
        }

        let pending_permit = Arc::clone(&self.pending_unlinks)
            .acquire_owned()
            .await
            .expect("background unlink semaphore is never closed");
        self.remove_cache_entry(bucket, key).await;
        let obj_path = self.object_path(bucket, key);
        self.record_drive_write();
        let bucket_dir = self.buckets_dir.join(bucket);
        let running_unlinks = Arc::clone(&self.running_unlinks);
        #[cfg(test)]
        let gate = self.unlink_gate.clone();
        tokio::spawn(async move {
            let _key_guard = key_guard;
            let _pending_permit = pending_permit;
            let _running_permit = running_unlinks
                .acquire_owned()
                .await
                .expect("background unlink semaphore is never closed");
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.acquire().await;
            }
            let _ = remove_file_if_exists(&obj_path).await;
            remove_empty_parents(&obj_path, &bucket_dir).await;
        });
        Ok(())
    }

    /// Drops the key's cache entry and cache file, then the cache folders they emptied.
    async fn remove_cache_entry(&self, bucket: &str, key: &str) {
        let Some(cache) = &self.cache else {
            return;
        };
        cache.remove_entry(bucket, key).await;
        let cache_path = cache.object_path(bucket, key);
        let _ = remove_file_if_exists(&cache_path).await;
        let cache_bucket_dir = cache.buckets_dir().join(bucket);
        if let Some(cache_parent) = cache_path.parent() {
            remove_emptied_ancestors(
                HashSet::from([cache_parent.to_path_buf()]),
                &cache_bucket_dir,
            )
            .await;
        }
    }

    /// Unlink many object files with bounded concurrency, then remove the folders those deletes
    /// emptied. Only ancestors of the deleted keys are considered, so folders holding anything
    /// (folder markers, `.versions`, `.uploads`) are left alone.
    pub async fn unlink_objects_batch(
        &self,
        bucket: &str,
        keys: &[String],
        concurrency: usize,
    ) -> Result<(), StorageError> {
        if keys.is_empty() {
            return Ok(());
        }

        let sem = Arc::new(Semaphore::new(concurrency.max(1)));
        let buckets_dir = self.buckets_dir.clone();
        let cache = self.cache.clone();
        let bucket_name = bucket.to_string();
        let mut handles = Vec::with_capacity(keys.len());
        for key in keys {
            self.record_drive_write();
            let permit = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
            let buckets_dir = buckets_dir.clone();
            let cache = cache.clone();
            let bucket_name = bucket_name.clone();
            let key = key.clone();
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let obj_path = object_path_in(&buckets_dir, &bucket_name, &key);
                if let Some(cache) = &cache {
                    cache.remove_entry(&bucket_name, &key).await;
                    let cache_path = cache.object_path(&bucket_name, &key);
                    let _ = remove_file_if_exists(&cache_path).await;
                }
                if let Err(error) = remove_file_if_exists(&obj_path).await {
                    tracing::warn!(
                        "Failed to remove deleted object file {}: {error}",
                        obj_path.display()
                    );
                }
            }));
        }
        for handle in handles {
            handle
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        }

        let bucket_dir = self.buckets_dir.join(bucket);
        let data_leaves = keys
            .iter()
            .filter_map(|key| {
                object_path_in(&self.buckets_dir, bucket, key)
                    .parent()
                    .map(Path::to_path_buf)
            })
            .collect();
        remove_emptied_ancestors(data_leaves, &bucket_dir).await;
        if let Some(cache) = &self.cache {
            let cache_bucket_dir = cache.buckets_dir().join(bucket);
            let cache_leaves = keys
                .iter()
                .filter_map(|key| {
                    cache
                        .object_path(bucket, key)
                        .parent()
                        .map(Path::to_path_buf)
                })
                .collect();
            remove_emptied_ancestors(cache_leaves, &cache_bucket_dir).await;
        }
        Ok(())
    }

    pub async fn remove_bucket_tree(&self, bucket: &str) -> Result<(), StorageError> {
        if let Some(cache) = &self.cache {
            cache.purge_bucket(bucket).await;
            let cache_path = cache.buckets_dir().join(bucket);
            let _ = fs::remove_dir_all(&cache_path).await;
        }
        // Waited for in write-back mode too: a bucket recreated under this name could otherwise lose
        // files flushed before the removal ran.
        remove_dir_all_if_exists(&self.buckets_dir.join(bucket)).await
    }

    /// Streams a part body into a temp file and verifies its checksum. The part file itself is
    /// untouched, so a failed or dropped upload leaves the previously stored part as it was.
    pub async fn stage_part(
        &self,
        bucket: &str,
        mut body: ByteStream,
        checksum: Option<(ChecksumAlgorithm, Option<String>)>,
        declared: &DeclaredDigests,
    ) -> Result<StagedPart, StorageError> {
        let temp_path = self.new_temp_path(bucket);
        let temp = TempPathGuard::new(temp_path.clone());
        let file =
            retry_after_creating_uploads_dir(&temp_path, |path| fs::File::create(path)).await?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_SIZE, file);
        let mut hasher = EtagMd5::new();
        let mut checksum_hasher = checksum
            .as_ref()
            .map(|(algo, _)| ChecksumHasher::new(*algo));
        let mut size: u64 = 0;
        let mut buf = vec![0u8; IO_BUFFER_SIZE];

        loop {
            let n = body.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            if let Some(ref mut ch) = checksum_hasher {
                ch.update(&buf[..n]);
            }
            size += n as u64;
            writer.write_all(&buf[..n]).await?;
        }
        writer.flush().await?;

        let (etag, checksum_algorithm, checksum_value) =
            finalize_flat_write_hashes(hasher, checksum_hasher, checksum, declared)?;
        self.record_drive_write();
        Ok(StagedPart {
            temp,
            etag,
            size,
            checksum_algorithm,
            checksum_value,
        })
    }

    /// A fresh temp path in the bucket's `.uploads`, on the same filesystem as the part files.
    pub fn new_temp_path(&self, bucket: &str) -> PathBuf {
        temp_payload_path(self.staging_buckets_dir(), bucket)
    }

    /// A fresh path for an object's previous payload. It sits beside the object's write path so
    /// the swap that keeps it stays on one filesystem.
    pub fn new_object_backup_path(&self, bucket: &str) -> PathBuf {
        temp_payload_path(self.write_buckets_dir(), bucket)
    }

    pub async fn assemble_multipart_temp(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        parts: &[PartMeta],
        compression: Compression,
    ) -> Result<WrittenPayload, StorageError> {
        let write_base = self.write_buckets_dir();
        let obj_path = object_path_in(write_base, bucket, key);
        let tmp_obj_path = temp_payload_path(write_base, bucket);
        let mut tmp_obj_guard = TempPathGuard::new(tmp_obj_path.clone());

        let mut etag_hasher = EtagMd5::new();
        for part in parts {
            let raw_md5 = hex::decode(part.etag.trim_matches('"'))
                .map_err(|_| StorageError::InvalidKey("invalid part etag".into()))?;
            etag_hasher.update(&raw_md5);
        }
        let etag = format!(
            "\"{}-{}\"",
            hex::encode(etag_hasher.finalize()),
            parts.len()
        );

        let mut compressed_size = None;
        let total_size = if parts.len() == 1 && compression == Compression::None {
            let part = &parts[0];
            let part_path = self.part_path(bucket, upload_id, part.part_number);
            let source_path = part_path.as_path();
            // The part stays in place, linked (or copied where links fail), so a failed row write
            // can be retried from it. The upload's cleanup removes it once the object is recorded.
            let linked = retry_after_creating_uploads_dir(&tmp_obj_path, |path| {
                fs::hard_link(source_path, path)
            })
            .await;
            if linked.is_err() {
                retry_after_creating_uploads_dir(&tmp_obj_path, |path| fs::copy(source_path, path))
                    .await
                    .map_err(StorageError::Io)?;
            }
            part.size
        } else {
            let out =
                retry_after_creating_uploads_dir(&tmp_obj_path, |path| fs::File::create(path))
                    .await?;
            let mut writer = BufWriter::with_capacity(IO_BUFFER_SIZE, out);
            let mut encoder = PayloadEncoder::new(compression);
            let mut total_size = 0u64;
            let mut buf = vec![0u8; IO_BUFFER_SIZE];

            for part in parts {
                let part_path = self.part_path(bucket, upload_id, part.part_number);
                let part_file = fs::File::open(&part_path).await?;
                let mut part_stream = BufReader::with_capacity(IO_BUFFER_SIZE, part_file);
                total_size +=
                    stream_to_writer(&mut part_stream, &mut writer, &mut encoder, &mut buf).await?;
            }
            compressed_size = encoder.finish(&mut writer).await?;
            writer.flush().await?;
            total_size
        };

        tmp_obj_guard.disarm();
        self.record_drive_write();
        Ok(WrittenPayload {
            size: total_size,
            etag,
            checksum_algorithm: None,
            checksum_value: None,
            compressed_size,
            tmp_path: tmp_obj_path,
            final_path: obj_path,
        })
    }

    pub async fn remove_upload_dir(
        &self,
        bucket: &str,
        upload_id: &str,
    ) -> Result<(), StorageError> {
        remove_dir_all_if_exists(&self.upload_dir(bucket, upload_id)).await
    }

    pub fn generate_version_id() -> String {
        let micros = chrono::Utc::now().timestamp_micros() as u64;
        let rand_suffix: u32 = rand::rng().random();
        format!("{:016}-{:08x}", micros, rand_suffix)
    }

    /// Makes `destination` hold the same bytes as `source`, which stays in place. A buckets-dir
    /// source is hard-linked, so afterwards both names share one inode and neither may be written
    /// in place. Any other source (the cache dir, which `populate_from_data` rewrites in place) is
    /// copied. The destination is replaced by a rename, so a failure leaves it as it was. `bucket`
    /// names the directory the temp file lives in, where the temp sweep looks.
    pub async fn link_payload(
        &self,
        bucket: &str,
        source: &Path,
        destination: &Path,
    ) -> Result<(), StorageError> {
        let source_is_linkable = source.starts_with(&self.buckets_dir);
        if source_is_linkable {
            let destination_dir = destination.parent().unwrap_or_else(|| Path::new("."));
            match retry_after_creating_dir(destination_dir, Some(source), || {
                fs::hard_link(source, destination)
            })
            .await
            {
                Ok(()) => {
                    self.record_drive_write();
                    return Ok(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(StorageError::Io(error));
                }
                // The destination exists, or hard links are unsupported: replace it via a temp.
                Err(_) => {}
            }
        }

        // Dropped on any early return, and also after a successful rename: the path is gone then,
        // or it is the destination's own inode, which rename leaves alone when both names match.
        let temp = TempPathGuard::new(temp_payload_path(&self.buckets_dir, bucket));
        let temp_dir = temp.path.parent().unwrap_or_else(|| Path::new("."));
        let linked = source_is_linkable
            && retry_after_creating_dir(temp_dir, Some(source), || {
                fs::hard_link(source, &temp.path)
            })
            .await
            .is_ok();
        if linked {
            // The temp shares the source's inode, whose mtime may be old enough for the temp
            // sweep to remove it mid-publish. Stamp it as in use (a failure here is harmless).
            if let Err(error) = std::fs::File::open(&temp.path)
                .and_then(|file| file.set_modified(std::time::SystemTime::now()))
            {
                tracing::warn!(
                    "failed to stamp {} as recent: {}",
                    temp.path.display(),
                    error
                );
            }
        } else {
            retry_after_creating_dir(temp_dir, Some(source), || fs::copy(source, &temp.path))
                .await?;
            // The copy must keep its source's mtime, which the read cache compares to tell a copy.
            let source_modified = fs::metadata(source)
                .await
                .and_then(|source_meta| source_meta.modified())
                .map_err(StorageError::Io)?;
            stamp_mtime(&temp.path, source_modified).map_err(StorageError::Io)?;
        }
        let destination_dir = destination.parent().unwrap_or_else(|| Path::new("."));
        retry_after_creating_dir(destination_dir, Some(&temp.path), || {
            fs::rename(&temp.path, destination)
        })
        .await?;
        self.record_drive_write();
        Ok(())
    }

    /// Stores the current payload at `data_path` as the version's file. Folder keys have no
    /// payload, and their version path is shared with the sibling object, so nothing is written.
    pub async fn archive_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        data_path: &Path,
    ) -> Result<(), StorageError> {
        if key.ends_with('/') {
            return Ok(());
        }
        let ver_data = self.version_data_path(bucket, key, version_id);
        self.link_payload(bucket, data_path, &ver_data).await
    }

    /// Keeps the bytes of `current`, the object's current row, under the file name its version
    /// uses, so the flat file can be replaced without losing them. An existing file whose length
    /// fits the row is left alone. A non-canonical key only creates a missing file, since its
    /// version directory is shared with the canonical key. Folder keys have no payload. When the
    /// bytes are already gone there is nothing to keep, so the caller may still replace the object.
    pub async fn preserve_current_payload(
        &self,
        bucket: &str,
        key: &str,
        current: &ObjectMeta,
    ) -> Result<(), StorageError> {
        let Some((source, ver_data)) = self.pending_payload_keep(bucket, key, current).await?
        else {
            return Ok(());
        };
        self.link_payload(bucket, &source, &ver_data).await
    }

    /// Hard-links the current payload of `current` under its version file name, without copying
    /// bytes. Returns `Ok(true)` when the payload is kept (already kept, nothing to keep, or
    /// linked now), and `Ok(false)` when it can only be kept by a copy, or the link fails. Callers
    /// use `false` to take the slower path for that key.
    pub async fn try_link_current_payload(
        &self,
        bucket: &str,
        key: &str,
        current: &ObjectMeta,
    ) -> Result<bool, StorageError> {
        let Some((source, ver_data)) = self.pending_payload_keep(bucket, key, current).await?
        else {
            return Ok(true);
        };
        if !source.starts_with(&self.buckets_dir) {
            return Ok(false);
        }
        let destination_dir = ver_data.parent().unwrap_or_else(|| Path::new("."));
        match retry_after_creating_dir(destination_dir, Some(source.as_path()), || {
            fs::hard_link(&source, &ver_data)
        })
        .await
        {
            Ok(()) => {
                self.record_drive_write();
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// The source file and version file path that keeping `current`'s payload needs. `None` when
    /// nothing is left to do: a folder key, a version file that already fits the row, or no file
    /// that holds the bytes.
    async fn pending_payload_keep(
        &self,
        bucket: &str,
        key: &str,
        current: &ObjectMeta,
    ) -> Result<Option<(PathBuf, PathBuf)>, StorageError> {
        if key.ends_with('/') {
            return Ok(None);
        }
        let ver_data = self.version_data_path(bucket, key, &current.version_file_id());
        match fs::metadata(&ver_data).await {
            Ok(existing) => {
                if current.accepts_stored_len(existing.len()) || !is_canonical_key(key) {
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(StorageError::Io(error)),
        }
        let Some(source) = self.current_payload_source(bucket, key, current).await? else {
            tracing::warn!(
                bucket,
                key,
                "current payload is missing, no version file kept"
            );
            return Ok(None);
        };
        Ok(Some((source, ver_data)))
    }

    /// The file holding the current object's bytes: its cache file in writeback mode, else the
    /// flat file. A write-through cache file can be partial, so it is never a source. `None` when
    /// no file fits the row.
    async fn current_payload_source(
        &self,
        bucket: &str,
        key: &str,
        current: &ObjectMeta,
    ) -> Result<Option<PathBuf>, StorageError> {
        if let Some(cache) = &self.cache
            && cache.writeback()
        {
            let cache_path = cache.object_path(bucket, key);
            if stored_len_matches(&cache_path, current).await? {
                return Ok(Some(cache_path));
            }
        }
        let flat_path = self.object_path(bucket, key);
        Ok(stored_len_matches(&flat_path, current)
            .await?
            .then_some(flat_path))
    }

    /// Removes a version's payload file. A folder key is a no-op: its version path belongs to
    /// the sibling object, so removing it would destroy that object's version.
    pub async fn unlink_version_blobs(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(), StorageError> {
        if key.ends_with('/') {
            return Ok(());
        }
        let _ = fs::remove_file(self.version_data_path(bucket, key, version_id)).await;
        let ver_dir = self.versions_dir(bucket, key);
        let _ = fs::remove_dir(&ver_dir).await;
        Ok(())
    }

    /// Unlink many version blob files with bounded concurrency.
    pub async fn unlink_version_blobs_batch(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
        concurrency: usize,
    ) -> Result<(), StorageError> {
        let sem = Arc::new(Semaphore::new(concurrency.max(1)));
        let mut handles = Vec::with_capacity(pairs.len());
        for (key, version_id) in pairs {
            // Folder keys share their version path with the sibling object (see `unlink_version_blobs`).
            if key.ends_with('/') {
                continue;
            }
            let permit = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
            let ver_data = self.version_data_path(bucket, key, version_id);
            let ver_dir = self.versions_dir(bucket, key);
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let _ = fs::remove_file(ver_data).await;
                let _ = fs::remove_dir(ver_dir).await;
            }));
        }
        for handle in handles {
            handle
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        }
        Ok(())
    }

    pub async fn open_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        meta: &ObjectMeta,
    ) -> Result<ByteStream, StorageError> {
        self.open_version_range(bucket, key, version_id, meta, 0, meta.size)
            .await
    }

    /// Byte-range counterpart of `open_version`; reads the version's own data file, compressed or not.
    pub async fn open_version_range(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        meta: &ObjectMeta,
        offset: u64,
        length: u64,
    ) -> Result<ByteStream, StorageError> {
        if key.ends_with('/') {
            return Ok(Box::pin(tokio::io::empty()));
        }
        let ver_data_path = self.version_data_path(bucket, key, version_id);
        let (mut file, len) = match open_file_if_present(&ver_data_path).await? {
            Some((file, m)) => (file, m.len()),
            None => return Err(StorageError::VersionNotFound(version_id.to_string())),
        };
        if !meta.accepts_stored_len(len) {
            return Err(StorageError::VersionNotFound(version_id.to_string()));
        }
        if meta.is_compressed_len(len) {
            return compression::open_range(file, len, meta.size, offset, length).await;
        }
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(StorageError::Io)?;
        Ok(Box::pin(BufReader::with_capacity(
            IO_BUFFER_SIZE,
            file.take(length),
        )))
    }

    /// Opens the stored file a copy of `meta` reads, with its metadata. An explicit version reads
    /// only its version file. A current object in a versioned bucket reads its version file when
    /// the length fits, as `resolve_read_path` does. Otherwise, under write-back, the cache file is
    /// used when its length fits `meta` (it may hold the only copy of a dirty object); else the
    /// flat file. `None` when no candidate exists.
    pub async fn open_stored_for_copy(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        versioned: bool,
        meta: &ObjectMeta,
    ) -> Result<Option<(fs::File, std::fs::Metadata)>, StorageError> {
        let version_path = self.version_data_path(bucket, key, &meta.version_file_id());
        if version_id.is_some() {
            return open_file_if_present(&version_path).await;
        }
        if versioned {
            if let Some((file, file_metadata)) = open_file_if_present(&version_path).await? {
                if meta.accepts_stored_len(file_metadata.len()) {
                    return Ok(Some((file, file_metadata)));
                }
            }
        }
        if let Some(cache) = self.cache.as_ref().filter(|cache| cache.writeback()) {
            if let Some((file, file_metadata)) =
                open_file_if_present(&cache.object_path(bucket, key)).await?
            {
                if meta.accepts_stored_len(file_metadata.len()) {
                    return Ok(Some((file, file_metadata)));
                }
            }
        }
        open_file_if_present(&self.object_path(bucket, key)).await
    }

    pub async fn restore_current_from_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(), StorageError> {
        if key.ends_with('/') {
            return self.write_folder_marker(bucket, key).await;
        }
        // Held until the cached copy is repopulated, so a publish cannot race the relink.
        let _pin = self.pin_cached_object(bucket, key).await;
        if let Some(cache) = &self.cache {
            cache.discard_entry(bucket, key).await;
        }
        let ver_data = self.version_data_path(bucket, key, version_id);
        let obj_path = self.object_path(bucket, key);
        self.link_payload(bucket, &ver_data, &obj_path).await?;
        if let Some(cache) = &self.cache {
            let size = fs::metadata(&obj_path)
                .await
                .map_err(StorageError::Io)?
                .len();
            let _ = cache.populate_from_data(bucket, key, &obj_path, size).await;
        }
        Ok(())
    }

    /// Removes crash-leftover temp files older than `TEMP_SWEEP_MIN_AGE`.
    pub async fn housekeeping_temp_sweep(&self, scope: TempSweepScope) -> u64 {
        self.housekeeping_temp_sweep_before(scope, SystemTime::now() - TEMP_SWEEP_MIN_AGE)
            .await
    }

    /// Removes temp files whose last change (the later of mtime and ctime) is before
    /// `stale_before`. A temp is kept when its times cannot be read or lie in the future.
    pub async fn housekeeping_temp_sweep_before(
        &self,
        scope: TempSweepScope,
        stale_before: SystemTime,
    ) -> u64 {
        let mut temp_removed = sweep_buckets_dir(&self.buckets_dir, scope, stale_before).await;
        if let Some(cache) = &self.cache {
            temp_removed += sweep_buckets_dir(cache.buckets_dir(), scope, stale_before).await;
        }
        temp_removed
    }

    /// Buckets dirs that can hold multipart upload directories: the object dir and, when
    /// write-back caching is on, the cache's buckets dir where uploads are staged.
    fn upload_base_dirs(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.buckets_dir.as_path())
            .chain(self.cache.as_ref().map(|cache| cache.buckets_dir()))
    }

    /// `(bucket, upload_id)` pairs with a stale upload directory in any upload base dir. A pair is
    /// only a candidate: the caller must confirm under the upload's lock that no row owns it.
    pub async fn stale_upload_dir_candidates(
        &self,
        stale_before: SystemTime,
    ) -> Vec<(String, String)> {
        let mut candidates = BTreeSet::new();
        for buckets_dir in self.upload_base_dirs() {
            candidates.extend(list_stale_upload_dirs(buckets_dir, stale_before).await);
        }
        candidates.into_iter().collect()
    }

    /// Removes the upload directory of `(bucket, upload_id)` from each upload base dir where it is
    /// still stale. Returns whether any directory was removed.
    pub async fn remove_stale_upload_dirs(
        &self,
        bucket: &str,
        upload_id: &str,
        stale_before: SystemTime,
    ) -> bool {
        let mut removed_any = false;
        for buckets_dir in self.upload_base_dirs() {
            let bucket_dir = buckets_dir.join(bucket);
            let uploads_dir = bucket_dir.join(".uploads");
            let upload_dir = uploads_dir.join(upload_id);
            if !is_real_dir(&bucket_dir).await
                || !is_real_dir(&uploads_dir).await
                || !is_stale_upload_dir(&upload_dir, stale_before).await
            {
                continue;
            }
            match fs::remove_dir_all(&upload_dir).await {
                Ok(()) => {
                    removed_any = true;
                    tracing::info!(
                        "housekeeping: removed orphan upload {}",
                        upload_dir.display()
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        "housekeeping: failed to remove orphan upload {}: {}",
                        upload_dir.display(),
                        error
                    );
                }
            }
        }
        removed_any
    }
}

/// `(bucket, upload_id)` for each stale, well-named upload directory under `buckets_dir`.
async fn list_stale_upload_dirs(
    buckets_dir: &Path,
    stale_before: SystemTime,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let Ok(mut bucket_entries) = fs::read_dir(buckets_dir).await else {
        return found;
    };
    while let Ok(Some(bucket_entry)) = bucket_entries.next_entry().await {
        if !matches!(bucket_entry.file_type().await, Ok(ft) if ft.is_dir()) {
            continue;
        }
        let Ok(bucket) = bucket_entry.file_name().into_string() else {
            continue;
        };
        let uploads_dir = bucket_entry.path().join(".uploads");
        if !is_real_dir(&uploads_dir).await {
            continue;
        }
        let Ok(mut upload_entries) = fs::read_dir(&uploads_dir).await else {
            continue;
        };
        while let Ok(Some(upload_entry)) = upload_entries.next_entry().await {
            let Ok(upload_id) = upload_entry.file_name().into_string() else {
                continue;
            };
            if is_upload_id(&upload_id)
                && is_stale_upload_dir(&upload_entry.path(), stale_before).await
            {
                found.push((bucket.clone(), upload_id));
            }
        }
    }
    found
}

/// True for names `create_multipart_upload` generates: a random (v4) UUID in lowercase hyphenated
/// form. Anything else in `.uploads` is not ours to remove.
fn is_upload_id(name: &str) -> bool {
    uuid::Uuid::parse_str(name).is_ok_and(|uuid| {
        uuid.get_version() == Some(uuid::Version::Random) && uuid.to_string() == name
    })
}

/// True when `path` is a real directory (not a symlink) and it and every direct entry were last
/// modified before `stale_before`. Any read error, or an mtime in the future, means not stale.
async fn is_stale_upload_dir(upload_dir: &Path, stale_before: SystemTime) -> bool {
    let now = SystemTime::now();
    let is_old = |metadata: &std::fs::Metadata| {
        metadata
            .modified()
            .is_ok_and(|modified| modified < stale_before && modified <= now)
    };
    let Ok(dir_metadata) = fs::symlink_metadata(upload_dir).await else {
        return false;
    };
    if !dir_metadata.is_dir() || !is_old(&dir_metadata) {
        return false;
    }
    let Ok(mut entries) = fs::read_dir(upload_dir).await else {
        return false;
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => match entry.metadata().await {
                Ok(metadata) if is_old(&metadata) => {}
                _ => return false,
            },
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// True when `path` is a directory and not a symlink to one.
async fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
}

/// Removes each of `leaf_dirs` and its ancestors while they stay empty. Goes deepest first, so a
/// parent is tried once, after all its emptied children are gone. `root` is never removed.
async fn remove_emptied_ancestors(leaf_dirs: HashSet<PathBuf>, root: &Path) {
    let mut pending: BTreeSet<(usize, PathBuf)> = leaf_dirs
        .into_iter()
        .map(|dir| (dir.components().count(), dir))
        .collect();
    while let Some((depth, dir)) = pending.pop_last() {
        if dir == root || !dir.starts_with(root) || fs::remove_dir(&dir).await.is_err() {
            continue;
        }
        if let Some(parent) = dir.parent() {
            pending.insert((depth - 1, parent.to_path_buf()));
        }
    }
}

async fn sweep_buckets_dir(
    buckets_dir: &Path,
    scope: TempSweepScope,
    stale_before: SystemTime,
) -> u64 {
    let mut temp_removed = 0u64;
    let mut bucket_entries = match fs::read_dir(buckets_dir).await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("housekeeping: cannot read buckets dir: {}", e);
            return 0;
        }
    };

    while let Ok(Some(bucket_entry)) = bucket_entries.next_entry().await {
        if !matches!(bucket_entry.file_type().await, Ok(ft) if ft.is_dir()) {
            continue;
        }
        let bucket_dir = bucket_entry.path();
        if scope == TempSweepScope::BucketRootsAndUploads {
            temp_removed += sweep_temp_files(&bucket_dir, stale_before).await;
        }
        temp_removed += sweep_temp_files(&bucket_dir.join(".uploads"), stale_before).await;
    }

    temp_removed
}

fn digest_flat_write(
    data: &[u8],
    checksum: Option<(ChecksumAlgorithm, Option<String>)>,
    declared: &DeclaredDigests,
) -> Result<(String, Option<ChecksumAlgorithm>, Option<String>), StorageError> {
    let mut hasher = EtagMd5::new();
    hasher.update(data);
    let checksum_hasher = checksum
        .as_ref()
        .map(|(algo, _)| ChecksumHasher::new(*algo))
        .map(|mut ch| {
            ch.update(data);
            ch
        });
    finalize_flat_write_hashes(hasher, checksum_hasher, checksum, declared)
}

/// Verifies a fully written payload against the client's expectations and returns its ETag and
/// checksum. Callers must run this before publishing the payload, so a mismatch leaves the
/// previous object in place.
fn finalize_flat_write_hashes(
    hasher: EtagMd5,
    checksum_hasher: Option<ChecksumHasher>,
    checksum: Option<(ChecksumAlgorithm, Option<String>)>,
    declared: &DeclaredDigests,
) -> Result<(String, Option<ChecksumAlgorithm>, Option<String>), StorageError> {
    let md5 = hasher.finalize();
    let (checksum_algorithm, checksum_value) = if let Some((algo, expected)) = checksum {
        let computed = checksum_hasher.unwrap().finalize_base64();
        if let Some(expected_val) = expected {
            if computed != expected_val {
                return Err(StorageError::ChecksumMismatch(format!(
                    "expected {}, got {}",
                    expected_val, computed
                )));
            }
        }
        (Some(algo), Some(computed))
    } else {
        (None, None)
    };
    verify_declared_digests(&md5, checksum_value.as_deref(), declared)?;
    Ok((
        format!("\"{}\"", hex::encode(md5)),
        checksum_algorithm,
        checksum_value,
    ))
}

/// Checks the payload's MD5 against `Content-MD5` and, for aws-chunked uploads, its computed
/// checksum against the trailer. Both trailer and MD5 are known only once the body is fully read.
fn verify_declared_digests(
    md5: &[u8; 16],
    computed_checksum: Option<&str>,
    declared: &DeclaredDigests,
) -> Result<(), StorageError> {
    if let Some(expected_md5) = &declared.content_md5 {
        let computed_md5 = base64::engine::general_purpose::STANDARD.encode(md5);
        if computed_md5 != *expected_md5 {
            return Err(StorageError::DigestMismatch(format!(
                "expected {}, got {}",
                expected_md5, computed_md5
            )));
        }
    }
    if let Some(trailer) = &declared.trailer {
        let lines = trailer.lines.lock().unwrap();
        // A declared trailer that never arrived means the aws-chunked framing was cut short.
        let Some(expected) = trailer_checksum_value(&lines, trailer.algorithm) else {
            return Err(StorageError::Io(truncated_body_error()));
        };
        if computed_checksum != Some(expected.as_str()) {
            return Err(StorageError::ChecksumMismatch(
                "trailer checksum does not match payload".into(),
            ));
        }
    }
    Ok(())
}

/// Reads a folder marker's body and verifies the digests declared for it. Markers store no
/// payload, so the body is only hashed; a mismatch rejects the marker before it is created.
pub async fn verify_folder_marker_body(
    mut body: ByteStream,
    checksum: Option<(ChecksumAlgorithm, Option<String>)>,
    declared: &DeclaredDigests,
) -> Result<(), StorageError> {
    let mut hasher = EtagMd5::new();
    let mut checksum_hasher = checksum
        .as_ref()
        .map(|(algorithm, _)| ChecksumHasher::new(*algorithm));
    let mut buf = vec![0u8; IO_BUFFER_SIZE];
    loop {
        let n = body.read(&mut buf).await.map_err(StorageError::Io)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(checksum_hasher) = checksum_hasher.as_mut() {
            checksum_hasher.update(&buf[..n]);
        }
    }
    finalize_flat_write_hashes(hasher, checksum_hasher, checksum, declared)?;
    Ok(())
}

/// Opens `path` and reads its metadata, or returns `None` when it does not exist. Both happen in one
/// blocking call, because every object read goes through here.
async fn open_file_if_present(
    path: &Path,
) -> Result<Option<(fs::File, std::fs::Metadata)>, StorageError> {
    let path = path.to_path_buf();
    let opened = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        Ok::<_, std::io::Error>((file, metadata))
    })
    .await
    .map_err(|error| StorageError::Io(std::io::Error::other(error)))?;
    match opened {
        Ok((file, metadata)) => Ok(Some((fs::File::from_std(file), metadata))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::Io(error)),
    }
}

/// Whether the file at `path` exists with a length that `meta` accepts. A missing file is `false`.
async fn stored_len_matches(path: &Path, meta: &ObjectMeta) -> Result<bool, StorageError> {
    match fs::metadata(path).await {
        Ok(file) => Ok(meta.accepts_stored_len(file.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StorageError::Io(error)),
    }
}

/// Returns a fresh temp path for a payload of `bucket` under `buckets_base`. Temps live in the
/// bucket's `.uploads` rather than beside their final key so the sweep finds leftovers at any
/// key depth. Pure path arithmetic: nothing is created until the caller writes the temp.
pub(crate) fn temp_payload_path(buckets_base: &Path, bucket: &str) -> PathBuf {
    buckets_base
        .join(bucket)
        .join(".uploads")
        .join(format!(".maxio-tmp-{}", uuid::Uuid::new_v4()))
}

/// How many times `retry_after_creating_dir` re-creates a missing directory before giving up. High
/// enough that a folder many deletes keep emptying does not fail an upload.
const DIR_CREATE_ATTEMPTS: u32 = 16;

/// Whether creating a directory failed because a concurrent prune removed part of its path. An
/// existing folder that vanishes before `create_dir_all` looks at it reports AlreadyExists. A file
/// in the way reports that too, and then the retried operation returns the lasting error.
fn is_prune_race(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists
    )
}

/// Runs `operation`, creating `directory` and retrying when it reports NotFound. A concurrent
/// delete can prune an emptied folder between attempts, hence the bounded retries. When `source`
/// (the temp or version being moved) is itself missing, its error is returned without creating
/// anything. Pass `None` when there is no source to check.
pub(crate) async fn retry_after_creating_dir<T, Fut>(
    directory: &Path,
    source: Option<&Path>,
    operation: impl Fn() -> Fut,
) -> std::io::Result<T>
where
    Fut: Future<Output = std::io::Result<T>>,
{
    let mut attempts_left = DIR_CREATE_ATTEMPTS;
    loop {
        let error = match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let source_present = match source {
            Some(path) => fs::try_exists(path).await.unwrap_or(false),
            None => true,
        };
        if error.kind() != std::io::ErrorKind::NotFound || attempts_left == 0 || !source_present {
            return Err(error);
        }
        attempts_left -= 1;
        match fs::create_dir_all(directory).await {
            Err(error) if !is_prune_race(&error) => return Err(error),
            _ => {}
        }
    }
}

/// Blocking twin of `retry_after_creating_dir`, for code that runs under a std lock or inside
/// `spawn_blocking`.
pub(crate) fn retry_after_creating_dir_blocking<T>(
    directory: &Path,
    source: Option<&Path>,
    operation: impl Fn() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempts_left = DIR_CREATE_ATTEMPTS;
    loop {
        let error = match operation() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let source_present = match source {
            Some(path) => path.try_exists().unwrap_or(false),
            None => true,
        };
        if error.kind() != std::io::ErrorKind::NotFound || attempts_left == 0 || !source_present {
            return Err(error);
        }
        attempts_left -= 1;
        match std::fs::create_dir_all(directory) {
            Err(error) if !is_prune_race(&error) => return Err(error),
            _ => {}
        }
    }
}

/// Runs `operation` on `temp_path`. The bucket's `.uploads` is created and the operation retried
/// once only when the first attempt reports it missing (new bucket, or pruned), so the common
/// case is a single filesystem call. Callers arm a `TempPathGuard` on `temp_path` beforehand.
pub(crate) async fn retry_after_creating_uploads_dir<T, Fut>(
    temp_path: &Path,
    operation: impl Fn(PathBuf) -> Fut,
) -> std::io::Result<T>
where
    Fut: Future<Output = std::io::Result<T>>,
{
    match operation(temp_path.to_path_buf()).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(uploads_dir) = temp_path.parent() {
                fs::create_dir_all(uploads_dir).await?;
            }
            operation(temp_path.to_path_buf()).await
        }
        result => result,
    }
}

/// Removes its temp file on drop unless disarmed by a publish that moved the file into place.
pub struct TempPathGuard {
    pub(super) path: PathBuf,
    armed: bool,
}

impl TempPathGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// Keeps the file once it has been handed to a publish that will remove it on failure.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A part body fully written to a temp file with its checksum verified. Dropping it unpublished
/// removes the temp file.
pub struct StagedPart {
    pub temp: TempPathGuard,
    pub etag: String,
    pub size: u64,
    pub checksum_algorithm: Option<ChecksumAlgorithm>,
    pub checksum_value: Option<String>,
}

/// A temp file swapped in over its final path, waiting for its row to be recorded.
pub struct PublishedFile {
    final_path: PathBuf,
    /// The previous file's bytes, kept at the temp path after an in-place exchange or at the backup
    /// path after a fallback; `None` when there was no previous file.
    previous: Option<TempPathGuard>,
    committed: bool,
}

impl PublishedFile {
    /// Keeps the new bytes. Call only after the row describing them has been recorded. The
    /// previous file's backup is removed on `tasks`; the caller does not wait for that removal.
    pub fn commit(mut self, tasks: &TaskTracker) {
        self.committed = true;
        if let Some(mut backup) = self.previous.take() {
            let backup_path = backup.path.clone();
            backup.disarm();
            tasks.spawn_blocking(move || {
                let _ = std::fs::remove_file(backup_path);
            });
        }
    }
}

impl Drop for PublishedFile {
    /// Any drop before `commit` puts the previous file back, so the file keeps matching its row.
    /// Runs synchronously because it may happen while a request future is being cancelled.
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        match self.previous.as_mut() {
            Some(backup) => {
                if let Err(error) = std::fs::rename(&backup.path, &self.final_path) {
                    // The backup is the only copy of the old bytes, so it must survive.
                    backup.disarm();
                    tracing::warn!(
                        "failed to restore {} from {}: {}",
                        self.final_path.display(),
                        backup.path.display(),
                        error
                    );
                }
            }
            None => match std::fs::remove_file(&self.final_path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        "failed to remove unrecorded file {}: {}",
                        self.final_path.display(),
                        error
                    );
                }
                _ => {}
            },
        }
    }
}

/// Swaps `temp` in over `final_path` and returns a `PublishedFile` that keeps the previous file
/// until it is committed. A new file is renamed into place with `RENAME_NOREPLACE`, so the temp's
/// inode becomes the final file and no temp name is left behind. An overwrite atomically exchanges
/// the temp with the previous file (`RENAME_EXCHANGE`), so the old bytes sit at the temp path until
/// commit removes them or an uncommitted drop renames them back. Where the filesystem lacks these
/// flags, or the exchange is refused, the previous file is moved aside to `backup_path` (a hard
/// link, or a copy where hard links are unavailable) and the temp is renamed over it.
/// `backup_path` should be on the same filesystem as `final_path`. Must run under the key's or
/// upload's lock.
pub async fn publish_file_over_previous(
    temp: TempPathGuard,
    final_path: PathBuf,
    backup_path: PathBuf,
) -> Result<PublishedFile, StorageError> {
    // The swap is a handful of metadata calls, so it runs as one blocking call instead of one
    // async hop per step. If the caller is cancelled, the returned `PublishedFile` is dropped with
    // the join handle and restores the previous file just as it would have.
    tokio::task::spawn_blocking(move || swap_over_previous(temp, final_path, backup_path))
        .await
        .map_err(|error| StorageError::Io(std::io::Error::other(error)))?
}

/// Renames `from` to `to` unless `to` exists, atomically. Non-Linux targets report `Unsupported`.
#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        from,
        rustix::fs::CWD,
        to,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn rename_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Atomically swaps the names `from` and `to`. Non-Linux targets report `Unsupported`.
#[cfg(target_os = "linux")]
fn rename_exchange(from: &Path, to: &Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        from,
        rustix::fs::CWD,
        to,
        rustix::fs::RenameFlags::EXCHANGE,
    )
    .map_err(std::io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn rename_exchange(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// True when a rename flag cannot be used here (old kernel, filesystem without support, another
/// platform, or a cross-device exchange), so the caller falls back to the link and copy path.
fn is_rename_flag_unsupported(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    let Some(raw_os_error) = error.raw_os_error() else {
        return false;
    };
    [
        rustix::io::Errno::INVAL,
        rustix::io::Errno::NOSYS,
        rustix::io::Errno::OPNOTSUPP,
        rustix::io::Errno::XDEV,
    ]
    .iter()
    .any(|errno| errno.raw_os_error() == raw_os_error)
}

/// Blocking body of `publish_file_over_previous`.
fn swap_over_previous(
    mut temp: TempPathGuard,
    final_path: PathBuf,
    backup_path: PathBuf,
) -> Result<PublishedFile, StorageError> {
    let final_dir = final_path.parent().unwrap_or_else(|| Path::new("."));
    let no_replace =
        retry_after_creating_dir_blocking(final_dir, Some(temp.path.as_path()), || {
            rename_no_replace(&temp.path, &final_path)
        });
    match no_replace {
        Ok(()) => {
            temp.disarm();
            return Ok(PublishedFile {
                final_path,
                previous: None,
                committed: false,
            });
        }
        Err(error) if is_rename_flag_unsupported(&error) => {
            let linked =
                retry_after_creating_dir_blocking(final_dir, Some(temp.path.as_path()), || {
                    std::fs::hard_link(&temp.path, &final_path)
                });
            if linked.is_ok() {
                return Ok(PublishedFile {
                    final_path,
                    previous: None,
                    committed: false,
                });
            }
        }
        // Anything else (including EEXIST) is decided by the checks below.
        Err(_) => {}
    }
    let existing = match std::fs::symlink_metadata(&final_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(StorageError::Io(error)),
    };
    // A directory is not a previous file; moving it aside would silently relocate it. Only an
    // emptied folder tree (left by a delete or a crash) is cleared so the file can take its name.
    let existing = match existing {
        Some(metadata) if metadata.is_dir() => {
            if !remove_empty_directory_tree(&final_path) {
                return Err(StorageError::Io(std::io::Error::from(
                    std::io::ErrorKind::IsADirectory,
                )));
            }
            None
        }
        other => other,
    };
    if existing.is_none() {
        retry_after_creating_dir_blocking(final_dir, Some(temp.path.as_path()), || {
            std::fs::rename(&temp.path, &final_path)
        })
        .map_err(StorageError::Io)?;
        temp.disarm();
        return Ok(PublishedFile {
            final_path,
            previous: None,
            committed: false,
        });
    }
    match rename_exchange(&temp.path, &final_path) {
        Ok(()) => {
            return Ok(PublishedFile {
                final_path,
                previous: Some(temp),
                committed: false,
            });
        }
        // A vanished previous file (ENOENT) takes the fallback, which then has nothing to move aside.
        Err(error)
            if is_rename_flag_unsupported(&error)
                || error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(StorageError::Io(error)),
    }
    let previous = move_previous_aside(&final_path, backup_path)?;
    let published = PublishedFile {
        final_path: final_path.clone(),
        previous,
        committed: false,
    };
    retry_after_creating_dir_blocking(final_dir, Some(temp.path.as_path()), || {
        std::fs::rename(&temp.path, &final_path)
    })
    .map_err(StorageError::Io)?;
    temp.disarm();
    Ok(published)
}

/// Removes `directory` and its subfolders bottom-up, but only when none of them holds a file.
/// Returns `false` as soon as anything is left, so the caller keeps the folder and its contents.
/// Subfolders emptied before a file is found are removed too, which loses nothing.
fn remove_empty_directory_tree(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if !file_type.is_dir() || !remove_empty_directory_tree(&entry.path()) {
            return false;
        }
    }
    std::fs::remove_dir(directory).is_ok()
}

/// Fallback for `swap_over_previous` when the in-place exchange is unavailable. Keeps a copy of the
/// current file at `backup_path` so an uncommitted publish can restore it. A hard link is tried
/// first. Where that fails (no hard links, or a different filesystem) the file is copied instead,
/// never renamed, so `final_path` keeps its bytes until the new file replaces them. Returns `None`
/// when the file vanished, since there is nothing to restore.
fn move_previous_aside(
    final_path: &Path,
    backup_path: PathBuf,
) -> Result<Option<TempPathGuard>, StorageError> {
    match std::fs::hard_link(final_path, &backup_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => match std::fs::copy(final_path, &backup_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                let _ = std::fs::remove_file(&backup_path);
                return Err(StorageError::Io(error));
            }
        },
    }
    Ok(Some(TempPathGuard::new(backup_path)))
}

/// Copy `reader` into `writer` using a fixed-size buffer (never the whole object).
pub async fn stream_to_writer<R, W>(
    reader: &mut R,
    writer: &mut W,
    encoder: &mut PayloadEncoder,
    buf: &mut [u8],
) -> Result<u64, StorageError>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut total = 0u64;
    loop {
        let n = reader.read(buf).await.map_err(StorageError::Io)?;
        if n == 0 {
            break;
        }
        encoder
            .write(writer, &buf[..n])
            .await
            .map_err(StorageError::Io)?;
        total += n as u64;
    }
    Ok(total)
}

async fn remove_file_if_exists(path: &Path) -> Result<(), StorageError> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

async fn remove_dir_all_if_exists(path: &Path) -> Result<(), StorageError> {
    match fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

/// Removes the directories between `obj_path` and `bucket_dir` that the unlink emptied, stopping
/// at the first one that is not empty or at the bucket directory itself.
async fn remove_empty_parents(obj_path: &Path, bucket_dir: &Path) {
    let mut dir = obj_path.parent();
    while let Some(d) = dir {
        if d == bucket_dir || fs::remove_dir(d).await.is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// The later of `metadata`'s mtime and ctime. A file swapped into place keeps its old mtime, but
/// renames and links always set ctime, so this is when the file last became a temp or was touched.
/// Returns `None` when either time is unavailable.
fn last_change_time(metadata: &std::fs::Metadata) -> Option<SystemTime> {
    let modified = metadata.modified().ok()?;
    let changed = UNIX_EPOCH
        + Duration::new(
            metadata.ctime().max(0) as u64,
            metadata.ctime_nsec().clamp(0, 999_999_999) as u32,
        );
    Some(modified.max(changed))
}

/// True when `entry`'s last change is before `stale_before`. Unreadable or future timestamps count
/// as fresh, so an unknown temp is kept rather than deleted.
async fn is_stale_temp(entry: &fs::DirEntry, stale_before: SystemTime) -> bool {
    let Ok(metadata) = entry.metadata().await else {
        return false;
    };
    last_change_time(&metadata)
        .is_some_and(|changed| changed < stale_before && changed <= SystemTime::now())
}

async fn sweep_temp_files(dir: &Path, stale_before: SystemTime) -> u64 {
    let mut removed = 0u64;
    let mut entries = match fs::read_dir(dir).await {
        Ok(e) => e,
        Err(_) => return 0,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(".maxio-tmp-") || !is_stale_temp(&entry, stale_before).await {
            continue;
        }
        let path = entry.path();
        let result = match entry.file_type().await {
            Ok(ft) if ft.is_dir() => fs::remove_dir_all(&path).await,
            _ => fs::remove_file(&path).await,
        };
        match result {
            Ok(()) => {
                removed += 1;
                tracing::info!("housekeeping: removed leftover temp {}", path.display());
            }
            Err(e) => {
                tracing::warn!(
                    "housekeeping: failed to remove temp {}: {}",
                    path.display(),
                    e
                )
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_previous_aside_copies_when_backup_is_on_another_filesystem() {
        // A backup on another filesystem makes the hard link fail with EXDEV, as it would on a
        // filesystem without hard links. The previous file must be copied, not renamed away.
        let root = tempfile::TempDir::new().unwrap();
        let backup_path =
            PathBuf::from("/dev/shm").join(format!("maxio-backup-{}", uuid::Uuid::new_v4()));
        let final_path = root.path().join("obj.txt");
        std::fs::write(&final_path, b"old").unwrap();

        let backup = move_previous_aside(&final_path, backup_path.clone())
            .unwrap()
            .expect("the previous file exists");

        assert_eq!(std::fs::read(&final_path).unwrap(), b"old");
        assert_eq!(std::fs::read(&backup_path).unwrap(), b"old");
        drop(backup);
        assert!(!backup_path.exists());
    }
}
