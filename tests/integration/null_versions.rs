use std::collections::HashMap;
use std::sync::Arc;

use diesel::prelude::*;
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use maxio::config::MemoryCacheLimits;
use maxio::db::repos::{CommitOutcome, KeyWrite, VersionsPage};
use maxio::iam::{Acl, ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::{
    BucketMeta, ChecksumAlgorithm, MetadataStore, ObjectMeta, PgMetadataStore, StorageError,
    VersioningState,
};

use crate::common;

const BUCKET: &str = "null-versions";
const NULL_VERSION: &str = "null";

const JAN_2023: &str = "2023-01-01T00:00:00.000Z";
const JAN_2024: &str = "2024-01-01T00:00:00.000Z";
const JAN_2025: &str = "2025-01-01T00:00:00.000Z";
const JAN_2026: &str = "2026-01-01T00:00:00.000Z";

/// A version id in the generator's format: micros, then a random suffix.
fn version_id(micros: i64) -> String {
    format!("{micros:016}-00000001")
}

const V_2024: i64 = 1704067200000000;
const V_2025: i64 = 1735689600000000;

struct Harness {
    database_url: String,
    store: Arc<dyn MetadataStore>,
}

async fn harness() -> Harness {
    let database_url = common::start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let store: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        MemoryCacheLimits::default(),
    ));
    store
        .create_bucket(&BucketMeta::new_for_owner(
            BUCKET.to_string(),
            ROOT_CANONICAL_ID.to_string(),
            ROOT_DISPLAY_NAME.to_string(),
        ))
        .await
        .unwrap();
    Harness {
        database_url,
        store,
    }
}

/// A plain object meta. `etag` labels the content so assertions can tell writes apart.
fn object(key: &str, version_id: Option<&str>, last_modified: &str, etag: &str) -> ObjectMeta {
    ObjectMeta {
        key: key.to_string(),
        size: 3,
        etag: etag.to_string(),
        content_type: "text/plain".to_string(),
        last_modified: last_modified.to_string(),
        owner_id: ROOT_CANONICAL_ID.to_string(),
        owner_display_name: ROOT_DISPLAY_NAME.to_string(),
        acl: None,
        version_id: version_id.map(str::to_string),
        is_delete_marker: false,
        checksum_algorithm: None,
        checksum_value: None,
        tags: None,
        part_sizes: None,
        compressed_size: None,
    }
}

fn delete_marker(key: &str, version_id: &str, last_modified: &str) -> ObjectMeta {
    ObjectMeta {
        is_delete_marker: true,
        ..object(key, Some(version_id), last_modified, "")
    }
}

async fn commit(store: &dyn MetadataStore, write: KeyWrite<'_>) -> CommitOutcome {
    store.commit_key_write(BUCKET, write).await.unwrap()
}

/// `(key, version id, is_latest)` for each entry of a page, with the null id spelled `"null"`.
fn rows(page: &VersionsPage) -> Vec<(String, String, bool)> {
    page.items
        .iter()
        .map(|listed| {
            (
                listed.meta.key.clone(),
                listed
                    .meta
                    .version_id
                    .clone()
                    .unwrap_or_else(|| NULL_VERSION.to_string()),
                listed.is_latest,
            )
        })
        .collect()
}

async fn all_rows(store: &dyn MetadataStore) -> Vec<(String, String, bool)> {
    let page = store
        .list_object_versions_page(BUCKET, "", None, None, 1000)
        .await
        .unwrap();
    rows(&page)
}

/// Pages through the whole bucket `max_keys` entries at a time, following the returned markers.
async fn walk(store: &dyn MetadataStore, max_keys: usize) -> Vec<(String, String, bool)> {
    let mut collected = Vec::new();
    let mut key_marker: Option<String> = None;
    let mut version_marker: Option<String> = None;
    loop {
        let page = store
            .list_object_versions_page(
                BUCKET,
                "",
                key_marker.as_deref(),
                version_marker.as_deref(),
                max_keys,
            )
            .await
            .unwrap();
        collected.extend(rows(&page));
        if !page.is_truncated {
            return collected;
        }
        key_marker = page.next_key_marker;
        version_marker = page.next_version_id_marker;
    }
}

fn row(key: &str, version: &str, is_latest: bool) -> (String, String, bool) {
    (key.to_string(), version.to_string(), is_latest)
}

#[tokio::test]
async fn versioned_write_demotes_null_object_keeping_side_rows() {
    let h = harness().await;
    let mut null_object = object("doc.txt", None, JAN_2023, "null-etag");
    null_object.tags = Some(HashMap::from([("env".to_string(), "prod".to_string())]));
    null_object.acl = Some(Acl::private(ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME));
    null_object.checksum_algorithm = Some(ChecksumAlgorithm::SHA256);
    null_object.checksum_value = Some("c2hhMjU2".to_string());
    commit(h.store.as_ref(), KeyWrite::NullObject(&null_object)).await;

    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1-etag");
    commit(h.store.as_ref(), KeyWrite::Version(&v1)).await;

    let demoted = h
        .store
        .get_object_version_meta(BUCKET, "doc.txt", NULL_VERSION)
        .await
        .unwrap();
    assert_eq!(demoted.etag, "null-etag");
    assert_eq!(
        demoted
            .tags
            .as_ref()
            .and_then(|tags| tags.get("env"))
            .map(String::as_str),
        Some("prod")
    );
    assert!(demoted.acl.is_some());
    assert_eq!(demoted.checksum_value.as_deref(), Some("c2hhMjU2"));
    assert!(matches!(
        demoted.checksum_algorithm,
        Some(ChecksumAlgorithm::SHA256)
    ));

    let current = h.store.get_object_meta(BUCKET, "doc.txt").await.unwrap();
    assert_eq!(current.version_id.as_deref(), Some(v1_id.as_str()));
    assert_eq!(
        all_rows(h.store.as_ref()).await,
        vec![
            row("doc.txt", &v1_id, true),
            row("doc.txt", NULL_VERSION, false)
        ]
    );
}

#[tokio::test]
async fn suspended_write_replaces_null_object_and_keeps_one_null() {
    let h = harness().await;
    let store = h.store.as_ref();
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1-etag");
    commit(store, KeyWrite::Version(&v1)).await;

    h.store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    let first = object("doc.txt", None, JAN_2025, "a-etag");
    assert!(
        !commit(store, KeyWrite::NullObject(&first))
            .await
            .removed_null_version
    );
    assert_eq!(
        all_rows(store).await,
        vec![
            row("doc.txt", NULL_VERSION, true),
            row("doc.txt", &v1_id, false)
        ]
    );

    let second = object("doc.txt", None, JAN_2025, "b-etag");
    assert!(
        !commit(store, KeyWrite::NullObject(&second))
            .await
            .removed_null_version
    );
    let current = store.get_object_meta(BUCKET, "doc.txt").await.unwrap();
    assert_eq!(current.etag, "b-etag");

    let v2_id = version_id(V_2025 + 1);
    let v2 = object("doc.txt", Some(&v2_id), JAN_2026, "v2-etag");
    commit(store, KeyWrite::Version(&v2)).await;
    assert_eq!(
        store
            .get_object_version_meta(BUCKET, "doc.txt", NULL_VERSION)
            .await
            .unwrap()
            .etag,
        "b-etag"
    );

    let third = object("doc.txt", None, JAN_2026, "c-etag");
    assert!(
        commit(store, KeyWrite::NullObject(&third))
            .await
            .removed_null_version
    );
    assert_eq!(
        store
            .get_object_version_meta(BUCKET, "doc.txt", NULL_VERSION)
            .await
            .unwrap()
            .etag,
        "c-etag"
    );
    assert_eq!(
        all_rows(store).await,
        vec![
            row("doc.txt", NULL_VERSION, true),
            row("doc.txt", &v2_id, false),
            row("doc.txt", &v1_id, false)
        ]
    );
}

#[tokio::test]
async fn at_most_one_null_per_key_across_writes() {
    let h = harness().await;
    let store = h.store.as_ref();
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let null_before = |rows: &[(String, String, bool)]| {
        rows.iter()
            .filter(|(_, version, _)| version == NULL_VERSION)
            .count()
    };

    let a = object("doc.txt", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a)).await;
    assert_eq!(null_before(&all_rows(store).await), 1);

    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    assert_eq!(null_before(&all_rows(store).await), 1);

    let b = object("doc.txt", None, JAN_2024, "b");
    commit(store, KeyWrite::NullObject(&b)).await;
    assert_eq!(null_before(&all_rows(store).await), 1);

    let marker = delete_marker("doc.txt", NULL_VERSION, JAN_2025);
    commit(store, KeyWrite::NullDeleteMarker(&marker)).await;
    assert_eq!(null_before(&all_rows(store).await), 1);
}

#[tokio::test]
async fn null_delete_marker_hides_null_object_and_is_listed_as_null() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();

    let marker = delete_marker("doc.txt", NULL_VERSION, JAN_2024);
    assert!(
        !commit(store, KeyWrite::NullDeleteMarker(&marker))
            .await
            .removed_null_version
    );
    assert!(matches!(
        store.get_object_meta(BUCKET, "doc.txt").await,
        Err(StorageError::NotFound(_))
    ));
    assert_eq!(
        all_rows(store).await,
        vec![row("doc.txt", NULL_VERSION, true)]
    );
    let listed = store
        .get_object_version_meta(BUCKET, "doc.txt", NULL_VERSION)
        .await
        .unwrap();
    assert!(listed.is_delete_marker);

    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2025);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2025, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    assert_eq!(
        all_rows(store).await,
        vec![
            row("doc.txt", &v1_id, true),
            row("doc.txt", NULL_VERSION, false)
        ]
    );
    assert!(
        store
            .get_object_version_meta(BUCKET, "doc.txt", NULL_VERSION)
            .await
            .unwrap()
            .is_delete_marker
    );
}

#[tokio::test]
async fn delete_null_current_object_removes_it_without_touching_versions() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a)).await;

    let deleted = store
        .delete_object_versions_batch(BUCKET, &[("doc.txt".to_string(), NULL_VERSION.to_string())])
        .await
        .unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].version_id, NULL_VERSION);
    assert!(deleted[0].current_changed);
    assert!(!deleted[0].is_delete_marker);
    assert!(matches!(
        store.get_object_meta(BUCKET, "doc.txt").await,
        Err(StorageError::NotFound(_))
    ));
    assert!(all_rows(store).await.is_empty());
}

#[tokio::test]
async fn delete_noncurrent_null_version_keeps_current_version() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;

    let deleted = store
        .delete_object_versions_batch(BUCKET, &[("doc.txt".to_string(), NULL_VERSION.to_string())])
        .await
        .unwrap();
    assert_eq!(deleted.len(), 1);
    assert!(!deleted[0].current_changed);
    assert_eq!(
        store
            .get_object_meta(BUCKET, "doc.txt")
            .await
            .unwrap()
            .version_id
            .as_deref(),
        Some(v1_id.as_str())
    );
    assert_eq!(all_rows(store).await, vec![row("doc.txt", &v1_id, true)]);
}

#[tokio::test]
async fn delete_noncurrent_null_marker_keeps_current_version() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    let marker = delete_marker("doc.txt", NULL_VERSION, JAN_2024);
    commit(store, KeyWrite::NullDeleteMarker(&marker)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2025);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2025, "v1");
    commit(store, KeyWrite::Version(&v1)).await;

    // The marker is noncurrent here, so removing it leaves v1 current.
    let deleted = store
        .delete_object_versions_batch(BUCKET, &[("doc.txt".to_string(), NULL_VERSION.to_string())])
        .await
        .unwrap();
    assert!(deleted[0].is_delete_marker);
    assert!(!deleted[0].current_changed);
    assert_eq!(
        store.get_object_meta(BUCKET, "doc.txt").await.unwrap().etag,
        "v1"
    );
}

#[tokio::test]
async fn promotion_of_null_row_when_current_version_is_deleted() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "null-etag");
    commit(store, KeyWrite::NullObject(&a)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;

    let deleted = store
        .delete_object_versions_batch(BUCKET, &[("doc.txt".to_string(), v1_id.clone())])
        .await
        .unwrap();
    assert!(deleted[0].current_changed);

    let current = store.get_object_meta(BUCKET, "doc.txt").await.unwrap();
    assert_eq!(current.version_id, None);
    assert_eq!(current.etag, "null-etag");
    // Promoted: the `null` row moved to `objects`, so it is listed once and as the latest entry.
    assert_eq!(
        all_rows(store).await,
        vec![row("doc.txt", NULL_VERSION, true)]
    );
}

#[tokio::test]
async fn promotion_picks_newest_by_order_including_null_rows() {
    let h = harness().await;
    let store = h.store.as_ref();
    let a = object("doc.txt", None, JAN_2023, "null-etag");
    commit(store, KeyWrite::NullObject(&a)).await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1_id = version_id(V_2024);
    let v1 = object("doc.txt", Some(&v1_id), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    let v2_id = version_id(V_2025);
    let v2 = object("doc.txt", Some(&v2_id), JAN_2025, "v2");
    commit(store, KeyWrite::Version(&v2)).await;

    // The null row was written in 2023, so v1 (2024) is newer and takes over.
    store
        .delete_object_versions_batch(BUCKET, &[("doc.txt".to_string(), v2_id.clone())])
        .await
        .unwrap();
    assert_eq!(
        store
            .get_object_meta(BUCKET, "doc.txt")
            .await
            .unwrap()
            .version_id
            .as_deref(),
        Some(v1_id.as_str())
    );
    assert_eq!(
        all_rows(store).await,
        vec![
            row("doc.txt", &v1_id, true),
            row("doc.txt", NULL_VERSION, false)
        ]
    );
}

#[tokio::test]
async fn list_pages_walk_through_null_versions_without_gaps_or_repeats() {
    let h = harness().await;
    let store = h.store.as_ref();
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();

    // "doc": a noncurrent null between two versions. "pic": a current null object alone.
    // "zip": a current null object heading a noncurrent version.
    let a_null = object("doc", None, JAN_2023, "a");
    commit(store, KeyWrite::NullObject(&a_null)).await;
    let a_v1_id = version_id(V_2024);
    commit(
        store,
        KeyWrite::Version(&object("doc", Some(&a_v1_id), JAN_2024, "v1")),
    )
    .await;
    let a_v2_id = version_id(V_2025);
    commit(
        store,
        KeyWrite::Version(&object("doc", Some(&a_v2_id), JAN_2025, "v2")),
    )
    .await;

    commit(
        store,
        KeyWrite::NullObject(&object("pic", None, JAN_2023, "p")),
    )
    .await;

    let c_v1_id = version_id(V_2024);
    commit(
        store,
        KeyWrite::Version(&object("zip", Some(&c_v1_id), JAN_2024, "z1")),
    )
    .await;
    commit(
        store,
        KeyWrite::NullObject(&object("zip", None, JAN_2026, "z")),
    )
    .await;

    let expected = vec![
        row("doc", &a_v2_id, true),
        row("doc", &a_v1_id, false),
        row("doc", NULL_VERSION, false),
        row("pic", NULL_VERSION, true),
        row("zip", NULL_VERSION, true),
        row("zip", &c_v1_id, false),
    ];
    assert_eq!(all_rows(store).await, expected);
    for max_keys in 1..=3 {
        assert_eq!(walk(store, max_keys).await, expected, "max_keys={max_keys}");
    }
}

#[tokio::test]
async fn migration_repairs_rows_seeded_before_it_runs() {
    let h = harness().await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    // Put the schema back to the state before the null-versions migration, then seed the stale rows
    // that the old code left behind.
    conn.batch_execute(include_str!(
        "../../src/db/migrations/20261230120000_null_versions/down.sql"
    ))
    .await
    .unwrap();
    conn.batch_execute(
        "DELETE FROM __diesel_schema_migrations WHERE version = '20261230120000';
         INSERT INTO objects (bucket_id, key, size, etag, content_type, last_modified, owner_id, owner_display_name, version_id)
             SELECT id, 'stale-current', 3, 'e', 't', now(), 'o', 'o', NULL FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'stale-current', '1672531200000000-00000001', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'marker-gap', '1672531200000000-00000002', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';",
    )
    .await
    .unwrap();

    maxio::db::run_migrations(&h.database_url).await.unwrap();

    let store = h.store.as_ref();
    store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    assert_eq!(
        all_rows(store)
            .await
            .into_iter()
            .filter(|(key, _, _)| key == "stale-current")
            .collect::<Vec<_>>(),
        vec![
            row("stale-current", NULL_VERSION, true),
            row("stale-current", "1672531200000000-00000001", false)
        ]
    );
    assert_eq!(
        all_rows(store)
            .await
            .into_iter()
            .filter(|(key, _, _)| key == "marker-gap")
            .collect::<Vec<_>>(),
        vec![
            row("marker-gap", NULL_VERSION, true),
            row("marker-gap", "1672531200000000-00000002", false)
        ]
    );
    assert!(
        store
            .get_object_version_meta(BUCKET, "marker-gap", NULL_VERSION)
            .await
            .unwrap()
            .is_delete_marker
    );
    assert!(matches!(
        store.get_object_meta(BUCKET, "marker-gap").await,
        Err(StorageError::NotFound(_))
    ));
}

#[derive(QueryableByName)]
struct CopiedRowCounts {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    tags: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    acl_grants: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    checksums: i64,
}

#[tokio::test]
async fn migration_adds_version_rows_for_objects_without_one() {
    let h = harness().await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    conn.batch_execute(include_str!(
        "../../src/db/migrations/20261230120000_null_versions/down.sql"
    ))
    .await
    .unwrap();
    // The current object's version row is missing, and an older row still says it is current.
    conn.batch_execute(
        "DELETE FROM __diesel_schema_migrations WHERE version = '20261230120000';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'lost-version', '1672531200000000-00000001', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';
         INSERT INTO objects (bucket_id, key, size, etag, content_type, last_modified, owner_id, owner_display_name, version_id)
             SELECT id, 'lost-version', 3, 'e', 't', now(), 'o', 'o', '1672531200000000-00000002' FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_tags (object_id, tag_key, tag_value)
             SELECT o.id, 'env', 'prod' FROM objects o JOIN buckets b ON b.id = o.bucket_id WHERE b.name = 'null-versions' AND o.key = 'lost-version';
         INSERT INTO object_acl_grants (object_id, grantee_type, permission)
             SELECT o.id, 'CanonicalUser', 'READ' FROM objects o JOIN buckets b ON b.id = o.bucket_id WHERE b.name = 'null-versions' AND o.key = 'lost-version';
         INSERT INTO object_checksums (object_id, algorithm, value)
             SELECT o.id, 'SHA256', 'x' FROM objects o JOIN buckets b ON b.id = o.bucket_id WHERE b.name = 'null-versions' AND o.key = 'lost-version';",
    )
    .await
    .unwrap();

    maxio::db::run_migrations(&h.database_url).await.unwrap();

    // Version listing reads only the object rows of an unversioned bucket.
    h.store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    assert_eq!(
        all_rows(h.store.as_ref())
            .await
            .into_iter()
            .filter(|(key, _, _)| key == "lost-version")
            .collect::<Vec<_>>(),
        vec![
            row("lost-version", "1672531200000000-00000002", true),
            row("lost-version", "1672531200000000-00000001", false)
        ]
    );
    // Migrating closed the idle connection held above.
    drop(conn);
    let mut conn = pool.get().await.unwrap();
    let counts = diesel::sql_query(
        "SELECT (SELECT count(*) FROM object_version_tags t JOIN object_versions v ON v.id = t.object_version_id
                  WHERE v.key = 'lost-version') AS tags,
                (SELECT count(*) FROM object_version_acl_grants g JOIN object_versions v ON v.id = g.object_version_id
                  WHERE v.key = 'lost-version') AS acl_grants,
                (SELECT count(*) FROM object_version_checksums c JOIN object_versions v ON v.id = c.object_version_id
                  WHERE v.key = 'lost-version') AS checksums",
    )
    .get_result::<CopiedRowCounts>(&mut *conn)
    .await
    .unwrap();
    assert_eq!(
        (counts.tags, counts.acl_grants, counts.checksums),
        (1, 1, 1)
    );
}

#[derive(QueryableByName)]
struct PlanLine {
    #[diesel(sql_type = diesel::sql_types::Text, column_name = "QUERY PLAN")]
    plan: String,
}

#[tokio::test]
async fn version_order_queries_use_the_order_index_in_a_large_bucket() {
    let h = harness().await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    conn.batch_execute(
        "INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'k' || lpad(g::text, 6, '0'), lpad(g::text, 16, '0') || '-00000001', 1, 'e', 't', now(), 'o', 'o', g = 1
             FROM buckets, generate_series(1, 20000) AS g WHERE name = 'null-versions';
         ANALYZE object_versions;",
    )
    .await
    .unwrap();

    let bucket_id: uuid::Uuid = maxio::db::schema::buckets::table
        .filter(maxio::db::schema::buckets::name.eq(BUCKET))
        .select(maxio::db::schema::buckets::id)
        .first(&mut conn)
        .await
        .unwrap();
    let newest_lookup = format!(
        r#"EXPLAIN SELECT version_id FROM object_versions WHERE bucket_id = '{bucket_id}' AND key = 'k000042' ORDER BY COALESCE(null_order, version_id COLLATE "C") DESC LIMIT 1"#
    );
    let page_query = format!(
        r#"EXPLAIN SELECT key, version_id FROM object_versions WHERE bucket_id = '{bucket_id}' AND key >= 'k000100' ORDER BY key ASC, COALESCE(null_order, version_id COLLATE "C") DESC LIMIT 101"#
    );
    for query in [newest_lookup, page_query] {
        let plan: String = diesel::sql_query(query)
            .load::<PlanLine>(&mut conn)
            .await
            .unwrap()
            .into_iter()
            .map(|line| line.plan)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("object_versions_bucket_key_order_idx"),
            "expected the order index in plan:\n{plan}"
        );
    }
}

#[tokio::test]
async fn real_id_delete_marker_hides_current_object() {
    let h = harness().await;
    let store = h.store.as_ref();
    store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1 = object("doc.txt", Some(&version_id(V_2024)), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    let marker = delete_marker("doc.txt", &version_id(V_2025), JAN_2025);
    commit(store, KeyWrite::Version(&marker)).await;
    let got = store.get_object_meta(BUCKET, "doc.txt").await;
    assert!(
        matches!(got, Err(StorageError::NotFound(_))),
        "deleted key still current: {got:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_writes_keep_one_current_and_one_null() {
    let h = harness().await;
    h.store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    let (mut two_current, mut lost_null) = (0, 0);
    for i in 0..200 {
        let key = format!("vv{i}");
        let a = object(&key, Some(&version_id(V_2024)), JAN_2024, "a");
        let b = object(&key, Some(&version_id(V_2025)), JAN_2025, "b");
        let (s1, s2) = (h.store.clone(), h.store.clone());
        let t1 = tokio::spawn(async move {
            s1.commit_key_write(BUCKET, KeyWrite::Version(&a))
                .await
                .unwrap()
        });
        let t2 = tokio::spawn(async move {
            s2.commit_key_write(BUCKET, KeyWrite::Version(&b))
                .await
                .unwrap()
        });
        t1.await.unwrap();
        t2.await.unwrap();

        let key2 = format!("nv{i}");
        let n = object(&key2, None, JAN_2023, "n");
        let v = object(&key2, Some(&version_id(V_2024)), JAN_2024, "v");
        let (s1, s2) = (h.store.clone(), h.store.clone());
        let t1 = tokio::spawn(async move {
            s1.commit_key_write(BUCKET, KeyWrite::NullObject(&n))
                .await
                .unwrap()
        });
        let t2 = tokio::spawn(async move {
            s2.commit_key_write(BUCKET, KeyWrite::Version(&v))
                .await
                .unwrap()
        });
        t1.await.unwrap();
        t2.await.unwrap();

        let count: Vec<CountRow> = diesel::sql_query(format!(
            "SELECT count(*) FILTER (WHERE key='{key}' AND is_current) AS a, count(*) FILTER (WHERE key='{key2}') + (SELECT count(*) FROM objects WHERE key='{key2}' AND version_id IS NULL) AS b FROM object_versions"
        ))
        .load(&mut conn)
        .await
        .unwrap();
        if count[0].a > 1 {
            two_current += 1;
        }
        if count[0].b < 2 {
            lost_null += 1;
        }
    }
    assert_eq!((two_current, lost_null), (0, 0));
}

#[derive(QueryableByName)]
struct CountRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    a: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    b: i64,
}

#[tokio::test]
async fn demote_over_existing_null_row_refreshes_its_order() {
    let h = harness().await;
    let store = h.store.as_ref();
    store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    // A 'null' marker row, as the migration inserts it.
    let marker = delete_marker("doc.txt", NULL_VERSION, JAN_2023);
    commit(store, KeyWrite::NullDeleteMarker(&marker)).await;
    // The suspended PUT of the storage layer as it is after this commit.
    let null_object = object("doc.txt", None, JAN_2025, "new-null");
    let put_ctx = store.fetch_put_bucket_context(BUCKET).await.unwrap();
    store
        .upsert_object(BUCKET, &null_object, &put_ctx)
        .await
        .unwrap();
    store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1 = object("doc.txt", Some(&version_id(V_2024)), JAN_2026, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    let rows: Vec<PlanLine> = diesel::sql_query(
        "SELECT concat_ws(' ', etag, null_order, 'noncurrent_since=' || coalesce(noncurrent_since::text,'NULL'), 'marker=' || is_delete_marker) AS \"QUERY PLAN\" FROM object_versions WHERE version_id='null'",
    )
    .load(&mut conn)
    .await
    .unwrap();
    assert!(
        !rows[0].plan.contains("noncurrent_since=NULL"),
        "{}",
        rows[0].plan
    );
}

#[tokio::test]
async fn migration_records_one_null_marker_per_deleted_key() {
    let h = harness().await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    conn.batch_execute(include_str!(
        "../../src/db/migrations/20261230120000_null_versions/down.sql"
    ))
    .await
    .unwrap();
    conn.batch_execute(
        "DELETE FROM __diesel_schema_migrations WHERE version = '20261230120000';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'two-current', '1672531200000000-00000001', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'two-current', '1704067200000000-00000001', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current, is_delete_marker)
             SELECT id, 'marker-current', '1704067200000000-00000002', 0, '', '', now(), 'o', 'o', true, true FROM buckets WHERE name = 'null-versions';
         INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'marker-current', '1672531200000000-00000001', 3, 'e', 't', now(), 'o', 'o', true FROM buckets WHERE name = 'null-versions';",
    )
    .await
    .unwrap();

    maxio::db::run_migrations(&h.database_url).await.unwrap();

    let store = h.store.as_ref();
    store
        .set_versioning_state(BUCKET, VersioningState::Suspended)
        .await
        .unwrap();
    assert_eq!(
        all_rows(store)
            .await
            .into_iter()
            .filter(|(key, _, _)| key == "two-current")
            .collect::<Vec<_>>(),
        vec![
            row("two-current", NULL_VERSION, true),
            row("two-current", "1704067200000000-00000001", false),
            row("two-current", "1672531200000000-00000001", false)
        ]
    );
    assert_eq!(
        all_rows(store)
            .await
            .into_iter()
            .filter(|(key, _, _)| key == "marker-current")
            .collect::<Vec<_>>(),
        vec![
            row("marker-current", "1704067200000000-00000002", true),
            row("marker-current", "1672531200000000-00000001", false)
        ]
    );
}

#[tokio::test]
async fn migration_keeps_the_version_being_served_current() {
    let h = harness().await;
    let store = h.store.as_ref();
    store
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let v1 = object("doc.txt", Some(&version_id(V_2024)), JAN_2024, "v1");
    commit(store, KeyWrite::Version(&v1)).await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    // The state a suspended PUT left: the served version is noncurrent while objects still names it.
    conn.batch_execute(include_str!(
        "../../src/db/migrations/20261230120000_null_versions/down.sql"
    ))
    .await
    .unwrap();
    conn.batch_execute(
        "DELETE FROM __diesel_schema_migrations WHERE version = '20261230120000';
         UPDATE object_versions SET is_current = false, noncurrent_since = now() WHERE version_id = '1704067200000000-00000001';",
    )
    .await
    .unwrap();

    maxio::db::run_migrations(&h.database_url).await.unwrap();

    assert_eq!(
        all_rows(store).await,
        vec![row("doc.txt", &version_id(V_2024), true)]
    );
}

#[tokio::test]
async fn deep_cursor_page_uses_the_order_index() {
    let h = harness().await;
    let pool = maxio::db::create_pool(&h.database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    conn.batch_execute(
        "INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, last_modified, owner_id, owner_display_name, is_current)
             SELECT id, 'k' || lpad(g::text, 6, '0'), lpad(g::text, 16, '0') || '-00000001', 1, 'e', 't', now(), 'o', 'o', g = 1
             FROM buckets, generate_series(1, 20000) AS g WHERE name = 'null-versions';
         ANALYZE object_versions;",
    )
    .await
    .unwrap();

    let bucket_id: uuid::Uuid = maxio::db::schema::buckets::table
        .filter(maxio::db::schema::buckets::name.eq(BUCKET))
        .select(maxio::db::schema::buckets::id)
        .first(&mut conn)
        .await
        .unwrap();
    let order = r#"COALESCE(null_order, version_id COLLATE "C")"#;
    let cursor = "k019000";
    let cursor_order = "0000000000000000-00000002";
    let page_query = format!(
        "EXPLAIN SELECT key, version_id FROM object_versions WHERE bucket_id = '{bucket_id}' AND key >= '{cursor}' AND (key > '{cursor}' OR (key = '{cursor}' AND {order} < '{cursor_order}')) ORDER BY key ASC, {order} DESC LIMIT 101"
    );
    let plan: String = diesel::sql_query(page_query)
        .load::<PlanLine>(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .map(|line| line.plan)
        .collect::<Vec<_>>()
        .join("\n");
    // The range must start at the marker's key; otherwise the scan walks every row before it.
    assert!(
        plan.contains("key >= 'k019000'"),
        "expected the index range to start at the marker:\n{plan}"
    );
}
