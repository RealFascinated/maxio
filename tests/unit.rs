#![allow(
    clippy::needless_borrows_for_generic_args,
    clippy::redundant_pattern_matching
)]

#[path = "support/postgres.rs"]
mod postgres;

#[path = "unit/checksum.rs"]
mod checksum;
#[path = "unit/config.rs"]
mod config;
#[path = "unit/console_objects.rs"]
mod console_objects;
#[path = "unit/cors.rs"]
mod cors;
#[path = "unit/db_caches.rs"]
mod db_caches;
#[path = "unit/fixtures.rs"]
mod fixtures;
#[path = "unit/hashing.rs"]
mod hashing;
#[path = "unit/iam.rs"]
mod iam;
#[path = "unit/iam_cache.rs"]
mod iam_cache;
#[path = "unit/listing.rs"]
mod listing;
#[path = "unit/metrics.rs"]
mod metrics;
#[path = "unit/metrics_history.rs"]
mod metrics_history;
#[path = "unit/multipart_parts.rs"]
mod multipart_parts;
#[path = "unit/object.rs"]
mod object;
#[path = "unit/object_keys.rs"]
mod object_keys;
#[path = "unit/object_overwrite.rs"]
mod object_overwrite;
#[path = "unit/signature_v4.rs"]
mod signature_v4;
#[path = "unit/storage.rs"]
mod storage;
