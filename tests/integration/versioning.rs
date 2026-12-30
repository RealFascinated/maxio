use crate::common::*;

#[tokio::test]
async fn test_put_get_bucket_versioning() {
    let base_url = start_server().await;
    let bucket = "ver-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let enable = s3_request(
        "PUT",
        &format!("{}/{bucket}?versioning", base_url),
        br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#.to_vec(),
    )
    .await;
    assert_eq!(enable.status(), 200);

    let get = s3_request("GET", &format!("{}/{bucket}?versioning", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    let body = get.text().await.unwrap();
    assert!(body.contains("<Status>Enabled</Status>"));

    let put1 = s3_request("PUT", &format!("{}/{bucket}/obj", base_url), b"v1".to_vec()).await;
    assert_eq!(put1.status(), 200);
    let vid1 = put1
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let put2 = s3_request("PUT", &format!("{}/{bucket}/obj", base_url), b"v2".to_vec()).await;
    let vid2 = put2
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(vid1, vid2);

    let hist = s3_request(
        "GET",
        &format!("{}/{bucket}/obj?versionId={vid1}", base_url),
        vec![],
    )
    .await;
    assert_eq!(hist.status(), 200);
    assert_eq!(&hist.bytes().await.unwrap()[..], b"v1");

    let suspend = s3_request(
        "PUT",
        &format!("{}/{bucket}?versioning", base_url),
        br#"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"#
            .to_vec(),
    )
    .await;
    assert_eq!(suspend.status(), 200);

    let get_suspended =
        s3_request("GET", &format!("{}/{bucket}?versioning", base_url), vec![]).await;
    assert_eq!(get_suspended.status(), 200);
    let suspended_body = get_suspended.text().await.unwrap();
    assert!(suspended_body.contains("<Status>Suspended</Status>"));
}

const VERSIONING_ENABLED: &[u8] = br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#;
const VERSIONING_SUSPENDED: &[u8] =
    br#"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"#;

async fn create_versioned_bucket(base_url: &str, bucket: &str) {
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    set_versioning(base_url, bucket, VERSIONING_ENABLED).await;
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

/// Writes `body` and returns the version id, which is absent when versioning is off or suspended.
async fn put_object(base_url: &str, bucket: &str, key: &str, body: &[u8]) -> Option<String> {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), body.to_vec()).await;
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("x-amz-version-id")
        .map(|value| value.to_str().unwrap().to_string())
}

/// Adds a delete marker to `key` and returns the marker's version id.
async fn delete_marker(base_url: &str, bucket: &str, key: &str) -> String {
    let response = s3_request("DELETE", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
    assert_eq!(response.status(), 204);
    response
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

async fn delete_version(base_url: &str, bucket: &str, key: &str, version_id: &str) {
    let response = s3_request(
        "DELETE",
        &format!("{base_url}/{bucket}/{key}?versionId={version_id}"),
        vec![],
    )
    .await;
    assert_eq!(response.status(), 204);
}

async fn delete_objects(base_url: &str, bucket: &str, targets: &[(&str, &str)]) {
    let objects: String = targets
        .iter()
        .map(|(key, version_id)| {
            format!("<Object><Key>{key}</Key><VersionId>{version_id}</VersionId></Object>")
        })
        .collect();
    let body = format!("<Delete>{objects}</Delete>");
    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        body.into_bytes(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("<Error>"), "{text}");
}

struct ListedVersion {
    version_id: String,
    is_latest: bool,
    is_delete_marker: bool,
}

/// Extracts the `<Version>` and `<DeleteMarker>` entries of `key` from a ListObjectVersions body.
fn listed_versions(body: &str, key: &str) -> Vec<ListedVersion> {
    let mut listed = Vec::new();
    for (tag, is_delete_marker) in [("Version", false), ("DeleteMarker", true)] {
        let close = format!("</{tag}>");
        for block in body.split(format!("<{tag}>").as_str()).skip(1) {
            let block = &block[..block.find(close.as_str()).unwrap()];
            if extract_xml_tag(block, "Key").as_deref() != Some(key) {
                continue;
            }
            listed.push(ListedVersion {
                version_id: extract_xml_tag(block, "VersionId").unwrap(),
                is_latest: extract_xml_tag(block, "IsLatest").unwrap() == "true",
                is_delete_marker,
            });
        }
    }
    listed
}

/// Checks what a client sees for `key`: GET body, HEAD, ListObjectsV2 and the IsLatest entry of
/// ListObjectVersions. `latest_version_id` is the entry that must be IsLatest (a delete marker
/// when the object is absent); `None` skips the version listing check.
async fn assert_visible(
    base_url: &str,
    bucket: &str,
    key: &str,
    expected_body: Option<&[u8]>,
    latest_version_id: Option<&str>,
) {
    let get = s3_request("GET", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
    let head = s3_request("HEAD", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
    let listing = s3_request("GET", &format!("{base_url}/{bucket}?list-type=2"), vec![])
        .await
        .text()
        .await
        .unwrap();
    let key_listed = listing.contains(&format!("<Key>{key}</Key>"));
    match expected_body {
        Some(expected) => {
            assert_eq!(get.status(), 200);
            assert_eq!(&get.bytes().await.unwrap()[..], expected);
            assert_eq!(head.status(), 200);
            assert!(key_listed, "{listing}");
        }
        None => {
            assert_eq!(get.status(), 404);
            assert_eq!(head.status(), 404);
            assert!(!key_listed, "{listing}");
        }
    }

    if let Some(version_id) = latest_version_id {
        let versions = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![])
            .await
            .text()
            .await
            .unwrap();
        let listed = listed_versions(&versions, key);
        let latest: Vec<&ListedVersion> = listed.iter().filter(|entry| entry.is_latest).collect();
        assert_eq!(latest.len(), 1, "{versions}");
        assert_eq!(latest[0].version_id, version_id, "{versions}");
        assert_eq!(
            latest[0].is_delete_marker,
            expected_body.is_none(),
            "{versions}"
        );
    }
}

#[tokio::test]
async fn test_removing_old_version_under_marker_keeps_object_absent() {
    let base_url = start_server().await;
    let bucket = "ver-old-under-marker";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    let marker = delete_marker(&base_url, bucket, "obj").await;
    delete_version(&base_url, bucket, "obj", &v1).await;
    assert_visible(&base_url, bucket, "obj", None, Some(marker.as_str())).await;

    delete_version(&base_url, bucket, "obj", &marker).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"two".as_slice()),
        Some(v2.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_removing_current_version_promotes_next_version() {
    let base_url = start_server().await;
    let bucket = "ver-current-promotes";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    delete_version(&base_url, bucket, "obj", &v2).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_removing_noncurrent_version_leaves_current_untouched() {
    let base_url = start_server().await;
    let bucket = "ver-noncurrent-untouched";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    delete_version(&base_url, bucket, "obj", &v1).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"two".as_slice()),
        Some(v2.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_batch_removing_old_versions_under_marker_keeps_object_absent() {
    let base_url = start_server().await;
    let bucket = "ver-batch-under-marker";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    let marker = delete_marker(&base_url, bucket, "obj").await;
    delete_objects(
        &base_url,
        bucket,
        &[("obj", v2.as_str()), ("obj", v1.as_str())],
    )
    .await;
    assert_visible(&base_url, bucket, "obj", None, Some(marker.as_str())).await;
}

#[tokio::test]
async fn test_batch_removing_marker_and_old_version_restores_newest_remaining() {
    let base_url = start_server().await;
    let bucket = "ver-batch-marker-restore";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    let marker = delete_marker(&base_url, bucket, "obj").await;
    delete_objects(
        &base_url,
        bucket,
        &[("obj", marker.as_str()), ("obj", v1.as_str())],
    )
    .await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"two".as_slice()),
        Some(v2.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_batch_removing_current_version_under_marker_keeps_object_absent() {
    let base_url = start_server().await;
    let bucket = "ver-batch-current-under-marker";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    let marker = delete_marker(&base_url, bucket, "obj").await;
    delete_objects(&base_url, bucket, &[("obj", v2.as_str())]).await;
    assert_visible(&base_url, bucket, "obj", None, Some(marker.as_str())).await;

    delete_version(&base_url, bucket, "obj", &marker).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_removing_old_version_keeps_suspended_null_current() {
    let base_url = start_server().await;
    let bucket = "ver-null-current-survives";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    set_versioning(&base_url, bucket, VERSIONING_SUSPENDED).await;
    assert!(
        put_object(&base_url, bucket, "obj", b"null-body")
            .await
            .is_none()
    );
    delete_version(&base_url, bucket, "obj", &v1).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"null-body".as_slice()),
        None,
    )
    .await;

    let null_get = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(null_get.status(), 200);
    assert_eq!(&null_get.bytes().await.unwrap()[..], b"null-body");
}

#[tokio::test]
async fn test_batch_removing_old_version_keeps_suspended_null_current() {
    let base_url = start_server().await;
    let bucket = "ver-batch-null-survives";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    set_versioning(&base_url, bucket, VERSIONING_SUSPENDED).await;
    put_object(&base_url, bucket, "obj", b"null-body").await;
    delete_objects(&base_url, bucket, &[("obj", v1.as_str())]).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"null-body".as_slice()),
        None,
    )
    .await;
}

#[tokio::test]
async fn test_removing_null_current_promotes_previous_version() {
    let base_url = start_server().await;
    let bucket = "ver-null-removal-promotes";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    set_versioning(&base_url, bucket, VERSIONING_SUSPENDED).await;
    put_object(&base_url, bucket, "obj", b"null-body").await;
    delete_version(&base_url, bucket, "obj", "null").await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
}

fn compressible(length: usize) -> Vec<u8> {
    (0..length).map(|index| ((index / 13) % 97) as u8).collect()
}

#[tokio::test]
async fn test_removing_versions_keeps_compressed_current_readable() {
    let base_url = start_server().await;
    let bucket = "ver-compressed-current";
    create_versioned_bucket(&base_url, bucket).await;
    enable_compression(&base_url, bucket).await;

    let first = compressible(200_000);
    let second: Vec<u8> = first.iter().map(|byte| byte.wrapping_add(1)).collect();
    let third: Vec<u8> = first.iter().map(|byte| byte.wrapping_add(2)).collect();
    let v1 = put_object(&base_url, bucket, "obj", &first).await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", &second).await.unwrap();
    let v3 = put_object(&base_url, bucket, "obj", &third).await.unwrap();

    delete_version(&base_url, bucket, "obj", &v1).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(third.as_slice()),
        Some(v3.as_str()),
    )
    .await;
    delete_version(&base_url, bucket, "obj", &v3).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(second.as_slice()),
        Some(v2.as_str()),
    )
    .await;
}

#[tokio::test]
async fn test_promoted_version_keeps_its_own_tags_and_acl() {
    let base_url = start_server().await;
    let bucket = "ver-promote-own-metadata";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2_response = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}/obj"),
        b"two".to_vec(),
        vec![("x-amz-tagging", "env=prod"), ("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(v2_response.status(), 200);
    let v2 = v2_response
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    delete_version(&base_url, bucket, "obj", &v2).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
    let tagging = s3_request("GET", &format!("{base_url}/{bucket}/obj?tagging"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(!tagging.contains("<Key>env</Key>"), "{tagging}");
    let acl = s3_request("GET", &format!("{base_url}/{bucket}/obj?acl"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(!acl.contains("AllUsers"), "{acl}");
}

#[tokio::test]
async fn test_removing_newest_version_after_suspended_delete_keeps_object_absent() {
    let base_url = start_server().await;
    let bucket = "ver-suspended-delete-stays-deleted";
    create_versioned_bucket(&base_url, bucket).await;

    put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    set_versioning(&base_url, bucket, VERSIONING_SUSPENDED).await;
    let delete = s3_request("DELETE", &format!("{base_url}/{bucket}/obj"), vec![]).await;
    assert_eq!(delete.status(), 204);
    assert_eq!(delete.headers().get("x-amz-delete-marker").unwrap(), "true");
    assert_eq!(delete.headers().get("x-amz-version-id").unwrap(), "null");
    assert_visible(&base_url, bucket, "obj", None, Some("null")).await;

    delete_version(&base_url, bucket, "obj", &v2).await;
    assert_visible(&base_url, bucket, "obj", None, None).await;
}

#[tokio::test]
async fn test_batch_removing_newest_version_after_suspended_delete_keeps_object_absent() {
    let base_url = start_server().await;
    let bucket = "ver-batch-suspended-delete-stays-deleted";
    create_versioned_bucket(&base_url, bucket).await;

    put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    let v2 = put_object(&base_url, bucket, "obj", b"two").await.unwrap();
    set_versioning(&base_url, bucket, VERSIONING_SUSPENDED).await;
    let delete = s3_request("DELETE", &format!("{base_url}/{bucket}/obj"), vec![]).await;
    assert_eq!(delete.status(), 204);

    delete_objects(&base_url, bucket, &[("obj", v2.as_str())]).await;
    assert_visible(&base_url, bucket, "obj", None, None).await;
}

#[tokio::test]
async fn test_batch_removing_null_version_in_enabled_bucket_adds_no_marker() {
    let base_url = start_server().await;
    let bucket = "ver-batch-null-enabled";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    delete_objects(&base_url, bucket, &[("obj", "null")]).await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
}

/// Where the blob layer keeps `key`'s version payload named `file_id`.
fn version_file_path(data_dir: &str, bucket: &str, key: &str, file_id: &str) -> std::path::PathBuf {
    std::path::Path::new(data_dir)
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join(key)
        .join(format!("{file_id}.data"))
}

#[tokio::test]
async fn current_version_is_served_from_its_version_file() {
    let server = start_server().await;
    let bucket = "ver-read-version-file";
    create_versioned_bucket(&server, bucket).await;
    put_object(&server, bucket, "obj", b"original")
        .await
        .unwrap();

    // Same-length bytes in the flat file, as left by a write that crashed before its row committed.
    let flat_path = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join("obj");
    std::fs::remove_file(&flat_path).unwrap();
    std::fs::write(&flat_path, b"replaced").unwrap();

    let get = s3_request("GET", &format!("{server}/{bucket}/obj"), vec![]).await;
    assert_eq!(get.status(), 200);
    assert_eq!(&get.bytes().await.unwrap()[..], b"original");
}

#[tokio::test]
async fn get_null_version_returns_the_noncurrent_null_bytes() {
    let (server, _storage, meta) = start_server_with_metadata().await;
    let bucket = "ver-get-null";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"null bytes").await;

    // The suspended write is the current null. Keep its bytes under the name a null version
    // is stored by, as archiving it on overwrite does.
    let flat_path = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join("obj");
    let null_meta = meta
        .get_object_version_meta(bucket, "obj", "null")
        .await
        .unwrap();
    let null_path = version_file_path(
        server.data_dir(),
        bucket,
        "obj",
        &null_meta.version_file_id(),
    );
    std::fs::create_dir_all(null_path.parent().unwrap()).unwrap();
    std::fs::copy(&flat_path, &null_path).unwrap();

    // A newer version replaces it, which demotes the null row.
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    let current = maxio::storage::ObjectMeta {
        version_id: Some("9999999999999999-00000001".to_string()),
        size: 13,
        ..null_meta
    };
    meta.commit_key_write(bucket, maxio::db::repos::KeyWrite::Version(&current))
        .await
        .unwrap();
    std::fs::write(&flat_path, b"current bytes").unwrap();

    let get = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(get.status(), 200);
    assert_eq!(&get.bytes().await.unwrap()[..], b"null bytes");

    let head = s3_request(
        "HEAD",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers().get("content-length").unwrap(), "10");
}

#[tokio::test]
async fn deleting_null_version_removes_noncurrent_null() {
    let (server, _storage, meta) = start_server_with_metadata().await;
    let bucket = "ver-delete-null";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"null bytes").await;

    // Demote the null under a newer version, as `get_null_version_returns_the_noncurrent_null_bytes` does.
    let flat_path = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join("obj");
    let null_meta = meta
        .get_object_version_meta(bucket, "obj", "null")
        .await
        .unwrap();
    let null_path = version_file_path(
        server.data_dir(),
        bucket,
        "obj",
        &null_meta.version_file_id(),
    );
    std::fs::create_dir_all(null_path.parent().unwrap()).unwrap();
    std::fs::copy(&flat_path, &null_path).unwrap();
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    let current_id = "9999999999999999-00000001";
    let current = maxio::storage::ObjectMeta {
        version_id: Some(current_id.to_string()),
        size: 13,
        ..null_meta
    };
    meta.commit_key_write(bucket, maxio::db::repos::KeyWrite::Version(&current))
        .await
        .unwrap();
    std::fs::write(&flat_path, b"current bytes").unwrap();

    delete_version(&server, bucket, "obj", "null").await;

    let null_get = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(null_get.status(), 404);
    assert!(!null_path.exists());
    assert_visible(
        &server,
        bucket,
        "obj",
        Some(b"current bytes".as_slice()),
        Some(current_id),
    )
    .await;
}

#[tokio::test]
async fn get_null_version_without_a_null_is_not_found() {
    let server = start_server().await;
    let bucket = "ver-get-missing-null";
    create_versioned_bucket(&server, bucket).await;
    put_object(&server, bucket, "obj", b"current")
        .await
        .unwrap();

    let get = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(get.status(), 404);

    let head = s3_request(
        "HEAD",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(head.status(), 404);
}

#[tokio::test]
async fn test_delete_null_version_leaves_real_current_version_untouched() {
    let base_url = start_server().await;
    let bucket = "ver-null-delete-real-current";
    create_versioned_bucket(&base_url, bucket).await;

    let v1 = put_object(&base_url, bucket, "obj", b"one").await.unwrap();
    delete_version(&base_url, bucket, "obj", "null").await;
    assert_visible(
        &base_url,
        bucket,
        "obj",
        Some(b"one".as_slice()),
        Some(v1.as_str()),
    )
    .await;
}

/// Lists the payload files kept for `key`, sorted by name.
fn version_file_names(data_dir: &str, bucket: &str, key: &str) -> Vec<String> {
    let versions_dir = std::path::Path::new(data_dir)
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join(key);
    let mut names: Vec<String> = std::fs::read_dir(versions_dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn enabling_versioning_keeps_the_old_object_as_null_version() {
    let server = start_server().await;
    let bucket = "ver-enable-keeps-null";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    put_object(&server, bucket, "obj", b"old bytes").await;
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    put_object(&server, bucket, "obj", b"new bytes").await;

    let null = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(null.status(), 200);
    assert_eq!(&null.bytes().await.unwrap()[..], b"old bytes");
    let current = s3_request("GET", &format!("{server}/{bucket}/obj"), vec![]).await;
    assert_eq!(&current.bytes().await.unwrap()[..], b"new bytes");
}

#[tokio::test]
async fn suspended_put_keeps_real_versions_and_is_the_only_latest() {
    let server = start_server().await;
    let bucket = "ver-suspended-keeps-versions";
    create_versioned_bucket(&server, bucket).await;
    let real_id = put_object(&server, bucket, "obj", b"versioned bytes")
        .await
        .unwrap();
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"null bytes").await;

    let listing = s3_request("GET", &format!("{server}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    let listed = listed_versions(&listing, "obj");
    assert_eq!(listed.len(), 2, "{listing}");
    let latest: Vec<&ListedVersion> = listed.iter().filter(|version| version.is_latest).collect();
    assert_eq!(latest.len(), 1, "{listing}");
    assert_eq!(latest[0].version_id, "null", "{listing}");

    let real = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId={real_id}"),
        vec![],
    )
    .await;
    assert_eq!(&real.bytes().await.unwrap()[..], b"versioned bytes");
}

#[tokio::test]
async fn suspended_overwrite_replaces_the_null_version_file() {
    let server = start_server().await;
    let bucket = "ver-suspended-replaces-null-file";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    put_object(&server, bucket, "obj", b"first").await;
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    put_object(&server, bucket, "obj", b"second").await;
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"third").await;

    // Replacing the null "first" removes its file, and "second" keeps the file it was archived to.
    let files = version_file_names(server.data_dir(), bucket, "obj");
    assert_eq!(files.len(), 1, "{files:?}");
    let null = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(&null.bytes().await.unwrap()[..], b"third");
}

#[tokio::test]
async fn suspended_put_over_an_unarchived_version_preserves_it() {
    let server = start_server().await;
    let bucket = "ver-suspended-preserves-unarchived";
    create_versioned_bucket(&server, bucket).await;
    let real_id = put_object(&server, bucket, "obj", b"kept bytes")
        .await
        .unwrap();
    let version_file = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join("obj")
        .join(format!("{real_id}.data"));
    std::fs::remove_file(&version_file).unwrap();

    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"null bytes").await;

    let real = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId={real_id}"),
        vec![],
    )
    .await;
    assert_eq!(real.status(), 200);
    assert_eq!(&real.bytes().await.unwrap()[..], b"kept bytes");
}

#[tokio::test]
async fn folder_marker_in_suspended_bucket_is_the_only_latest() {
    let server = start_server().await;
    let bucket = "ver-suspended-folder-marker";
    create_versioned_bucket(&server, bucket).await;
    put_object(&server, bucket, "dir/", b"").await;
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "dir/", b"").await;

    let listing = s3_request("GET", &format!("{server}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    let listed = listed_versions(&listing, "dir/");
    assert_eq!(listed.len(), 2, "{listing}");
    let latest: Vec<&ListedVersion> = listed.iter().filter(|version| version.is_latest).collect();
    assert_eq!(latest.len(), 1, "{listing}");
    assert_eq!(latest[0].version_id, "null", "{listing}");
}

#[tokio::test]
async fn versioned_put_replaces_an_object_whose_file_is_gone() {
    let server = start_server().await;
    let bucket = "ver-put-missing-file";
    let client_url = format!("{server}/{bucket}");
    s3_request("PUT", &client_url, vec![]).await;
    put_object(&server, bucket, "obj", b"lost").await;
    let flat_path = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join("obj");
    std::fs::remove_file(&flat_path).unwrap();
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;

    put_object(&server, bucket, "obj", b"replacement")
        .await
        .unwrap();

    let get = s3_request("GET", &format!("{client_url}/obj"), vec![]).await;
    assert_eq!(get.status(), 200);
    assert_eq!(&get.bytes().await.unwrap()[..], b"replacement");
}

#[tokio::test]
async fn enabled_delete_of_pre_versioning_object_keeps_null_version() {
    let server = start_server().await;
    let bucket = "ver-delete-keeps-null";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    put_object(&server, bucket, "obj", b"old bytes").await;
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;

    let marker_id = delete_marker(&server, bucket, "obj").await;

    assert_visible(&server, bucket, "obj", None, Some(&marker_id)).await;
    let null = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(&null.bytes().await.unwrap()[..], b"old bytes");

    delete_version(&server, bucket, "obj", &marker_id).await;
    assert_visible(&server, bucket, "obj", Some(b"old bytes"), Some("null")).await;
}

#[tokio::test]
async fn suspended_delete_writes_null_marker() {
    let server = start_server().await;
    let bucket = "ver-suspended-delete-marker";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;
    put_object(&server, bucket, "obj", b"null bytes").await;

    assert_eq!(delete_marker(&server, bucket, "obj").await, "null");

    assert_visible(&server, bucket, "obj", None, Some("null")).await;
}

#[tokio::test]
async fn suspended_delete_keeps_real_versions() {
    let server = start_server().await;
    let bucket = "ver-suspended-delete-keeps-versions";
    create_versioned_bucket(&server, bucket).await;
    let real_id = put_object(&server, bucket, "obj", b"versioned bytes")
        .await
        .unwrap();
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;

    assert_eq!(delete_marker(&server, bucket, "obj").await, "null");

    assert_visible(&server, bucket, "obj", None, Some("null")).await;
    let real = s3_request(
        "GET",
        &format!("{server}/{bucket}/obj?versionId={real_id}"),
        vec![],
    )
    .await;
    assert_eq!(real.status(), 200);
    assert_eq!(&real.bytes().await.unwrap()[..], b"versioned bytes");
}

#[tokio::test]
async fn suspended_batch_delete_writes_null_markers() {
    let server = start_server().await;
    let bucket = "ver-suspended-batch-delete";
    create_versioned_bucket(&server, bucket).await;
    put_object(&server, bucket, "a", b"first").await;
    put_object(&server, bucket, "b", b"second").await;
    set_versioning(&server, bucket, VERSIONING_SUSPENDED).await;

    let response = s3_request(
        "POST",
        &format!("{server}/{bucket}?delete"),
        b"<Delete><Object><Key>a</Key></Object><Object><Key>b</Key></Object></Delete>".to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("<Error>"), "{text}");

    assert_visible(&server, bucket, "a", None, Some("null")).await;
    assert_visible(&server, bucket, "b", None, Some("null")).await;
}

#[tokio::test]
async fn versioned_delete_of_an_object_whose_file_is_gone() {
    let server = start_server().await;
    let bucket = "ver-delete-missing-file";
    let client_url = format!("{server}/{bucket}");
    s3_request("PUT", &client_url, vec![]).await;
    put_object(&server, bucket, "obj", b"lost").await;
    let flat_path = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join("obj");
    std::fs::remove_file(&flat_path).unwrap();
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;

    let marker_id = delete_marker(&server, bucket, "obj").await;

    assert_visible(&server, bucket, "obj", None, Some(&marker_id)).await;
}

#[tokio::test]
async fn writeback_versioned_overwrite_leaves_version_copy_matching_cache_file() {
    let (server, cache_dir) = start_server_with_writeback_cache().await;
    let bucket = "ver-writeback-copy";
    create_versioned_bucket(&server, bucket).await;
    put_object(&server, bucket, "obj", b"v1").await;
    let version_id = put_object(&server, bucket, "obj", b"v2").await.unwrap();

    // The version file is a copy of the write's payload, so it must keep that payload's mtime
    // for reads to be served from the cache file.
    let cache_file = std::path::Path::new(&cache_dir)
        .join("buckets")
        .join(bucket)
        .join("obj");
    let version_file = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket)
        .join(".versions")
        .join("obj")
        .join(format!("{version_id}.data"));
    let cache_mtime = std::fs::metadata(&cache_file).unwrap().modified().unwrap();
    let version_mtime = std::fs::metadata(&version_file)
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(version_mtime, cache_mtime);
}

#[tokio::test]
async fn deleting_the_null_delete_marker_reports_a_delete_marker() {
    let server = start_server().await;
    let bucket = "null-marker-delete";
    create_versioned_bucket(&server, bucket).await;
    set_versioning(
        &server,
        bucket,
        b"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
    )
    .await;
    put_object(&server, bucket, "obj", b"body").await;
    // A delete while suspended writes a null delete marker.
    assert_eq!(
        s3_request("DELETE", &format!("{server}/{bucket}/obj"), vec![])
            .await
            .status(),
        204
    );

    let response = s3_request(
        "DELETE",
        &format!("{server}/{bucket}/obj?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(response.status(), 204);
    assert_eq!(response.headers()["x-amz-delete-marker"], "true");
}

#[tokio::test]
async fn test_old_version_range_and_head_read_that_version() {
    let base_url = start_server().await;
    let bucket = "old-version-range";
    create_versioned_bucket(&base_url, bucket).await;

    // Same length, different bytes: a read that falls back to the current object returns the wrong bytes.
    let old_body = vec![b'1'; 4096];
    let old_version = put_object(&base_url, bucket, "k", &old_body).await.unwrap();
    put_object(&base_url, bucket, "k", &vec![b'2'; 4096]).await;

    let range = s3_request_with_headers(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId={old_version}"),
        vec![],
        vec![("range", "bytes=10-19")],
    )
    .await;
    assert_eq!(range.status(), 206);
    assert_eq!(range.headers()["content-range"], "bytes 10-19/4096");
    assert_eq!(range.headers()["x-amz-version-id"], old_version);
    assert_eq!(range.bytes().await.unwrap().as_ref(), &old_body[10..20]);

    let head = s3_request(
        "HEAD",
        &format!("{base_url}/{bucket}/k?versionId={old_version}"),
        vec![],
    )
    .await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], "4096");
    assert_eq!(head.headers()["x-amz-version-id"], old_version);
}

#[tokio::test]
async fn test_old_multipart_version_part_number_reads_that_version() {
    let base_url = start_server().await;
    let bucket = "old-version-parts";
    create_versioned_bucket(&base_url, bucket).await;

    let create = s3_request("POST", &format!("{base_url}/{bucket}/k?uploads="), vec![]).await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();
    let part_one = vec![b'A'; 5 * 1024 * 1024];
    let part_two = vec![b'B'; 1024 * 1024];
    let mut completed_parts = String::new();
    for (part_number, data) in [(1, &part_one), (2, &part_two)] {
        let put = s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/k?partNumber={part_number}&uploadId={upload_id}"),
            data.clone(),
        )
        .await;
        assert_eq!(put.status(), 200);
        let etag = put.headers()["etag"].to_str().unwrap().to_string();
        completed_parts.push_str(&format!(
            "<Part><PartNumber>{part_number}</PartNumber><ETag>{etag}</ETag></Part>"
        ));
    }
    let complete = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/k?uploadId={upload_id}"),
        format!("<CompleteMultipartUpload>{completed_parts}</CompleteMultipartUpload>")
            .into_bytes(),
    )
    .await;
    assert_eq!(complete.status(), 200);
    put_object(&base_url, bucket, "k", b"replacement").await;

    let listing = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    let multipart_version = listed_versions(&listing, "k")
        .into_iter()
        .find(|listed| !listed.is_latest)
        .unwrap()
        .version_id;

    for (part_number, expected) in [(1, &part_one), (2, &part_two)] {
        let part = s3_request(
            "GET",
            &format!(
                "{base_url}/{bucket}/k?partNumber={part_number}&versionId={multipart_version}"
            ),
            vec![],
        )
        .await;
        assert_eq!(part.status(), 206);
        assert_eq!(part.headers()["x-amz-version-id"], multipart_version);
        assert_eq!(part.bytes().await.unwrap().as_ref(), expected.as_slice());
    }
}

#[tokio::test]
async fn null_version_range_and_copy_read_the_null_version() {
    let server = start_server().await;
    let bucket = "ver-null-range";
    s3_request("PUT", &format!("{server}/{bucket}"), vec![]).await;
    put_object(&server, bucket, "obj", b"old bytes").await;
    set_versioning(&server, bucket, VERSIONING_ENABLED).await;
    let null_url = format!("{server}/{bucket}/obj?versionId=null");

    // Read once while the null is current, then again once a newer version has replaced it.
    for replaced in [false, true] {
        if replaced {
            put_object(&server, bucket, "obj", b"new bytes").await;
        }
        let range =
            s3_request_with_headers("GET", &null_url, vec![], vec![("range", "bytes=0-2")]).await;
        assert_eq!(range.status(), 206, "replaced: {replaced}");
        assert_eq!(&range.bytes().await.unwrap()[..], b"old");
    }

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{server}/{bucket}/restored"),
        vec![],
        vec![(
            "x-amz-copy-source",
            &format!("/{bucket}/obj?versionId=null"),
        )],
    )
    .await;
    assert_eq!(copy.status(), 200);
    let restored = s3_request("GET", &format!("{server}/{bucket}/restored"), vec![]).await;
    assert_eq!(&restored.bytes().await.unwrap()[..], b"old bytes");
}

/// Creates `key` with a single-part multipart upload in `bucket` and returns the complete response.
async fn complete_single_part_multipart_upload(
    base_url: &str,
    bucket: &str,
    key: &str,
) -> reqwest::Response {
    let create = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploads="),
        vec![],
    )
    .await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();
    let put = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/{key}?partNumber=1&uploadId={upload_id}"),
        b"multipart body".to_vec(),
    )
    .await;
    assert_eq!(put.status(), 200);
    let etag = put.headers()["etag"].to_str().unwrap().to_string();
    s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploadId={upload_id}"),
        format!(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part></CompleteMultipartUpload>"
        )
        .into_bytes(),
    )
    .await
}

#[tokio::test]
async fn test_complete_multipart_upload_returns_version_id_when_versioned() {
    let base_url = start_server().await;
    let bucket = "complete-version-header";
    create_versioned_bucket(&base_url, bucket).await;

    let complete = complete_single_part_multipart_upload(&base_url, bucket, "k").await;
    assert_eq!(complete.status(), 200);
    let version_header = complete.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();

    let listing = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    let listed = listed_versions(&listing, "k");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].version_id, version_header);
}

#[tokio::test]
async fn test_complete_multipart_upload_omits_version_id_when_unversioned_or_suspended() {
    let base_url = start_server().await;

    let unversioned = "complete-unversioned";
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{unversioned}"), vec![])
            .await
            .status(),
        200
    );
    let complete = complete_single_part_multipart_upload(&base_url, unversioned, "k").await;
    assert_eq!(complete.status(), 200);
    assert!(complete.headers().get("x-amz-version-id").is_none());

    let suspended = "complete-suspended";
    create_versioned_bucket(&base_url, suspended).await;
    set_versioning(&base_url, suspended, VERSIONING_SUSPENDED).await;
    let complete = complete_single_part_multipart_upload(&base_url, suspended, "k").await;
    assert_eq!(complete.status(), 200);
    assert!(complete.headers().get("x-amz-version-id").is_none());
}
