use crate::common::*;

#[tokio::test]
async fn test_get_object_conditional_headers() {
    let base_url = start_server().await;
    let bucket = "cond-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{}/{bucket}/cond.txt", base_url),
            b"conditional test".to_vec(),
        )
        .await
        .status(),
        200
    );

    let head = s3_request("HEAD", &format!("{}/{bucket}/cond.txt", base_url), vec![]).await;
    assert_eq!(head.status(), 200);
    let etag = head
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let ok = s3_request_with_headers(
        "GET",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-match", &etag)],
    )
    .await;
    assert_eq!(ok.status(), 200);

    let bad_match = s3_request_with_headers(
        "GET",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(bad_match.status(), 412);

    let not_modified = s3_request_with_headers(
        "GET",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-none-match", &etag)],
    )
    .await;
    assert_eq!(not_modified.status(), 304);

    let ok_none = s3_request_with_headers(
        "GET",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-none-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(ok_none.status(), 200);

    let head_ok = s3_request_with_headers(
        "HEAD",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-match", &etag)],
    )
    .await;
    assert_eq!(head_ok.status(), 200);

    let head_fail = s3_request_with_headers(
        "HEAD",
        &format!("{}/{bucket}/cond.txt", base_url),
        vec![],
        vec![("if-match", "\"bad\"")],
    )
    .await;
    assert_eq!(head_fail.status(), 412);
}

/// Enables versioning on a new bucket.
async fn create_versioned_bucket(base_url: &str, bucket: &str) {
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let configuration = br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#;
    let response = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        configuration.to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
}

fn header_value(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Deletes the flat payload of `key` and every version payload beside it, as if the data dir lost them.
fn remove_all_payloads(server: &ServerHandle, bucket: &str, key: &str) {
    let bucket_dir = std::path::Path::new(server.data_dir())
        .join("buckets")
        .join(bucket);
    std::fs::remove_file(bucket_dir.join(key)).unwrap();
    // Only versioned buckets have a `.versions` directory.
    if let Ok(entries) = std::fs::read_dir(bucket_dir.join(".versions").join(key)) {
        for entry in entries {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
    }
}

#[tokio::test]
async fn conditional_full_get_304_skips_missing_payload() {
    let server = start_server().await;
    let bucket = "cond-304-no-payload";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let put = s3_request(
        "PUT",
        &format!("{server}/{bucket}/obj.txt"),
        b"payload".to_vec(),
    )
    .await;
    let etag = header_value(&put, "etag");
    remove_all_payloads(&server, bucket, "obj.txt");

    let not_modified = s3_request_with_headers(
        "GET",
        &format!("{server}/{bucket}/obj.txt"),
        vec![],
        vec![("if-none-match", &etag)],
    )
    .await;
    assert_eq!(not_modified.status(), 304);
}

#[tokio::test]
async fn conditional_full_get_412_skips_missing_payload() {
    let server = start_server().await;
    let bucket = "cond-412-no-payload";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{server}/{bucket}/obj.txt"),
            b"payload".to_vec()
        )
        .await
        .status(),
        200
    );
    remove_all_payloads(&server, bucket, "obj.txt");

    let precondition_failed = s3_request_with_headers(
        "GET",
        &format!("{server}/{bucket}/obj.txt"),
        vec![],
        vec![("if-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(precondition_failed.status(), 412);
}

#[tokio::test]
async fn conditional_full_get_non_matching_returns_body_and_headers() {
    let server = start_server().await;
    let bucket = "cond-200-body";
    assert_eq!(
        s3_request("PUT", &format!("{server}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let put = s3_request(
        "PUT",
        &format!("{server}/{bucket}/obj.txt"),
        b"payload".to_vec(),
    )
    .await;
    let etag = header_value(&put, "etag");

    let response = s3_request_with_headers(
        "GET",
        &format!("{server}/{bucket}/obj.txt"),
        vec![],
        vec![("if-none-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(header_value(&response, "etag"), etag);
    assert_eq!(&response.bytes().await.unwrap()[..], b"payload");
}

#[tokio::test]
async fn conditional_versioned_get_304_skips_missing_payload() {
    let server = start_server().await;
    let bucket = "cond-versioned-304";
    create_versioned_bucket(&server, bucket).await;
    let put = s3_request(
        "PUT",
        &format!("{server}/{bucket}/obj.txt"),
        b"first".to_vec(),
    )
    .await;
    let etag = header_value(&put, "etag");
    let version_id = header_value(&put, "x-amz-version-id");
    // Overwriting makes the first version noncurrent, so its payload is read from `.versions`.
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{server}/{bucket}/obj.txt"),
            b"second".to_vec()
        )
        .await
        .status(),
        200
    );
    remove_all_payloads(&server, bucket, "obj.txt");

    let not_modified = s3_request_with_headers(
        "GET",
        &format!("{server}/{bucket}/obj.txt?versionId={version_id}"),
        vec![],
        vec![("if-none-match", &etag)],
    )
    .await;
    assert_eq!(not_modified.status(), 304);
}

#[tokio::test]
async fn conditional_versioned_get_non_matching_returns_version_body_and_headers() {
    let server = start_server().await;
    let bucket = "cond-versioned-200";
    create_versioned_bucket(&server, bucket).await;
    let put = s3_request(
        "PUT",
        &format!("{server}/{bucket}/obj.txt"),
        b"first".to_vec(),
    )
    .await;
    let etag = header_value(&put, "etag");
    let version_id = header_value(&put, "x-amz-version-id");
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{server}/{bucket}/obj.txt"),
            b"second".to_vec()
        )
        .await
        .status(),
        200
    );

    let response = s3_request_with_headers(
        "GET",
        &format!("{server}/{bucket}/obj.txt?versionId={version_id}"),
        vec![],
        vec![("if-none-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(header_value(&response, "etag"), etag);
    assert_eq!(header_value(&response, "x-amz-version-id"), version_id);
    assert_eq!(&response.bytes().await.unwrap()[..], b"first");
}
