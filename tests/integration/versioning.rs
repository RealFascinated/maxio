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

async fn enable_compression(base_url: &str, bucket: &str) {
    let session = console_login(base_url).await;
    let set = client()
        .put(format!("{base_url}/api/buckets/{bucket}/compression"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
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
    assert!(delete.headers().get("x-amz-delete-marker").is_none());
    assert_visible(&base_url, bucket, "obj", None, None).await;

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
