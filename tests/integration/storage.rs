use maxio::storage::ObjectSideRows;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

use crate::common::*;
use diesel::sql_query;
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use maxio::storage::blob::{BlobStorage, TempSweepScope};
use maxio::storage::compression_job::{CompressionPhase, CompressionState};
use maxio::storage::{MetadataStore, ObjectStorage, PgMetadataStore, Storage, VersioningState};
use tempfile::TempDir;

use crate::faulty_metadata::{FaultPlan, FaultyMetadataStore, WriteFault};

/// Creates a root-owned, private bucket, optionally with versioning enabled.
async fn create_bucket(storage: &Arc<dyn Storage>, name: &str, versioning: bool) {
    let mut meta = maxio::storage::BucketMeta::new_for_owner(
        name.to_string(),
        maxio::iam::ROOT_CANONICAL_ID.to_string(),
        maxio::iam::ROOT_DISPLAY_NAME.to_string(),
    );
    meta.versioning = versioning;
    storage.create_bucket(&meta).await.unwrap();
}

#[tokio::test]
async fn test_list_objects_page_db_pagination() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "page-bucket", false).await;

    for key in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        storage
            .put_object(
                "page-bucket",
                key,
                "text/plain",
                Box::pin(std::io::Cursor::new(b"x")),
                None,
                None,
                Default::default(),
                ObjectSideRows::default(),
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
}

#[tokio::test]
async fn test_list_objects_delimited_page_skips_dense_folders() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "dense-bucket", false).await;

    for key in ["a-file.txt", "z-file.txt"] {
        storage
            .put_object(
                "dense-bucket",
                key,
                "text/plain",
                Box::pin(std::io::Cursor::new(b"x")),
                None,
                None,
                Default::default(),
                ObjectSideRows::default(),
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
                Default::default(),
                ObjectSideRows::default(),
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
                Default::default(),
                ObjectSideRows::default(),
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
}

#[tokio::test]
async fn test_put_rollback_when_publish_fails() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "rollback-bucket", false).await;

    // Block publish by occupying the final object path with a directory that holds a file; an empty
    // one would be cleared.
    let blocked = tmp
        .path()
        .join("buckets")
        .join("rollback-bucket")
        .join("blocked.txt");
    tokio::fs::create_dir_all(&blocked).await.unwrap();
    tokio::fs::write(blocked.join("kept.txt"), b"kept")
        .await
        .unwrap();

    let put_err = storage
        .put_object(
            "rollback-bucket",
            "blocked.txt",
            "text/plain",
            Box::pin(std::io::Cursor::new(b"data")),
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await;
    assert!(matches!(put_err, Err(maxio::storage::StorageError::Io(_))));

    assert!(
        storage
            .head_object("rollback-bucket", "blocked.txt")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_housekeeping_removes_stale_multipart_uploads() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "mp-bucket", false).await;

    let upload = storage
        .create_multipart_upload(
            "mp-bucket",
            "stale.txt",
            "text/plain",
            None,
            maxio::storage::ObjectSideRows::default(),
        )
        .await
        .unwrap();
    let upload_id = upload.upload_id.clone();

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (removed, _) = storage
        .housekeeping_sweep(
            chrono::Duration::milliseconds(10),
            TempSweepScope::UploadsOnly,
        )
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
}

async fn create_multipart_bucket(storage: &Arc<dyn Storage>, name: &str) {
    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: name.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: false,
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

/// Creates an upload with one part on disk and returns its id.
async fn create_upload_with_part(storage: &Arc<dyn Storage>, bucket: &str) -> String {
    let upload = storage
        .create_multipart_upload(
            bucket,
            "file.txt",
            "text/plain",
            None,
            maxio::storage::ObjectSideRows::default(),
        )
        .await
        .unwrap();
    storage
        .upload_part(
            bucket,
            &upload.upload_id,
            1,
            Box::pin(std::io::Cursor::new(b"part bytes".to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap();
    upload.upload_id
}

#[tokio::test]
async fn test_housekeeping_removes_stale_upload_rows_and_part_files() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    let upload_id = create_upload_with_part(&storage, "mp-bucket").await;
    let upload_dir = tmp
        .path()
        .join("buckets/mp-bucket/.uploads")
        .join(&upload_id);
    assert!(upload_dir.exists());

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (removed, _) = storage
        .housekeeping_sweep(
            chrono::Duration::milliseconds(10),
            TempSweepScope::UploadsOnly,
        )
        .await;

    assert_eq!(removed, 1);
    assert!(
        storage
            .list_multipart_uploads("mp-bucket", None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!upload_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_fresh_upload_and_completes_it() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    let stale_upload_id = create_upload_with_part(&storage, "mp-bucket").await;
    tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
    let fresh_upload = storage
        .create_multipart_upload(
            "mp-bucket",
            "fresh.txt",
            "text/plain",
            None,
            maxio::storage::ObjectSideRows::default(),
        )
        .await
        .unwrap();
    let fresh_part = storage
        .upload_part(
            "mp-bucket",
            &fresh_upload.upload_id,
            1,
            Box::pin(std::io::Cursor::new(b"fresh bytes".to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap();

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::seconds(3), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 1);
    let remaining = storage
        .list_multipart_uploads("mp-bucket", None)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].upload_id, fresh_upload.upload_id);
    assert!(
        !tmp.path()
            .join("buckets/mp-bucket/.uploads")
            .join(&stale_upload_id)
            .exists()
    );
    assert!(
        tmp.path()
            .join("buckets/mp-bucket/.uploads")
            .join(&fresh_upload.upload_id)
            .exists()
    );
    storage
        .complete_multipart_upload(
            "mp-bucket",
            "fresh.txt",
            &fresh_upload.upload_id,
            &[(1, fresh_part.etag)],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_housekeeping_continues_past_failed_upload_abort() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let real: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let plan = Arc::new(FaultPlan::default());
    let meta: Arc<dyn MetadataStore> = Arc::new(FaultyMetadataStore {
        inner: Arc::clone(&real),
        plan: Arc::clone(&plan),
        writer: real,
    });
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(
        BlobStorage::new(data_dir).await.unwrap(),
        meta,
    ));
    create_multipart_bucket(&storage, "mp-bucket").await;

    let failing_upload_id = create_upload_with_part(&storage, "mp-bucket").await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let other_upload_id = create_upload_with_part(&storage, "mp-bucket").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // The oldest stale upload is aborted first, so it takes the failure.
    plan.fail_next_abort(WriteFault::FailBeforeWrite);
    let (removed, _) = storage
        .housekeeping_sweep(
            chrono::Duration::milliseconds(50),
            TempSweepScope::UploadsOnly,
        )
        .await;

    assert_eq!(removed, 1);
    let remaining = storage
        .list_multipart_uploads("mp-bucket", None)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].upload_id, failing_upload_id);
    let uploads_dir = tmp.path().join("buckets/mp-bucket/.uploads");
    assert!(uploads_dir.join(&failing_upload_id).exists());
    assert!(!uploads_dir.join(&other_upload_id).exists());
}

const ONE_HOUR: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const TWO_HOURS: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

/// Sets `path`'s own mtime to `age` ago. Call it on a directory only after its entries change.
fn age_path(path: &Path, age: std::time::Duration) {
    std::fs::File::open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

/// Ages every direct entry of `upload_dir`, then the directory itself.
fn age_upload_dir(upload_dir: &Path, age: std::time::Duration) {
    for entry in std::fs::read_dir(upload_dir).unwrap() {
        age_path(&entry.unwrap().path(), age);
    }
    age_path(upload_dir, age);
}

/// Writes `<uploads_dir>/<name>` with one part file, all aged by `age`: a multipart directory
/// with no database row, as an older version left it.
fn create_aged_orphan_upload_dir(
    uploads_dir: &Path,
    name: &str,
    age: std::time::Duration,
) -> PathBuf {
    let upload_dir = uploads_dir.join(name);
    std::fs::create_dir_all(&upload_dir).unwrap();
    std::fs::write(upload_dir.join("1"), b"orphan bytes").unwrap();
    age_upload_dir(&upload_dir, age);
    upload_dir
}

#[tokio::test]
async fn test_housekeeping_removes_orphan_upload_dir_without_row() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    let uploads_dir = tmp.path().join("buckets/mp-bucket/.uploads");
    let orphan_dir =
        create_aged_orphan_upload_dir(&uploads_dir, &uuid::Uuid::new_v4().to_string(), ONE_HOUR);

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 1);
    assert!(!orphan_dir.exists());
    assert!(uploads_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_recent_orphan_upload_dir() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    let uploads_dir = tmp.path().join("buckets/mp-bucket/.uploads");
    let orphan_dir = create_aged_orphan_upload_dir(
        &uploads_dir,
        &uuid::Uuid::new_v4().to_string(),
        std::time::Duration::from_secs(60),
    );

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 0);
    assert!(orphan_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_orphan_upload_dir_with_recent_part() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    // The directory is aged last, so only the recent part differs from the stale entries.
    let orphan_dir = tmp
        .path()
        .join("buckets/mp-bucket/.uploads")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("1"), b"old part").unwrap();
    age_path(&orphan_dir.join("1"), ONE_HOUR);
    std::fs::write(orphan_dir.join("2"), b"recent part").unwrap();
    age_path(&orphan_dir, ONE_HOUR);

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 0);
    assert!(orphan_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_aged_upload_dir_with_live_row_and_completes_it() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;

    let upload = storage
        .create_multipart_upload(
            "mp-bucket",
            "live.txt",
            "text/plain",
            None,
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
    let part = storage
        .upload_part(
            "mp-bucket",
            &upload.upload_id,
            1,
            Box::pin(std::io::Cursor::new(b"live bytes".to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap();
    let upload_dir = tmp
        .path()
        .join("buckets/mp-bucket/.uploads")
        .join(&upload.upload_id);
    age_upload_dir(&upload_dir, TWO_HOURS);

    // The row is fresh, so only the directory's age makes it a candidate.
    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::hours(1), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 0);
    assert!(upload_dir.exists());
    storage
        .complete_multipart_upload(
            "mp-bucket",
            "live.txt",
            &upload.upload_id,
            &[(1, part.etag)],
        )
        .await
        .unwrap();
    let (mut body, _) = storage.get_object("mp-bucket", "live.txt").await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"live bytes");
}

#[tokio::test]
async fn test_housekeeping_keeps_orphan_dir_when_row_exists_in_another_bucket() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;
    create_multipart_bucket(&storage, "other-bucket").await;

    let upload = storage
        .create_multipart_upload(
            "other-bucket",
            "file.txt",
            "text/plain",
            None,
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
    // The row belongs to other-bucket, but its directory sits under mp-bucket.
    let misplaced_dir = tmp
        .path()
        .join("buckets/mp-bucket/.uploads")
        .join(&upload.upload_id);
    std::fs::create_dir_all(misplaced_dir.parent().unwrap()).unwrap();
    std::fs::rename(
        tmp.path()
            .join("buckets/other-bucket/.uploads")
            .join(&upload.upload_id),
        &misplaced_dir,
    )
    .unwrap();
    age_upload_dir(&misplaced_dir, TWO_HOURS);

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 0);
    assert!(misplaced_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_orphan_dir_when_row_lookup_fails() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let real: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let plan = Arc::new(FaultPlan::default());
    let meta: Arc<dyn MetadataStore> = Arc::new(FaultyMetadataStore {
        inner: Arc::clone(&real),
        plan: Arc::clone(&plan),
        writer: real,
    });
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(
        BlobStorage::new(data_dir).await.unwrap(),
        meta,
    ));
    create_multipart_bucket(&storage, "mp-bucket").await;

    let uploads_dir = tmp.path().join("buckets/mp-bucket/.uploads");
    let orphan_dir =
        create_aged_orphan_upload_dir(&uploads_dir, &uuid::Uuid::new_v4().to_string(), ONE_HOUR);

    plan.fail_next_upload_lookup();
    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;
    assert_eq!(removed, 0);
    assert!(orphan_dir.exists());

    // The same directory goes once the lookup succeeds, so the failure was the only reason to keep it.
    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;
    assert_eq!(removed, 1);
    assert!(!orphan_dir.exists());
}

#[tokio::test]
async fn test_housekeeping_keeps_entries_that_are_not_orphan_upload_dirs() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;
    create_multipart_bucket(&storage, "mp-bucket").await;
    let uploads_dir = tmp.path().join("buckets/mp-bucket/.uploads");

    let uppercase_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let odd_dir_names = [
        "not-an-upload",
        ".maxio-tmp-leftover",
        uppercase_id.as_str(),
    ];
    for name in odd_dir_names {
        create_aged_orphan_upload_dir(&uploads_dir, name, ONE_HOUR);
    }

    let plain_file = uploads_dir.join(uuid::Uuid::new_v4().to_string());
    std::fs::write(&plain_file, b"not a dir").unwrap();
    age_path(&plain_file, ONE_HOUR);

    // The symlink's target is outside the buckets dir, so only the link could cause a removal.
    let outside_dir = tmp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("keep.txt");
    std::fs::write(&outside_file, b"keep bytes").unwrap();
    age_upload_dir(&outside_dir, ONE_HOUR);
    let symlink = uploads_dir.join(uuid::Uuid::new_v4().to_string());
    std::os::unix::fs::symlink(&outside_dir, &symlink).unwrap();

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 0);
    for name in odd_dir_names {
        assert!(uploads_dir.join(name).is_dir());
    }
    assert!(plain_file.is_file());
    assert!(symlink.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&outside_file).unwrap(), b"keep bytes");
}

#[tokio::test]
async fn test_housekeeping_removes_orphan_upload_dir_in_write_back_cache() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let cache = maxio::storage::cache::CacheLayer::new(
        &cache_dir,
        PathBuf::from(&data_dir).join("buckets"),
        1024 * 1024 * 1024,
        true,
        std::time::Duration::from_secs(30),
    )
    .await
    .unwrap();
    let blobs = BlobStorage::new(&data_dir)
        .await
        .unwrap()
        .with_cache(Arc::new(cache));
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));
    create_multipart_bucket(&storage, "mp-bucket").await;

    // Uploads are staged in the cache's buckets dir when write-back is on.
    let uploads_dir = PathBuf::from(&cache_dir).join("buckets/mp-bucket/.uploads");
    let orphan_dir =
        create_aged_orphan_upload_dir(&uploads_dir, &uuid::Uuid::new_v4().to_string(), ONE_HOUR);

    let (removed, _) = storage
        .housekeeping_sweep(chrono::Duration::minutes(10), TempSweepScope::UploadsOnly)
        .await;

    assert_eq!(removed, 1);
    assert!(!orphan_dir.exists());
}

#[tokio::test]
async fn test_orphan_meta_scan_and_delete() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;

    create_bucket(&storage, "orphan-bucket", false).await;

    let body: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"orphan test".to_vec()));
    storage
        .put_object(
            "orphan-bucket",
            "missing.txt",
            "text/plain",
            body,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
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

    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::new(pool.clone()), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].bucket, "orphan-bucket");
    assert_eq!(orphans[0].key, "missing.txt");

    let storage = ObjectStorage::new(
        BlobStorage::new(&data_dir).await.unwrap(),
        Arc::new(PgMetadataStore::new(
            Arc::new(pool.clone()),
            maxio::config::MemoryCacheLimits::default(),
        )),
    );
    let removed = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 1);

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::new(pool), &blobs, None)
        .await
        .unwrap();
    assert!(orphans.is_empty());
}

/// Storage and the metadata store it uses, over one fresh database. Tests seed rows through the
/// same store, so repair sees the rows the test wrote.
async fn orphan_test_storage(
    data_dir: &str,
    database_url: &str,
) -> (
    ObjectStorage,
    Arc<dyn MetadataStore>,
    Arc<maxio::db::DbPool>,
) {
    maxio::db::run_migrations(database_url).await.unwrap();
    let pool = Arc::new(
        maxio::db::create_pool(database_url, Default::default())
            .await
            .unwrap(),
    );
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::clone(&pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let blobs = BlobStorage::new(data_dir).await.unwrap();
    let storage = ObjectStorage::new(blobs, Arc::clone(&meta));
    (storage, meta, pool)
}

async fn create_orphan_bucket(storage: &ObjectStorage, bucket: &str) {
    storage
        .create_bucket(&maxio::storage::BucketMeta::new_for_owner(
            bucket.to_string(),
            maxio::iam::ROOT_CANONICAL_ID.to_string(),
            maxio::iam::ROOT_DISPLAY_NAME.to_string(),
        ))
        .await
        .unwrap();
}

async fn put_orphan_test_bytes(storage: &ObjectStorage, bucket: &str, key: &str, bytes: &[u8]) {
    let body: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(bytes.to_vec()));
    storage
        .put_object(
            bucket,
            key,
            "text/plain",
            body,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn orphan_scan_ignores_folder_version_rows() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, _meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "folder-orphans").await;
    storage
        .set_versioning_state("folder-orphans", VersioningState::Enabled)
        .await
        .unwrap();
    // The first marker becomes a noncurrent version row that has no payload file.
    put_orphan_test_bytes(&storage, "folder-orphans", "photos/", b"").await;
    put_orphan_test_bytes(&storage, "folder-orphans", "photos/", b"").await;

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(pool, &blobs, None)
        .await
        .unwrap();
    assert!(orphans.is_empty(), "{orphans:?}");
}

#[tokio::test]
async fn orphan_scan_keeps_current_object_that_only_has_a_version_file() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, _meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "version-only").await;
    storage
        .set_versioning_state("version-only", VersioningState::Enabled)
        .await
        .unwrap();
    put_orphan_test_bytes(&storage, "version-only", "doc.txt", b"version bytes").await;
    tokio::fs::remove_file(
        tmp.path()
            .join("buckets")
            .join("version-only")
            .join("doc.txt"),
    )
    .await
    .unwrap();

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(pool, &blobs, None)
        .await
        .unwrap();
    assert!(orphans.is_empty(), "{orphans:?}");
}

#[tokio::test]
async fn orphan_repair_removes_a_missing_null_version() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "null-orphans").await;
    put_orphan_test_bytes(&storage, "null-orphans", "n.txt", b"first").await;
    storage
        .set_versioning_state("null-orphans", VersioningState::Enabled)
        .await
        .unwrap();
    // Replacing the null object keeps it as the key's null version, in its own payload file.
    put_orphan_test_bytes(&storage, "null-orphans", "n.txt", b"second").await;

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert!(orphans.is_empty(), "{orphans:?}");

    let null_file = std::fs::read_dir(tmp.path().join("buckets/null-orphans/.versions/n.txt"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("null-"))
        })
        .unwrap();
    tokio::fs::remove_file(&null_file).await.unwrap();

    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    let removed = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(
        meta.get_object_version_meta("null-orphans", "n.txt", "null")
            .await
            .is_err()
    );
    assert_eq!(
        meta.get_object_meta("null-orphans", "n.txt")
            .await
            .unwrap()
            .size,
        6
    );
}

#[tokio::test]
async fn orphan_repair_of_current_version_promotes_the_next_one() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "promote-orphans").await;
    storage
        .set_versioning_state("promote-orphans", VersioningState::Enabled)
        .await
        .unwrap();
    put_orphan_test_bytes(&storage, "promote-orphans", "p.txt", b"first").await;
    put_orphan_test_bytes(&storage, "promote-orphans", "p.txt", b"second").await;
    // The current bytes are gone from both the version file and the flat file.
    let versions_dir = tmp.path().join("buckets/promote-orphans/.versions/p.txt");
    let current = meta
        .get_object_meta("promote-orphans", "p.txt")
        .await
        .unwrap();
    let current_version_id = current.version_id.clone().unwrap();
    tokio::fs::remove_file(versions_dir.join(format!("{current_version_id}.data")))
        .await
        .unwrap();
    tokio::fs::remove_file(tmp.path().join("buckets/promote-orphans/p.txt"))
        .await
        .unwrap();

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    let removed = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 1);

    let promoted = meta
        .get_object_meta("promote-orphans", "p.txt")
        .await
        .unwrap();
    assert_eq!(promoted.size, 5);
    assert!(promoted.version_id.is_some());
    assert_ne!(
        promoted.version_id.as_deref(),
        Some(current_version_id.as_str())
    );
}

#[tokio::test]
async fn orphan_repair_skips_an_object_rewritten_after_the_scan() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "rewrite-orphans").await;
    put_orphan_test_bytes(&storage, "rewrite-orphans", "r.txt", b"old").await;
    tokio::fs::remove_file(tmp.path().join("buckets/rewrite-orphans/r.txt"))
        .await
        .unwrap();

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");

    // A write lands between the scan and the repair, so the row is no longer the scanned one.
    put_orphan_test_bytes(&storage, "rewrite-orphans", "r.txt", b"new").await;
    let removed = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 0);
    assert_eq!(
        meta.get_object_meta("rewrite-orphans", "r.txt")
            .await
            .unwrap()
            .size,
        3
    );
}

#[tokio::test]
async fn orphan_scan_and_repair_fail_when_the_bucket_directory_is_missing() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, _meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "unmounted-bucket").await;
    put_orphan_test_bytes(&storage, "unmounted-bucket", "data.txt", b"unmounted").await;
    let bucket_dir = tmp.path().join("buckets/unmounted-bucket");
    tokio::fs::remove_file(bucket_dir.join("data.txt"))
        .await
        .unwrap();

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");

    // The disk goes away between the scan and the repair.
    tokio::fs::remove_dir_all(&bucket_dir).await.unwrap();
    let repair_error = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap_err();
    assert!(repair_error.to_string().contains("unmounted-bucket"));

    let scan_error = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap_err();
    assert!(scan_error.to_string().contains("unmounted-bucket"));
    assert!(
        storage
            .head_object("unmounted-bucket", "data.txt")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn orphan_repair_still_removes_a_missing_file_in_an_existing_bucket_directory() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let (storage, _meta, pool) = orphan_test_storage(&data_dir, &database_url).await;
    create_orphan_bucket(&storage, "existing-bucket").await;
    for key in ["kept.txt", "missing.txt"] {
        put_orphan_test_bytes(&storage, "existing-bucket", key, b"repair").await;
    }
    tokio::fs::remove_file(tmp.path().join("buckets/existing-bucket/missing.txt"))
        .await
        .unwrap();

    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let orphans = maxio::storage::orphans::scan_orphaned_meta(Arc::clone(&pool), &blobs, None)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    assert_eq!(orphans[0].key, "missing.txt");
    let removed = maxio::storage::orphans::delete_orphaned_meta(&storage, None, &orphans)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(
        storage
            .head_object("existing-bucket", "kept.txt")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_current_objects() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "lc-sweep-bucket", false).await;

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
        .put_object(
            "lc-sweep-bucket",
            "old.txt",
            "text/plain",
            body,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();

    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    diesel::sql_query(
        "UPDATE objects SET last_modified = NOW() - INTERVAL '2 days' WHERE key = 'old.txt'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
    assert!(deleted >= 1);
    assert!(
        storage
            .head_object("lc-sweep-bucket", "old.txt")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_noncurrent_versions() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    create_bucket(&storage, "lc-nc-bucket", true).await;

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
        .put_object(
            "lc-nc-bucket",
            "obj.txt",
            "text/plain",
            put_v1,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
    let vid1 = r1.version_id.unwrap();

    let put_v2: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v2".to_vec()));
    storage
        .put_object(
            "lc-nc-bucket",
            "obj.txt",
            "text/plain",
            put_v2,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();

    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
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

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
    assert!(deleted >= 1);

    assert!(
        storage
            .head_object_version("lc-nc-bucket", "obj.txt", &vid1)
            .await
            .is_err()
    );
    assert!(storage.head_object("lc-nc-bucket", "obj.txt").await.is_ok());
}

async fn collect_version_candidates(meta: &dyn MetadataStore, limit: i64) -> Vec<(String, String)> {
    let mut state = CompressionState {
        phase: CompressionPhase::Versions,
        ..Default::default()
    };
    let mut collected = Vec::new();
    loop {
        let page = meta
            .list_compression_candidates("paging-bucket", &state, limit)
            .await
            .unwrap();
        let Some(last) = page.last() else {
            break;
        };
        state.cursor_key = Some(last.key.clone());
        state.cursor_version = last.version_id.clone();
        collected.extend(
            page.into_iter()
                .map(|candidate| (candidate.key, candidate.version_id.unwrap())),
        );
    }
    collected
}

#[tokio::test]
async fn test_compression_versions_paging_visits_each_candidate_once() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "paging-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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

    // Shared prefixes, a key that is a prefix of another, unicode, and versions whose
    // text order differs from numeric order ("v10" < "v2").
    let keys = [
        "docs/a.txt",
        "docs/a.txt.bak",
        "docs/ü/naïve.txt",
        "shared/prefix/one",
        "shared/prefix/one/two",
        "shared/prefix/two",
        "日本語/ファイル.txt",
        "z",
    ];
    let version_ids = ["v1", "v10", "v2"];
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    {
        let mut conn = pool.get().await.unwrap();
        for key in keys {
            for version_id in version_ids {
                sql_query(
                    "INSERT INTO object_versions (bucket_id, key, version_id, size, etag, \
                     content_type, last_modified, owner_id, owner_display_name, is_current) \
                     SELECT id, $1, $2, 4096, '\"x\"', 'text/plain', NOW(), 'maxioadmin', \
                     'maxioadmin', false FROM buckets WHERE name = 'paging-bucket'",
                )
                .bind::<diesel::sql_types::Text, _>(key)
                .bind::<diesel::sql_types::Text, _>(version_id)
                .execute(&mut *conn)
                .await
                .unwrap();
            }
        }
    }

    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let everything = collect_version_candidates(meta.as_ref(), 1000).await;
    assert_eq!(everything.len(), keys.len() * version_ids.len());
    for limit in [1, 2, 7] {
        assert_eq!(
            collect_version_candidates(meta.as_ref(), limit).await,
            everything,
            "paging with limit {limit}"
        );
    }
}

#[tokio::test]
async fn test_lifecycle_sweep_keeps_noncurrent_age_across_overwrites() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "lc-overwrite-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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
            "lc-overwrite-bucket",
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
            "lc-overwrite-bucket",
            "obj.txt",
            "text/plain",
            put_v1,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
    let vid1 = r1.version_id.unwrap();

    let put_v2: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v2".to_vec()));
    storage
        .put_object(
            "lc-overwrite-bucket",
            "obj.txt",
            "text/plain",
            put_v2,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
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

    // A further overwrite must not restart the noncurrent clock of v1.
    let put_v3: maxio::storage::ByteStream = Box::pin(std::io::Cursor::new(b"v3".to_vec()));
    storage
        .put_object(
            "lc-overwrite-bucket",
            "obj.txt",
            "text/plain",
            put_v3,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
    assert_eq!(deleted, 1);

    assert!(
        storage
            .head_object_version("lc-overwrite-bucket", "obj.txt", &vid1)
            .await
            .is_err()
    );
    assert!(
        storage
            .head_object("lc-overwrite-bucket", "obj.txt")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_list_buckets_cold_cache_matches_per_bucket_loads() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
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
}

#[tokio::test]
async fn test_lifecycle_sweep_keeps_absent_object_under_marker() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "lc-marker-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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
            Default::default(),
            ObjectSideRows::default(),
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
            Default::default(),
            ObjectSideRows::default(),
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

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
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
}

#[tokio::test]
async fn test_batch_rollback_keeps_read_cache_consistent() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: "rollback-bucket".to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: true,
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
                .put_object(
                    "rollback-bucket",
                    key,
                    "text/plain",
                    stream,
                    None,
                    None,
                    Default::default(),
                    ObjectSideRows::default(),
                )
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
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_valid_keys_past_invalid_key() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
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

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
    assert_eq!(deleted, 3);
    for key in ["old-1.txt", "old-2.txt", "old-3.txt"] {
        assert!(storage.head_object("lc-invalid-key", key).await.is_err());
    }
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
        .put_object(
            bucket,
            key,
            "text/plain",
            body,
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_lifecycle_sweep_expires_exact_keys_across_buckets_and_pages() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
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

    let (deleted, _) = storage.lifecycle_sweep().await.unwrap();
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
}

#[tokio::test]
async fn test_migration_starts_the_clock_for_undated_noncurrent_versions() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let _storage = create_storage(data_dir, &database_url).await;
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();

    sql_query(
        "INSERT INTO buckets (name, created_at, versioning, owner_id, owner_display_name) \
         VALUES ('undated-bucket', NOW(), true, 'maxioadmin', 'maxioadmin')",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    sql_query(
        "INSERT INTO object_versions (bucket_id, key, version_id, size, etag, content_type, \
         last_modified, owner_id, owner_display_name, is_current, noncurrent_since) \
         SELECT id, 'obj.txt', v.version_id, 1, '\"x\"', 'text/plain', NOW(), 'maxioadmin', \
         'maxioadmin', v.is_current, v.noncurrent_since FROM buckets, (VALUES \
         ('undated', false, NULL), \
         ('dated', false, TIMESTAMPTZ '2026-01-01'), \
         ('current', true, NULL)) AS v(version_id, is_current, noncurrent_since) \
         WHERE name = 'undated-bucket'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();

    conn.batch_execute(include_str!(
        "../../src/db/migrations/20261230160000_backfill_noncurrent_since/up.sql"
    ))
    .await
    .unwrap();

    // Undated rows start now, never in the past, so no version expires early.
    let matching = sql_query(
        "SELECT 1 FROM object_versions WHERE \
         (version_id = 'undated' AND noncurrent_since > NOW() - INTERVAL '1 minute') \
         OR (version_id = 'dated' AND noncurrent_since = TIMESTAMPTZ '2026-01-01') \
         OR (version_id = 'current' AND noncurrent_since IS NULL)",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    assert_eq!(matching, 3);
}
