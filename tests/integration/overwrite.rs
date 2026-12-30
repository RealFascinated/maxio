use diesel_async::{AsyncConnection, AsyncPgConnection, SimpleAsyncConnection};
use maxio::storage::blob::BlobStorage;
use maxio::storage::cache::CacheLayer;
use maxio::storage::checksum::ChecksumHasher;
use maxio::storage::{ChecksumAlgorithm, MetadataStore, ObjectStorage, PgMetadataStore, Storage};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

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

/// A PUT whose row write is slow keeps its cache file: the publish pins the key, so an eviction
/// running meanwhile skips it. The PUT succeeds and a GET afterwards reads the new bytes.
#[tokio::test]
async fn overwrite_survives_eviction_during_slow_row_write() {
    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let (_postgres, database_url) = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    // A 4-byte limit makes every reservation evict whatever is evictable.
    let cache = Arc::new(
        CacheLayer::new(
            &cache_dir,
            PathBuf::from(&data_dir).join("buckets"),
            4,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(&data_dir)
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));
    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "slow-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: false,
            cors_rules: None,
            owner_id: maxio::iam::ROOT_CANONICAL_ID.to_string(),
            owner_display_name: maxio::iam::ROOT_DISPLAY_NAME.to_string(),
            acl: Some(maxio::iam::Acl::private(
                maxio::iam::ROOT_CANONICAL_ID,
                maxio::iam::ROOT_DISPLAY_NAME,
            )),
            policy: None,
        })
        .await
        .unwrap();
    storage
        .put_object(
            "slow-bucket",
            "obj.txt",
            "text/plain",
            Box::pin(std::io::Cursor::new(b"aaaa".to_vec())),
            None,
            None,
            Default::default(),
        )
        .await
        .unwrap();
    // The first object is flushed, so its cache entry is clean and evictable.
    cache.flush_dirty().await.unwrap();

    // Holding a table lock that blocks writes (not reads) makes the next row write slow.
    let mut lock_connection = AsyncPgConnection::establish(&database_url).await.unwrap();
    let lock_task = tokio::spawn(async move {
        lock_connection
            .batch_execute(
                "BEGIN; LOCK TABLE objects IN SHARE ROW EXCLUSIVE MODE; SELECT pg_sleep(2); COMMIT;",
            )
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let put_storage = Arc::clone(&storage);
    let put_task = tokio::spawn(async move {
        put_storage
            .put_object(
                "slow-bucket",
                "obj.txt",
                "text/plain",
                Box::pin(std::io::Cursor::new(b"bbbbbbbb".to_vec())),
                None,
                None,
                Default::default(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Eviction runs while the overwrite is still waiting on its row write.
    let _ = cache.reserve_space(4).await;

    put_task.await.unwrap().unwrap();
    lock_task.await.unwrap();
    let (mut body, _meta) = storage.get_object("slow-bucket", "obj.txt").await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"bbbbbbbb");
}
