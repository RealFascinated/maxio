#![allow(
    clippy::needless_borrows_for_generic_args,
    clippy::useless_vec,
    clippy::needless_range_loop,
    clippy::manual_repeat_n
)]

#[path = "integration/common.rs"]
mod common;
#[path = "support/postgres.rs"]
mod postgres;

#[path = "integration/acl.rs"]
mod acl;
#[path = "integration/auth.rs"]
mod auth;
#[path = "integration/bucket.rs"]
mod bucket;
#[path = "integration/checksum.rs"]
mod checksum;
#[path = "integration/chunked_upload.rs"]
mod chunked_upload;
#[path = "integration/compression.rs"]
mod compression;
#[path = "integration/conditionals.rs"]
mod conditionals;
#[path = "integration/console.rs"]
mod console;
#[path = "integration/console_admin.rs"]
mod console_admin;
#[path = "integration/console_admin_extended.rs"]
mod console_admin_extended;
#[path = "integration/console_buckets.rs"]
mod console_buckets;
#[path = "integration/console_upload.rs"]
mod console_upload;
#[path = "integration/jobs.rs"]
mod jobs;

#[path = "integration/copy.rs"]
mod copy;
#[path = "integration/cors.rs"]
mod cors;
#[path = "integration/default_buckets.rs"]
mod default_buckets;
#[path = "integration/delete_objects.rs"]
mod delete_objects;
#[path = "integration/fast_copy.rs"]
mod fast_copy;
#[path = "integration/folder_marker.rs"]
mod folder_marker;
#[path = "integration/iam.rs"]
mod iam;
#[path = "integration/iam_cache.rs"]
mod iam_cache;
#[path = "integration/lifecycle.rs"]
mod lifecycle;
#[path = "integration/lifecycle_races.rs"]
mod lifecycle_races;
#[path = "integration/list_v1.rs"]
mod list_v1;
#[path = "integration/list_v2.rs"]
mod list_v2;
#[path = "integration/listing_pagination.rs"]
mod listing_pagination;

#[path = "integration/listing_cursors.rs"]
mod listing_cursors;
#[path = "integration/metrics.rs"]
mod metrics;
#[path = "integration/multipart.rs"]
mod multipart;
#[path = "integration/nodelay.rs"]
mod nodelay;
#[path = "integration/null_versions.rs"]
mod null_versions;
#[path = "integration/object.rs"]
mod object;
#[path = "integration/overwrite.rs"]
mod overwrite;
#[path = "integration/policy.rs"]
mod policy;
#[path = "integration/presigned.rs"]
mod presigned;
#[path = "integration/range.rs"]
mod range;
#[path = "integration/response_compression.rs"]
mod response_compression;
#[path = "integration/server.rs"]
mod server;
#[path = "integration/storage.rs"]
mod storage;
#[path = "integration/tagging.rs"]
mod tagging;
#[path = "integration/upload_part_copy.rs"]
mod upload_part_copy;
#[path = "integration/version_listing.rs"]
mod version_listing;
#[path = "integration/versioning.rs"]
mod versioning;

#[path = "integration/faulty_metadata.rs"]
mod faulty_metadata;
#[path = "integration/write_faults.rs"]
mod write_faults;

#[path = "integration/key_canonical.rs"]
mod key_canonical;

#[path = "integration/delete_batch_support.rs"]
mod delete_batch_support;

#[path = "integration/versioned_delete_batch.rs"]
mod versioned_delete_batch;

#[path = "integration/version_id_delete_batch.rs"]
mod version_id_delete_batch;

#[path = "integration/stale_plans.rs"]
mod stale_plans;
