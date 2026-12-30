use async_trait::async_trait;
use std::collections::HashMap;

pub use crate::db::repos::PutBucketContext;
use crate::db::repos::ReplacedEntries;

use super::compression::Compression;
use super::compression_job::{CompressionCandidate, CompressionState};
use super::traits::{DelimitedListPage, ListPage};
use super::{
    BucketMeta, CorsRule, LifecycleRule, MultipartUploadMeta, ObjectMeta, PartMeta, StorageError,
    VersioningState,
};
use crate::jobs::{Job, JobKind, JobStatus};
use uuid::Uuid;

#[async_trait]
pub trait MetadataStore: Send + Sync {
    async fn create_bucket(&self, meta: &BucketMeta) -> Result<bool, StorageError>;
    async fn head_bucket(&self, name: &str) -> Result<bool, StorageError>;
    async fn delete_bucket(&self, name: &str) -> Result<bool, StorageError>;
    async fn list_buckets(&self) -> Result<Vec<BucketMeta>, StorageError>;
    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), StorageError>;
    async fn get_bucket_policy(&self, bucket: &str) -> Result<Option<String>, StorageError>;
    async fn delete_bucket_policy(&self, bucket: &str) -> Result<(), StorageError>;
    async fn put_bucket_acl(&self, bucket: &str, acl: crate::iam::Acl) -> Result<(), StorageError>;
    async fn get_bucket_acl(&self, bucket: &str) -> Result<crate::iam::Acl, StorageError>;
    async fn put_bucket_cors(&self, bucket: &str, rules: Vec<CorsRule>)
    -> Result<(), StorageError>;
    async fn get_bucket_cors(&self, bucket: &str) -> Result<Vec<CorsRule>, StorageError>;
    async fn delete_bucket_cors(&self, bucket: &str) -> Result<(), StorageError>;
    async fn put_bucket_lifecycle(
        &self,
        bucket: &str,
        rules: Vec<LifecycleRule>,
    ) -> Result<(), StorageError>;
    async fn get_bucket_lifecycle(&self, bucket: &str) -> Result<Vec<LifecycleRule>, StorageError>;
    async fn delete_bucket_lifecycle(&self, bucket: &str) -> Result<(), StorageError>;
    async fn list_buckets_with_lifecycle(
        &self,
    ) -> Result<Vec<crate::db::repos::BucketLifecycleEntry>, StorageError>;
    async fn list_due_lifecycle_probes(
        &self,
        probes: &[crate::db::repos::LifecycleProbe],
    ) -> Result<Vec<usize>, StorageError>;
    async fn list_expired_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError>;
    async fn list_expired_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        prefix: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&crate::db::repos::ExpiredVersionRef>,
        limit: i64,
    ) -> Result<Vec<crate::db::repos::ExpiredVersionRef>, StorageError>;
    /// Returns the listed keys that are still due. Runs under the key locks, so a key overwritten
    /// after listing drops out instead of being deleted.
    async fn filter_still_due_current_objects(
        &self,
        bucket_id: uuid::Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
        keys: Vec<String>,
    ) -> Result<Vec<String>, StorageError>;
    /// Returns the listed noncurrent versions that are still due and not current again.
    async fn filter_still_due_noncurrent_versions(
        &self,
        bucket_id: uuid::Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
        versions: Vec<crate::db::repos::ExpiredVersionRef>,
    ) -> Result<Vec<crate::db::repos::ExpiredVersionRef>, StorageError>;
    async fn get_versioning_state(
        &self,
        bucket: &str,
    ) -> Result<crate::storage::VersioningState, StorageError>;
    async fn set_versioning_state(
        &self,
        bucket: &str,
        state: crate::storage::VersioningState,
    ) -> Result<(), StorageError>;

    async fn get_compression(&self, bucket: &str) -> Result<Compression, StorageError>;
    async fn set_compression(
        &self,
        bucket: &str,
        compression: Compression,
    ) -> Result<(), StorageError>;

    async fn save_job(&self, job: &Job) -> Result<(), StorageError>;
    async fn get_job(&self, id: Uuid) -> Result<Option<Job>, StorageError>;
    async fn list_jobs(
        &self,
        kind: Option<JobKind>,
        scope: Option<&str>,
        status: Option<JobStatus>,
        limit: i64,
    ) -> Result<Vec<Job>, StorageError>;
    /// Drops all but the newest `keep` finished runs of one kind and scope.
    async fn prune_jobs(
        &self,
        kind: JobKind,
        scope: Option<&str>,
        keep: i64,
    ) -> Result<(), StorageError>;

    /// `(count, total size)` of current objects and versions still stored uncompressed.
    async fn count_compression_candidates(&self, bucket: &str) -> Result<(i64, i64), StorageError>;
    async fn list_compression_candidates(
        &self,
        bucket: &str,
        state: &CompressionState,
        limit: i64,
    ) -> Result<Vec<CompressionCandidate>, StorageError>;
    /// Returns `false` when the object changed since `etag` was read.
    async fn set_object_compressed_size(
        &self,
        bucket: &str,
        key: &str,
        etag: &str,
        compressed_size: u64,
    ) -> Result<bool, StorageError>;
    async fn set_version_compressed_size(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        etag: &str,
        compressed_size: u64,
    ) -> Result<bool, StorageError>;
    async fn sample_compression_candidates(
        &self,
        bucket: &str,
        limit: i64,
    ) -> Result<Vec<(String, u64)>, StorageError>;

    async fn fetch_put_bucket_context(
        &self,
        bucket: &str,
    ) -> Result<PutBucketContext, StorageError>;
    async fn fetch_bucket_auth_context(
        &self,
        bucket: &str,
    ) -> Result<crate::db::repos::BucketAuthSnapshot, StorageError>;
    async fn upsert_object(
        &self,
        bucket: &str,
        meta: &ObjectMeta,
        put_ctx: Option<&PutBucketContext>,
    ) -> Result<(), StorageError>;
    /// Drops the cached copy of an object row. Called after an `upsert_object` error, because the
    /// row may still have been written, so the next read must go to the database.
    async fn invalidate_object(&self, bucket: &str, key: &str);
    async fn get_object_meta(&self, bucket: &str, key: &str) -> Result<ObjectMeta, StorageError>;
    async fn get_object_for_read(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<ObjectMeta, StorageError>;
    async fn delete_object_meta(&self, bucket: &str, key: &str) -> Result<(), StorageError>;
    /// The subset of `keys` that have a current objects row, read from the database itself.
    async fn existing_object_keys(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<String>, StorageError>;
    async fn delete_objects_by_keys(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<String>, StorageError>;
    async fn list_objects_page(
        &self,
        bucket: &str,
        prefix: &str,
        start_after: Option<&str>,
        max_keys: usize,
        search: Option<&str>,
    ) -> Result<ListPage, StorageError>;
    /// Count and total size of current objects whose key starts with `prefix` (literal match, folder markers included).
    async fn count_objects_under_prefix(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<(i64, i64), StorageError>;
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
    ) -> Result<DelimitedListPage, StorageError>;
    async fn put_object_acl(
        &self,
        bucket: &str,
        key: &str,
        acl: crate::iam::Acl,
    ) -> Result<(), StorageError>;
    async fn get_object_acl(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<crate::iam::Acl, StorageError>;
    async fn put_object_tags(
        &self,
        bucket: &str,
        key: &str,
        tags: HashMap<String, String>,
    ) -> Result<(), StorageError>;
    async fn get_object_tags(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<HashMap<String, String>, StorageError>;
    async fn delete_object_tags(&self, bucket: &str, key: &str) -> Result<(), StorageError>;

    async fn get_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ObjectMeta, StorageError>;
    /// The current object and the `null` version of `key`, read in one call for a write or delete
    /// that replaces them. Each entry is loaded without tags, ACL or checksum.
    async fn get_replaced_entries(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<ReplacedEntries, StorageError>;
    /// Deletes one version and repoints the current object in the same transaction. Returns
    /// whether the current object changed, so callers only resync blobs when it did.
    async fn delete_object_version_meta(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, StorageError>;
    /// Commits one write to a key: the object row and the version rows it implies, in one transaction.
    async fn commit_key_write(
        &self,
        bucket: &str,
        write: crate::db::repos::KeyWrite<'_>,
    ) -> Result<crate::db::repos::CommitOutcome, StorageError>;
    /// `get_replaced_entries` for many keys, read in two queries. `keys` must be unique.
    async fn get_replaced_entries_batch(
        &self,
        bucket: &str,
        keys: &[String],
    ) -> Result<HashMap<String, ReplacedEntries>, StorageError>;
    /// Writes one delete marker per key in one transaction. `markers` are sorted by key and unique.
    async fn commit_delete_markers(
        &self,
        bucket: &str,
        markers: &[ObjectMeta],
        versioning: VersioningState,
    ) -> Result<(), StorageError>;
    async fn delete_object_versions_batch(
        &self,
        bucket: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<crate::db::repos::DeletedVersion>, StorageError>;
    async fn list_object_versions_page(
        &self,
        bucket: &str,
        prefix: &str,
        key_marker: Option<&str>,
        version_id_marker: Option<&str>,
        max_keys: usize,
    ) -> Result<crate::db::repos::VersionsPage, StorageError>;
    async fn create_multipart_upload(&self, meta: &MultipartUploadMeta)
    -> Result<(), StorageError>;
    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<MultipartUploadMeta, StorageError>;
    async fn load_multipart_session(
        &self,
        upload_id: &str,
    ) -> Result<(MultipartUploadMeta, Vec<PartMeta>), StorageError>;
    async fn abort_multipart_upload(&self, upload_id: &str) -> Result<(), StorageError>;
    async fn upsert_part(&self, upload_id: &str, part: &PartMeta) -> Result<(), StorageError>;
    /// Drops the cached part rows of an upload. Called after an `upsert_part` error, because the
    /// row may still have been written, so the next read must go to the database.
    async fn invalidate_parts(&self, upload_id: &str);
    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartMeta>, StorageError>;
    /// Reads one part row without the session cache, so a failed write can be checked against
    /// what the database actually holds.
    async fn get_part_uncached(
        &self,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Option<PartMeta>, StorageError>;
    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<MultipartUploadMeta>, StorageError>;
    /// Lists `(bucket, upload_id)` for uploads initiated before `stale_before`, oldest first.
    async fn list_stale_uploads(
        &self,
        stale_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, String)>, StorageError>;
}
