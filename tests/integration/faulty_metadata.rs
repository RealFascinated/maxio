//! Fault-injecting `MetadataStore` for integration tests. It delegates every call to a real
//! Postgres-backed store, except the writes whose failures the tests need to script:
//! `upsert_object`, `upsert_part` and `abort_multipart_upload`. The delegating methods are
//! generated from the trait.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use maxio::db::repos::PutBucketContext;
use maxio::jobs::{Job, JobKind, JobStatus};
use maxio::storage::compression::Compression;
use maxio::storage::compression_job::{CompressionCandidate, CompressionState};
use maxio::storage::traits::{DelimitedListPage, ListPage};
use maxio::storage::{
    BucketMeta, CorsRule, LifecycleRule, MetadataStore, MultipartUploadMeta, ObjectMeta, PartMeta,
    StorageError,
};
use std::collections::HashMap;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

/// How the next scripted row write misbehaves. Each fault applies once.
#[derive(Clone, Copy)]
pub enum WriteFault {
    /// The row write returns an error and nothing is written.
    FailBeforeWrite,
    /// The row is written, but the caller gets an error (a lost reply).
    LoseReply,
    /// The row is written after a delay, so a request can be dropped while it waits.
    Slow(Duration),
}

tokio::task_local! {
    /// Set around a compression job call. Only metadata calls made inside it can be held, so a
    /// competing writer running in another task is never paused by mistake.
    pub static COMPRESSION_JOB: ();
}

/// A held metadata call of the compression job. The job waits inside the call until released.
struct JobCallHold {
    method: &'static str,
    /// 1-based: the `nth` job call to `method` is the one that waits.
    nth: usize,
    seen: usize,
    arrived: Arc<Notify>,
    open: watch::Receiver<bool>,
}

/// Test-side handle of a [`JobCallHold`].
pub struct HeldJobCall {
    arrived: Arc<Notify>,
    open: watch::Sender<bool>,
}

impl HeldJobCall {
    /// Resolves once the job has reached the held call and is waiting there.
    pub async fn arrived(&self) {
        self.arrived.notified().await;
    }

    /// Lets the job continue past the held call.
    pub fn release(&self) {
        self.open.send_replace(true);
    }
}

/// Faults waiting for the next object or part row write, and pauses for the compression job.
#[derive(Default)]
pub struct FaultPlan {
    object_upsert: Mutex<Option<WriteFault>>,
    part_upsert: Mutex<Option<WriteFault>>,
    multipart_abort: Mutex<Option<WriteFault>>,
    /// Makes the next `get_multipart_upload` fail with an I/O error, as a lost database connection would.
    multipart_lookup: Mutex<bool>,
    job_holds: Mutex<Vec<JobCallHold>>,
    /// Calls to `fetch_put_bucket_context` from any task; the first step of every bulk delete.
    put_context_calls: AtomicUsize,
}

impl FaultPlan {
    pub fn fail_next_object_write(&self, fault: WriteFault) {
        *self.object_upsert.lock().unwrap() = Some(fault);
    }

    pub fn fail_next_part_write(&self, fault: WriteFault) {
        *self.part_upsert.lock().unwrap() = Some(fault);
    }

    pub fn fail_next_abort(&self, fault: WriteFault) {
        *self.multipart_abort.lock().unwrap() = Some(fault);
    }

    pub fn fail_next_upload_lookup(&self) {
        *self.multipart_lookup.lock().unwrap() = true;
    }

    /// Makes the `nth` (1-based) compression-job call to `method` wait until released.
    pub fn hold_job_call(&self, method: &'static str, nth: usize) -> HeldJobCall {
        self.register_hold(method, nth)
    }

    /// Makes the first `delete_object_meta` call, from any task, wait until released.
    pub fn hold_first_delete_object_meta(&self) -> HeldJobCall {
        self.register_hold("delete_object_meta", 1)
    }

    fn register_hold(&self, method: &'static str, nth: usize) -> HeldJobCall {
        let (open_sender, open_receiver) = watch::channel(false);
        let arrived = Arc::new(Notify::new());
        self.job_holds.lock().unwrap().push(JobCallHold {
            method,
            nth,
            seen: 0,
            arrived: Arc::clone(&arrived),
            open: open_receiver,
        });
        HeldJobCall {
            arrived,
            open: open_sender,
        }
    }

    /// Counts a metadata call and waits if it is a held compression-job call.
    async fn pass_job_call(&self, method: &'static str) {
        if COMPRESSION_JOB.try_with(|_| ()).is_err() {
            return;
        }
        self.pass_hold(method).await;
    }

    /// Counts a call to `method` and waits if the call is held.
    async fn pass_hold(&self, method: &'static str) {
        let open = {
            let mut holds = self.job_holds.lock().unwrap();
            let mut waiting_on = None;
            for hold in holds.iter_mut().filter(|hold| hold.method == method) {
                hold.seen += 1;
                if hold.seen == hold.nth {
                    hold.arrived.notify_one();
                    waiting_on = Some(hold.open.clone());
                }
            }
            waiting_on
        };
        if let Some(mut open) = open {
            let _ = open.wait_for(|open| *open).await;
        }
    }

    /// Number of `fetch_put_bucket_context` calls so far.
    pub fn put_context_calls(&self) -> usize {
        self.put_context_calls.load(Ordering::SeqCst)
    }
}

/// Wraps a real metadata store and applies the scripted write faults.
pub struct FaultyMetadataStore {
    pub inner: Arc<dyn MetadataStore>,
    pub plan: Arc<FaultPlan>,
    /// Same database, separate in-process caches: a lost reply commits through this one.
    pub writer: Arc<dyn MetadataStore>,
}

/// Runs `write` under `fault`. A lost reply still performs the write, so the row is committed.
async fn apply_write_fault<Output, Write, WriteFuture>(
    fault: Option<WriteFault>,
    write: Write,
) -> Result<Output, StorageError>
where
    Write: FnOnce() -> WriteFuture,
    WriteFuture: Future<Output = Result<Output, StorageError>>,
{
    match fault {
        None => write().await,
        Some(WriteFault::FailBeforeWrite) => Err(StorageError::Io(std::io::Error::other(
            "injected: row write failed",
        ))),
        Some(WriteFault::LoseReply) => {
            write().await?;
            Err(StorageError::Io(std::io::Error::other(
                "injected: reply lost after commit",
            )))
        }
        Some(WriteFault::Slow(delay)) => {
            tokio::time::sleep(delay).await;
            write().await
        }
    }
}

#[async_trait]
impl MetadataStore for FaultyMetadataStore {
    async fn upsert_object(
        &self,
        bucket: &str,
        meta: &ObjectMeta,
        put_ctx: &PutBucketContext,
    ) -> Result<(), StorageError> {
        let fault = self.plan.object_upsert.lock().unwrap().take();
        let target = if matches!(fault, Some(WriteFault::LoseReply)) {
            &self.writer
        } else {
            &self.inner
        };
        apply_write_fault(fault, || target.upsert_object(bucket, meta, put_ctx)).await
    }

    async fn upsert_part(&self, upload_id: &str, part: &PartMeta) -> Result<(), StorageError> {
        let fault = self.plan.part_upsert.lock().unwrap().take();
        let target = if matches!(fault, Some(WriteFault::LoseReply)) {
            &self.writer
        } else {
            &self.inner
        };
        apply_write_fault(fault, || target.upsert_part(upload_id, part)).await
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

    async fn list_expired_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        self.inner
            .list_expired_current_objects(bucket_id, prefix, cutoff, start_after, limit)
            .await
    }

    async fn list_expired_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&maxio::db::repos::ExpiredVersionRef>,
        limit: i64,
    ) -> Result<Vec<maxio::db::repos::ExpiredVersionRef>, StorageError> {
        self.inner
            .list_expired_noncurrent_versions(bucket_id, prefix, cutoff, start_after, limit)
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
        self.plan.pass_job_call("set_object_compressed_size").await;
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
        self.plan.pass_job_call("set_version_compressed_size").await;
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
        self.plan.put_context_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch_put_bucket_context(bucket).await
    }

    async fn fetch_bucket_auth_context(
        &self,
        bucket: &str,
    ) -> Result<maxio::db::repos::BucketAuthSnapshot, StorageError> {
        self.inner.fetch_bucket_auth_context(bucket).await
    }

    async fn invalidate_object(&self, bucket: &str, key: &str) {
        self.inner.invalidate_object(bucket, key).await
    }

    async fn invalidate_parts(&self, upload_id: &str) {
        self.inner.invalidate_parts(upload_id).await
    }

    async fn get_object_meta(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError> {
        self.plan.pass_job_call("get_object_meta").await;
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
        self.plan.pass_hold("delete_object_meta").await;
        self.inner.delete_object_meta(bucket, key).await
    }

    async fn existing_object_keys(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<String>, StorageError> {
        self.inner.existing_object_keys(bucket, keys).await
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

    async fn get_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ObjectMeta, StorageError> {
        self.plan.pass_job_call("get_object_version_meta").await;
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

    async fn delete_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, StorageError> {
        self.inner
            .delete_object_version_meta(bucket, key, version_id)
            .await
    }

    async fn delete_object_versions_batch(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<maxio::db::repos::DeletedVersion>, StorageError> {
        self.inner.delete_object_versions_batch(bucket, pairs).await
    }

    async fn commit_key_write(
        &self,
        bucket: &str,
        write: maxio::db::repos::KeyWrite<'_>,
    ) -> Result<maxio::db::repos::CommitOutcome, StorageError> {
        let fault = self.plan.object_upsert.lock().unwrap().take();
        let target = if matches!(fault, Some(WriteFault::LoseReply)) {
            &self.writer
        } else {
            &self.inner
        };
        apply_write_fault(fault, || target.commit_key_write(bucket, write)).await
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
        let fault = self.plan.object_upsert.lock().unwrap().take();
        let target = if matches!(fault, Some(WriteFault::LoseReply)) {
            &self.writer
        } else {
            &self.inner
        };
        apply_write_fault(fault, || {
            target.commit_delete_markers(bucket, markers, versioning)
        })
        .await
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
        if std::mem::take(&mut *self.plan.multipart_lookup.lock().unwrap()) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected: upload lookup failed",
            )));
        }
        self.inner.get_multipart_upload(upload_id).await
    }

    async fn load_multipart_session(
        &self,
        upload_id: &str,
    ) -> Result<(MultipartUploadMeta, Vec<PartMeta>), StorageError> {
        self.inner.load_multipart_session(upload_id).await
    }

    async fn abort_multipart_upload(&self, upload_id: &str) -> Result<(), StorageError> {
        let fault = self.plan.multipart_abort.lock().unwrap().take();
        apply_write_fault(fault, || self.inner.abort_multipart_upload(upload_id)).await
    }

    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartMeta>, StorageError> {
        self.inner.list_parts(upload_id).await
    }

    async fn get_part_uncached(
        &self,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Option<PartMeta>, StorageError> {
        self.inner.get_part_uncached(upload_id, part_number).await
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
}
