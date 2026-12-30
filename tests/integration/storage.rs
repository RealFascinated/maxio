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
async fn test_lifecycle_sweep_expires_valid_keys_past_invalid_key() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_lifecycle_test_bucket(&storage, "lc-invalid-key", false).await;
    storage
        .put_bucket_lifecycle(
            "lc-invalid-key",
            vec![maxio::storage::LifecycleRule {
                id: "expire".into(),
                enabled: true,
                prefix: None,
                actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
            }],
        )
        .await
        .unwrap();
    for key in ["old-1.txt", "old-2.txt", "old-3.txt"] {
        put_lifecycle_test_object(&storage, "lc-invalid-key", key).await;
    }

    // A stored key that fails validate_key sorts first ("../" < "old"), so it leads the page.
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    diesel::sql_query(
        "UPDATE objects SET last_modified = NOW() - INTERVAL '2 days' WHERE bucket_id = (SELECT id FROM buckets WHERE name = 'lc-invalid-key')",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    diesel::sql_query(
        "INSERT INTO objects (bucket_id, key, size, etag, content_type, last_modified, owner_id, owner_display_name) \
         SELECT bucket_id, '../escape.txt', size, etag, content_type, last_modified, owner_id, owner_display_name \
         FROM objects WHERE key = 'old-1.txt'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();

    let deleted = storage.lifecycle_sweep().await.unwrap();
    assert_eq!(deleted, 3);
    for key in ["old-1.txt", "old-2.txt", "old-3.txt"] {
        assert!(storage.head_object("lc-invalid-key", key).await.is_err());
    }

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

async fn create_lifecycle_test_bucket(
    storage: &Arc<dyn maxio::storage::Storage>,
    name: &str,
    versioning: bool,
) {
    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: name.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning,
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
}

async fn put_lifecycle_test_object(
    storage: &Arc<dyn maxio::storage::Storage>,
    bucket: &str,
    key: &str,
) {
    let body: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"object".to_vec()));
    storage
        .put_object(bucket, key, "text/plain", body, None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_exact_keys_across_buckets_and_pages() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_lifecycle_test_bucket(&storage, "lc-plain", false).await;
    create_lifecycle_test_bucket(&storage, "lc-versioned", true).await;
    create_lifecycle_test_bucket(&storage, "lc-suspended", true).await;
    storage
        .set_versioning_state("lc-suspended", maxio::storage::VersioningState::Suspended)
        .await
        .unwrap();

    // Rule 1 uses LIKE metacharacters in its prefix: "a%_b/" must not match "aXYb/".
    // Rule 2 is disabled and must expire nothing.
    storage
        .put_bucket_lifecycle(
            "lc-plain",
            vec![
                maxio::storage::LifecycleRule {
                    id: "under-prefix".into(),
                    enabled: true,
                    prefix: Some("a%_b/".into()),
                    actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
                },
                maxio::storage::LifecycleRule {
                    id: "disabled".into(),
                    enabled: false,
                    prefix: Some("dis/".into()),
                    actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
                },
            ],
        )
        .await
        .unwrap();
    storage
        .put_bucket_lifecycle(
            "lc-versioned",
            vec![maxio::storage::LifecycleRule {
                id: "all".into(),
                enabled: true,
                prefix: None,
                actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
            }],
        )
        .await
        .unwrap();
    storage
        .put_bucket_lifecycle(
            "lc-suspended",
            vec![maxio::storage::LifecycleRule {
                id: "all".into(),
                enabled: true,
                prefix: None,
                actions: vec![maxio::storage::LifecycleAction::ExpireObjects { days: 1 }],
            }],
        )
        .await
        .unwrap();

    // 1100 expired keys in the plain bucket span more than one sweep page.
    let mut plain_expired = vec!["a%_b/hit-1".to_string(), "a%_b/hit-2".to_string()];
    plain_expired.extend((0..1100).map(|index| format!("a%_b/bulk-{index:04}")));
    let plain_kept = ["aXYb/miss", "a%_bX/miss", "a%_b/fresh", "dis/keep"];
    for key in plain_expired.iter().map(String::as_str).chain(plain_kept) {
        put_lifecycle_test_object(&storage, "lc-plain", key).await;
    }
    put_lifecycle_test_object(&storage, "lc-versioned", "v-old").await;
    put_lifecycle_test_object(&storage, "lc-versioned", "v-fresh").await;
    put_lifecycle_test_object(&storage, "lc-suspended", "s-old").await;

    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    diesel::sql_query(
        "UPDATE objects SET last_modified = NOW() - INTERVAL '2 days' \
         WHERE key NOT IN ('a%_b/fresh', 'v-fresh')",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    let deleted = storage.lifecycle_sweep().await.unwrap();
    assert_eq!(deleted, plain_expired.len() as u64 + 2);

    for key in &plain_expired {
        assert!(
            storage.head_object("lc-plain", key).await.is_err(),
            "{key} should expire"
        );
    }
    for key in plain_kept {
        assert!(
            storage.head_object("lc-plain", key).await.is_ok(),
            "{key} should survive"
        );
    }
    assert!(storage.head_object("lc-versioned", "v-old").await.is_err());
    assert!(storage.head_object("lc-versioned", "v-fresh").await.is_ok());
    assert!(storage.head_object("lc-suspended", "s-old").await.is_err());

    let _postgres = postgres;
}

#[tokio::test]
async fn test_list_buckets_cold_cache_matches_per_bucket_loads() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let (postgres, database_url) = start_postgres().await;
    let writer = create_storage(data_dir, &database_url).await;
    let owner_id = maxio::iam::ROOT_CANONICAL_ID;
    let owner_name = maxio::iam::ROOT_DISPLAY_NAME;

    for (name, versioning) in [
        ("list-cold-a", true),
        ("list-cold-b", false),
        ("list-cold-c", false),
    ] {
        writer
            .create_bucket(&maxio::storage::BucketMeta {
                name: name.to_string(),
                created_at: "2026-06-07T00:00:00.000Z".to_string(),
                versioning,
                cors_rules: None,
                owner_id: owner_id.to_string(),
                owner_display_name: owner_name.to_string(),
                acl: Some(maxio::iam::Acl::private(owner_id, owner_name)),
                policy: None,
            })
            .await
            .unwrap();
    }
    let policy = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":"*","Action":"s3:GetObject","Resource":"arn:aws:s3:::list-cold-a/*"}]}"#;
    writer
        .put_bucket_policy("list-cold-a", policy)
        .await
        .unwrap();
    writer
        .put_bucket_cors(
            "list-cold-a",
            vec![maxio::storage::CorsRule {
                allowed_origins: vec!["https://example.com".to_string()],
                allowed_methods: vec!["GET".to_string()],
                allowed_headers: vec![],
                expose_headers: vec![],
                max_age_seconds: Some(60),
            }],
        )
        .await
        .unwrap();
    let mut shared_acl = maxio::iam::Acl::private(owner_id, owner_name);
    shared_acl.grants.push(maxio::iam::AclGrant {
        grantee: maxio::iam::Grantee::all_users(),
        permission: maxio::iam::AclPermission::Read,
    });
    writer
        .put_bucket_acl("list-cold-b", shared_acl)
        .await
        .unwrap();

    // A fresh instance has an empty bucket cache, so the listing starts cold.
    let lister = create_storage(data_dir, &database_url).await;
    let listed = lister.list_buckets().await.unwrap();
    assert_eq!(listed.len(), 3);

    for listed_bucket in &listed {
        // One fresh instance per bucket: each per-bucket load starts cold too.
        let loader = create_storage(data_dir, &database_url).await;
        let policy = loader.get_bucket_policy(&listed_bucket.name).await.unwrap();
        let acl = loader.get_bucket_acl(&listed_bucket.name).await.unwrap();
        let versioning = loader
            .get_versioning_state(&listed_bucket.name)
            .await
            .unwrap()
            == maxio::storage::VersioningState::Enabled;

        assert_eq!(listed_bucket.policy, policy, "{}", listed_bucket.name);
        assert_eq!(
            listed_bucket.versioning, versioning,
            "{}",
            listed_bucket.name
        );
        assert_eq!(
            serde_json::to_value(listed_bucket.acl.clone().unwrap_or_else(|| {
                maxio::iam::Acl::private(&listed_bucket.owner_id, &listed_bucket.owner_display_name)
            }))
            .unwrap(),
            serde_json::to_value(acl).unwrap(),
            "{}",
            listed_bucket.name
        );
    }

    let _postgres = postgres;
}
