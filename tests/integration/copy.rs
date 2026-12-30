use crate::common::*;

#[tokio::test]
async fn test_copy_object_basic() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;

    // Upload source object
    s3_request(
        "PUT",
        &format!("{}/mybucket/src.txt", base_url),
        b"copy me".to_vec(),
    )
    .await;

    // Copy to new key in same bucket
    let resp = s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/dst.txt", base_url),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/src.txt")],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<CopyObjectResult"));
    assert!(body.contains("<ETag>"));
    assert!(body.contains("<LastModified>"));

    // Verify destination content matches source
    let resp = s3_request("GET", &format!("{}/mybucket/dst.txt", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);
    let content = resp.bytes().await.unwrap();
    assert_eq!(content.as_ref(), b"copy me");
}

#[tokio::test]
async fn test_copy_object_cross_bucket() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/src-bucket", base_url), vec![]).await;
    s3_request("PUT", &format!("{}/dst-bucket", base_url), vec![]).await;

    s3_request(
        "PUT",
        &format!("{}/src-bucket/file.txt", base_url),
        b"cross bucket".to_vec(),
    )
    .await;

    let resp = s3_request_with_headers(
        "PUT",
        &format!("{}/dst-bucket/file.txt", base_url),
        vec![],
        vec![("x-amz-copy-source", "/src-bucket/file.txt")],
    )
    .await;
    assert_eq!(resp.status(), 200);

    let resp = s3_request("GET", &format!("{}/dst-bucket/file.txt", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"cross bucket");
}

#[tokio::test]
async fn test_copy_object_metadata_copy() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;

    // Upload with specific content-type
    s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/src.txt", base_url),
        b"hello".to_vec(),
        vec![("content-type", "text/plain")],
    )
    .await;

    // Copy with default COPY directive
    s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/dst.txt", base_url),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/src.txt")],
    )
    .await;

    // HEAD destination — content-type should be preserved
    let resp = s3_request("HEAD", &format!("{}/mybucket/dst.txt", base_url), vec![]).await;
    assert_eq!(
        resp.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "text/plain"
    );
}

#[tokio::test]
async fn test_copy_object_metadata_replace() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;

    s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/src.txt", base_url),
        b"hello".to_vec(),
        vec![("content-type", "text/plain")],
    )
    .await;

    // Copy with REPLACE directive and new content-type
    s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/dst.txt", base_url),
        vec![],
        vec![
            ("x-amz-copy-source", "/mybucket/src.txt"),
            ("x-amz-metadata-directive", "REPLACE"),
            ("content-type", "application/json"),
        ],
    )
    .await;

    let resp = s3_request("HEAD", &format!("{}/mybucket/dst.txt", base_url), vec![]).await;
    assert_eq!(
        resp.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "application/json"
    );
}

#[tokio::test]
async fn test_copy_object_source_not_found() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;

    let resp = s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/dst.txt", base_url),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/nonexistent.txt")],
    )
    .await;
    assert_eq!(resp.status(), 404);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Code>NoSuchKey</Code>"));
}

#[tokio::test]
async fn test_copy_object_no_leading_slash() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/src.txt", base_url),
        b"no slash".to_vec(),
    )
    .await;

    // Copy source without leading slash
    let resp = s3_request_with_headers(
        "PUT",
        &format!("{}/mybucket/dst.txt", base_url),
        vec![],
        vec![("x-amz-copy-source", "mybucket/src.txt")],
    )
    .await;
    assert_eq!(resp.status(), 200);

    let resp = s3_request("GET", &format!("{}/mybucket/dst.txt", base_url), vec![]).await;
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"no slash");
}

#[tokio::test]
async fn test_copy_object_from_old_version_restores_it() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request(
        "PUT",
        &format!("{base_url}/mybucket?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    let old_put = s3_request(
        "PUT",
        &format!("{base_url}/mybucket/k"),
        b"old bytes".to_vec(),
    )
    .await;
    let old_version = old_put.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();
    s3_request(
        "PUT",
        &format!("{base_url}/mybucket/k"),
        b"new bytes".to_vec(),
    )
    .await;

    let copy_source = format!("/mybucket/k?versionId={old_version}");
    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/k"),
        vec![],
        vec![("x-amz-copy-source", copy_source.as_str())],
    )
    .await;
    assert_eq!(copy.status(), 200);
    assert_eq!(copy.headers()["x-amz-copy-source-version-id"], old_version);

    let restored = s3_request("GET", &format!("{base_url}/mybucket/k"), vec![]).await;
    assert_eq!(restored.bytes().await.unwrap().as_ref(), b"old bytes");
}

#[tokio::test]
async fn test_copy_object_unknown_version_is_no_such_version() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request("PUT", &format!("{base_url}/mybucket/k"), b"data".to_vec()).await;

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/k?versionId=does-not-exist")],
    )
    .await;
    assert_eq!(copy.status(), 404);
    assert!(copy.text().await.unwrap().contains("NoSuchVersion"));
}

#[tokio::test]
async fn test_copy_object_empty_version_id_is_invalid_argument() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request("PUT", &format!("{base_url}/mybucket/k"), b"data".to_vec()).await;

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/k?versionId=")],
    )
    .await;
    assert_eq!(copy.status(), 400);
    assert!(copy.text().await.unwrap().contains("InvalidArgument"));
}

#[tokio::test]
async fn test_copy_object_key_containing_encoded_version_marker_copies_that_key() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request(
        "PUT",
        &format!("{base_url}/mybucket/a%3FversionId%3Dx"),
        b"literal key".to_vec(),
    )
    .await;

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/a%3FversionId%3Dx")],
    )
    .await;
    assert_eq!(copy.status(), 200);

    let copied = s3_request("GET", &format!("{base_url}/mybucket/dst.txt"), vec![]).await;
    assert_eq!(copied.bytes().await.unwrap().as_ref(), b"literal key");
}

/// Reads the tag set of `key` as the XML body of `GET ?tagging`.
async fn get_tagging_body(base_url: &str, key: &str) -> String {
    let resp = s3_request("GET", &format!("{base_url}/{key}?tagging"), vec![]).await;
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap()
}

#[tokio::test]
async fn test_copy_object_keeps_source_tags_and_self_copy_works() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/src.txt"),
        b"tagged".to_vec(),
        vec![("x-amz-tagging", "env=prod&team=platform")],
    )
    .await;

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/src.txt")],
    )
    .await;
    assert_eq!(copy.status(), 200);
    let body = get_tagging_body(&base_url, "mybucket/dst.txt").await;
    assert!(body.contains("<Key>env</Key><Value>prod</Value>"));
    assert!(body.contains("<Key>team</Key><Value>platform</Value>"));

    let self_copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/src.txt"),
        vec![],
        vec![("x-amz-copy-source", "/mybucket/src.txt")],
    )
    .await;
    assert_eq!(self_copy.status(), 200);
    let body = get_tagging_body(&base_url, "mybucket/src.txt").await;
    assert!(body.contains("<Key>env</Key><Value>prod</Value>"));
    assert!(body.contains("<Key>team</Key><Value>platform</Value>"));
}

#[tokio::test]
async fn test_copy_object_tagging_directive_replace_uses_request_tags() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/src.txt"),
        b"tagged".to_vec(),
        vec![("x-amz-tagging", "env=prod&team=platform")],
    )
    .await;

    let replaced = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/replaced.txt"),
        vec![],
        vec![
            ("x-amz-copy-source", "/mybucket/src.txt"),
            ("x-amz-tagging-directive", "REPLACE"),
            ("x-amz-tagging", "env=staging"),
        ],
    )
    .await;
    assert_eq!(replaced.status(), 200);
    let body = get_tagging_body(&base_url, "mybucket/replaced.txt").await;
    assert!(body.contains("<Key>env</Key><Value>staging</Value>"));
    assert!(!body.contains("team"));

    let untagged = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/untagged.txt"),
        vec![],
        vec![
            ("x-amz-copy-source", "/mybucket/src.txt"),
            ("x-amz-tagging-directive", "REPLACE"),
        ],
    )
    .await;
    assert_eq!(untagged.status(), 200);
    let body = get_tagging_body(&base_url, "mybucket/untagged.txt").await;
    assert!(!body.contains("<Key>"));
}

#[tokio::test]
async fn test_copy_object_unknown_tagging_directive_is_invalid_argument() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request(
        "PUT",
        &format!("{base_url}/mybucket/src.txt"),
        b"src".to_vec(),
    )
    .await;

    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![
            ("x-amz-copy-source", "/mybucket/src.txt"),
            ("x-amz-tagging-directive", "MERGE"),
        ],
    )
    .await;
    assert_eq!(copy.status(), 400);
    assert!(copy.text().await.unwrap().contains("InvalidArgument"));
}

#[tokio::test]
async fn test_copy_object_from_old_version_copies_that_versions_tags() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/mybucket"), vec![]).await;
    s3_request(
        "PUT",
        &format!("{base_url}/mybucket?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    let old_put = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/k"),
        b"old bytes".to_vec(),
        vec![("x-amz-tagging", "env=old")],
    )
    .await;
    let old_version = old_put.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();
    s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/k"),
        b"new bytes".to_vec(),
        vec![("x-amz-tagging", "env=new")],
    )
    .await;

    let copy_source = format!("/mybucket/k?versionId={old_version}");
    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/mybucket/dst.txt"),
        vec![],
        vec![("x-amz-copy-source", copy_source.as_str())],
    )
    .await;
    assert_eq!(copy.status(), 200);
    let body = get_tagging_body(&base_url, "mybucket/dst.txt").await;
    assert!(body.contains("<Key>env</Key><Value>old</Value>"));
    assert!(!body.contains("new"));
}
