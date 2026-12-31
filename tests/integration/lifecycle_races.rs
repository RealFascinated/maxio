use crate::common::*;
use async_trait::async_trait;
use diesel::sql_query;
use diesel_async::RunQueryDsl;
use futures::future::BoxFuture;
use maxio::db::repos::PutBucketContext;
use maxio::jobs::Job;
use maxio::jobs::JobKind;
use maxio::jobs::JobStatus;
use maxio::storage::BatchDeleteObject;
use maxio::storage::BucketMeta;
use maxio::storage::CorsRule;
use maxio::storage::LifecycleAction;
use maxio::storage::LifecycleRule;
use maxio::storage::MetadataStore;
use maxio::storage::MultipartUploadMeta;
use maxio::storage::ObjectMeta;
use maxio::storage::ObjectSideRows;
use maxio::storage::ObjectStorage;
use maxio::storage::PartMeta;
use maxio::storage::PgMetadataStore;
use maxio::storage::Storage;
use maxio::storage::StorageError;
use maxio::storage::VersioningState;
use maxio::storage::blob::BlobStorage;
use maxio::storage::compression::Compression;
use maxio::storage::compression_job::CompressionCandidate;
use maxio::storage::compression_job::CompressionState;
use maxio::storage::traits::DelimitedListPage;
use maxio::storage::traits::ListPage;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;

/// Work a concurrent request would do while a sweep sits between listing and deleting.
type ListingHook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// Forwards every metadata call to Postgres, plus race hooks: one-shot actions that run right
/// after a lifecycle listing, a lifecycle recheck, or a key write commit returns, and injected
/// failures for one version's delete, one listing prefix, and the versioning lookup.
struct RacingMetadataStore {
    inner: PgMetadataStore,
    after_listing: StdMutex<Option<ListingHook>>,
    after_recheck: StdMutex<Option<ListingHook>>,
    after_commit_key_write: StdMutex<Option<ListingHook>>,
    before_version_batch: StdMutex<Option<ListingHook>>,
    after_version_batch: StdMutex<Option<ListingHook>>,
    after_put_bucket_context: StdMutex<Option<ListingHook>>,
    failing_version_id: StdMutex<Option<String>>,
    failing_commit_key: StdMutex<Option<String>>,
    failing_batch_delete: AtomicBool,
    failing_listing_prefix: StdMutex<Option<String>>,
    failing_versioning_lookup: AtomicBool,
    noncurrent_listings: AtomicUsize,
}

impl RacingMetadataStore {
    fn new(inner: PgMetadataStore) -> Self {
        Self {
            inner,
            after_listing: StdMutex::new(None),
            after_recheck: StdMutex::new(None),
            after_commit_key_write: StdMutex::new(None),
            before_version_batch: StdMutex::new(None),
            after_version_batch: StdMutex::new(None),
            after_put_bucket_context: StdMutex::new(None),
            failing_version_id: StdMutex::new(None),
            failing_commit_key: StdMutex::new(None),
            failing_batch_delete: AtomicBool::new(false),
            failing_listing_prefix: StdMutex::new(None),
            failing_versioning_lookup: AtomicBool::new(false),
            noncurrent_listings: AtomicUsize::new(0),
        }
    }

    /// Takes the hook out before awaiting it, so the std mutex is never held across an await.
    async fn run_hook(slot: &StdMutex<Option<ListingHook>>) {
        let hook = slot.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

#[derive(diesel::QueryableByName)]
struct RowCount {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
}

/// A sweep on one bucket plus the concurrent writes that race it. `storage` sweeps through the
/// racing metadata store; `writer` is an unhooked store on the same database and data dir.
struct Harness {
    _data_dir: TempDir,
    data_dir_path: String,
    database_url: String,
    storage: Arc<dyn Storage>,
    writer: Arc<dyn Storage>,
    racing: Arc<RacingMetadataStore>,
}

impl Harness {
    async fn new() -> Self {
        let database_url = start_postgres().await;
        let data_dir = TempDir::new().unwrap();
        let data_dir_path = data_dir.path().to_str().unwrap().to_string();
        let writer = create_storage(&data_dir_path, &database_url).await;
        let pool = maxio::db::create_pool(&database_url, Default::default())
            .await
            .unwrap();
        let racing = Arc::new(RacingMetadataStore::new(PgMetadataStore::new(
            Arc::new(pool),
            maxio::config::MemoryCacheLimits::default(),
        )));
        let meta: Arc<dyn MetadataStore> = racing.clone();
        let blobs = BlobStorage::new(&data_dir_path).await.unwrap();
        let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));
        Self {
            _data_dir: data_dir,
            data_dir_path,
            database_url,
            storage,
            writer,
            racing,
        }
    }

    /// A storage with empty caches. Verifications read through it, because an instance that made
    /// the writes itself has its metadata cache updated and would hide a wrong delete.
    async fn fresh_storage(&self) -> Arc<dyn Storage> {
        create_storage(&self.data_dir_path, &self.database_url).await
    }

    async fn create_bucket(&self, bucket: &str, versioned: bool) {
        self.storage
            .create_bucket(&BucketMeta {
                name: bucket.to_string(),
                created_at: "2026-06-07T00:00:00.000Z".to_string(),
                versioning: false,
                cors_rules: None,
                owner_id: maxio::iam::ROOT_CANONICAL_ID.to_string(),
                owner_display_name: maxio::iam::ROOT_DISPLAY_NAME.to_string(),
                acl: Some(maxio::iam::Acl::private(
                    maxio::iam::ROOT_CANONICAL_ID,
                    maxio::iam::ROOT_DISPLAY_NAME,
                )),
                policy: None,
            })
            .await
            .unwrap();
        if versioned {
            self.storage
                .set_versioning_state(bucket, VersioningState::Enabled)
                .await
                .unwrap();
        }
    }

    /// Writes an object through the racing store and returns its version id (versioned buckets only).
    async fn put(&self, bucket: &str, key: &str, body: &'static [u8]) -> Option<String> {
        self.storage
            .put_object(
                bucket,
                key,
                "text/plain",
                Box::pin(std::io::Cursor::new(body)),
                None,
                None,
                Default::default(),
                ObjectSideRows::default(),
            )
            .await
            .unwrap()
            .version_id
    }

    async fn set_lifecycle_action(&self, bucket: &str, action: LifecycleAction) {
        self.storage
            .put_bucket_lifecycle(
                bucket,
                vec![LifecycleRule {
                    id: "race-rule".to_string(),
                    enabled: true,
                    prefix: None,
                    actions: vec![action],
                }],
            )
            .await
            .unwrap();
    }

    /// Backdates the live row so it is due for `ExpireObjects { days: 1 }`.
    async fn age_current_object(&self, bucket: &str, key: &str) {
        self.run_sql(&format!(
            "UPDATE objects SET last_modified = NOW() - INTERVAL '10 days' \
             WHERE bucket_id = (SELECT id FROM buckets WHERE name = '{bucket}') AND key = '{key}'"
        ))
        .await;
    }

    /// Backdates a noncurrent row so it is due for `NoncurrentVersionExpiration { noncurrent_days: 1 }`.
    async fn age_noncurrent_version(&self, bucket: &str, key: &str, version_id: &str) {
        self.run_sql(&format!(
            "UPDATE object_versions SET noncurrent_since = NOW() - INTERVAL '10 days' \
             WHERE bucket_id = (SELECT id FROM buckets WHERE name = '{bucket}') \
             AND key = '{key}' AND version_id = '{version_id}'"
        ))
        .await;
    }

    async fn run_sql(&self, query: &str) {
        let pool = maxio::db::create_pool(&self.database_url, Default::default())
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        sql_query(query).execute(&mut *conn).await.unwrap();
    }

    async fn count_rows(&self, query: &str) -> i64 {
        let pool = maxio::db::create_pool(&self.database_url, Default::default())
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        sql_query(query)
            .get_result::<RowCount>(&mut *conn)
            .await
            .unwrap()
            .count
    }

    fn after_next_listing(&self, hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static) {
        *self.racing.after_listing.lock().unwrap() = Some(Box::new(hook));
    }

    fn after_next_recheck(&self, hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static) {
        *self.racing.after_recheck.lock().unwrap() = Some(Box::new(hook));
    }

    fn after_next_commit_key_write(
        &self,
        hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.racing.after_commit_key_write.lock().unwrap() = Some(Box::new(hook));
    }

    fn after_next_version_batch(
        &self,
        hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.racing.after_version_batch.lock().unwrap() = Some(Box::new(hook));
    }

    fn before_next_version_batch(
        &self,
        hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.racing.before_version_batch.lock().unwrap() = Some(Box::new(hook));
    }

    fn after_next_put_bucket_context(
        &self,
        hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.racing.after_put_bucket_context.lock().unwrap() = Some(Box::new(hook));
    }
}

#[async_trait]
impl MetadataStore for RacingMetadataStore {
    async fn existing_object_keys(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<String>, StorageError> {
        self.inner.existing_object_keys(bucket, keys).await
    }

    async fn create_bucket(&self, meta: &BucketMeta) -> Result<bool, StorageError> {
        self.inner.create_bucket(meta).await
    }

    async fn head_bucket(&self, name: &str) -> Result<bool, StorageError> {
        self.inner.head_bucket(name).await
    }

    async fn delete_bucket(&self, name: &str) -> Result<bool, StorageError> {
        self.inner.delete_bucket(name).await
    }

    async fn list_buckets(&self) -> Result<Vec<BucketMeta>, StorageError> {
        self.inner.list_buckets().await
    }

    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), StorageError> {
        self.inner.put_bucket_policy(bucket, policy).await
    }

    async fn get_bucket_policy(&self, bucket: &str) -> Result<Option<String>, StorageError> {
        self.inner.get_bucket_policy(bucket).await
    }

    async fn delete_bucket_policy(&self, bucket: &str) -> Result<(), StorageError> {
        self.inner.delete_bucket_policy(bucket).await
    }

    async fn put_bucket_acl(&self, bucket: &str, acl: maxio::iam::Acl) -> Result<(), StorageError> {
        self.inner.put_bucket_acl(bucket, acl).await
    }

    async fn get_bucket_acl(&self, bucket: &str) -> Result<maxio::iam::Acl, StorageError> {
        self.inner.get_bucket_acl(bucket).await
    }

    async fn put_bucket_cors(
        &self,
        bucket: &str,
        rules: Vec<CorsRule>,
    ) -> Result<(), StorageError> {
        self.inner.put_bucket_cors(bucket, rules).await
    }

    async fn get_bucket_cors(&self, bucket: &str) -> Result<Vec<CorsRule>, StorageError> {
        self.inner.get_bucket_cors(bucket).await
    }

    async fn delete_bucket_cors(&self, bucket: &str) -> Result<(), StorageError> {
        self.inner.delete_bucket_cors(bucket).await
    }

    async fn put_bucket_lifecycle(
        &self,
        bucket: &str,
        rules: Vec<LifecycleRule>,
    ) -> Result<(), StorageError> {
        self.inner.put_bucket_lifecycle(bucket, rules).await
    }

    async fn get_bucket_lifecycle(&self, bucket: &str) -> Result<Vec<LifecycleRule>, StorageError> {
        self.inner.get_bucket_lifecycle(bucket).await
    }

    async fn delete_bucket_lifecycle(&self, bucket: &str) -> Result<(), StorageError> {
        self.inner.delete_bucket_lifecycle(bucket).await
    }

    async fn list_buckets_with_lifecycle(
        &self,
    ) -> Result<Vec<maxio::db::repos::BucketLifecycleEntry>, StorageError> {
        self.inner.list_buckets_with_lifecycle().await
    }

    async fn invalidate_object(&self, bucket: &str, key: &str) {
        self.inner.invalidate_object(bucket, key).await
    }

    async fn invalidate_parts(&self, upload_id: &str) {
        self.inner.invalidate_parts(upload_id).await
    }

    async fn get_part_uncached(
        &self,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Option<PartMeta>, StorageError> {
        self.inner.get_part_uncached(upload_id, part_number).await
    }

    async fn list_due_lifecycle_probes(
        &self,
        probes: &[maxio::db::repos::LifecycleProbe],
    ) -> Result<Vec<usize>, StorageError> {
        self.inner.list_due_lifecycle_probes(probes).await
    }

    async fn filter_still_due_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
        keys: Vec<String>,
    ) -> Result<Vec<String>, StorageError> {
        let due = self
            .inner
            .filter_still_due_current_objects(bucket_id, cutoff, keys)
            .await?;
        Self::run_hook(&self.after_recheck).await;
        Ok(due)
    }

    async fn filter_still_due_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
        versions: Vec<maxio::db::repos::ExpiredVersionRef>,
    ) -> Result<Vec<maxio::db::repos::ExpiredVersionRef>, StorageError> {
        let due = self
            .inner
            .filter_still_due_noncurrent_versions(bucket_id, cutoff, versions)
            .await?;
        Self::run_hook(&self.after_recheck).await;
        Ok(due)
    }

    async fn get_versioning_state(
        &self,
        bucket: &str,
    ) -> Result<maxio::storage::VersioningState, StorageError> {
        if self.failing_versioning_lookup.load(Ordering::SeqCst) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected versioning lookup failure",
            )));
        }
        self.inner.get_versioning_state(bucket).await
    }

    async fn set_versioning_state(
        &self,
        bucket: &str,
        state: maxio::storage::VersioningState,
    ) -> Result<(), StorageError> {
        self.inner.set_versioning_state(bucket, state).await
    }

    async fn get_compression(&self, bucket: &str) -> Result<Compression, StorageError> {
        self.inner.get_compression(bucket).await
    }

    async fn set_compression(
        &self,
        bucket: &str,
        compression: Compression,
    ) -> Result<(), StorageError> {
        self.inner.set_compression(bucket, compression).await
    }

    async fn save_job(&self, job: &Job) -> Result<(), StorageError> {
        self.inner.save_job(job).await
    }

    async fn get_job(&self, id: Uuid) -> Result<Option<Job>, StorageError> {
        self.inner.get_job(id).await
    }

    async fn list_jobs(
        &self,
        kind: Option<JobKind>,
        scope: Option<&str>,
        status: Option<JobStatus>,
        limit: i64,
    ) -> Result<Vec<Job>, StorageError> {
        self.inner.list_jobs(kind, scope, status, limit).await
    }

    async fn prune_jobs(
        &self,
        kind: JobKind,
        scope: Option<&str>,
        keep: i64,
    ) -> Result<(), StorageError> {
        self.inner.prune_jobs(kind, scope, keep).await
    }

    async fn count_compression_candidates(&self, bucket: &str) -> Result<(i64, i64), StorageError> {
        self.inner.count_compression_candidates(bucket).await
    }

    async fn list_compression_candidates(
        &self,
        bucket: &str,
        state: &CompressionState,
        limit: i64,
    ) -> Result<Vec<CompressionCandidate>, StorageError> {
        self.inner
            .list_compression_candidates(bucket, state, limit)
            .await
    }

    async fn set_object_compressed_size(
        &self,
        bucket: &str,
        key: &str,
        etag: &str,
        compressed_size: u64,
    ) -> Result<bool, StorageError> {
        self.inner
            .set_object_compressed_size(bucket, key, etag, compressed_size)
            .await
    }

    async fn set_version_compressed_size(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        etag: &str,
        compressed_size: u64,
    ) -> Result<bool, StorageError> {
        self.inner
            .set_version_compressed_size(bucket, key, version_id, etag, compressed_size)
            .await
    }

    async fn sample_compression_candidates(
        &self,
        bucket: &str,
        limit: i64,
    ) -> Result<Vec<(String, u64)>, StorageError> {
        self.inner
            .sample_compression_candidates(bucket, limit)
            .await
    }

    async fn fetch_put_bucket_context(
        &self,
        bucket: &str,
    ) -> Result<PutBucketContext, StorageError> {
        let context = self.inner.fetch_put_bucket_context(bucket).await?;
        Self::run_hook(&self.after_put_bucket_context).await;
        Ok(context)
    }

    async fn fetch_bucket_auth_context(
        &self,
        bucket: &str,
    ) -> Result<maxio::db::repos::BucketAuthSnapshot, StorageError> {
        self.inner.fetch_bucket_auth_context(bucket).await
    }

    async fn upsert_object(
        &self,
        bucket: &str,
        meta: &ObjectMeta,
        put_ctx: Option<&PutBucketContext>,
    ) -> Result<(), StorageError> {
        self.inner.upsert_object(bucket, meta, put_ctx).await
    }

    async fn get_object_meta(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError> {
        self.inner.get_object_meta(bucket, key).await
    }

    async fn get_object_for_read(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<ObjectMeta, StorageError> {
        self.inner.get_object_for_read(bucket, key).await
    }

    async fn delete_object_meta(&self, bucket: &str, key: &str) -> Result<(), StorageError> {
        self.inner.delete_object_meta(bucket, key).await
    }

    async fn delete_objects_by_keys(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<String>, StorageError> {
        if self.failing_batch_delete.load(Ordering::SeqCst) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected batch delete failure",
            )));
        }
        self.inner.delete_objects_by_keys(bucket, keys).await
    }

    async fn list_objects_page(
        &self,
        bucket: &str,
        prefix: &str,
        start_after: Option<&str>,
        max_keys: usize,
        search: Option<&str>,
    ) -> Result<ListPage, StorageError> {
        self.inner
            .list_objects_page(bucket, prefix, start_after, max_keys, search)
            .await
    }

    async fn count_objects_under_prefix(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<(i64, i64), StorageError> {
        self.inner.count_objects_under_prefix(bucket, prefix).await
    }

    async fn list_objects_delimited_page(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
        start_after: Option<&str>,
        max_keys: usize,
        search: Option<&str>,
        sort: maxio::db::repos::ConsoleListSort,
        order: maxio::db::repos::SortOrder,
    ) -> Result<DelimitedListPage, StorageError> {
        self.inner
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
            .await
    }

    async fn put_object_acl(
        &self,
        bucket: &str,
        key: &str,
        acl: maxio::iam::Acl,
    ) -> Result<(), StorageError> {
        self.inner.put_object_acl(bucket, key, acl).await
    }

    async fn get_object_acl(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<maxio::iam::Acl, StorageError> {
        self.inner.get_object_acl(bucket, key).await
    }

    async fn put_object_tags(
        &self,
        bucket: &str,
        key: &str,
        tags: HashMap<String, String>,
    ) -> Result<(), StorageError> {
        self.inner.put_object_tags(bucket, key, tags).await
    }

    async fn get_object_tags(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<HashMap<String, String>, StorageError> {
        self.inner.get_object_tags(bucket, key).await
    }

    async fn delete_object_tags(&self, bucket: &str, key: &str) -> Result<(), StorageError> {
        self.inner.delete_object_tags(bucket, key).await
    }

    async fn get_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ObjectMeta, StorageError> {
        self.inner
            .get_object_version_meta(bucket, key, version_id)
            .await
    }

    async fn get_replaced_entries(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<maxio::db::repos::ReplacedEntries, StorageError> {
        self.inner.get_replaced_entries(bucket, key).await
    }

    async fn commit_key_write(
        &self,
        bucket: &str,
        write: maxio::db::repos::KeyWrite<'_>,
    ) -> Result<maxio::db::repos::CommitOutcome, StorageError> {
        let key = match write {
            maxio::db::repos::KeyWrite::Version(meta)
            | maxio::db::repos::KeyWrite::NullObject(meta)
            | maxio::db::repos::KeyWrite::NullDeleteMarker(meta) => meta.key.as_str(),
        };
        if self.failing_commit_key.lock().unwrap().as_deref() == Some(key) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected commit failure",
            )));
        }
        let outcome = self.inner.commit_key_write(bucket, write).await?;
        Self::run_hook(&self.after_commit_key_write).await;
        Ok(outcome)
    }

    async fn get_replaced_entries_batch(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<HashMap<String, maxio::db::repos::ReplacedEntries>, StorageError> {
        self.inner.get_replaced_entries_batch(bucket, keys).await
    }

    async fn commit_delete_markers(
        &self,
        bucket: &str,
        markers: &[ObjectMeta],
        versioning: maxio::storage::VersioningState,
    ) -> Result<(), StorageError> {
        let failing_key = self.failing_commit_key.lock().unwrap().clone();
        if markers
            .iter()
            .any(|marker| failing_key.as_deref() == Some(marker.key.as_str()))
        {
            return Err(StorageError::Io(std::io::Error::other(
                "injected commit failure",
            )));
        }
        self.inner
            .commit_delete_markers(bucket, markers, versioning)
            .await?;
        Self::run_hook(&self.after_commit_key_write).await;
        Ok(())
    }

    async fn delete_object_versions_batch(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<maxio::db::repos::DeletedVersion>, StorageError> {
        Self::run_hook(&self.before_version_batch).await;
        let deleted = self
            .inner
            .delete_object_versions_batch(bucket, pairs)
            .await?;
        Self::run_hook(&self.after_version_batch).await;
        Ok(deleted)
    }

    async fn list_object_versions_page(
        &self,
        bucket: &str,
        prefix: &str,
        key_marker: Option<&str>,
        version_id_marker: Option<&str>,
        max_keys: usize,
    ) -> Result<maxio::db::repos::VersionsPage, StorageError> {
        self.inner
            .list_object_versions_page(bucket, prefix, key_marker, version_id_marker, max_keys)
            .await
    }

    async fn create_multipart_upload(
        &self,
        meta: &MultipartUploadMeta,
    ) -> Result<(), StorageError> {
        self.inner.create_multipart_upload(meta).await
    }

    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<MultipartUploadMeta, StorageError> {
        self.inner.get_multipart_upload(upload_id).await
    }

    async fn load_multipart_session(
        &self,
        upload_id: &str,
    ) -> Result<(MultipartUploadMeta, Vec<PartMeta>), StorageError> {
        self.inner.load_multipart_session(upload_id).await
    }

    async fn abort_multipart_upload(&self, upload_id: &str) -> Result<(), StorageError> {
        self.inner.abort_multipart_upload(upload_id).await
    }

    async fn upsert_part(&self, upload_id: &str, part: &PartMeta) -> Result<(), StorageError> {
        self.inner.upsert_part(upload_id, part).await
    }

    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartMeta>, StorageError> {
        self.inner.list_parts(upload_id).await
    }

    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<MultipartUploadMeta>, StorageError> {
        self.inner.list_multipart_uploads(bucket, prefix).await
    }

    async fn list_stale_uploads(
        &self,
        stale_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, String)>, StorageError> {
        self.inner.list_stale_uploads(stale_before).await
    }

    async fn list_expired_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        if self.failing_listing_prefix.lock().unwrap().as_deref() == Some(prefix) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected listing failure",
            )));
        }
        let listed = self
            .inner
            .list_expired_current_objects(bucket_id, prefix, cutoff, start_after, limit)
            .await;
        Self::run_hook(&self.after_listing).await;
        listed
    }

    async fn list_expired_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&maxio::db::repos::ExpiredVersionRef>,
        limit: i64,
    ) -> Result<Vec<maxio::db::repos::ExpiredVersionRef>, StorageError> {
        self.noncurrent_listings.fetch_add(1, Ordering::SeqCst);
        let listed = self
            .inner
            .list_expired_noncurrent_versions(bucket_id, prefix, cutoff, start_after, limit)
            .await;
        Self::run_hook(&self.after_listing).await;
        listed
    }

    async fn delete_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, StorageError> {
        if self.failing_version_id.lock().unwrap().as_deref() == Some(version_id) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected delete failure",
            )));
        }
        self.inner
            .delete_object_version_meta(bucket, key, version_id)
            .await
    }
}

#[tokio::test]
async fn sweep_keeps_object_overwritten_after_listing() {
    let harness = Harness::new().await;
    harness.create_bucket("race-current", false).await;
    harness.put("race-current", "k", b"old").await;
    harness.age_current_object("race-current", "k").await;
    harness
        .set_lifecycle_action("race-current", LifecycleAction::ExpireObjects { days: 1 })
        .await;

    let writer = harness.writer.clone();
    harness.after_next_listing(move || {
        Box::pin(async move {
            writer
                .put_object(
                    "race-current",
                    "k",
                    "text/plain",
                    Box::pin(std::io::Cursor::new(b"fresh overwrite")),
                    None,
                    None,
                    Default::default(),
                    ObjectSideRows::default(),
                )
                .await
                .unwrap();
        })
    });

    harness.storage.lifecycle_sweep().await.unwrap();

    let overwritten = harness
        .fresh_storage()
        .await
        .head_object("race-current", "k")
        .await
        .unwrap();
    assert_eq!(overwritten.size, "fresh overwrite".len() as u64);
}

#[tokio::test]
async fn sweep_keeps_noncurrent_version_promoted_after_listing() {
    let harness = Harness::new().await;
    harness.create_bucket("race-promoted", true).await;
    let old_version = harness
        .put("race-promoted", "v", b"old version")
        .await
        .unwrap();
    let current_version = harness
        .put("race-promoted", "v", b"current version")
        .await
        .unwrap();
    harness
        .age_noncurrent_version("race-promoted", "v", &old_version)
        .await;
    harness
        .set_lifecycle_action(
            "race-promoted",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    // Deleting the newer version makes the listed old one live again before the sweep deletes it.
    let writer = harness.writer.clone();
    harness.after_next_listing(move || {
        Box::pin(async move {
            writer
                .delete_object_version("race-promoted", "v", &current_version)
                .await
                .unwrap();
        })
    });

    harness.storage.lifecycle_sweep().await.unwrap();

    let promoted = harness
        .fresh_storage()
        .await
        .head_object("race-promoted", "v")
        .await
        .unwrap();
    assert_eq!(promoted.version_id.as_deref(), Some(old_version.as_str()));
}

#[tokio::test]
async fn noncurrent_sweep_moves_past_version_whose_delete_fails() {
    let harness = Harness::new().await;
    harness.create_bucket("race-stuck", true).await;
    let stuck_version = harness.put("race-stuck", "v", b"stuck").await.unwrap();
    harness.put("race-stuck", "v", b"current").await;
    harness
        .age_noncurrent_version("race-stuck", "v", &stuck_version)
        .await;
    harness
        .set_lifecycle_action(
            "race-stuck",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;
    *harness.racing.failing_version_id.lock().unwrap() = Some(stuck_version.clone());

    let sweep = tokio::time::timeout(Duration::from_secs(10), harness.storage.lifecycle_sweep())
        .await
        .expect("sweep kept relisting the version whose delete fails");

    assert_eq!(sweep.unwrap().0, 0);
    assert_eq!(
        harness.racing.noncurrent_listings.load(Ordering::SeqCst),
        2,
        "one listing for the failing version, one empty listing that ends the sweep"
    );
}

#[tokio::test]
async fn sweep_expires_due_current_objects_and_noncurrent_versions() {
    let harness = Harness::new().await;
    harness.create_bucket("due-current", false).await;
    harness.put("due-current", "old", b"old").await;
    harness.put("due-current", "fresh", b"fresh").await;
    harness.age_current_object("due-current", "old").await;
    harness
        .set_lifecycle_action("due-current", LifecycleAction::ExpireObjects { days: 1 })
        .await;

    harness.create_bucket("due-versions", true).await;
    let old_version = harness
        .put("due-versions", "v", b"old version")
        .await
        .unwrap();
    harness.put("due-versions", "v", b"current version").await;
    harness
        .age_noncurrent_version("due-versions", "v", &old_version)
        .await;
    harness
        .set_lifecycle_action(
            "due-versions",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    let (expired, _) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(expired, 2);
    let fresh = harness.fresh_storage().await;
    assert!(fresh.head_object("due-current", "old").await.is_err());
    assert!(fresh.head_object("due-current", "fresh").await.is_ok());
    let current = fresh.head_object("due-versions", "v").await.unwrap();
    assert_eq!(current.size, "current version".len() as u64);
}

#[tokio::test]
async fn noncurrent_null_version_expires() {
    let harness = Harness::new().await;
    let bucket = "null-expires";
    harness.create_bucket(bucket, false).await;
    harness
        .storage
        .set_versioning_state(bucket, VersioningState::Suspended)
        .await
        .unwrap();
    harness.put(bucket, "v", b"null bytes").await;

    // Demote the null under a newer version, as `get_null_version_returns_the_noncurrent_null_bytes` does.
    let flat_path = std::path::Path::new(&harness.data_dir_path)
        .join("buckets")
        .join(bucket)
        .join("v");
    let null_meta = harness
        .racing
        .get_object_version_meta(bucket, "v", "null")
        .await
        .unwrap();
    let null_path = std::path::Path::new(&harness.data_dir_path)
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join("v")
        .join(format!("{}.data", null_meta.version_file_id()));
    std::fs::create_dir_all(null_path.parent().unwrap()).unwrap();
    std::fs::copy(&flat_path, &null_path).unwrap();
    harness
        .storage
        .set_versioning_state(bucket, VersioningState::Enabled)
        .await
        .unwrap();
    let current = ObjectMeta {
        version_id: Some("9999999999999999-00000001".to_string()),
        size: 13,
        ..null_meta
    };
    harness
        .racing
        .commit_key_write(bucket, maxio::db::repos::KeyWrite::Version(&current))
        .await
        .unwrap();
    std::fs::write(&flat_path, b"current bytes").unwrap();
    harness.age_noncurrent_version(bucket, "v", "null").await;
    harness
        .set_lifecycle_action(
            bucket,
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    let (expired, _) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(expired, 1);
    assert!(!null_path.exists());
    let fresh = harness.fresh_storage().await;
    assert!(
        fresh
            .head_object_version(bucket, "v", "null")
            .await
            .is_err()
    );
    assert_eq!(fresh.head_object(bucket, "v").await.unwrap().size, 13);
}

#[tokio::test]
async fn noncurrent_sweep_skips_invalid_stored_key() {
    let harness = Harness::new().await;
    harness.create_bucket("race-invalid-noncurrent", true).await;
    let old_version = harness
        .put("race-invalid-noncurrent", "v", b"old version")
        .await
        .unwrap();
    harness
        .put("race-invalid-noncurrent", "v", b"current version")
        .await;
    harness
        .age_noncurrent_version("race-invalid-noncurrent", "v", &old_version)
        .await;
    // A stored key that fails validate_key sorts first ("../" < "v"), so it leads the page.
    harness
        .run_sql(&format!(
            "INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current, noncurrent_since) \
             SELECT bucket_id, '../escape.txt', version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, FALSE, noncurrent_since \
             FROM object_versions WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-invalid-noncurrent') AND key = 'v' AND version_id = '{old_version}'"
        ))
        .await;
    harness
        .set_lifecycle_action(
            "race-invalid-noncurrent",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(
        harness
            .count_rows("SELECT COUNT(*) AS count FROM object_versions WHERE key = '../escape.txt'")
            .await,
        1,
        "an invalid stored key is left in place, not deleted"
    );
    assert_eq!(
        harness
            .count_rows(&format!(
                "SELECT COUNT(*) AS count FROM object_versions WHERE key = 'v' AND version_id = '{old_version}'"
            ))
            .await,
        0,
        "the valid due version on the same page still expires"
    );
}

#[tokio::test]
async fn delete_fails_when_versioning_lookup_fails() {
    let harness = Harness::new().await;
    harness.create_bucket("race-lookup", false).await;
    harness.put("race-lookup", "k", b"keep me").await;

    harness
        .racing
        .failing_versioning_lookup
        .store(true, Ordering::SeqCst);
    let result = harness.storage.delete_object("race-lookup", "k").await;
    harness
        .racing
        .failing_versioning_lookup
        .store(false, Ordering::SeqCst);

    assert!(
        result.is_err(),
        "a failed versioning lookup must not fall back to a hard delete"
    );
    assert!(
        harness
            .fresh_storage()
            .await
            .head_object("race-lookup", "k")
            .await
            .is_ok()
    );
}

/// Guard: passes before and after the batching change, and fails if the page or chunk locks are
/// removed, because the overwrite would then land between the recheck and the delete.
#[tokio::test]
async fn guard_sweep_holds_page_lock_through_recheck_and_delete() {
    let harness = Harness::new().await;
    harness.create_bucket("race-recheck", true).await;
    harness.put("race-recheck", "k", b"old").await;
    harness.age_current_object("race-recheck", "k").await;
    harness
        .set_lifecycle_action("race-recheck", LifecycleAction::ExpireObjects { days: 1 })
        .await;

    // Same instance as the sweep, so the writer shares its in-process key locks.
    let writer = harness.storage.clone();
    let overwrite: Arc<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(StdMutex::new(None));
    let overwrite_slot = overwrite.clone();
    harness.after_next_recheck(move || {
        Box::pin(async move {
            // Spawned, not awaited: the overwrite has to wait for the sweep's lock.
            *overwrite_slot.lock().unwrap() = Some(tokio::spawn(async move {
                writer
                    .put_object(
                        "race-recheck",
                        "k",
                        "text/plain",
                        Box::pin(std::io::Cursor::new(b"fresh overwrite")),
                        None,
                        None,
                        Default::default(),
                        ObjectSideRows::default(),
                    )
                    .await
                    .unwrap();
            }));
            // Gives an unlocked overwrite time to land between the recheck and the delete.
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
    });

    harness.storage.lifecycle_sweep().await.unwrap();

    let handle = overwrite
        .lock()
        .unwrap()
        .take()
        .expect("the recheck hook ran");
    handle.await.unwrap();
    let current = harness
        .fresh_storage()
        .await
        .head_object("race-recheck", "k")
        .await
        .unwrap();
    assert_eq!(current.size, "fresh overwrite".len() as u64);
}

/// Guard: noncurrent paging must keep going past one 500-row page, including a page boundary
/// that falls inside a single key's versions.
#[tokio::test]
async fn guard_noncurrent_sweep_pages_past_batch_size() {
    let harness = Harness::new().await;
    harness.create_bucket("race-pages", true).await;
    for _ in 0..520 {
        harness.put("race-pages", "v", b"version").await;
    }
    harness
        .run_sql(
            "UPDATE object_versions SET noncurrent_since = NOW() - INTERVAL '10 days' \
             WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-pages') AND is_current = FALSE",
        )
        .await;
    harness
        .set_lifecycle_action(
            "race-pages",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(
        harness
            .count_rows(
                "SELECT COUNT(*) AS count FROM object_versions \
                 WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-pages') AND is_current = FALSE"
            )
            .await,
        0,
        "every noncurrent version is past the cutoff, across pages"
    );
}

#[tokio::test]
async fn sweep_continues_past_failing_bucket() {
    let harness = Harness::new().await;
    harness.create_bucket("race-broken", false).await;
    harness.put("race-broken", "broken/old", b"old").await;
    harness
        .age_current_object("race-broken", "broken/old")
        .await;
    harness
        .storage
        .put_bucket_lifecycle(
            "race-broken",
            vec![LifecycleRule {
                id: "broken".to_string(),
                enabled: true,
                prefix: Some("broken/".to_string()),
                actions: vec![LifecycleAction::ExpireObjects { days: 1 }],
            }],
        )
        .await
        .unwrap();

    harness.create_bucket("race-healthy", false).await;
    harness.put("race-healthy", "old", b"old").await;
    harness.age_current_object("race-healthy", "old").await;
    harness
        .set_lifecycle_action("race-healthy", LifecycleAction::ExpireObjects { days: 1 })
        .await;

    *harness.racing.failing_listing_prefix.lock().unwrap() = Some("broken/".to_string());
    let sweep = harness.storage.lifecycle_sweep().await;

    assert!(
        sweep.is_ok(),
        "one failing rule must not stop the sweep: {sweep:?}"
    );
    assert!(
        harness
            .fresh_storage()
            .await
            .head_object("race-healthy", "old")
            .await
            .is_err(),
        "the healthy bucket still expires"
    );
}

#[tokio::test]
async fn delete_objects_leaves_version_keys_unlocked_while_markers_delete() {
    let harness = Harness::new().await;
    harness.create_bucket("race-batch", true).await;
    harness.put("race-batch", "marker-key", b"marker").await;
    let old_version = harness
        .put("race-batch", "version-key", b"old version")
        .await
        .unwrap();

    // Runs inside the marker delete, after the version-id delete of "version-key" has finished.
    // Same instance as the sweep, so the writer shares its in-process key locks.
    let writer = harness.storage.clone();
    let writer_done = Arc::new(AtomicBool::new(false));
    let overwrite: Arc<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(StdMutex::new(None));
    let overwrite_slot = overwrite.clone();
    let finished_during_batch = Arc::new(AtomicBool::new(false));
    let finished_flag = finished_during_batch.clone();
    harness.after_next_commit_key_write(move || {
        Box::pin(async move {
            let done = writer_done.clone();
            *overwrite_slot.lock().unwrap() = Some(tokio::spawn(async move {
                writer
                    .put_object(
                        "race-batch",
                        "version-key",
                        "text/plain",
                        Box::pin(std::io::Cursor::new(b"fresh overwrite")),
                        None,
                        None,
                        Default::default(),
                        ObjectSideRows::default(),
                    )
                    .await
                    .unwrap();
                done.store(true, Ordering::SeqCst);
            }));
            for _ in 0..200 {
                if writer_done.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            finished_flag.store(writer_done.load(Ordering::SeqCst), Ordering::SeqCst);
        })
    });

    harness
        .storage
        .delete_objects_batch(
            "race-batch",
            &[
                BatchDeleteObject {
                    key: "marker-key".to_string(),
                    version_id: None,
                },
                BatchDeleteObject {
                    key: "version-key".to_string(),
                    version_id: Some(old_version),
                },
            ],
        )
        .await
        .unwrap();

    assert!(
        finished_during_batch.load(Ordering::SeqCst),
        "an overwrite of a version-id key must not wait for the marker deletes of the batch"
    );
    let handle = overwrite
        .lock()
        .unwrap()
        .take()
        .expect("the commit hook ran");
    handle.await.unwrap();
}

#[tokio::test]
async fn sweep_releases_chunk_locks_before_next_chunk() {
    let harness = Harness::new().await;
    harness.create_bucket("race-chunks", true).await;
    for index in 0..40 {
        harness
            .put("race-chunks", &format!("k-{index:02}"), b"old")
            .await;
    }
    harness
        .run_sql(
            "UPDATE objects SET last_modified = NOW() - INTERVAL '10 days' \
             WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-chunks')",
        )
        .await;
    harness
        .set_lifecycle_action("race-chunks", LifecycleAction::ExpireObjects { days: 1 })
        .await;

    // Fires after the first chunk's recheck. The last key sits in a later chunk, so an overwrite
    // of it should finish while the first chunk is still being deleted.
    // Same instance as the sweep, so the writer shares its in-process key locks.
    let writer = harness.storage.clone();
    let writer_done = Arc::new(AtomicBool::new(false));
    let overwrite: Arc<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(StdMutex::new(None));
    let overwrite_slot = overwrite.clone();
    let finished_during_sweep = Arc::new(AtomicBool::new(false));
    let finished_flag = finished_during_sweep.clone();
    harness.after_next_recheck(move || {
        Box::pin(async move {
            let done = writer_done.clone();
            *overwrite_slot.lock().unwrap() = Some(tokio::spawn(async move {
                writer
                    .put_object(
                        "race-chunks",
                        "k-39",
                        "text/plain",
                        Box::pin(std::io::Cursor::new(b"fresh overwrite")),
                        None,
                        None,
                        Default::default(),
                        ObjectSideRows::default(),
                    )
                    .await
                    .unwrap();
                done.store(true, Ordering::SeqCst);
            }));
            for _ in 0..200 {
                if writer_done.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            finished_flag.store(writer_done.load(Ordering::SeqCst), Ordering::SeqCst);
        })
    });

    harness.storage.lifecycle_sweep().await.unwrap();

    assert!(
        finished_during_sweep.load(Ordering::SeqCst),
        "a key in a later chunk must not wait for the whole page's sweep"
    );
    let handle = overwrite
        .lock()
        .unwrap()
        .take()
        .expect("the recheck hook ran");
    handle.await.unwrap();
}

/// Guard: a version delete that races a noncurrent chunk waits for the chunk's key locks, so it
/// cannot promote a due version between the recheck and its delete. Fails if the chunk locks are
/// removed.
#[tokio::test]
async fn guard_noncurrent_sweep_holds_chunk_lock_through_recheck_and_delete() {
    let harness = Harness::new().await;
    harness.create_bucket("race-nc-guard", true).await;
    let old_version = harness.put("race-nc-guard", "k", b"old").await.unwrap();
    let current_version = harness.put("race-nc-guard", "k", b"current").await.unwrap();
    harness
        .age_noncurrent_version("race-nc-guard", "k", &old_version)
        .await;
    harness
        .set_lifecycle_action(
            "race-nc-guard",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;

    // Same instance as the sweep, so the writer shares its in-process key locks.
    let writer = harness.storage.clone();
    let writer_done = Arc::new(AtomicBool::new(false));
    let delete: Arc<StdMutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(StdMutex::new(None));
    let delete_slot = delete.clone();
    let finished_during_sweep = Arc::new(AtomicBool::new(false));
    let finished_flag = finished_during_sweep.clone();
    harness.after_next_recheck(move || {
        Box::pin(async move {
            let done = writer_done.clone();
            *delete_slot.lock().unwrap() = Some(tokio::spawn(async move {
                writer
                    .delete_object_version("race-nc-guard", "k", &current_version)
                    .await
                    .unwrap();
                done.store(true, Ordering::SeqCst);
            }));
            // Gives an unlocked delete time to promote the due version before the sweep deletes it.
            tokio::time::sleep(Duration::from_millis(300)).await;
            finished_flag.store(writer_done.load(Ordering::SeqCst), Ordering::SeqCst);
        })
    });

    harness.storage.lifecycle_sweep().await.unwrap();

    assert!(
        !finished_during_sweep.load(Ordering::SeqCst),
        "a delete of the current version must wait for the noncurrent chunk's key locks"
    );
    let handle = delete.lock().unwrap().take().expect("the recheck hook ran");
    handle.await.unwrap();
}

/// Regression: a DeleteObjects entry repeated for one key writes a single delete marker, and every
/// duplicate entry reports that marker.
#[tokio::test]
async fn delete_objects_duplicate_marker_entries_write_one_marker() {
    let harness = Harness::new().await;
    harness.create_bucket("race-dup", true).await;
    harness.put("race-dup", "k", b"body").await;

    let results = harness
        .storage
        .delete_objects_batch(
            "race-dup",
            &[
                BatchDeleteObject {
                    key: "k".to_string(),
                    version_id: None,
                },
                BatchDeleteObject {
                    key: "k".to_string(),
                    version_id: None,
                },
            ],
        )
        .await
        .unwrap();

    assert_eq!(
        harness
            .count_rows(
                "SELECT COUNT(*) AS count FROM object_versions \
                 WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-dup') \
                 AND key = 'k' AND is_delete_marker = TRUE"
            )
            .await,
        1,
        "one delete marker per distinct key"
    );
    let marker_ids: Vec<Option<String>> = results
        .iter()
        .map(|(_, outcome)| outcome.as_ref().unwrap().version_id.clone())
        .collect();
    assert!(marker_ids[0].is_some(), "the marker has a version id");
    assert_eq!(
        marker_ids[0], marker_ids[1],
        "the duplicate entry reports the same marker"
    );
    assert!(
        results
            .iter()
            .all(|(_, outcome)| outcome.as_ref().unwrap().is_delete_marker)
    );
}

/// Regression: an unversioned DeleteObjects batch re-reads the versioning state under its key locks.
/// A bucket that turned versioned while the batch waited must get a delete marker, not a plain delete.
#[tokio::test]
async fn delete_objects_batch_that_races_enabling_versioning_writes_a_marker() {
    let harness = Harness::new().await;
    harness.create_bucket("race-enable", false).await;
    harness.put("race-enable", "k", b"body").await;

    let storage = harness.storage.clone();
    harness.after_next_put_bucket_context(move || {
        Box::pin(async move {
            storage
                .set_versioning_state("race-enable", VersioningState::Enabled)
                .await
                .unwrap();
        })
    });
    harness
        .storage
        .delete_objects_batch(
            "race-enable",
            &[BatchDeleteObject {
                key: "k".to_string(),
                version_id: None,
            }],
        )
        .await
        .unwrap();

    assert_eq!(
        harness
            .count_rows(
                "SELECT COUNT(*) AS count FROM object_versions \
                 WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-enable') \
                 AND key = 'k' AND is_delete_marker = TRUE"
            )
            .await,
        1,
        "the batch ran under the enabled state, so it wrote a delete marker"
    );
}

/// Regression: an orphan repair whose row is deleted by a concurrent writer before the batch delete
/// reports nothing removed, so the repair count matches the rows it actually removed.
#[tokio::test]
async fn orphan_repair_that_loses_its_row_to_a_concurrent_delete_reports_nothing_removed() {
    let harness = Harness::new().await;
    harness.create_bucket("orphan-race", false).await;
    harness.put("orphan-race", "k", b"body").await;
    tokio::fs::remove_file(
        std::path::Path::new(&harness.data_dir_path)
            .join("buckets")
            .join("orphan-race")
            .join("k"),
    )
    .await
    .unwrap();
    let pool = Arc::new(
        maxio::db::create_pool(&harness.database_url, Default::default())
            .await
            .unwrap(),
    );
    let blobs = BlobStorage::new(&harness.data_dir_path).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(pool, &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1);

    let meta: Arc<dyn MetadataStore> = harness.racing.clone();
    let repair_storage = ObjectStorage::new(
        BlobStorage::new(&harness.data_dir_path).await.unwrap(),
        meta,
    );
    let writer = harness.writer.clone();
    harness.before_next_version_batch(move || {
        Box::pin(async move {
            writer.delete_object("orphan-race", "k").await.unwrap();
        })
    });
    let removed = maxio::storage::orphans::delete_orphaned_meta(&repair_storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 0);
}

/// Regression: a version-id DeleteObjects batch locks one chunk of keys at a time, so an overwrite
/// of a key in a later chunk finishes while the first chunk is still deleting.
#[tokio::test]
async fn delete_objects_version_batch_releases_chunk_locks_before_next_chunk() {
    let harness = Harness::new().await;
    harness.create_bucket("race-version-chunks", true).await;
    let mut entries = Vec::new();
    // 300 keys make two chunks of 256; the first chunk holds k-000..k-255.
    for index in 0..300 {
        let key = format!("k-{index:03}");
        let version_id = harness
            .put("race-version-chunks", &key, b"old")
            .await
            .unwrap();
        entries.push(BatchDeleteObject {
            key,
            version_id: Some(version_id),
        });
    }

    // Fires after the first chunk's version deletes. `k-297` sits in the second chunk. Key stripes
    // come from a fixed hash, and the first chunk holds 170 of the 256 stripes; `k-297` is on a
    // stripe it does not hold, so its overwrite can finish while the first chunk still holds its
    // locks. If the stripe hash changes, pick another second-chunk key that avoids the first chunk's
    // stripes.
    // Same instance as the sweep, so the writer shares its in-process key locks.
    let writer = harness.storage.clone();
    let writer_done = Arc::new(AtomicBool::new(false));
    let overwrite: Arc<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(StdMutex::new(None));
    let overwrite_slot = overwrite.clone();
    let finished_during_batch = Arc::new(AtomicBool::new(false));
    let finished_flag = finished_during_batch.clone();
    harness.after_next_version_batch(move || {
        Box::pin(async move {
            let done = writer_done.clone();
            *overwrite_slot.lock().unwrap() = Some(tokio::spawn(async move {
                writer
                    .put_object(
                        "race-version-chunks",
                        "k-297",
                        "text/plain",
                        Box::pin(std::io::Cursor::new(b"fresh overwrite")),
                        None,
                        None,
                        Default::default(),
                        ObjectSideRows::default(),
                    )
                    .await
                    .unwrap();
                done.store(true, Ordering::SeqCst);
            }));
            for _ in 0..200 {
                if writer_done.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            finished_flag.store(writer_done.load(Ordering::SeqCst), Ordering::SeqCst);
        })
    });

    harness
        .storage
        .delete_objects_batch("race-version-chunks", &entries)
        .await
        .unwrap();

    assert!(
        finished_during_batch.load(Ordering::SeqCst),
        "a key in a later chunk must not wait for the whole DeleteObjects batch"
    );
    let handle = overwrite
        .lock()
        .unwrap()
        .take()
        .expect("the version batch hook ran");
    handle.await.unwrap();
}

/// Regression: a versioned current-object chunk with one failed delete counts the rule as failed,
/// and the other keys in that chunk and every later chunk still expire.
#[tokio::test]
async fn sweep_counts_failed_versioned_current_delete_and_continues() {
    let harness = Harness::new().await;
    harness.create_bucket("race-current-fail", true).await;
    for index in 0..40 {
        harness
            .put("race-current-fail", &format!("k-{index:02}"), b"old")
            .await;
    }
    harness
        .run_sql(
            "UPDATE objects SET last_modified = NOW() - INTERVAL '10 days' \
             WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-current-fail')",
        )
        .await;
    harness
        .set_lifecycle_action(
            "race-current-fail",
            LifecycleAction::ExpireObjects { days: 1 },
        )
        .await;
    *harness.racing.failing_commit_key.lock().unwrap() = Some("k-05".to_string());

    let (expired, failed_rules) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(failed_rules, 1, "the rule with a failed delete is counted");
    assert_eq!(expired, 39, "every other key still expires");
    let fresh = harness.fresh_storage().await;
    assert!(
        fresh.head_object("race-current-fail", "k-05").await.is_ok(),
        "the key whose delete failed is still current"
    );
    assert!(
        fresh
            .head_object("race-current-fail", "k-39")
            .await
            .is_err(),
        "a key in a later chunk still expires"
    );
}

/// A batched marker commit that fails for one key fails only that key; the other keys in the
/// chunk each still get exactly one marker.
#[tokio::test]
async fn delete_objects_marker_commit_failure_fails_only_its_key() {
    let harness = Harness::new().await;
    harness.create_bucket("race-marker-fail", true).await;
    for key in ["k-00", "k-01", "k-02"] {
        harness.put("race-marker-fail", key, b"data").await;
    }
    *harness.racing.failing_commit_key.lock().unwrap() = Some("k-01".to_string());
    let objects: Vec<maxio::storage::BatchDeleteObject> = ["k-00", "k-01", "k-02"]
        .iter()
        .map(|key| maxio::storage::BatchDeleteObject {
            key: key.to_string(),
            version_id: None,
        })
        .collect();

    let results = harness
        .storage
        .delete_objects_batch("race-marker-fail", &objects)
        .await
        .unwrap();

    let failed_keys: Vec<&str> = results
        .iter()
        .filter(|(_, result)| result.is_err())
        .map(|(object, _)| object.key.as_str())
        .collect();
    assert_eq!(failed_keys, vec!["k-01"], "only the injected key fails");
    let fresh = harness.fresh_storage().await;
    assert!(
        fresh.head_object("race-marker-fail", "k-01").await.is_ok(),
        "the failed key is still current"
    );
    let listed = fresh
        .list_object_versions_page("race-marker-fail", "", None, None, 100)
        .await
        .unwrap();
    for key in ["k-00", "k-02"] {
        let markers = listed
            .items
            .iter()
            .filter(|item| item.meta.key == key && item.meta.is_delete_marker)
            .count();
        assert_eq!(markers, 1, "{key} gets exactly one marker");
    }
}

/// Regression: an unversioned current-object page whose batch delete fails counts the rule as
/// failed and leaves its objects in place.
#[tokio::test]
async fn sweep_counts_failed_unversioned_batch_delete() {
    let harness = Harness::new().await;
    harness.create_bucket("race-batch-fail", false).await;
    harness.put("race-batch-fail", "old", b"old").await;
    harness.age_current_object("race-batch-fail", "old").await;
    harness
        .set_lifecycle_action(
            "race-batch-fail",
            LifecycleAction::ExpireObjects { days: 1 },
        )
        .await;
    harness
        .racing
        .failing_batch_delete
        .store(true, Ordering::SeqCst);

    let (expired, failed_rules) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(
        failed_rules, 1,
        "the rule with a failed batch delete is counted"
    );
    assert_eq!(expired, 0);
    assert!(
        harness
            .fresh_storage()
            .await
            .head_object("race-batch-fail", "old")
            .await
            .is_ok()
    );
}

/// Regression: a noncurrent chunk with one failed version delete counts the rule as failed, and
/// the other due versions still expire.
#[tokio::test]
async fn noncurrent_sweep_counts_failed_version_delete_and_continues() {
    let harness = Harness::new().await;
    harness.create_bucket("race-nc-fail", true).await;
    let stuck_version = harness.put("race-nc-fail", "k", b"v1").await.unwrap();
    let second_version = harness.put("race-nc-fail", "k", b"v2").await.unwrap();
    harness.put("race-nc-fail", "k", b"v3").await;
    harness
        .age_noncurrent_version("race-nc-fail", "k", &stuck_version)
        .await;
    harness
        .age_noncurrent_version("race-nc-fail", "k", &second_version)
        .await;
    harness
        .set_lifecycle_action(
            "race-nc-fail",
            LifecycleAction::NoncurrentVersionExpiration { noncurrent_days: 1 },
        )
        .await;
    *harness.racing.failing_version_id.lock().unwrap() = Some(stuck_version.clone());

    let (expired, failed_rules) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(
        failed_rules, 1,
        "the rule with a failed version delete is counted"
    );
    assert_eq!(expired, 1, "the other due version still expires");
    assert_eq!(
        harness
            .count_rows(&format!(
                "SELECT COUNT(*) AS count FROM object_versions \
                 WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-nc-fail') \
                 AND version_id = '{stuck_version}'"
            ))
            .await,
        1,
        "the version whose delete failed is still stored"
    );
}

/// Regression: a rule whose cutoff falls before Postgres' timestamp range is skipped instead of
/// failing the shared probe that every other bucket's rules are checked through.
#[tokio::test]
async fn sweep_skips_rule_with_cutoff_out_of_postgres_range() {
    let harness = Harness::new().await;
    harness.create_bucket("race-far-past", false).await;
    harness.put("race-far-past", "k", b"keep").await;
    harness
        .set_lifecycle_action(
            "race-far-past",
            LifecycleAction::ExpireObjects { days: 3_000_000 },
        )
        .await;

    harness.create_bucket("race-due-beside", false).await;
    harness.put("race-due-beside", "old", b"old").await;
    harness.age_current_object("race-due-beside", "old").await;
    harness
        .set_lifecycle_action(
            "race-due-beside",
            LifecycleAction::ExpireObjects { days: 1 },
        )
        .await;

    let sweep = harness.storage.lifecycle_sweep().await;

    assert!(
        sweep.is_ok(),
        "one out-of-range rule must not fail the sweep: {sweep:?}"
    );
    let fresh = harness.fresh_storage().await;
    assert!(
        fresh.head_object("race-due-beside", "old").await.is_err(),
        "the other bucket's due object still expires"
    );
    assert!(fresh.head_object("race-far-past", "k").await.is_ok());
}

#[tokio::test]
async fn lifecycle_expiry_in_suspended_bucket_writes_null_marker() {
    let harness = Harness::new().await;
    harness.create_bucket("race-null-expiry", false).await;
    harness.put("race-null-expiry", "old", b"old").await;
    harness
        .storage
        .set_versioning_state("race-null-expiry", VersioningState::Suspended)
        .await
        .unwrap();
    harness.age_current_object("race-null-expiry", "old").await;
    harness
        .set_lifecycle_action(
            "race-null-expiry",
            LifecycleAction::ExpireObjects { days: 1 },
        )
        .await;

    let (expired, failed_rules) = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!((expired, failed_rules), (1, 0));
    assert!(
        harness
            .fresh_storage()
            .await
            .head_object("race-null-expiry", "old")
            .await
            .is_err(),
        "the expired object is hidden"
    );
    assert_eq!(
        harness
            .count_rows(
                "SELECT COUNT(*) AS count FROM object_versions \
                 WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'race-null-expiry') \
                 AND version_id = 'null' AND is_delete_marker AND is_current"
            )
            .await,
        1,
        "the expiry leaves a null delete marker"
    );
}
