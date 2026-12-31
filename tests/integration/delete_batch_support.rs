//! Helpers shared by the DeleteObjects tests for versioned buckets: request builders, response and
//! listing parsers, row readers and the invariant checks that every test ends with.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use diesel::sql_types::{Bool, Nullable, Text};
use diesel::{QueryableByName, sql_query};
use diesel_async::RunQueryDsl;
use maxio::iam::{ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::{BucketMeta, Storage, StorageError};
use tokio::io::AsyncReadExt;

use crate::common::*;

pub const VERSIONING_ENABLED: &[u8] = br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#;
pub const VERSIONING_SUSPENDED: &[u8] =
    br#"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"#;

/// One `<Deleted>` entry of a DeleteObjects response.
pub struct DeletedEntry {
    pub key: String,
    pub version_id: Option<String>,
    pub delete_marker_version_id: Option<String>,
}

/// One `<Version>` or `<DeleteMarker>` entry of a ListObjectVersions body.
pub struct ListedVersion {
    pub key: String,
    pub version_id: String,
    pub is_latest: bool,
    pub is_delete_marker: bool,
}

/// One `object_versions` row of a bucket, with the null id spelled `NULL`.
#[derive(QueryableByName)]
pub struct VersionRow {
    #[diesel(sql_type = Text)]
    pub key: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub version_id: Option<String>,
    #[diesel(sql_type = Bool)]
    pub is_current: bool,
    #[diesel(sql_type = Bool)]
    pub is_delete_marker: bool,
    #[diesel(sql_type = Bool)]
    pub noncurrent_since_is_null: bool,
}

/// One `objects` row of a bucket, with the null id spelled `NULL`.
#[derive(QueryableByName)]
pub struct ObjectRow {
    #[diesel(sql_type = Text)]
    pub key: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub version_id: Option<String>,
    #[diesel(sql_type = Bool)]
    pub is_delete_marker: bool,
}

/// Creates an unversioned bucket over HTTP.
pub async fn create_bucket(base_url: &str, bucket: &str) {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    assert_eq!(response.status(), 200);
}

pub async fn set_versioning(base_url: &str, bucket: &str, configuration: &[u8]) {
    let response = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        configuration.to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
}

/// Writes `body` to `key` over HTTP. Returns the version id, or `None` in an unversioned bucket.
pub async fn put_object(base_url: &str, bucket: &str, key: &str, body: &[u8]) -> Option<String> {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), body.to_vec()).await;
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("x-amz-version-id")
        .map(|value| value.to_str().unwrap().to_string())
}

/// Reads `key` at `version_id` over HTTP and returns its bytes.
pub async fn get_version_bytes(
    base_url: &str,
    bucket: &str,
    key: &str,
    version_id: &str,
) -> Vec<u8> {
    let response = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/{key}?versionId={version_id}"),
        vec![],
    )
    .await;
    assert_eq!(response.status(), 200, "{key} at {version_id}");
    response.bytes().await.unwrap().to_vec()
}

pub fn delete_request_body(keys: &[&str]) -> Vec<u8> {
    let objects: String = keys
        .iter()
        .map(|key| format!("<Object><Key>{key}</Key></Object>"))
        .collect();
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Delete>{objects}</Delete>"#).into_bytes()
}

/// Every `<Deleted>` entry of a DeleteObjects body, in response order. Any `<Error>` fails the test.
pub fn deleted_entries(body: &str) -> Vec<DeletedEntry> {
    assert!(!body.contains("<Error>"), "{body}");
    body.split("<Deleted>")
        .skip(1)
        .map(|block| {
            let block = &block[..block.find("</Deleted>").unwrap()];
            DeletedEntry {
                key: extract_xml_tag(block, "Key").unwrap(),
                version_id: extract_xml_tag(block, "VersionId"),
                delete_marker_version_id: extract_xml_tag(block, "DeleteMarkerVersionId"),
            }
        })
        .collect()
}

/// POSTs a DeleteObjects request with plain keys (no VersionId) and returns the `<Deleted>` entries.
pub async fn delete_markers(base_url: &str, bucket: &str, keys: &[&str]) -> Vec<DeletedEntry> {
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
pub async fn list_versions(base_url: &str, bucket: &str) -> Vec<ListedVersion> {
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

/// Path of a version payload file, as `BlobStorage::versions_dir` lays it out: a `.versions/`
/// directory in the key's parent directory, holding one directory named by the key's last segment.
pub fn version_file_path(data_dir: &str, bucket: &str, key: &str, file_id: &str) -> PathBuf {
    let key_path = Path::new(key);
    let parent = key_path.parent().unwrap_or(Path::new(""));
    let name = key_path.file_name().unwrap_or(std::ffi::OsStr::new(key));
    Path::new(data_dir)
        .join("buckets")
        .join(bucket)
        .join(parent)
        .join(".versions")
        .join(name)
        .join(format!("{file_id}.data"))
}

pub async fn create_storage_bucket(storage: &dyn Storage, name: &str, versioning: bool) {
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

pub async fn put_bytes(storage: &dyn Storage, bucket: &str, key: &str, payload: &[u8]) {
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

pub async fn read_bytes(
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
pub async fn rename_rows(database_url: &str, from: &str, to: &str) {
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

pub async fn version_rows(database_url: &str, bucket: &str) -> Vec<VersionRow> {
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

pub async fn object_rows(database_url: &str, bucket: &str) -> Vec<ObjectRow> {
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

/// Each key with rows has exactly one current `object_versions` row, and `noncurrent_since` is NULL
/// on exactly that row. A current null object (flat file, no `objects` version id) may have none.
pub async fn assert_one_current_version_per_key(database_url: &str, bucket: &str) {
    let rows = version_rows(database_url, bucket).await;
    let null_current_keys: HashSet<String> = object_rows(database_url, bucket)
        .await
        .into_iter()
        .filter(|object| object.version_id.is_none() && !object.is_delete_marker)
        .map(|object| object.key)
        .collect();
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
        let current_count = current_counts.get(key).copied().unwrap_or(0);
        if null_current_keys.contains(key) {
            assert!(
                current_count <= 1,
                "{key} must have at most one current row"
            );
        } else {
            assert_eq!(current_count, 1, "{key} must have exactly one current row");
        }
    }
}

/// `objects` names the same current entry as the current `object_versions` row of every key, and
/// a key with no `objects` row has no live current version.
pub async fn assert_objects_agree_with_versions(database_url: &str, bucket: &str) {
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
        let Some(current) = current_by_key.get(&object.key) else {
            // A current null object has no current row; anything else must have one.
            assert!(
                object.version_id.is_none() && !object.is_delete_marker,
                "{}: objects row without a current version row",
                object.key
            );
            continue;
        };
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
