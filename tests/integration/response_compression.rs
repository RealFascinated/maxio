use crate::common::*;

/// Client that never negotiates or decodes content codings, so tests see the wire bytes.
fn raw_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .build()
        .unwrap()
}

/// Client that decodes gzip and brotli bodies, so compressed payloads can be compared with plain ones.
fn decoding_client() -> reqwest::Client {
    reqwest::Client::builder()
        .gzip(true)
        .brotli(true)
        .build()
        .unwrap()
}

#[tokio::test]
async fn test_ui_assets_are_compressed_for_gzip_and_brotli() {
    let base_url = start_server().await;
    let url = format!("{base_url}/ui/");

    let plain = raw_client().get(&url).send().await.unwrap();
    assert_eq!(plain.status(), 200);
    assert!(plain.headers().get("content-encoding").is_none());
    let plain_body = plain.bytes().await.unwrap();

    for encoding in ["gzip", "br"] {
        let response = raw_client()
            .get(&url)
            .header("accept-encoding", encoding)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers().get("content-encoding").unwrap(),
            encoding
        );
        assert!(
            response
                .headers()
                .get("vary")
                .unwrap()
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("accept-encoding")
        );
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "no-store, must-revalidate"
        );
        assert!(response.headers().get("etag").is_some());

        let decoded = decoding_client()
            .get(&url)
            .header("accept-encoding", encoding)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(decoded, plain_body);
    }
}

#[tokio::test]
async fn test_console_object_listing_is_compressed() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;
    let bucket = "compressed-listing-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    for index in 0..50 {
        assert_eq!(
            s3_request(
                "PUT",
                &format!("{base_url}/{bucket}/listed-{index:03}.txt"),
                b"x".to_vec(),
            )
            .await
            .status(),
            200
        );
    }

    let url = format!("{base_url}/api/buckets/{bucket}/objects?prefix=");
    let response = raw_client()
        .get(&url)
        .header("cookie", format!("maxio_session={session}"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("content-encoding").unwrap(), "gzip");

    let body: serde_json::Value = decoding_client()
        .get(&url)
        .header("cookie", format!("maxio_session={session}"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["files"].as_array().unwrap().len(), 50);
}

#[tokio::test]
async fn test_console_download_is_not_compressed() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;
    let bucket = "uncompressed-download-bucket";
    let key = "download.txt";
    let content = "abcdefghij".repeat(100).into_bytes();

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}"),
            content.clone()
        )
        .await
        .status(),
        200
    );

    let response = raw_client()
        .get(format!(
            "{base_url}/api/buckets/{bucket}/objects/{key}?download=1"
        ))
        .header("cookie", format!("maxio_session={session}"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("content-encoding").is_none());
    assert!(response.headers().get("content-disposition").is_some());
    assert_eq!(response.bytes().await.unwrap().as_ref(), content.as_slice());
}

#[tokio::test]
async fn test_s3_get_is_not_compressed() {
    let base_url = start_server().await;
    let bucket = "uncompressed-s3-get-bucket";
    let key = "s3-get.txt";
    let content = "abcdefghij".repeat(100).into_bytes();

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}"),
            content.clone()
        )
        .await
        .status(),
        200
    );

    let response = s3_request_with_headers(
        "GET",
        &format!("{base_url}/{bucket}/{key}"),
        vec![],
        vec![("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("content-encoding").is_none());
    assert_eq!(response.bytes().await.unwrap().as_ref(), content.as_slice());
}

#[tokio::test]
async fn test_s3_range_get_is_not_compressed() {
    let base_url = start_server().await;
    let bucket = "uncompressed-s3-range-bucket";
    let key = "s3-range.txt";
    let content = "abcdefghij".repeat(100).into_bytes();

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}"),
            content.clone()
        )
        .await
        .status(),
        200
    );

    let response = s3_request_with_headers(
        "GET",
        &format!("{base_url}/{bucket}/{key}"),
        vec![],
        vec![("accept-encoding", "gzip"), ("range", "bytes=0-9")],
    )
    .await;
    assert_eq!(response.status(), 206);
    assert!(response.headers().get("content-encoding").is_none());
    assert_eq!(response.bytes().await.unwrap().as_ref(), &content[..10]);
}

#[tokio::test]
async fn test_ui_asset_with_only_unsupported_encoding_is_served_plain() {
    let base_url = start_server().await;

    let response = raw_client()
        .get(format!("{base_url}/ui/"))
        .header("accept-encoding", "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("content-encoding").is_none());
}
