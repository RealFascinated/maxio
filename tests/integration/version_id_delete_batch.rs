//! DeleteObjects with explicit VersionIds in versioned buckets. These tests pin today's per-key
//! behaviour before the VersionId path is batched; every one must pass on the current code.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use diesel::sql_types::{Nullable, Text};
use diesel::{QueryableByName, sql_query};
use diesel_async::RunQueryDsl;
use maxio::storage::{BatchDeleteObject, MetadataStore};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::common::*;
use crate::delete_batch_support::*;

/// One `object_versions` row of a key, with the noncurrent date as text.
#[derive(QueryableByName)]
struct NoncurrentSinceRow {
    #[diesel(sql_type = Text)]
    version_id: String,
    #[diesel(sql_type = Nullable<Text>)]
    noncurrent_since: Option<String>,
}

/// What one key must look like once the batch has run.
struct ExpectedKey {
    key: String,
    /// Bytes GET returns; `None` when the current entry is a delete marker or nothing is left.
    current_body: Option<Vec<u8>>,
    /// `(key, value)` tags of the current version.
    tags: Vec<(&'static str, &'static str)>,
    /// Whether the current version's ACL grants AllUsers.
    acl_public: bool,
    /// `(version id, is_delete_marker)` of every entry, the current one first.
    listed: Vec<(String, bool)>,
    /// `(version id, payload file)` of every version that had a payload before the batch.
    payloads: Vec<(String, PathBuf)>,
    /// Version ids the batch removes.
    removed: Vec<String>,
}

/// A key planted before the batch, and the version the batch deletes from it.
struct Planted {
    expected: ExpectedKey,
    current_version_id: String,
}

/// Builds a DeleteObjects body with an optional VersionId per entry.
fn delete_pairs_body(pairs: &[(&str, Option<&str>)]) -> Vec<u8> {
    let objects: String = pairs
        .iter()
        .map(|(key, version_id)| match version_id {
            Some(version_id) => {
                format!("<Object><Key>{key}</Key><VersionId>{version_id}</VersionId></Object>")
            }
            None => format!("<Object><Key>{key}</Key></Object>"),
        })
        .collect();
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Delete>{objects}</Delete>"#).into_bytes()
}

/// POSTs a DeleteObjects request built from `(key, VersionId)` pairs and returns the raw body.
async fn delete_pairs(base_url: &str, bucket: &str, pairs: &[(&str, Option<&str>)]) -> String {
    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_pairs_body(pairs),
    )
    .await;
    assert_eq!(response.status(), 200);
    response.text().await.unwrap()
}

/// Writes `body` to `key` in a versioned bucket and returns the new version id.
async fn put_version(base_url: &str, bucket: &str, key: &str, body: &[u8]) -> String {
    put_object(base_url, bucket, key, body)
        .await
        .expect("a versioned bucket returns a version id")
}

/// Writes `body` to `key` with extra request headers and returns the new version id.
async fn put_version_with_headers(
    base_url: &str,
    bucket: &str,
    key: &str,
    body: &[u8],
    headers: Vec<(&str, &str)>,
) -> String {
    let response = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}/{key}"),
        body.to_vec(),
        headers,
    )
    .await;
    assert_eq!(response.status(), 200, "{key}");
    response
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Uploads `parts` as a multipart object in a versioned bucket and returns the new version id.
async fn multipart_put(base_url: &str, bucket: &str, key: &str, parts: &[Vec<u8>]) -> String {
    let create = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploads="),
        vec![],
    )
    .await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();
    let mut etags = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let part_number = index + 1;
        let response = s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}?partNumber={part_number}&uploadId={upload_id}"),
            part.clone(),
        )
        .await;
        assert_eq!(response.status(), 200);
        etags.push(
            response
                .headers()
                .get("etag")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
        );
    }
    let completed_parts: String = etags
        .iter()
        .enumerate()
        .map(|(index, etag)| {
            format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>",
                index + 1
            )
        })
        .collect();
    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploadId={upload_id}"),
        format!("<CompleteMultipartUpload>{completed_parts}</CompleteMultipartUpload>")
            .into_bytes(),
    )
    .await;
    assert_eq!(response.status(), 200);
    // CompleteMultipartUpload does not report the version id, so take the current entry from listing.
    list_versions(base_url, bucket)
        .await
        .into_iter()
        .find(|entry| entry.key == key && entry.is_latest)
        .expect("a completed upload is the current version")
        .version_id
}

/// Bytes that compress well, the shape the compression tests use.
fn compressible(length: usize) -> Vec<u8> {
    (0..length).map(|index| ((index / 13) % 97) as u8).collect()
}

/// The pre-versioning body of a null key, shared by the setup and the expectations.
fn null_bytes(key: &str) -> Vec<u8> {
    format!("null bytes of {key}").into_bytes()
}

/// The payload file of `version_id` as it is on disk now, read from the metadata row.
async fn payload_of(
    meta: &dyn MetadataStore,
    data_dir: &str,
    bucket: &str,
    key: &str,
    version_id: &str,
) -> (String, PathBuf) {
    let file_id = meta
        .get_object_version_meta(bucket, key, version_id)
        .await
        .unwrap()
        .version_file_id();
    (
        version_id.to_string(),
        version_file_path(data_dir, bucket, key, &file_id),
    )
}

/// Asserts the `?versions` entries of `key` as `(version id, is_delete_marker)`, ignoring order.
/// The first expected entry is the current one, and it is the only entry flagged IsLatest.
async fn assert_listed(base_url: &str, bucket: &str, key: &str, expected: &[(&str, bool)]) {
    let listing = list_versions(base_url, bucket).await;
    let key_entries: Vec<&ListedVersion> =
        listing.iter().filter(|entry| entry.key == key).collect();
    let mut actual: Vec<(&str, bool)> = key_entries
        .iter()
        .map(|entry| (entry.version_id.as_str(), entry.is_delete_marker))
        .collect();
    let mut wanted = expected.to_vec();
    actual.sort();
    wanted.sort();
    assert_eq!(actual, wanted, "{key}: ?versions");

    let latest: Vec<&str> = key_entries
        .iter()
        .filter(|entry| entry.is_latest)
        .map(|entry| entry.version_id.as_str())
        .collect();
    let expected_latest: Vec<&str> = expected.first().map(|(id, _)| *id).into_iter().collect();
    assert_eq!(latest, expected_latest, "{key}: IsLatest");
}

/// Asserts GET returns `expected` bytes, or 404 when nothing is current.
async fn assert_current_bytes(base_url: &str, bucket: &str, key: &str, expected: Option<&[u8]>) {
    let response = s3_request("GET", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
    match expected {
        Some(bytes) => {
            assert_eq!(response.status(), 200, "{key}");
            assert_eq!(response.bytes().await.unwrap().to_vec(), bytes, "{key}");
        }
        None => assert_eq!(response.status(), 404, "{key}"),
    }
}

/// Checks one key through GET, HEAD, ?tagging, ?acl, ?versions and its payload files.
async fn assert_key_state(base_url: &str, bucket: &str, expected: &ExpectedKey) {
    let key = expected.key.as_str();
    let url = format!("{base_url}/{bucket}/{key}");
    match &expected.current_body {
        Some(bytes) => {
            assert_current_bytes(base_url, bucket, key, Some(bytes)).await;
            let head = s3_request("HEAD", &url, vec![]).await;
            assert_eq!(head.status(), 200, "{key}");
            assert_eq!(
                head.headers()
                    .get("content-length")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                bytes.len().to_string(),
                "{key}"
            );
            let tagging = s3_request("GET", &format!("{url}?tagging"), vec![]).await;
            assert_eq!(tagging.status(), 200, "{key}");
            let tagging = tagging.text().await.unwrap();
            assert_eq!(
                tagging.matches("<Tag>").count(),
                expected.tags.len(),
                "{key}: {tagging}"
            );
            for (tag_key, tag_value) in &expected.tags {
                assert!(
                    tagging.contains(&format!("<Key>{tag_key}</Key><Value>{tag_value}</Value>")),
                    "{key}: {tagging}"
                );
            }
            let acl = s3_request("GET", &format!("{url}?acl"), vec![]).await;
            assert_eq!(acl.status(), 200, "{key}");
            let acl = acl.text().await.unwrap();
            assert_eq!(
                acl.contains("AllUsers"),
                expected.acl_public,
                "{key}: {acl}"
            );
        }
        None => {
            for (method, suffix) in [
                ("GET", ""),
                ("HEAD", ""),
                ("GET", "?tagging"),
                ("GET", "?acl"),
            ] {
                let response = s3_request(method, &format!("{url}{suffix}"), vec![]).await;
                assert_eq!(response.status(), 404, "{key}: {method} {suffix}");
            }
        }
    }

    let listed: Vec<(&str, bool)> = expected
        .listed
        .iter()
        .map(|(version_id, is_delete_marker)| (version_id.as_str(), *is_delete_marker))
        .collect();
    assert_listed(base_url, bucket, key, &listed).await;

    for (version_id, path) in &expected.payloads {
        assert_eq!(
            path.exists(),
            !expected.removed.contains(version_id),
            "{key} {version_id}: payload file {}",
            path.display()
        );
    }
}

/// `noncurrent_since` of every `object_versions` row of `key`, by version id (`null` for the null id).
async fn noncurrent_since_by_version(
    database_url: &str,
    bucket: &str,
    key: &str,
) -> HashMap<String, Option<String>> {
    let pool = maxio::db::create_pool(database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "SELECT v.version_id, v.noncurrent_since::text AS noncurrent_since \
         FROM object_versions v JOIN buckets b ON b.id = v.bucket_id \
         WHERE b.name = $1 AND v.key = $2",
    )
    .bind::<Text, _>(bucket)
    .bind::<Text, _>(key)
    .load::<NoncurrentSinceRow>(&mut *conn)
    .await
    .unwrap()
    .into_iter()
    .map(|row| (row.version_id, row.noncurrent_since))
    .collect()
}

/// Next entry: a real version with tags, a public ACL and a checksum, under a newer plain version.
async fn plant_tagged(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let payload = format!("tagged bytes of {key}").into_bytes();
    let checksum = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&payload));
    let older_id = put_version_with_headers(
        base_url,
        bucket,
        key,
        &payload,
        vec![
            ("x-amz-tagging", "env=prod&team=core"),
            ("x-amz-acl", "public-read"),
            ("x-amz-checksum-sha256", checksum.as_str()),
        ],
    )
    .await;
    let newer_id = put_version(base_url, bucket, key, b"plain newer bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: Some(payload),
            tags: vec![("env", "prod"), ("team", "core")],
            acl_public: true,
            listed: vec![(older_id.clone(), false)],
            payloads: vec![
                payload_of(meta, data_dir, bucket, key, &older_id).await,
                payload_of(meta, data_dir, bucket, key, &newer_id).await,
            ],
            removed: vec![newer_id.clone()],
        },
        current_version_id: newer_id,
    }
}

/// Next entry: a real multipart version with two parts, under a newer plain version.
async fn plant_multipart(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let parts = vec![
        vec![b'm'; 5 * 1024 * 1024],
        b"tail of the multipart object".to_vec(),
    ];
    let older_id = multipart_put(base_url, bucket, key, &parts).await;
    let newer_id = put_version(base_url, bucket, key, b"plain newer bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: Some(parts.concat()),
            tags: vec![],
            acl_public: false,
            listed: vec![(older_id.clone(), false)],
            payloads: vec![
                payload_of(meta, data_dir, bucket, key, &older_id).await,
                payload_of(meta, data_dir, bucket, key, &newer_id).await,
            ],
            removed: vec![newer_id.clone()],
        },
        current_version_id: newer_id,
    }
}

/// Next entry: a real version stored compressed, under a newer plain version.
async fn plant_compressed(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let original = compressible(64 * 1024);
    let older_id = put_version(base_url, bucket, key, &original).await;
    assert!(
        meta.get_object_version_meta(bucket, key, &older_id)
            .await
            .unwrap()
            .compressed_size
            .is_some(),
        "{key}: the fixture must be stored compressed"
    );
    let newer_id = put_version(base_url, bucket, key, b"plain newer bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: Some(original),
            tags: vec![],
            acl_public: false,
            listed: vec![(older_id.clone(), false)],
            payloads: vec![
                payload_of(meta, data_dir, bucket, key, &older_id).await,
                payload_of(meta, data_dir, bucket, key, &newer_id).await,
            ],
            removed: vec![newer_id.clone()],
        },
        current_version_id: newer_id,
    }
}

/// Next entry: the `null` row of a pre-versioning object, under a newer real version.
async fn plant_null(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let newer_id = put_version(base_url, bucket, key, b"versioned newer bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: Some(null_bytes(key)),
            tags: vec![],
            acl_public: false,
            listed: vec![("null".to_string(), false)],
            payloads: vec![
                payload_of(meta, data_dir, bucket, key, "null").await,
                payload_of(meta, data_dir, bucket, key, &newer_id).await,
            ],
            removed: vec![newer_id.clone()],
        },
        current_version_id: newer_id,
    }
}

/// Next entry: a delete marker, under a newer real version.
async fn plant_marker(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let older_id = put_version(base_url, bucket, key, b"marker older bytes").await;
    let marker = delete_markers(base_url, bucket, &[key]).await;
    let marker_id = marker[0].delete_marker_version_id.clone().unwrap();
    let newer_id = put_version(base_url, bucket, key, b"marker newer bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: None,
            tags: vec![],
            acl_public: false,
            listed: vec![(marker_id, true), (older_id.clone(), false)],
            payloads: vec![
                payload_of(meta, data_dir, bucket, key, &older_id).await,
                payload_of(meta, data_dir, bucket, key, &newer_id).await,
            ],
            removed: vec![newer_id.clone()],
        },
        current_version_id: newer_id,
    }
}

/// Next entry: nothing. The key has one real version, and the batch removes it.
async fn plant_nothing(
    base_url: &str,
    data_dir: &str,
    meta: &dyn MetadataStore,
    bucket: &str,
    key: &str,
) -> Planted {
    let only_id = put_version(base_url, bucket, key, b"nothing left bytes").await;
    Planted {
        expected: ExpectedKey {
            key: key.to_string(),
            current_body: None,
            tags: vec![],
            acl_public: false,
            listed: vec![],
            payloads: vec![payload_of(meta, data_dir, bucket, key, &only_id).await],
            removed: vec![only_id.clone()],
        },
        current_version_id: only_id,
    }
}

/// One DeleteObjects request removes the current version of 44 keys. Each key's next entry is a
/// different kind: a tagged real version, a multipart one, a compressed one, a null row, a delete
/// marker, or nothing.
#[tokio::test]
async fn version_id_batch_removes_current_versions_of_mixed_next_entries() {
    let (server, _storage, meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let data_dir = server.data_dir().to_string();
    let bucket = "vid-batch-mixed";
    create_bucket(&base_url, bucket).await;
    // Pre-versioning objects become the null rows: they must exist before versioning is enabled.
    for index in 0..9 {
        let key = format!("null-{index:02}.txt");
        put_object(&base_url, bucket, &key, &null_bytes(&key)).await;
    }
    enable_compression(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;

    let meta: &dyn MetadataStore = meta.as_ref();
    let mut planted = Vec::new();
    for index in 0..9 {
        planted.push(
            plant_tagged(
                &base_url,
                &data_dir,
                meta,
                bucket,
                &format!("tagged-{index:02}.txt"),
            )
            .await,
        );
        if index < 4 {
            planted.push(
                plant_multipart(
                    &base_url,
                    &data_dir,
                    meta,
                    bucket,
                    &format!("multipart-{index:02}.txt"),
                )
                .await,
            );
            planted.push(
                plant_compressed(
                    &base_url,
                    &data_dir,
                    meta,
                    bucket,
                    &format!("compressed-{index:02}.txt"),
                )
                .await,
            );
        }
        planted.push(
            plant_null(
                &base_url,
                &data_dir,
                meta,
                bucket,
                &format!("null-{index:02}.txt"),
            )
            .await,
        );
        planted.push(
            plant_marker(
                &base_url,
                &data_dir,
                meta,
                bucket,
                &format!("marker-{index:02}.txt"),
            )
            .await,
        );
        planted.push(
            plant_nothing(
                &base_url,
                &data_dir,
                meta,
                bucket,
                &format!("nothing-{index:02}.txt"),
            )
            .await,
        );
    }
    assert!(planted.len() >= 40, "the request must cover 40+ keys");

    let pairs: Vec<(&str, Option<&str>)> = planted
        .iter()
        .map(|plant| {
            (
                plant.expected.key.as_str(),
                Some(plant.current_version_id.as_str()),
            )
        })
        .collect();
    let body = delete_pairs(&base_url, bucket, &pairs).await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), pairs.len(), "{body}");
    for (entry, (key, version_id)) in entries.iter().zip(&pairs) {
        assert_eq!(entry.key, *key);
        assert_eq!(entry.version_id.as_deref(), *version_id, "{key}");
        assert_eq!(entry.delete_marker_version_id, None, "{key}");
    }

    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
    for plant in &planted {
        assert_key_state(&base_url, bucket, &plant.expected).await;
    }
}

/// Deleting a delete marker by its VersionId brings the version under it back.
#[tokio::test]
async fn deleting_current_marker_by_version_id_brings_back_previous_version() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-marker-by-id";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let real_id = put_version(&base_url, bucket, "doc.txt", b"before marker").await;
    let marker = delete_markers(&base_url, bucket, &["doc.txt"]).await;
    let marker_id = marker[0].delete_marker_version_id.clone().unwrap();

    let body = delete_pairs(&base_url, bucket, &[("doc.txt", Some(&marker_id))]).await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), 1, "{body}");
    assert_eq!(entries[0].version_id.as_deref(), Some(marker_id.as_str()));
    assert_eq!(
        entries[0].delete_marker_version_id.as_deref(),
        Some(marker_id.as_str())
    );
    assert!(body.contains("<DeleteMarker>true</DeleteMarker>"), "{body}");

    assert_current_bytes(&base_url, bucket, "doc.txt", Some(b"before marker")).await;
    assert_listed(&base_url, bucket, "doc.txt", &[(real_id.as_str(), false)]).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// The newest two entries of one key go in one request; the older one becomes current.
#[tokio::test]
async fn version_id_batch_deletes_newest_two_entries_of_one_key() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-newest-two";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let oldest_id = put_version(&base_url, bucket, "k", b"one").await;
    let middle_id = put_version(&base_url, bucket, "k", b"two").await;
    let newest_id = put_version(&base_url, bucket, "k", b"three").await;

    let body = delete_pairs(
        &base_url,
        bucket,
        &[("k", Some(&newest_id)), ("k", Some(&middle_id))],
    )
    .await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), 2, "{body}");
    assert_eq!(entries[0].version_id.as_deref(), Some(newest_id.as_str()));
    assert_eq!(entries[1].version_id.as_deref(), Some(middle_id.as_str()));

    assert_current_bytes(&base_url, bucket, "k", Some(b"one")).await;
    assert_listed(&base_url, bucket, "k", &[(oldest_id.as_str(), false)]).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// Every version and marker of one key goes in one request. The key disappears, and a neighbour
/// key in the same bucket is untouched.
#[tokio::test]
async fn version_id_batch_deletes_every_version_of_a_key() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-every-version";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let first_id = put_version(&base_url, bucket, "gone.txt", b"first").await;
    let marker_id = delete_markers(&base_url, bucket, &["gone.txt"]).await[0]
        .delete_marker_version_id
        .clone()
        .unwrap();
    let second_id = put_version(&base_url, bucket, "gone.txt", b"second").await;
    let neighbour_id = put_version(&base_url, bucket, "stays.txt", b"neighbour").await;

    let body = delete_pairs(
        &base_url,
        bucket,
        &[
            ("gone.txt", Some(&first_id)),
            ("gone.txt", Some(&marker_id)),
            ("gone.txt", Some(&second_id)),
        ],
    )
    .await;
    assert_eq!(deleted_entries(&body).len(), 3, "{body}");

    assert_current_bytes(&base_url, bucket, "gone.txt", None).await;
    assert_listed(&base_url, bucket, "gone.txt", &[]).await;
    assert_current_bytes(&base_url, bucket, "stays.txt", Some(b"neighbour")).await;
    assert_listed(
        &base_url,
        bucket,
        "stays.txt",
        &[(neighbour_id.as_str(), false)],
    )
    .await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// Deleting a noncurrent version leaves the current version and its listing flag alone.
#[tokio::test]
async fn deleting_noncurrent_version_leaves_current_unchanged() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-noncurrent";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let older_id = put_version(&base_url, bucket, "n.txt", b"older").await;
    let current_id = put_version(&base_url, bucket, "n.txt", b"current").await;

    let body = delete_pairs(&base_url, bucket, &[("n.txt", Some(&older_id))]).await;
    assert_eq!(deleted_entries(&body).len(), 1, "{body}");

    assert_current_bytes(&base_url, bucket, "n.txt", Some(b"current")).await;
    assert_listed(&base_url, bucket, "n.txt", &[(current_id.as_str(), false)]).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// `null` names the current null object, the noncurrent null row, or nothing at all. The first two
/// go; a missing null succeeds and changes nothing.
#[tokio::test]
async fn null_version_id_covers_current_noncurrent_and_missing_null() {
    let (server, _storage, meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let data_dir = server.data_dir().to_string();
    let bucket = "vid-null";
    create_bucket(&base_url, bucket).await;
    put_object(&base_url, bucket, "null-current.txt", b"current null").await;
    put_object(&base_url, bucket, "null-noncurrent.txt", b"noncurrent null").await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let null_real_id =
        put_version(&base_url, bucket, "null-noncurrent.txt", b"real over null").await;
    let real_id = put_version(&base_url, bucket, "missing.txt", b"real").await;
    let meta: &dyn MetadataStore = meta.as_ref();
    let noncurrent_null_file = payload_of(meta, &data_dir, bucket, "null-noncurrent.txt", "null")
        .await
        .1;
    let current_null_file = Path::new(&data_dir)
        .join("buckets")
        .join(bucket)
        .join("null-current.txt");
    assert!(noncurrent_null_file.exists(), "fixture: null row file");
    assert!(current_null_file.exists(), "fixture: current null file");

    let body = delete_pairs(
        &base_url,
        bucket,
        &[
            ("null-current.txt", Some("null")),
            ("null-noncurrent.txt", Some("null")),
            ("never-existed.txt", Some("null")),
            ("missing.txt", Some("null")),
        ],
    )
    .await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), 4, "{body}");
    for entry in &entries {
        assert_eq!(entry.version_id.as_deref(), Some("null"), "{}", entry.key);
        assert_eq!(entry.delete_marker_version_id, None, "{}", entry.key);
    }

    assert_current_bytes(&base_url, bucket, "null-current.txt", None).await;
    assert_listed(&base_url, bucket, "null-current.txt", &[]).await;
    assert!(
        !current_null_file.exists(),
        "current null file must be removed"
    );

    assert_current_bytes(
        &base_url,
        bucket,
        "null-noncurrent.txt",
        Some(b"real over null"),
    )
    .await;
    assert_listed(
        &base_url,
        bucket,
        "null-noncurrent.txt",
        &[(null_real_id.as_str(), false)],
    )
    .await;
    assert!(
        !noncurrent_null_file.exists(),
        "null row file must be removed"
    );

    assert_current_bytes(&base_url, bucket, "never-existed.txt", None).await;
    assert_listed(&base_url, bucket, "never-existed.txt", &[]).await;

    assert_current_bytes(&base_url, bucket, "missing.txt", Some(b"real")).await;
    assert_listed(
        &base_url,
        bucket,
        "missing.txt",
        &[(real_id.as_str(), false)],
    )
    .await;

    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// A real version id that does not exist fails only its own entry; the other entry is deleted.
#[tokio::test]
async fn missing_real_version_id_fails_only_its_own_entry() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-missing-real";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let a_id = put_version(&base_url, bucket, "a.txt", b"a bytes").await;
    let b_id = put_version(&base_url, bucket, "b.txt", b"b bytes").await;

    let body = delete_pairs(
        &base_url,
        bucket,
        &[("a.txt", Some("no-such-version")), ("b.txt", Some(&b_id))],
    )
    .await;
    assert_eq!(body.matches("<Error>").count(), 1, "{body}");
    assert!(
        body.contains("<Key>a.txt</Key><Code>InternalError</Code>"),
        "{body}"
    );
    assert_eq!(body.matches("<Deleted>").count(), 1, "{body}");
    assert!(body.contains("<Key>b.txt</Key>"), "{body}");

    assert_current_bytes(&base_url, bucket, "a.txt", Some(b"a bytes")).await;
    assert_listed(&base_url, bucket, "a.txt", &[(a_id.as_str(), false)]).await;
    assert_current_bytes(&base_url, bucket, "b.txt", None).await;
    assert_listed(&base_url, bucket, "b.txt", &[]).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// Repeated `(key, VersionId)` pairs report one outcome for every entry. Repeated plain keys get
/// one marker, reported by every entry.
#[tokio::test]
async fn duplicate_entries_report_one_outcome_per_pair() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-duplicates";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let older_id = put_version(&base_url, bucket, "f.txt", b"f older").await;
    let newer_id = put_version(&base_url, bucket, "f.txt", b"f newer").await;
    let g_id = put_version(&base_url, bucket, "g.txt", b"g only").await;

    let body = delete_pairs(
        &base_url,
        bucket,
        &[
            ("f.txt", Some(&newer_id)),
            ("f.txt", Some(&newer_id)),
            ("g.txt", None),
            ("g.txt", None),
        ],
    )
    .await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), 4, "{body}");
    assert_eq!(entries[0].version_id.as_deref(), Some(newer_id.as_str()));
    assert_eq!(entries[1].version_id.as_deref(), Some(newer_id.as_str()));
    let marker_id = entries[2].delete_marker_version_id.clone().unwrap();
    assert_eq!(
        entries[3].delete_marker_version_id.as_deref(),
        Some(marker_id.as_str())
    );

    assert_current_bytes(&base_url, bucket, "f.txt", Some(b"f older")).await;
    assert_listed(&base_url, bucket, "f.txt", &[(older_id.as_str(), false)]).await;
    assert_listed(
        &base_url,
        bucket,
        "g.txt",
        &[(marker_id.as_str(), true), (g_id.as_str(), false)],
    )
    .await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// The same key named with a VersionId and without one: the version goes first, then a marker is
/// stacked on what is left, and the response keeps request order.
#[tokio::test]
async fn key_with_version_id_and_plain_entry_deletes_version_then_marker() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-then-marker";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let older_id = put_version(&base_url, bucket, "k.txt", b"one").await;
    let newer_id = put_version(&base_url, bucket, "k.txt", b"two").await;

    let body = delete_pairs(
        &base_url,
        bucket,
        &[("k.txt", Some(&newer_id)), ("k.txt", None)],
    )
    .await;
    let entries = deleted_entries(&body);
    assert_eq!(entries.len(), 2, "{body}");
    assert_eq!(entries[0].version_id.as_deref(), Some(newer_id.as_str()));
    assert_eq!(entries[0].delete_marker_version_id, None);
    let marker_id = entries[1].delete_marker_version_id.clone().unwrap();
    assert_eq!(entries[1].version_id.as_deref(), Some(marker_id.as_str()));

    assert_current_bytes(&base_url, bucket, "k.txt", None).await;
    assert_listed(
        &base_url,
        bucket,
        "k.txt",
        &[(marker_id.as_str(), true), (older_id.as_str(), false)],
    )
    .await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// `noncurrent_since` of the older entries survives a promotion; the promoted entry becomes NULL.
#[tokio::test]
async fn promotion_keeps_noncurrent_since_of_older_entries() {
    let (server, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = server.to_string();
    let bucket = "vid-noncurrent-since";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;
    let oldest_id = put_version(&base_url, bucket, "p.txt", b"oldest").await;
    let middle_id = put_version(&base_url, bucket, "p.txt", b"middle").await;
    let newest_id = put_version(&base_url, bucket, "p.txt", b"newest").await;

    let before = noncurrent_since_by_version(&database_url, bucket, "p.txt").await;
    assert!(before[&oldest_id].is_some(), "fixture: noncurrent date");
    assert!(before[&middle_id].is_some(), "fixture: noncurrent date");
    assert_eq!(before[&newest_id], None, "fixture: current has no date");

    let body = delete_pairs(&base_url, bucket, &[("p.txt", Some(&newest_id))]).await;
    assert_eq!(deleted_entries(&body).len(), 1, "{body}");

    let after = noncurrent_since_by_version(&database_url, bucket, "p.txt").await;
    assert_eq!(
        after.get(&oldest_id),
        before.get(&oldest_id),
        "oldest date must not move"
    );
    assert_eq!(
        after[&middle_id], None,
        "the promoted entry is current, so its date is NULL"
    );
    assert!(!after.contains_key(&newest_id), "the removed row is gone");
    assert_current_bytes(&base_url, bucket, "p.txt", Some(b"middle")).await;
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// A key stored under the non-canonical spelling `a//b`: deleting its current version promotes its
/// older version, keeps that version's file, and never touches the canonical key `a/b`.
#[tokio::test]
async fn version_id_batch_promotes_on_non_canonical_alias_key() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "vid-alias";
    create_storage_bucket(storage.as_ref(), bucket, true).await;
    put_bytes(storage.as_ref(), bucket, "a/b", b"payload-1").await;
    put_bytes(storage.as_ref(), bucket, "a/b", b"payload-2").await;
    rename_rows(&database_url, "a/b", "a//b").await;

    let rows = version_rows(&database_url, bucket).await;
    let current_id = rows
        .iter()
        .find(|row| row.key == "a//b" && row.is_current)
        .and_then(|row| row.version_id.clone())
        .unwrap();

    let results = storage
        .delete_objects_batch(
            bucket,
            &[BatchDeleteObject {
                key: "a//b".to_string(),
                version_id: Some(current_id.clone()),
            }],
        )
        .await
        .unwrap();
    let (_, outcome) = &results[0];
    let delete_result = outcome.as_ref().unwrap();
    assert_eq!(
        delete_result.version_id.as_deref(),
        Some(current_id.as_str())
    );
    assert!(!delete_result.is_delete_marker);

    assert_eq!(
        read_bytes(storage.as_ref(), bucket, "a//b").await.unwrap(),
        b"payload-1"
    );
    // Both spellings resolve to the same rows (the second PUT demoted the renamed row), so the
    // promotion shows through the canonical spelling too.
    assert_eq!(
        read_bytes(storage.as_ref(), bucket, "a/b").await.unwrap(),
        b"payload-1"
    );
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// Four keys take a new PUT and a VersionId batch in every round. The batch removes the versions
/// the previous round wrote, so every removed id exists. After the last round each key's current
/// version is its last PUT, and the invariants hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_puts_during_version_id_batches_keep_invariants() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    let bucket = "vid-batch-race";
    create_storage_bucket(storage.as_ref(), bucket, true).await;
    let keys: Vec<String> = (0..4).map(|index| format!("race-{index}")).collect();

    let mut previous_ids: Vec<(String, String)> = Vec::new();
    let mut last_payloads: HashMap<String, Vec<u8>> = HashMap::new();
    for round in 0..30 {
        let mut writers = Vec::new();
        for key in &keys {
            let storage = Arc::clone(&storage);
            let key = key.clone();
            let payload = format!("round-{round}").into_bytes();
            writers.push(tokio::spawn(async move {
                let result = storage
                    .put_object(
                        bucket,
                        &key,
                        "text/plain",
                        Box::pin(std::io::Cursor::new(payload.clone())),
                        None,
                        None,
                        Default::default(),
                        Default::default(),
                    )
                    .await
                    .unwrap();
                (key, payload, result.version_id.unwrap())
            }));
        }
        let batch: Vec<BatchDeleteObject> = previous_ids
            .iter()
            .map(|(key, version_id)| BatchDeleteObject {
                key: key.clone(),
                version_id: Some(version_id.clone()),
            })
            .collect();
        let batch_storage = Arc::clone(&storage);
        let batcher =
            tokio::spawn(async move { batch_storage.delete_objects_batch(bucket, &batch).await });

        let mut written_ids = Vec::new();
        for writer in writers {
            let (key, payload, version_id) = writer.await.unwrap();
            last_payloads.insert(key.clone(), payload);
            written_ids.push((key, version_id));
        }
        let results = batcher.await.unwrap().unwrap();
        for (object, outcome) in &results {
            if let Err(error) = outcome {
                panic!("round {round} {}: {error}", object.key);
            }
        }
        previous_ids = written_ids;
    }

    for key in &keys {
        let bytes = read_bytes(storage.as_ref(), bucket, key).await.unwrap();
        assert_eq!(
            bytes, last_payloads[key],
            "{key}: current must be the last PUT"
        );
    }
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}

/// With the write-back cache on, deleting the newest version of several keys must expose the
/// older bytes through GET, not whatever the cache still holds for the deleted version.
#[tokio::test]
async fn version_id_batch_with_writeback_cache_restores_older_bytes() {
    let (server, _cache_dir, database_url) = start_server_with_writeback_database().await;
    let base_url = server.to_string();
    let bucket = "vid-writeback";
    create_bucket(&base_url, bucket).await;
    set_versioning(&base_url, bucket, VERSIONING_ENABLED).await;

    let keys: Vec<String> = (0..4).map(|index| format!("wb-{index}.txt")).collect();
    let mut newest_ids = Vec::new();
    for key in &keys {
        put_version(&base_url, bucket, key, format!("old-{key}").as_bytes()).await;
        newest_ids.push(put_version(&base_url, bucket, key, format!("new-{key}").as_bytes()).await);
    }

    let pairs: Vec<(&str, Option<&str>)> = keys
        .iter()
        .zip(&newest_ids)
        .map(|(key, version_id)| (key.as_str(), Some(version_id.as_str())))
        .collect();
    let body = delete_pairs(&base_url, bucket, &pairs).await;
    assert_eq!(deleted_entries(&body).len(), keys.len(), "{body}");

    for key in &keys {
        assert_current_bytes(
            &base_url,
            bucket,
            key,
            Some(format!("old-{key}").as_bytes()),
        )
        .await;
    }
    assert_one_current_version_per_key(&database_url, bucket).await;
    assert_objects_agree_with_versions(&database_url, bucket).await;
}
