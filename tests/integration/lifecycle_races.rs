use crate::common::*;
use async_trait::async_trait;
use diesel::sql_query;
use diesel_async::RunQueryDsl;
use futures::future::BoxFuture;
use maxio::db::repos::PutBucketContext;
use maxio::jobs::Job;
use maxio::jobs::JobKind;
use maxio::jobs::JobStatus;
use maxio::storage::BucketMeta;
use maxio::storage::CorsRule;
use maxio::storage::LifecycleAction;
use maxio::storage::LifecycleRule;
use maxio::storage::MetadataStore;
use maxio::storage::MultipartUploadMeta;
use maxio::storage::ObjectMeta;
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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use testcontainers_modules::postgres::Postgres;
use uuid::Uuid;

/// Work a concurrent request would do while a sweep sits between listing and deleting.
type ListingHook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// Forwards every metadata call to Postgres, plus two race hooks: a one-shot action that runs
/// right after a lifecycle listing returns, and an injected failure for one version's delete.
struct RacingMetadataStore {
    inner: PgMetadataStore,
    after_listing: StdMutex<Option<ListingHook>>,
    failing_version_id: StdMutex<Option<String>>,
    noncurrent_listings: AtomicUsize,
}

impl RacingMetadataStore {
    fn new(inner: PgMetadataStore) -> Self {
        Self {
            inner,
            after_listing: StdMutex::new(None),
            failing_version_id: StdMutex::new(None),
            noncurrent_listings: AtomicUsize::new(0),
        }
    }

    /// Takes the hook out before awaiting it, so the std mutex is never held across an await.
    async fn run_listing_hook(&self) {
        let hook = self.after_listing.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

/// A sweep on one bucket plus the concurrent writes that race it. `storage` sweeps through the
/// racing metadata store; `writer` is an unhooked store on the same database and data dir.
struct Harness {
    _postgres: testcontainers::ContainerAsync<Postgres>,
    _data_dir: TempDir,
    data_dir_path: String,
    database_url: String,
    storage: Arc<dyn Storage>,
    writer: Arc<dyn Storage>,
    racing: Arc<RacingMetadataStore>,
}

impl Harness {
    async fn new() -> Self {
        let (postgres, database_url) = start_postgres().await;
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
            _postgres: postgres,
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

    fn after_next_listing(&self, hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static) {
        *self.racing.after_listing.lock().unwrap() = Some(Box::new(hook));
    }
}

#[async_trait]
impl MetadataStore for RacingMetadataStore {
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
        self.inner
            .filter_still_due_current_objects(bucket_id, cutoff, keys)
            .await
    }

    async fn filter_still_due_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
        versions: Vec<maxio::db::repos::ExpiredVersionRef>,
    ) -> Result<Vec<maxio::db::repos::ExpiredVersionRef>, StorageError> {
        self.inner
            .filter_still_due_noncurrent_versions(bucket_id, cutoff, versions)
            .await
    }

    async fn get_versioning_state(
        &self,
        bucket: &str,
    ) -> Result<maxio::storage::VersioningState, StorageError> {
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
        self.inner.fetch_put_bucket_context(bucket).await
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

    async fn insert_version(&self, bucket: &str, meta: &ObjectMeta) -> Result<(), StorageError> {
        self.inner.insert_version(bucket, meta).await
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

    async fn delete_object_versions_batch(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<(String, String, bool)>, StorageError> {
        self.inner.delete_object_versions_batch(bucket, pairs).await
    }

    async fn list_object_versions(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<ObjectMeta>, StorageError> {
        self.inner.list_object_versions(bucket, prefix).await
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

    async fn remove_current_object_meta(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<(), StorageError> {
        self.inner.remove_current_object_meta(bucket, key).await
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

    async fn cleanup_stale_uploads(
        &self,
        stale_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StorageError> {
        self.inner.cleanup_stale_uploads(stale_before).await
    }

    async fn list_expired_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let listed = self
            .inner
            .list_expired_current_objects(bucket_id, prefix, cutoff, start_after, limit)
            .await;
        self.run_listing_hook().await;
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
        self.run_listing_hook().await;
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

    assert_eq!(sweep.unwrap(), 0);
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

    let expired = harness.storage.lifecycle_sweep().await.unwrap();

    assert_eq!(expired, 2);
    let fresh = harness.fresh_storage().await;
    assert!(fresh.head_object("due-current", "old").await.is_err());
    assert!(fresh.head_object("due-current", "fresh").await.is_ok());
    let current = fresh.head_object("due-versions", "v").await.unwrap();
    assert_eq!(current.size, "current version".len() as u64);
}
