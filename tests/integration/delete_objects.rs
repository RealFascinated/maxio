use crate::common::*;

#[tokio::test]
async fn test_delete_objects_batch() {
    // mc uses POST /{bucket}?delete to delete objects (DeleteObjects API)
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/a.txt", base_url),
        b"aaa".to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/b.txt", base_url),
        b"bbb".to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/c.txt", base_url),
        b"ccc".to_vec(),
    )
    .await;

    // Batch delete a.txt and b.txt
    let delete_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Delete>
  <Object><Key>a.txt</Key></Object>
  <Object><Key>b.txt</Key></Object>
</Delete>"#;

    let resp = s3_request(
        "POST",
        &format!("{}/mybucket?delete", base_url),
        delete_xml.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<Deleted>"),
        "Response should contain Deleted elements"
    );
    assert!(body.contains("<Key>a.txt</Key>"));
    assert!(body.contains("<Key>b.txt</Key>"));

    // Verify a.txt and b.txt are gone
    let resp = s3_request("GET", &format!("{}/mybucket/a.txt", base_url), vec![]).await;
    assert_eq!(resp.status(), 404);
    let resp = s3_request("GET", &format!("{}/mybucket/b.txt", base_url), vec![]).await;
    assert_eq!(resp.status(), 404);

    // c.txt should still exist
    let resp = s3_request("GET", &format!("{}/mybucket/c.txt", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_delete_objects_requires_delete_query_param() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/keep.txt", base_url),
        b"keep".to_vec(),
    )
    .await;

    let delete_xml = r#"<Delete><Object><Key>keep.txt</Key></Object></Delete>"#;
    let resp = s3_request(
        "POST",
        &format!("{}/mybucket", base_url),
        delete_xml.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(resp.status(), 400);

    let get = s3_request("GET", &format!("{}/mybucket/keep.txt", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
}

#[tokio::test]
async fn test_delete_objects_batch_missing_bucket_returns_404() {
    let base_url = start_server().await;

    let delete_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Delete>
  <Object><Key>a.txt</Key></Object>
</Delete>"#;

    let resp = s3_request(
        "POST",
        &format!("{}/missing-bucket?delete", base_url),
        delete_xml.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(resp.status(), 404);
    let body = resp.text().await.unwrap();
    assert!(body.contains("NoSuchBucket"), "body: {}", body);
}

#[tokio::test]
async fn test_delete_objects_batch_with_version_id() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/ver-bucket", base_url), vec![]).await;
    s3_request(
        "PUT",
        &format!("{}/ver-bucket?versioning", base_url),
        br#"<?xml version="1.0" encoding="UTF-8"?>
<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Status>Enabled</Status>
</VersioningConfiguration>"#
            .to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{}/ver-bucket/obj.txt", base_url),
        b"v1".to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{}/ver-bucket/obj.txt", base_url),
        b"v2".to_vec(),
    )
    .await;

    let list_resp = s3_request("GET", &format!("{}/ver-bucket?versions", base_url), vec![]).await;
    let list_body = list_resp.text().await.unwrap();
    let old_vid = list_body
        .split("<VersionId>")
        .nth(2)
        .and_then(|s| s.split("</VersionId>").next())
        .expect("second version id");
    assert_ne!(old_vid, "null");

    let delete_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Delete>
  <Object><Key>obj.txt</Key><VersionId>{old_vid}</VersionId></Object>
</Delete>"#
    );
    let resp = s3_request(
        "POST",
        &format!("{}/ver-bucket?delete", base_url),
        delete_xml.into_bytes(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Deleted>"), "body: {}", body);
    assert!(
        !body.contains("<Error>"),
        "batch delete should not report errors: {}",
        body
    );

    let list_resp = s3_request("GET", &format!("{}/ver-bucket?versions", base_url), vec![]).await;
    let list_body = list_resp.text().await.unwrap();
    assert!(
        !list_body.contains(&format!("<VersionId>{old_vid}</VersionId>")),
        "old version should be gone: {}",
        list_body
    );
}

#[tokio::test]
async fn test_list_object_versions_pagination() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/page-bucket", base_url), vec![]).await;
    for key in ["a.txt", "b.txt", "c.txt"] {
        s3_request(
            "PUT",
            &format!("{}/page-bucket/{key}", base_url),
            b"x".to_vec(),
        )
        .await;
    }

    let resp = s3_request(
        "GET",
        &format!("{}/page-bucket?versions&max-keys=2", base_url),
        vec![],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<IsTruncated>true</IsTruncated>"), "{}", body);
    assert!(body.contains("<NextKeyMarker>"), "{}", body);

    let marker = body
        .split("<NextKeyMarker>")
        .nth(1)
        .and_then(|s| s.split("</NextKeyMarker>").next())
        .expect("next key marker");
    let resp = s3_request(
        "GET",
        &format!(
            "{}/page-bucket?versions&max-keys=2&key-marker={marker}",
            base_url
        ),
        vec![],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<IsTruncated>false</IsTruncated>"),
        "{}",
        body
    );
}

#[tokio::test]
async fn test_trailing_slash_bucket_routes() {
    // mc sends PUT /bucket/ (with trailing slash)
    let base_url = start_server().await;

    // Create with trailing slash
    let resp = s3_request("PUT", &format!("{}/mybucket/", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);

    // HEAD with trailing slash
    let resp = s3_request("HEAD", &format!("{}/mybucket/", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);

    // GET (list) with trailing slash
    let resp = s3_request(
        "GET",
        &format!("{}/mybucket/?list-type=2", base_url),
        vec![],
    )
    .await;
    assert_eq!(resp.status(), 200);

    // DELETE with trailing slash
    let resp = s3_request("DELETE", &format!("{}/mybucket/", base_url), vec![]).await;
    assert_eq!(resp.status(), 204);
}

#[tokio::test]
async fn test_delete_objects_unescapes_entity_refs_in_keys() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    s3_request("PUT", &format!("{}/mybucket/a", base_url), b"aaa".to_vec()).await;
    s3_request(
        "PUT",
        &format!("{}/mybucket/a%26b", base_url),
        b"aandb".to_vec(),
    )
    .await;

    let delete_xml = r#"<Delete><Object><Key>a&amp;b</Key></Object></Delete>"#;
    let resp = s3_request(
        "POST",
        &format!("{}/mybucket?delete", base_url),
        delete_xml.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Key>a&amp;b</Key>"), "body: {body}");

    let resp = s3_request("GET", &format!("{}/mybucket/a", base_url), vec![]).await;
    assert_eq!(resp.status(), 200, "key `a` must survive");
    let resp = s3_request("GET", &format!("{}/mybucket/a%26b", base_url), vec![]).await;
    assert_eq!(resp.status(), 404, "key `a&b` must be deleted");
}

#[tokio::test]
async fn test_delete_objects_untrimmed_keys_do_not_delete_neighbour() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    s3_request("PUT", &format!("{}/mybucket/a", base_url), b"aaa".to_vec()).await;

    let delete_xml =
        r#"<Delete><Object><Key> a</Key></Object><Object><Key>a </Key></Object></Delete>"#;
    let resp = s3_request(
        "POST",
        &format!("{}/mybucket?delete", base_url),
        delete_xml.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let resp = s3_request("GET", &format!("{}/mybucket/a", base_url), vec![]).await;
    assert_eq!(resp.status(), 200, "key `a` must survive");
}

#[tokio::test]
async fn test_delete_objects_batch_reports_a_null_delete_marker() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{base_url}/null-batch"), vec![]).await;
    s3_request(
        "PUT",
        &format!("{base_url}/null-batch?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{base_url}/null-batch?versioning"),
        b"<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{base_url}/null-batch/obj.txt"),
        b"v1".to_vec(),
    )
    .await;
    // A delete while suspended writes a null delete marker.
    s3_request("DELETE", &format!("{base_url}/null-batch/obj.txt"), vec![]).await;

    let body =
        br#"<Delete><Object><Key>obj.txt</Key><VersionId>null</VersionId></Object></Delete>"#;
    let response = s3_request(
        "POST",
        &format!("{base_url}/null-batch?delete"),
        body.to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let xml = response.text().await.unwrap();
    assert!(xml.contains("<DeleteMarker>true</DeleteMarker>"), "{xml}");
    assert!(
        xml.contains("<DeleteMarkerVersionId>null</DeleteMarkerVersionId>"),
        "{xml}"
    );
}

/// Creates an IAM user with one inline policy and returns its (access key, secret key).
async fn create_user_with_policy(base_url: &str, user: &str, policy: &str) -> (String, String) {
    assert_eq!(
        iam_action(base_url, &[("Action", "CreateUser"), ("UserName", user)])
            .await
            .status(),
        200
    );
    let key_resp = iam_action(
        base_url,
        &[("Action", "CreateAccessKey"), ("UserName", user)],
    )
    .await;
    let key_body = key_resp.text().await.unwrap();
    let access_key = extract_xml_tag(&key_body, "AccessKeyId").unwrap();
    let secret_key = extract_xml_tag(&key_body, "SecretAccessKey").unwrap();
    assert_eq!(
        iam_action(
            base_url,
            &[
                ("Action", "PutUserPolicy"),
                ("UserName", user),
                ("PolicyName", "delete-objects"),
                ("PolicyDocument", policy),
            ],
        )
        .await
        .status(),
        200
    );
    (access_key, secret_key)
}

fn delete_body(keys: &[&str], quiet: bool) -> String {
    let objects: String = keys
        .iter()
        .map(|key| format!("<Object><Key>{key}</Key></Object>"))
        .collect();
    let quiet_xml = if quiet { "<Quiet>true</Quiet>" } else { "" };
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Delete>{quiet_xml}{objects}</Delete>"#)
}

async fn put_bucket_objects(base_url: &str, bucket: &str, keys: &[&str]) {
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    for key in keys {
        assert_eq!(
            s3_request(
                "PUT",
                &format!("{base_url}/{bucket}/{key}"),
                b"data".to_vec()
            )
            .await
            .status(),
            200
        );
    }
}

async fn object_exists(base_url: &str, bucket: &str, key: &str) -> bool {
    s3_request("HEAD", &format!("{base_url}/{bucket}/{key}"), vec![])
        .await
        .status()
        == 200
}

#[tokio::test]
async fn test_delete_objects_explicit_deny_keeps_denied_key() {
    let base_url = start_server().await;
    let bucket = "carve-bucket";
    put_bucket_objects(&base_url, bucket, &["a.txt", "secret/key.txt", "b.txt"]).await;

    let policy = format!(
        r#"{{"Version":"2012-10-17","Statement":[
            {{"Effect":"Allow","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/*"}},
            {{"Effect":"Deny","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/secret/*"}}]}}"#
    );
    let (access_key, secret_key) = create_user_with_policy(&base_url, "carver", &policy).await;

    let response = s3_request_as(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_body(&["a.txt", "secret/key.txt", "b.txt"], false).into_bytes(),
        &access_key,
        &secret_key,
    )
    .await;
    assert_eq!(response.status(), 200);
    let xml = response.text().await.unwrap();
    assert!(
        xml.contains("<Error><Key>secret/key.txt</Key><Code>AccessDenied</Code>"),
        "{xml}"
    );
    assert!(xml.contains("<Deleted><Key>a.txt</Key>"), "{xml}");
    assert!(xml.contains("<Deleted><Key>b.txt</Key>"), "{xml}");

    assert!(!object_exists(&base_url, bucket, "a.txt").await);
    assert!(!object_exists(&base_url, bucket, "b.txt").await);
    assert!(object_exists(&base_url, bucket, "secret/key.txt").await);
}

#[tokio::test]
async fn test_delete_objects_allow_on_prefix_only_denies_outside_prefix() {
    let base_url = start_server().await;
    let bucket = "prefix-bucket";
    put_bucket_objects(&base_url, bucket, &["logs/a.txt", "outside.txt"]).await;

    let policy = format!(
        r#"{{"Version":"2012-10-17","Statement":[
            {{"Effect":"Allow","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/logs/*"}}]}}"#
    );
    let (access_key, secret_key) = create_user_with_policy(&base_url, "logger", &policy).await;

    let response = s3_request_as(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_body(&["logs/a.txt", "outside.txt"], false).into_bytes(),
        &access_key,
        &secret_key,
    )
    .await;
    assert_eq!(response.status(), 200);
    let xml = response.text().await.unwrap();
    assert!(xml.contains("<Deleted><Key>logs/a.txt</Key>"), "{xml}");
    assert!(
        xml.contains("<Error><Key>outside.txt</Key><Code>AccessDenied</Code>"),
        "{xml}"
    );

    assert!(!object_exists(&base_url, bucket, "logs/a.txt").await);
    assert!(object_exists(&base_url, bucket, "outside.txt").await);
}

#[tokio::test]
async fn test_delete_objects_quiet_returns_only_errors() {
    let base_url = start_server().await;
    let bucket = "quiet-bucket";
    put_bucket_objects(&base_url, bucket, &["logs/a.txt", "outside.txt"]).await;

    let policy = format!(
        r#"{{"Version":"2012-10-17","Statement":[
            {{"Effect":"Allow","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/logs/*"}}]}}"#
    );
    let (access_key, secret_key) = create_user_with_policy(&base_url, "quiet-user", &policy).await;

    let response = s3_request_as(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_body(&["logs/a.txt", "outside.txt"], true).into_bytes(),
        &access_key,
        &secret_key,
    )
    .await;
    assert_eq!(response.status(), 200);
    let xml = response.text().await.unwrap();
    assert!(!xml.contains("<Deleted>"), "{xml}");
    assert!(
        xml.contains("<Error><Key>outside.txt</Key><Code>AccessDenied</Code>"),
        "{xml}"
    );
    assert!(!object_exists(&base_url, bucket, "logs/a.txt").await);
}

#[tokio::test]
async fn test_delete_objects_root_ignores_bucket_deny() {
    let base_url = start_server().await;
    let bucket = "root-bucket";
    put_bucket_objects(&base_url, bucket, &["a.txt", "secret/key.txt"]).await;

    let policy = format!(
        r#"{{"Version":"2012-10-17","Statement":[
            {{"Effect":"Deny","Principal":"*","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/*"}}]}}"#
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}?policy"),
            policy.into_bytes()
        )
        .await
        .status(),
        204
    );

    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}?delete"),
        delete_body(&["a.txt", "secret/key.txt"], false).into_bytes(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let xml = response.text().await.unwrap();
    assert!(!xml.contains("<Error>"), "{xml}");
    assert!(!object_exists(&base_url, bucket, "a.txt").await);
    assert!(!object_exists(&base_url, bucket, "secret/key.txt").await);
}

#[tokio::test]
async fn test_delete_objects_anonymous_refused_like_single_delete() {
    let base_url = start_server().await;
    let bucket = "anon-bucket";
    put_bucket_objects(&base_url, bucket, &["open/a.txt", "closed.txt"]).await;

    let policy = format!(
        r#"{{"Version":"2012-10-17","Statement":[
            {{"Effect":"Allow","Principal":"*","Action":"s3:DeleteObject","Resource":"arn:aws:s3:::{bucket}/open/*"}}]}}"#
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}?policy"),
            policy.into_bytes()
        )
        .await
        .status(),
        204
    );

    // The auth middleware refuses anonymous non-GET requests before the handler, so the batch
    // route is refused exactly as single DELETE is.
    let single = client()
        .delete(format!("{base_url}/{bucket}/open/a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(single.status(), 403);

    let batch = client()
        .post(format!("{base_url}/{bucket}?delete"))
        .body(delete_body(&["open/a.txt", "closed.txt"], false))
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 403);

    assert!(object_exists(&base_url, bucket, "open/a.txt").await);
    assert!(object_exists(&base_url, bucket, "closed.txt").await);
}
