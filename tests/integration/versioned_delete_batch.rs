//! Pins today's DeleteObjects behaviour for versioned buckets, before delete markers are batched.
//! Every test here must pass on the unbatched code path; they are the parity baseline.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use diesel::sql_types::{Bool, Nullable, Text};
use diesel::{QueryableByName, sql_query};
use diesel_async::RunQueryDsl;
use maxio::iam::{ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::{BatchDeleteObject, BucketMeta, Storage, StorageError, VersioningState};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

use crate::common::*;

const VERSIONING_ENABLED: &[u8] = br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#;
const VERSIONING_SUSPENDED: &[u8] =
    br#"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"#;

/// One `<Deleted>` entry of a DeleteObjects response.
struct DeletedEntry {
    key: String,
    delete_marker_version_id: Option<String>,
}

/// One `<Version>` or `<DeleteMarker>` entry of a ListObjectVersions body.
struct ListedVersion {
    key: String,
    version_id: String,
    is_latest: bool,
    is_delete_marker: bool,
}

/// One `object_versions` row of a bucket, with the null id spelled `NULL`.
#[derive(QueryableByName)]
struct VersionRow {
    #[diesel(sql_type = Text)]
    key: String,
    #[diesel(sql_type = Nullable<Text>)]
    version_id: Option<String>,
    #[diesel(sql_type = Bool)]
    is_current: bool,
    #[diesel(sql_type = Bool)]
    is_delete_marker: bool,
    #[diesel(sql_type = Bool)]
    noncurrent_since_is_null: bool,
}

/// One `objects` row of a bucket, with the null id spelled `NULL`.
#[derive(QueryableByName)]
struct ObjectRow {
    #[diesel(sql_type = Text)]
    key: String,
    #[diesel(sql_type = Nullable<Text>)]
    version_id: Option<String>,
    #[diesel(sql_type = Bool)]
    is_delete_marker: bool,
}

/// Creates an unversioned bucket over HTTP.
async fn create_bucket(base_url: &str, bucket: &str) {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    assert_eq!(response.status(), 200);
}

async fn set_versioning(base_url: &str, bucket: &str, configuration: &[u8]) {
    let response = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        configuration.to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
}

/// Writes `body` to `key` over HTTP. Returns the version id, or `None` in an unversioned bucket.
async fn put_object(base_url: &str, bucket: &str, key: &str, body: &[u8]) -> Option<String> {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), body.to_vec()).await;
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("x-amz-version-id")
        .map(|value| value.to_str().unwrap().to_string())
}

/// Reads `key` at `version_id` over HTTP and returns its bytes.
async fn get_version_bytes(base_url: &str, bucket: &str, key: &str, version_id: &str) -> Vec<u8> {
    let response = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/{key}?versionId={version_id}"),
        vec![],
    )
    .await;
    assert_eq!(response.status(), 200, "{key} at {version_id}");
    response.bytes().await.unwrap().to_vec()
}

fn delete_request_body(keys: &[&str]) -> Vec<u8> {
    let objects: String = keys
        .iter()
        .map(|key| format!("<Object><Key>{key}</Key></Object>"))
        .collect();
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Delete>{objects}</Delete>"#).into_bytes()
}

/// Every `<Deleted>` entry of a DeleteObjects body, in response order. Any `<Error>` fails the test.
fn deleted_entries(body: &str) -> Vec<DeletedEntry> {
    assert!(!body.contains("<Error>"), "{body}");
    body.split("<Deleted>")
        .skip(1)
        .map(|block| {
            let block = &block[..block.find("</Deleted>").unwrap()];
            DeletedEntry {
                key: extract_xml_tag(block, "Key").unwrap(),
                delete_marker_version_id: extract_xml_tag(block, "DeleteMarkerVersionId"),
            }
        })
        .collect()
}

/// POSTs a DeleteObjects request with plain keys (no VersionId) and returns the `<Deleted>` entries.
async fn delete_markers(base_url: &str, bucket: &str, keys: &[&str]) -> Vec<DeletedEntry> {
    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_request_body(keys),
    )
    .await;
    assert_eq!(response.status(), 200);
    deleted_entries(&response.text().await.unwrap())
}

/// Every version and delete marker of a bucket, from one ListObjectVersions page.
async fn list_versions(base_url: &str, bucket: &str) -> Vec<ListedVersion> {
    let body = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert_ne!(
        extract_xml_tag(&body, "IsTruncated").as_deref(),
        Some("true")
    );
    let mut listed = Vec::new();
    for (tag, is_delete_marker) in [("Version", false), ("DeleteMarker", true)] {
        let close = format!("</{tag}>");
        for block in body.split(format!("<{tag}>").as_str()).skip(1) {
            let block = &block[..block.find(close.as_str()).unwrap()];
            listed.push(ListedVersion {
                key: extract_xml_tag(block, "Key").unwrap(),
                version_id: extract_xml_tag(block, "VersionId").unwrap(),
                is_latest: extract_xml_tag(block, "IsLatest").unwrap() == "true",
                is_delete_marker,
            });
        }
    }
    listed
}

/// Path of a version payload file, as `ObjectStorage` lays it out under `.versions/`.
fn version_file_path(data_dir: &str, bucket: &str, key: &str, file_id: &str) -> PathBuf {
    Path::new(data_dir)
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join(key)
        .join(format!("{file_id}.data"))
}

async fn create_storage_bucket(storage: &dyn Storage, name: &str, versioning: bool) {
    storage
        .create_bucket(&BucketMeta {
            name: name.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning,
            cors_rules: None,
            owner_id: ROOT_CANONICAL_ID.to_string(),
            owner_display_name: ROOT_DISPLAY_NAME.to_string(),
            acl: Some(maxio::iam::Acl::private(
                ROOT_CANONICAL_ID,
                ROOT_DISPLAY_NAME,
            )),
            policy: None,
        })
        .await
        .unwrap();
}

async fn put_bytes(storage: &dyn Storage, bucket: &str, key: &str, payload: &[u8]) {
    storage
        .put_object(
            bucket,
            key,
            "text/plain",
            Box::pin(std::io::Cursor::new(payload.to_vec())),
            None,
            None,
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
}

async fn read_bytes(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
) -> Result<Vec<u8>, StorageError> {
    let (mut stream, _) = storage.get_object(bucket, key).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    Ok(bytes)
}

/// Moves the metadata rows of `from` to the non-canonical key `to`, the way rows written before
/// the canonical-key rule exist. Same helper as key_canonical.rs.
async fn rename_rows(database_url: &str, from: &str, to: &str) {
    let pool = maxio::db::create_pool(database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    for table in ["objects", "object_versions"] {
        sql_query(format!("UPDATE {table} SET key = $1 WHERE key = $2"))
            .bind::<Text, _>(to)
            .bind::<Text, _>(from)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
}

async fn version_rows(database_url: &str, bucket: &str) -> Vec<VersionRow> {
    let pool = maxio::db::create_pool(database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "SELECT v.key, NULLIF(v.version_id, 'null') AS version_id, v.is_current, \
         v.is_delete_marker, v.noncurrent_since IS NULL AS noncurrent_since_is_null \
         FROM object_versions v JOIN buckets b ON b.id = v.bucket_id \
         WHERE b.name = $1 ORDER BY v.key",
    )
    .bind::<Text, _>(bucket)
    .load::<VersionRow>(&mut *conn)
    .await
    .unwrap()
}

async fn object_rows(database_url: &str, bucket: &str) -> Vec<ObjectRow> {
    let pool = maxio::db::create_pool(database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "SELECT o.key, NULLIF(o.version_id, 'null') AS version_id, o.is_delete_marker \
         FROM objects o JOIN buckets b ON b.id = o.bucket_id WHERE b.name = $1",
    )
    .bind::<Text, _>(bucket)
    .load::<ObjectRow>(&mut *conn)
    .await
    .unwrap()
}

/// Each key has exactly one current `object_versions` row, and `noncurrent_since` is NULL on exactly that row.
async fn assert_one_current_version_per_key(database_url: &str, bucket: &str) {
    let rows = version_rows(database_url, bucket).await;
    let mut keys = HashSet::new();
    let mut current_counts: HashMap<&str, usize> = HashMap::new();
    for row in &rows {
        keys.insert(row.key.as_str());
        if row.is_current {
            *current_counts.entry(row.key.as_str()).or_default() += 1;
        }
        assert_eq!(
            row.is_current, row.noncurrent_since_is_null,
            "{} {:?}: noncurrent_since must be NULL exactly on the current row",
            row.key, row.version_id
        );
    }
    for key in keys {
        assert_eq!(
            current_counts.get(key).copied().unwrap_or(0),
            1,
            "{key} must have exactly one current row"
        );
    }
}

/// `objects` names the same current entry as the current `object_versions` row of every key, and
/// a key with no `objects` row has no live current version.
async fn assert_objects_agree_with_versions(database_url: &str, bucket: &str) {
    let versions = version_rows(database_url, bucket).await;
    let mut current_by_key: HashMap<String, VersionRow> = HashMap::new();
    for row in versions.into_iter().filter(|row| row.is_current) {
        let key = row.key.clone();
        assert!(
            current_by_key.insert(key.clone(), row).is_none(),
            "{key} has two current rows"
        );
    }
    let objects = object_rows(database_url, bucket).await;
    let objects_keys: HashSet<&str> = objects.iter().map(|object| object.key.as_str()).collect();
    assert_eq!(objects_keys.len(), objects.len(), "duplicate objects rows");

    for object in &objects {
        let current = current_by_key
            .get(&object.key)
            .unwrap_or_else(|| panic!("{}: objects row without a current version row", object.key));
        assert_eq!(object.version_id, current.version_id, "{}", object.key);
        assert_eq!(
            object.is_delete_marker, current.is_delete_marker,
            "{}",
            object.key
        );
    }
    for (key, current) in &current_by_key {
        assert!(
            current.is_delete_marker || objects_keys.contains(key.as_str()),
            "{key}: live current version without an objects row"
        );
    }
}

#[tokio::test]
async fn batch_markers_in_enabled_bucket_cover_repeats_and_missing_keys() {
    let base_url = start_server().await;
    let bucket = "batch-markers-enabled";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;

    let mut original_version_ids: HashMap<String, String> = HashMap::new();
    for index in 0..40 {
        let key = format!("obj-{index:02}");
        let version_id = put_object(&base_url, bucket, &key, key.as_bytes())
            .await
            .unwrap();
        original_version_ids.insert(key, version_id);
    }

    // The missing key sits in the middle and `obj-05` repeats at the end.
    let mut request_keys: Vec<String> = (0..20).map(|index| format!("obj-{index:02}")).collect();
    request_keys.push("missing.txt".to_string());
    request_keys.extend((20..40).map(|index| format!("obj-{index:02}")));
    request_keys.push("obj-05".to_string());
    let request_refs: Vec<&str> = request_keys.iter().map(String::as_str).collect();

    let deleted = delete_markers(&base_url, bucket, &request_refs).await;
    let deleted_keys: Vec<&str> = deleted.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(
        deleted_keys, request_refs,
        "one entry per request, in request order"
    );

    let mut marker_by_key: HashMap<&str, &str> = HashMap::new();
    for entry in &deleted {
        let marker = entry
            .delete_marker_version_id
            .as_deref()
            .unwrap_or_else(|| panic!("{} has no DeleteMarkerVersionId", entry.key));
        if let Some(previous) = marker_by_key.insert(entry.key.as_str(), marker) {
            assert_eq!(
                previous, marker,
                "repeated {} must report one marker",
                entry.key
            );
        }
    }
    assert_eq!(marker_by_key.len(), 41);

    let listed = list_versions(&base_url, bucket).await;
    assert_eq!(
        listed.len(),
        81,
        "40 originals, 40 markers, 1 marker for a missing key"
    );
    for (key, marker) in &marker_by_key {
        let markers: Vec<&ListedVersion> = listed
            .iter()
            .filter(|entry| entry.key == *key && entry.is_delete_marker)
            .collect();
        assert_eq!(markers.len(), 1, "{key} must have one marker");
        assert!(markers[0].is_latest, "{key}: marker must be latest");
        assert_eq!(markers[0].version_id, *marker, "{key}");
    }
    for (key, original_id) in &original_version_ids {
        let original = listed
            .iter()
            .find(|entry| entry.key == *key && entry.version_id == *original_id)
            .unwrap_or_else(|| panic!("{key}: original version not listed"));
        assert!(!original.is_latest, "{key}: original must be noncurrent");
        assert_eq!(
            get_version_bytes(&base_url, bucket, key, original_id).await,
            key.as_bytes()
        );
    }
    let current = s3_request("GET", &format!("{base_url}/{bucket}/obj-00"), vec![]).await;
    assert_eq!(current.status(), 404);
}

#[tokio::test]
async fn batch_marker_keeps_pre_versioning_null_tags_acl_and_checksum() {
    let (server, _storage, meta) = start_server_with_metadata().await;
    let bucket = "batch-markers-null-metadata";
    let key = "tagged.txt";
    let payload = b"pre-versioning payload";
    create_bucket(&server, bucket).await;

    let checksum = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(payload));
    let put = s3_request_with_headers(
        "PUT",
        &format!("{server}/{bucket}/{key}"),
        payload.to_vec(),
        vec![
            ("x-amz-tagging", "env=prod&team=core"),
            ("x-amz-acl", "public-read"),
            ("x-amz-checksum-sha256", checksum.as_str()),
        ],
    )
    .await;
    assert_eq!(put.status(), 200);
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;

    let before = meta
        .get_object_version_meta(bucket, key, "null")
        .await
        .unwrap();
    assert!(before.tags.is_some(), "the fixture must carry tags");
    assert!(before.acl.is_some(), "the fixture must carry an ACL");
    assert!(
        before.checksum_value.is_some(),
        "the fixture must carry a checksum"
    );

    let deleted = delete_markers(&server, bucket, &[key]).await;
    assert_eq!(deleted.len(), 1);
    assert!(deleted[0].delete_marker_version_id.is_some());

    let after = meta
        .get_object_version_meta(bucket, key, "null")
        .await
        .unwrap();
    let before_json = serde_json::to_value(&before).unwrap();
    let after_json = serde_json::to_value(&after).unwrap();
    // A current null has no id in its ObjectMeta; once moved to a `null` row it reports `null`.
    // That is the only field allowed to differ.
    assert_eq!(before.version_id, None);
    assert_eq!(after.version_id.as_deref(), Some("null"));
    let fields: HashSet<&String> = before_json
        .as_object()
        .unwrap()
        .keys()
        .chain(after_json.as_object().unwrap().keys())
        .filter(|field| field.as_str() != "version_id")
        .collect();
    for field in fields {
        assert_eq!(
            after_json.get(field.as_str()),
            before_json.get(field.as_str()),
            "the null version's `{field}` must not change"
        );
    }
    assert_eq!(
        get_version_bytes(&server, bucket, key, "null").await,
        payload
    );
    let current = s3_request("GET", &format!("{server}/{bucket}/{key}"), vec![]).await;
    assert_eq!(current.status(), 404);
}

#[tokio::test]
async fn suspended_batch_marker_replaces_each_null_once_and_keeps_real_versions() {
    let (server, _storage, meta) = start_server_with_metadata().await;
    let bucket = "batch-markers-suspended";
    create_bucket(&server, bucket).await;
    // Current null: written before versioning.
    put_object(&server, bucket, "n1.txt", b"null-only").await;
    // Noncurrent null: the enabled PUT below moves this null to a `null` row.
    put_object(&server, bucket, "n2.txt", b"old-null").await;
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    let n2_real = put_object(&server, bucket, "n2.txt", b"n2-real")
        .await
        .unwrap();
    let r1_first = put_object(&server, bucket, "r1.txt", b"r1-first")
        .await
        .unwrap();
    let r1_second = put_object(&server, bucket, "r1.txt", b"r1-second")
        .await
        .unwrap();
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;

    let data_dir = server.data_dir().to_string();
    let n1_flat_path = Path::new(&data_dir)
        .join("buckets")
        .join(bucket)
        .join("n1.txt");
    let n2_null_file = meta
        .get_object_version_meta(bucket, "n2.txt", "null")
        .await
        .unwrap()
        .version_file_id();
    let n2_null_path = version_file_path(&data_dir, bucket, "n2.txt", &n2_null_file);
    assert!(n1_flat_path.exists(), "fixture: current null file");
    assert!(n2_null_path.exists(), "fixture: noncurrent null file");

    let deleted = delete_markers(&server, bucket, &["n1.txt", "n2.txt", "r1.txt"]).await;
    assert_eq!(deleted.len(), 3);
    for entry in &deleted {
        assert!(entry.delete_marker_version_id.is_some(), "{}", entry.key);
    }

    assert!(
        !n1_flat_path.exists(),
        "old current null file must be removed"
    );
    assert!(
        !n2_null_path.exists(),
        "old noncurrent null file must be removed"
    );

    let listed = list_versions(&server, bucket).await;
    for key in ["n1.txt", "n2.txt", "r1.txt"] {
        let null_entries: Vec<&ListedVersion> = listed
            .iter()
            .filter(|entry| entry.key == key && entry.version_id == "null")
            .collect();
        assert_eq!(null_entries.len(), 1, "{key}: exactly one null entry");
        assert!(
            null_entries[0].is_delete_marker,
            "{key}: the null entry is the marker"
        );
        assert!(null_entries[0].is_latest, "{key}: the marker is latest");
    }
    assert_eq!(
        get_version_bytes(&server, bucket, "n2.txt", &n2_real).await,
        b"n2-real"
    );
    assert_eq!(
        get_version_bytes(&server, bucket, "r1.txt", &r1_first).await,
        b"r1-first"
    );
    assert_eq!(
        get_version_bytes(&server, bucket, "r1.txt", &r1_second).await,
        b"r1-second"
    );
}

#[tokio::test]
async fn batch_markers_leave_one_current_row_per_key_with_noncurrent_dates() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "batch-markers-rows";
    create_storage_bucket(storage.as_ref(), bucket, false).await;
    put_bytes(storage.as_ref(), bucket, "k-null", b"null-current").await;
    put_bytes(storage.as_ref(), bucket, "k-plain", b"plain-1").await;
    storage
        .set_versioning_state(bucket, VersioningState::Enabled)
        .await
        .unwrap();
    put_bytes(storage.as_ref(), bucket, "k-null", b"real-over-null").await;
    put_bytes(storage.as_ref(), bucket, "k-plain", b"plain-2").await;
    put_bytes(storage.as_ref(), bucket, "k-plain", b"plain-3").await;

    let first_batch: Vec<BatchDeleteObject> = ["k-null", "k-plain", "k-missing"]
        .iter()
        .map(|key| BatchDeleteObject {
            key: key.to_string(),
            version_id: None,
        })
        .collect();
    let first_results = storage
        .delete_objects_batch(bucket, &first_batch)
        .await
        .unwrap();
    assert!(first_results.iter().all(|(_, outcome)| outcome.is_ok()));
    assert_one_current_version_per_key(&database_url, bucket).await;

    // A second batch stacks a marker on a marker and keeps the invariant.
    let second_batch = vec![BatchDeleteObject {
        key: "k-plain".to_string(),
        version_id: None,
    }];
    let second_results = storage
        .delete_objects_batch(bucket, &second_batch)
        .await
        .unwrap();
    assert!(second_results.iter().all(|(_, outcome)| outcome.is_ok()));
    assert_one_current_version_per_key(&database_url, bucket).await;

    // A PUT over the marker makes a real current version again.
    put_bytes(storage.as_ref(), bucket, "k-null", b"after-marker").await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_eq!(
        read_bytes(storage.as_ref(), bucket, "k-null")
            .await
            .unwrap(),
        b"after-marker"
    );
}

#[tokio::test]
async fn batch_marker_on_folder_key_is_a_plain_marker() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "batch-markers-folder";
    create_storage_bucket(storage.as_ref(), bucket, true).await;
    put_bytes(storage.as_ref(), bucket, "photos/", b"").await;

    let results = storage
        .delete_objects_batch(
            bucket,
            &[BatchDeleteObject {
                key: "photos/".to_string(),
                version_id: None,
            }],
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let (_, outcome) = &results[0];
    let delete_result = outcome.as_ref().unwrap();
    assert!(delete_result.is_delete_marker);
    assert!(delete_result.version_id.is_some());
    assert_one_current_version_per_key(&database_url, bucket).await;
}

#[tokio::test]
async fn batch_markers_on_alias_keys_keep_the_shared_file() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "batch-markers-alias";
    create_storage_bucket(storage.as_ref(), bucket, true).await;
    put_bytes(storage.as_ref(), bucket, "a/b", b"payload-1").await;
    rename_rows(&database_url, "a/b", "a//b").await;
    put_bytes(storage.as_ref(), bucket, "a/b", b"payload-2").await;

    // Only the non-canonical spelling: a/b must keep its current bytes.
    let only_alias = vec![BatchDeleteObject {
        key: "a//b".to_string(),
        version_id: None,
    }];
    let results = storage
        .delete_objects_batch(bucket, &only_alias)
        .await
        .unwrap();
    assert!(results.iter().all(|(_, outcome)| outcome.is_ok()));
    assert_eq!(
        read_bytes(storage.as_ref(), bucket, "a/b").await.unwrap(),
        b"payload-2"
    );
    assert_one_current_version_per_key(&database_url, bucket).await;

    // Both spellings in one batch: each gets its marker, and a/b is now hidden by its marker.
    let both = vec![
        BatchDeleteObject {
            key: "a/b".to_string(),
            version_id: None,
        },
        BatchDeleteObject {
            key: "a//b".to_string(),
            version_id: None,
        },
    ];
    let results = storage.delete_objects_batch(bucket, &both).await.unwrap();
    for (object, outcome) in &results {
        let delete_result = outcome
            .as_ref()
            .unwrap_or_else(|error| panic!("{}: {error:?}", object.key));
        assert!(delete_result.is_delete_marker, "{}", object.key);
    }
    assert!(read_bytes(storage.as_ref(), bucket, "a/b").await.is_err());
    assert_one_current_version_per_key(&database_url, bucket).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_puts_and_batch_markers_keep_objects_and_versions_in_step() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "batch-markers-race";
    create_storage_bucket(storage.as_ref(), bucket, true).await;
    let keys: Vec<String> = (0..4).map(|index| format!("race-{index}")).collect();

    for round in 0..50 {
        let mut writers = Vec::new();
        for key in &keys {
            let storage = Arc::clone(&storage);
            let key = key.clone();
            let payload = format!("round-{round}").into_bytes();
            writers.push(tokio::spawn(async move {
                put_bytes(storage.as_ref(), bucket, &key, &payload).await;
            }));
        }
        let batch_storage = Arc::clone(&storage);
        let batch: Vec<BatchDeleteObject> = keys
            .iter()
            .map(|key| BatchDeleteObject {
                key: key.clone(),
                version_id: None,
            })
            .collect();
        let batcher =
            tokio::spawn(async move { batch_storage.delete_objects_batch(bucket, &batch).await });

        for writer in writers {
            writer.await.unwrap();
        }
        let results = batcher.await.unwrap().unwrap();
        for (object, outcome) in &results {
            if let Err(error) = outcome {
                panic!("round {round} {}: {error}", object.key);
            }
        }
    }

    assert_objects_agree_with_versions(&database_url, bucket).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
}

#[tokio::test]
async fn batch_markers_delete_600_keys_across_chunks() {
    let base_url = start_server().await;
    let bucket = "batch-markers-600";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let keys: Vec<String> = (0..600).map(|index| format!("bulk-{index:03}")).collect();
    for key in &keys {
        put_object(&base_url, bucket, key, key.as_bytes()).await;
    }

    let request_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let deleted = delete_markers(&base_url, bucket, &request_refs).await;
    let deleted_keys: Vec<&str> = deleted.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(deleted_keys, request_refs);
    assert!(
        deleted
            .iter()
            .all(|entry| entry.delete_marker_version_id.is_some()),
        "every key must get a marker"
    );

    let listing = s3_request("GET", &format!("{base_url}/{bucket}?list-type=2"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(
        !listing.contains("<Key>"),
        "no live object may remain: {listing}"
    );
}

/// Objects written before versioning are the only copies of their bytes. A batch marker delete in
/// the versioned bucket must keep every one of them as its null version.
#[tokio::test]
async fn batch_delete_keeps_every_pre_versioning_null_version() {
    let base_url = start_server().await;
    let bucket = "batch-keeps-nulls";
    create_bucket(&base_url, bucket).await;
    let keys: Vec<String> = (0..40)
        .map(|index| format!("null-{index:02}.txt"))
        .collect();
    for key in &keys {
        put_object(&base_url, bucket, key, format!("bytes of {key}").as_bytes()).await;
    }
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;

    let request_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let deleted = delete_markers(&base_url, bucket, &request_refs).await;
    assert_eq!(deleted.len(), keys.len());

    for key in &keys {
        assert_eq!(
            get_version_bytes(&base_url, bucket, key, "null").await,
            format!("bytes of {key}").as_bytes(),
            "{key}"
        );
    }
}

/// When one key's payload cannot be kept, only that key fails. Its bytes stay readable, and every
/// other key still gets its marker and keeps its null version.
#[tokio::test]
async fn batch_delete_fails_only_the_key_whose_payload_cannot_be_kept() {
    let (server, _storage, meta) = start_server_with_metadata().await;
    let bucket = "batch-keep-fails";
    create_bucket(&server, bucket).await;
    let keys: Vec<String> = (0..40)
        .map(|index| format!("kept-{index:02}.txt"))
        .collect();
    for key in &keys {
        put_object(&server, bucket, key, format!("bytes of {key}").as_bytes()).await;
    }
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;

    const FAILING_KEY: &str = "kept-07.txt";
    let data_dir = server.data_dir().to_string();
    let failing_file_id = meta
        .get_object_version_meta(bucket, FAILING_KEY, "null")
        .await
        .unwrap()
        .version_file_id();
    // A directory where the payload file must go makes keeping it fail. Reads skip it, because its
    // length is not the object's length.
    std::fs::create_dir_all(version_file_path(
        &data_dir,
        bucket,
        FAILING_KEY,
        &failing_file_id,
    ))
    .unwrap();

    let request_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let response = s3_request(
        "POST",
        &format!("{server}/{bucket}?delete"),
        delete_request_body(&request_refs),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert_eq!(body.matches("<Error>").count(), 1, "{body}");
    assert!(
        body.contains(&format!("<Key>{FAILING_KEY}</Key>")),
        "{body}"
    );
    assert_eq!(body.matches("<Deleted>").count(), keys.len() - 1, "{body}");

    for key in &keys {
        assert_eq!(
            get_version_bytes(&server, bucket, key, "null").await,
            format!("bytes of {key}").as_bytes(),
            "{key}"
        );
    }
}
