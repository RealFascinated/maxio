use std::sync::Arc;

use crate::common::*;
use diesel::sql_query;
use diesel_async::RunQueryDsl;
use maxio::storage::blob::BlobStorage;
use maxio::storage::{MetadataStore, PgMetadataStore};
use tempfile::TempDir;

#[tokio::test]
async fn test_list_objects_page_db_pagination() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "page-bucket".to_string(),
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

    for key in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        storage
            .put_object(
                "page-bucket",
                key,
                "text/plain",
                Box::pin(std::io::Cursor::new(b"x")),
                None,
                None,
            )
            .await
            .unwrap();
    }

    let page1 = storage
        .list_objects_page("page-bucket", "", None, 2, None)
        .await
        .unwrap();
    assert_eq!(page1.objects.len(), 2);
    assert!(page1.is_truncated);
    assert_eq!(page1.next_continuation.as_deref(), Some("b.txt"));

    let page2 = storage
        .list_objects_page(
            "page-bucket",
            "",
            page1.next_continuation.as_deref(),
            2,
            None,
        )
        .await
        .unwrap();
    assert_eq!(page2.objects.len(), 2);
    assert!(page2.is_truncated);
    assert_eq!(page2.next_continuation.as_deref(), Some("d.txt"));

    let page3 = storage
        .list_objects_page(
            "page-bucket",
            "",
            page2.next_continuation.as_deref(),
            2,
            None,
        )
        .await
        .unwrap();
    assert_eq!(page3.objects.len(), 1);
    assert!(!page3.is_truncated);
    let _postgres = postgres;
}

#[tokio::test]
async fn test_list_objects_delimited_page_skips_dense_folders() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "dense-bucket".to_string(),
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

    for key in ["a-file.txt", "z-file.txt"] {
        storage
            .put_object(
                "dense-bucket",
                key,
                "text/plain",
                Box::pin(std::io::Cursor::new(b"x")),
                None,
                None,
            )
            .await
            .unwrap();
    }

    for i in 0..500 {
        storage
            .put_object(
                "dense-bucket",
                &format!("big-folder/item-{i:03}.txt"),
                "text/plain",
                Box::pin(std::io::Cursor::new(b"x")),
                None,
                None,
            )
            .await
            .unwrap();
    }

    for key in ["other-folder/", "third-folder/"] {
        storage
            .put_object(
                "dense-bucket",
                key,
                "application/x-directory",
                Box::pin(tokio::io::empty()),
                None,
                None,
            )
            .await
            .unwrap();
    }

    let page = storage
        .list_objects_delimited_page(
            "dense-bucket",
            "",
            "/",
            None,
            200,
            None,
            maxio::db::repos::ConsoleListSort::Name,
            maxio::db::repos::SortOrder::Asc,
        )
        .await
        .unwrap();

    assert_eq!(
        page.prefixes,
        vec![
            "big-folder/".to_string(),
            "other-folder/".to_string(),
            "third-folder/".to_string(),
        ]
    );
    assert_eq!(
        page.files
            .iter()
            .map(|o| o.key.as_str())
            .collect::<Vec<_>>(),
        vec!["a-file.txt", "z-file.txt"]
    );
    assert!(page.next_continuation.is_none());

    let _postgres = postgres;
}

#[tokio::test]
async fn test_put_rollback_when_publish_fails() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "rollback-bucket".to_string(),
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

    // Block publish by occupying the final object path with a directory.
    let blocked = tmp
        .path()
        .join("buckets")
        .join("rollback-bucket")
        .join("blocked.txt");
    tokio::fs::create_dir_all(&blocked).await.unwrap();

    let put_err = storage
        .put_object(
            "rollback-bucket",
            "blocked.txt",
            "text/plain",
            Box::pin(std::io::Cursor::new(b"data")),
            None,
            None,
        )
        .await;
    assert!(matches!(put_err, Err(maxio::storage::StorageError::Io(_))));

    assert!(
        storage
            .head_object("rollback-bucket", "blocked.txt")
            .await
            .is_err()
    );
    let _postgres = postgres;
}

#[tokio::test]
async fn test_housekeeping_removes_stale_multipart_uploads() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "mp-bucket".to_string(),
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

    let upload = storage
        .create_multipart_upload("mp-bucket", "stale.txt", "text/plain", None)
        .await
        .unwrap();
    let upload_id = upload.upload_id.clone();

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::milliseconds(10))
        .await;
    assert!(removed >= 1);

    assert!(
        storage
            .list_multipart_uploads("mp-bucket", None)
            .await
            .unwrap()
            .iter()
            .all(|u| u.upload_id != upload_id)
    );
    let _postgres = postgres;
}

#[tokio::test]
async fn test_orphan_meta_scan_and_delete() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "orphan-bucket".to_string(),
            created_at: "2026-06-08T00:00:00.000Z".to_string(),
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

    let body: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"orphan test".to_vec()));
    storage
        .put_object(
            "orphan-bucket",
            "missing.txt",
            "text/plain",
            body,
            None,
            None,
        )
        .await
        .unwrap();

    tokio::fs::remove_file(
        tmp.path()
            .join("buckets")
            .join("orphan-bucket")
            .join("missing.txt"),
    )
    .await
    .unwrap();

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::new(pool.clone()), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].bucket, "orphan-bucket");
    assert_eq!(orphans[0].key, "missing.txt");

    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let removed = maxio::storage::orphans::delete_orphaned_meta(meta.as_ref(), &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 1);

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::new(pool), &blobs, None)
        .await
        .unwrap();
    assert!(orphans.is_empty());

    let _postgres = postgres;
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_current_objects() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "lc-sweep-bucket".to_string(),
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
        .put_bucket_lifecycle(
            "lc-sweep-bucket",
            vec![maxio::storage::LifecycleRule {
                id: "expire".into(),
                enabled: true,
                prefix: None,
                actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
            }],
        )
        .await
        .unwrap();

    let body: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"stale object".to_vec()));
    storage
        .put_object("lc-sweep-bucket", "old.txt", "text/plain", body, None, None)
        .await
        .unwrap();

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    diesel::sql_query(
        "UPDATE objects SET last_modified = NOW() - INTERVAL '2 days' WHERE key = 'old.txt'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();

    let deleted = storage.lifecycle_sweep().await.unwrap();
    assert!(deleted >= 1);
    assert!(
        storage
            .head_object("lc-sweep-bucket", "old.txt")
            .await
            .is_err()
    );

    let _postgres = postgres;
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_noncurrent_versions() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "lc-nc-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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
        .put_bucket_lifecycle(
            "lc-nc-bucket",
            vec![maxio::storage::LifecycleRule {
                id: "nc-expire".into(),
                enabled: true,
                prefix: None,
                actions: vec![
                    maxio::storage::LifecycleAction::NoncurrentVersionExpiration {
                        noncurrent_days: 1,
                    },
                ],
            }],
        )
        .await
        .unwrap();

    let put_v1: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v1".to_vec()));
    let r1 = storage
        .put_object("lc-nc-bucket", "obj.txt", "text/plain", put_v1, None, None)
        .await
        .unwrap();
    let vid1 = r1.version_id.unwrap();

    let put_v2: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v2".to_vec()));
    storage
        .put_object("lc-nc-bucket", "obj.txt", "text/plain", put_v2, None, None)
        .await
        .unwrap();

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "UPDATE object_versions SET noncurrent_since = NOW() - INTERVAL '2 days' \
         WHERE key = 'obj.txt' AND version_id = $1",
    )
    .bind::<diesel::sql_types::Text, _>(vid1.clone())
    .execute(&mut *conn)
    .await
    .unwrap();

    let deleted = storage.lifecycle_sweep().await.unwrap();
    assert!(deleted >= 1);

    assert!(
        storage
            .head_object_version("lc-nc-bucket", "obj.txt", &vid1)
            .await
            .is_err()
    );
    assert!(storage.head_object("lc-nc-bucket", "obj.txt").await.is_ok());

    let _postgres = postgres;
}

#[tokio::test]
async fn test_lifecycle_sweep_keeps_absent_object_under_marker() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "lc-marker-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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
        .put_bucket_lifecycle(
            "lc-marker-bucket",
            vec![maxio::storage::LifecycleRule {
                id: "nc-expire".into(),
                enabled: true,
                prefix: None,
                actions: vec![
                    maxio::storage::LifecycleAction::NoncurrentVersionExpiration {
                        noncurrent_days: 1,
                    },
                ],
            }],
        )
        .await
        .unwrap();

    let put_v1: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v1".to_vec()));
    let r1 = storage
        .put_object(
            "lc-marker-bucket",
            "obj.txt",
            "text/plain",
            put_v1,
            None,
            None,
        )
        .await
        .unwrap();
    let vid1 = r1.version_id.unwrap();

    let put_v2: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v2".to_vec()));
    storage
        .put_object(
            "lc-marker-bucket",
            "obj.txt",
            "text/plain",
            put_v2,
            None,
            None,
        )
        .await
        .unwrap();
    storage
        .delete_object("lc-marker-bucket", "obj.txt")
        .await
        .unwrap();

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "UPDATE object_versions SET noncurrent_since = NOW() - INTERVAL '2 days' \
         WHERE key = 'obj.txt' AND version_id = $1",
    )
    .bind::<diesel::sql_types::Text, _>(vid1.clone())
    .execute(&mut *conn)
    .await
    .unwrap();

    let deleted = storage.lifecycle_sweep().await.unwrap();
    assert!(deleted >= 1);

    assert!(
        storage
            .head_object_version("lc-marker-bucket", "obj.txt", &vid1)
            .await
            .is_err()
    );
    assert!(
        storage
            .head_object("lc-marker-bucket", "obj.txt")
            .await
            .is_err()
    );

    let _postgres = postgres;
}

#[tokio::test]
async fn test_batch_rollback_keeps_read_cache_consistent() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "rollback-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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

    let mut current_versions = Vec::new();
    for key in ["a", "b"] {
        for body in ["first", "second"] {
            let stream: maxio::storage::ByteStream =
                Box::pin(std::io::Cursor::new(body.as_bytes().to_vec()));
            let result = storage
                .put_object("rollback-bucket", key, "text/plain", stream, None, None)
                .await
                .unwrap();
            if body == "second" {
                current_versions.push(result.version_id.unwrap());
            }
        }
    }

    // Warms the read cache with the current versions before the failing batch.
    for key in ["a", "b"] {
        let meta = storage.head_object("rollback-bucket", key).await.unwrap();
        assert_eq!(
            meta.version_id.as_deref(),
            Some(current_versions[usize::from(key == "b")].as_str())
        );
    }

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "CREATE FUNCTION fail_key_b() RETURNS trigger AS $$ \
         BEGIN IF NEW.key = 'b' THEN RAISE EXCEPTION 'injected'; END IF; RETURN NEW; END $$ \
         LANGUAGE plpgsql",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    sql_query(
        "CREATE TRIGGER fail_key_b BEFORE INSERT OR UPDATE ON objects \
         FOR EACH ROW EXECUTE FUNCTION fail_key_b()",
    )
    .execute(&mut *conn)
    .await
    .unwrap();

    let targets = vec![
        maxio::storage::BatchDeleteObject {
            key: "a".to_string(),
            version_id: Some(current_versions[0].clone()),
        },
        maxio::storage::BatchDeleteObject {
            key: "b".to_string(),
            version_id: Some(current_versions[1].clone()),
        },
    ];
    let _ = storage
        .delete_objects_batch("rollback-bucket", &targets)
        .await;

    for (key, expected) in [("a", &current_versions[0]), ("b", &current_versions[1])] {
        let meta = storage.head_object("rollback-bucket", key).await.unwrap();
        assert_eq!(meta.version_id.as_deref(), Some(expected.as_str()));
    }

    let _postgres = postgres;
}
