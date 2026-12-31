use crate::common::*;

#[tokio::test]
async fn test_bucket_acl_canned_public_read_roundtrip() {
    let base_url = start_server().await;
    let bucket = "acl-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let put_acl = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}?acl", base_url),
        vec![],
        vec![("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(put_acl.status(), 200);

    let get_acl = s3_request("GET", &format!("{}/{bucket}?acl", base_url), vec![]).await;
    assert_eq!(get_acl.status(), 200);
    let body = get_acl.text().await.unwrap();
    assert!(body.contains("AllUsers"));
    assert!(body.contains("READ"));
}

#[tokio::test]
async fn test_object_acl_get_after_put() {
    let base_url = start_server().await;
    let bucket = "obj-acl-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{}/{bucket}/file.txt", base_url),
            b"data".to_vec(),
        )
        .await
        .status(),
        200
    );

    let put_private = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/file.txt?acl", base_url),
        vec![],
        vec![("x-amz-acl", "private")],
    )
    .await;
    assert_eq!(put_private.status(), 200);

    let put_acl = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/file.txt?acl", base_url),
        vec![],
        vec![("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(put_acl.status(), 200);

    let get_acl = s3_request(
        "GET",
        &format!("{}/{bucket}/file.txt?acl", base_url),
        vec![],
    )
    .await;
    assert_eq!(get_acl.status(), 200);
    let body = get_acl.text().await.unwrap();
    assert!(body.contains("Owner"));
    assert!(body.contains("AllUsers"));
}

#[tokio::test]
async fn test_public_read_acl_allows_anonymous_get() {
    let base_url = start_server().await;
    let bucket = "acl-anon-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    assert_eq!(
        s3_request_with_headers(
            "PUT",
            &format!("{}/{bucket}?acl", base_url),
            vec![],
            vec![("x-amz-acl", "public-read")],
        )
        .await
        .status(),
        200
    );

    assert_eq!(
        s3_request(
            "PUT",
            &format!("{}/{bucket}/open.txt", base_url),
            b"acl public data".to_vec(),
        )
        .await
        .status(),
        200
    );

    let anon = client()
        .get(format!("{}/{bucket}/open.txt", base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), 200);
    assert_eq!(&anon.bytes().await.unwrap()[..], b"acl public data");
}

#[tokio::test]
async fn test_create_bucket_with_canned_acl_stores_it() {
    let base_url = start_server().await;
    let bucket = "acl-create-public";

    let create = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}"),
        vec![],
        vec![("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(create.status(), 200);

    let body = s3_request("GET", &format!("{base_url}/{bucket}?acl"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(body.contains("AllUsers"), "{body}");
}

#[tokio::test]
async fn test_root_object_acl_bucket_owner_grant_uses_real_owner() {
    let base_url = start_server().await;
    let bucket = "acl-owner-grant";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), b"data".to_vec()).await;

    let put_acl = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}/k?acl"),
        vec![],
        vec![("x-amz-acl", "bucket-owner-read")],
    )
    .await;
    assert_eq!(put_acl.status(), 200);

    let body = s3_request("GET", &format!("{base_url}/{bucket}/k?acl"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(
        !body.contains("<ID/>") && !body.contains("<ID></ID>"),
        "{body}"
    );
    let read_grant = format!(
        "<Grantee xsi:type=\"CanonicalUser\"><ID>{}</ID><DisplayName>{}</DisplayName></Grantee><Permission>READ</Permission>",
        maxio::iam::ROOT_CANONICAL_ID,
        maxio::iam::ROOT_DISPLAY_NAME,
    );
    assert!(body.contains(&read_grant), "{body}");
}
