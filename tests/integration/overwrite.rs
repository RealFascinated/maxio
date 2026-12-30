use maxio::storage::ChecksumAlgorithm;
use maxio::storage::checksum::ChecksumHasher;

use crate::common::*;

/// Starts a server over an existing database and data dir. Each call builds fresh caches,
/// so a request to the returned URL behaves like a request after a restart.
async fn start_server_on(database_url: &str, data_dir: &str) -> String {
    let storage = create_storage(data_dir, database_url).await;
    let config = test_config(data_dir.to_string(), database_url.to_string(), "");
    let state = test_app_state(storage, std::sync::Arc::new(config)).await;
    let app = maxio::server::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn test_overwrite_without_checksum_clears_old_checksum() {
    let (_postgres, database_url) = start_postgres().await;
    let data_dir = tempfile::TempDir::new().unwrap();
    let data_dir_path = data_dir.path().to_str().unwrap();
    let bucket = "overwrite-checksum";
    let key = format!("{bucket}/obj.txt");

    let base = start_server_on(&database_url, data_dir_path).await;
    assert_eq!(
        s3_request("PUT", &format!("{base}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let mut hasher = ChecksumHasher::new(ChecksumAlgorithm::CRC32);
    hasher.update(b"first");
    let crc32 = hasher.finalize_base64();
    let first = s3_request_with_headers(
        "PUT",
        &format!("{base}/{key}"),
        b"first".to_vec(),
        vec![("x-amz-checksum-crc32", &crc32)],
    )
    .await;
    assert_eq!(first.status(), 200);

    // Control: the checksum is stored and visible to a cold server.
    let cold = start_server_on(&database_url, data_dir_path).await;
    let before = s3_request("GET", &format!("{cold}/{key}"), vec![]).await;
    assert_eq!(
        before.headers().get("x-amz-checksum-crc32").unwrap(),
        crc32.as_str()
    );

    let overwrite = s3_request("PUT", &format!("{cold}/{key}"), b"second".to_vec()).await;
    assert_eq!(overwrite.status(), 200);

    let restarted = start_server_on(&database_url, data_dir_path).await;
    let after = s3_request("GET", &format!("{restarted}/{key}"), vec![]).await;
    assert_eq!(after.status(), 200);
    assert!(after.headers().get("x-amz-checksum-crc32").is_none());
}

#[tokio::test]
async fn test_overwrite_without_tags_clears_old_tags() {
    let (_postgres, database_url) = start_postgres().await;
    let data_dir = tempfile::TempDir::new().unwrap();
    let data_dir_path = data_dir.path().to_str().unwrap();
    let bucket = "overwrite-tags";
    let key = format!("{bucket}/obj.txt");

    let base = start_server_on(&database_url, data_dir_path).await;
    assert_eq!(
        s3_request("PUT", &format!("{base}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let first = s3_request_with_headers(
        "PUT",
        &format!("{base}/{key}"),
        b"first".to_vec(),
        vec![("x-amz-tagging", "env=prod")],
    )
    .await;
    assert_eq!(first.status(), 200);

    // Control: the tag is stored and visible to a cold server.
    let cold = start_server_on(&database_url, data_dir_path).await;
    let before = s3_request("GET", &format!("{cold}/{key}?tagging"), vec![]).await;
    assert!(before.text().await.unwrap().contains("<Key>env</Key>"));

    let overwrite = s3_request("PUT", &format!("{cold}/{key}"), b"second".to_vec()).await;
    assert_eq!(overwrite.status(), 200);

    let restarted = start_server_on(&database_url, data_dir_path).await;
    let after = s3_request("GET", &format!("{restarted}/{key}?tagging"), vec![]).await;
    assert_eq!(after.status(), 200);
    assert!(!after.text().await.unwrap().contains("<Key>env</Key>"));
}

#[tokio::test]
async fn test_overwrite_without_acl_drops_public_read() {
    let (_postgres, database_url) = start_postgres().await;
    let data_dir = tempfile::TempDir::new().unwrap();
    let data_dir_path = data_dir.path().to_str().unwrap();
    let bucket = "overwrite-acl";
    let key = format!("{bucket}/obj.txt");

    let base = start_server_on(&database_url, data_dir_path).await;
    assert_eq!(
        s3_request("PUT", &format!("{base}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let first = s3_request_with_headers(
        "PUT",
        &format!("{base}/{key}"),
        b"first".to_vec(),
        vec![("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(first.status(), 200);

    // Control: the AllUsers grant is stored and visible to a cold server.
    let cold = start_server_on(&database_url, data_dir_path).await;
    let before = s3_request("GET", &format!("{cold}/{key}?acl"), vec![]).await;
    assert!(before.text().await.unwrap().contains("AllUsers"));

    let overwrite = s3_request("PUT", &format!("{cold}/{key}"), b"second".to_vec()).await;
    assert_eq!(overwrite.status(), 200);

    let restarted = start_server_on(&database_url, data_dir_path).await;
    let after = s3_request("GET", &format!("{restarted}/{key}?acl"), vec![]).await;
    assert_eq!(after.status(), 200);
    assert!(!after.text().await.unwrap().contains("AllUsers"));
}

/// Checksum-only PUTs to one key run through the upsert batcher, which may coalesce them. Whichever
/// write lands last, the stored checksum must describe the stored body.
#[tokio::test]
async fn test_concurrent_checksum_puts_store_checksum_of_stored_body() {
    let (_postgres, database_url) = start_postgres().await;
    let data_dir = tempfile::TempDir::new().unwrap();
    let data_dir_path = data_dir.path().to_str().unwrap();
    let bucket = "concurrent-checksum";
    let key = format!("{bucket}/obj.txt");

    let base = start_server_on(&database_url, data_dir_path).await;
    assert_eq!(
        s3_request("PUT", &format!("{base}/{bucket}"), vec![])
            .await
            .status(),
        200
    );

    let writes: Vec<_> = (0..50)
        .map(|index| {
            let url = format!("{base}/{key}");
            tokio::spawn(async move {
                let body = format!("body-{index}").into_bytes();
                let mut hasher = ChecksumHasher::new(ChecksumAlgorithm::CRC32);
                hasher.update(&body);
                let crc32 = hasher.finalize_base64();
                s3_request_with_headers(
                    "PUT",
                    &url,
                    body,
                    vec![("x-amz-checksum-crc32", crc32.as_str())],
                )
                .await
                .status()
            })
        })
        .collect();
    for write in writes {
        assert_eq!(write.await.unwrap(), 200);
    }

    let cold = start_server_on(&database_url, data_dir_path).await;
    let stored = s3_request("GET", &format!("{cold}/{key}"), vec![]).await;
    assert_eq!(stored.status(), 200);
    let stored_crc32 = stored
        .headers()
        .get("x-amz-checksum-crc32")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let stored_body = stored.bytes().await.unwrap();
    let mut hasher = ChecksumHasher::new(ChecksumAlgorithm::CRC32);
    hasher.update(&stored_body);
    assert_eq!(stored_crc32, hasher.finalize_base64());
}
