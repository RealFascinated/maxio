//! End-to-end overwrite tests with scripted row-write faults. Each test runs against a writeback
//! cache and a write-through cache where the scenario applies to both.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use maxio::db::repos::KeyWrite;
use maxio::storage::blob::BlobStorage;
use maxio::storage::cache::CacheLayer;
use maxio::storage::{
    MetadataStore, ObjectMeta, ObjectStorage, PgMetadataStore, Storage, StorageError,
    VersioningState,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

use crate::common::*;
use crate::faulty_metadata::{FaultPlan, FaultyMetadataStore, WriteFault};

const BUCKET: &str = "fault-bucket";
const KEY: &str = "obj.txt";

/// A storage stack over a fresh database, with the row-write fault plan attached.
struct Fixture {
    storage: Arc<dyn Storage>,
    meta: Arc<dyn MetadataStore>,
    data_dir: PathBuf,
    plan: Arc<FaultPlan>,
    _tmp: TempDir,
    _postgres: testcontainers::ContainerAsync<testcontainers_modules::postgres::Postgres>,
}

async fn fixture(writeback: bool) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let (postgres, database_url) = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let plan = Arc::new(FaultPlan::default());
    let writer_pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let writer: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(writer_pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let real: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let meta: Arc<dyn MetadataStore> = Arc::new(FaultyMetadataStore {
        inner: real,
        plan: Arc::clone(&plan),
        writer,
    });
    let cache = Arc::new(
        CacheLayer::new(
            &cache_dir,
            PathBuf::from(&data_dir).join("buckets"),
            1024 * 1024 * 1024,
            writeback,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(&data_dir).await.unwrap().with_cache(cache);
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, Arc::clone(&meta)));
    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: BUCKET.to_string(),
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
    Fixture {
        storage,
        meta,
        data_dir: PathBuf::from(data_dir),
        plan,
        _tmp: tmp,
        _postgres: postgres,
    }
}

async fn put(storage: &Arc<dyn Storage>, key: &str, bytes: &[u8]) -> Result<(), String> {
    storage
        .put_object(
            BUCKET,
            key,
            "text/plain",
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            None,
            None,
            Default::default(),
        )
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

async fn read(storage: &Arc<dyn Storage>, key: &str) -> Vec<u8> {
    let (mut body, _meta) = storage.get_object(BUCKET, key).await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    bytes
}

/// Both cache modes: the scenarios must hold whether the cache is written back or through.
const MODES: [bool; 2] = [true, false];

#[tokio::test]
async fn lost_commit_reply_with_equal_size_serves_new_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);

        put(&fixture.storage, KEY, b"bbbb").await.unwrap();

        assert_eq!(
            read(&fixture.storage, KEY).await,
            b"bbbb",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn lost_commit_reply_with_different_size_serves_new_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);

        put(&fixture.storage, KEY, b"bbbbbbbb").await.unwrap();

        assert_eq!(
            read(&fixture.storage, KEY).await,
            b"bbbbbbbb",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn failed_row_write_keeps_old_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        assert!(put(&fixture.storage, KEY, b"bbbbbbbb").await.is_err());

        assert_eq!(
            read(&fixture.storage, KEY).await,
            b"aaaa",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn failed_row_write_on_copy_style_overwrite_keeps_old_bytes() {
    // CopyObject stores its destination through the same row write as a PUT.
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, "src.txt", b"cccccccc").await.unwrap();
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        let source = read(&fixture.storage, "src.txt").await;
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        assert!(put(&fixture.storage, KEY, &source).await.is_err());

        assert_eq!(
            read(&fixture.storage, KEY).await,
            b"aaaa",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn multipart_complete_row_failure_keeps_old_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let part = storage
            .upload_part(
                BUCKET,
                &upload.upload_id,
                1,
                Box::pin(std::io::Cursor::new(b"cccccccc".to_vec())),
                None,
                Default::default(),
            )
            .await
            .unwrap();
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        let completed = storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, part.etag.clone())])
            .await;

        assert!(completed.is_err());
        assert_eq!(read(storage, KEY).await, b"aaaa", "writeback={writeback}");
    }
}

#[tokio::test]
async fn multipart_complete_lost_reply_serves_new_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let part = storage
            .upload_part(
                BUCKET,
                &upload.upload_id,
                1,
                Box::pin(std::io::Cursor::new(b"cccccccc".to_vec())),
                None,
                Default::default(),
            )
            .await
            .unwrap();
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);

        storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, part.etag.clone())])
            .await
            .unwrap();

        assert_eq!(
            read(storage, KEY).await,
            b"cccccccc",
            "writeback={writeback}"
        );
    }
}

/// Starts a multipart upload with part 1 holding `first`, returning the upload id and part etag.
async fn upload_first_part(storage: &Arc<dyn Storage>, first: &[u8]) -> (String, String) {
    let upload = storage
        .create_multipart_upload(BUCKET, KEY, "text/plain", None)
        .await
        .unwrap();
    let part = storage
        .upload_part(
            BUCKET,
            &upload.upload_id,
            1,
            Box::pin(std::io::Cursor::new(first.to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap();
    (upload.upload_id, part.etag)
}

#[tokio::test]
async fn lost_part_reply_on_reupload_serves_new_part() {
    let fixture = fixture(false).await;
    let storage = &fixture.storage;
    let (upload_id, _old_etag) = upload_first_part(storage, b"aaaa").await;
    fixture.plan.fail_next_part_write(WriteFault::LoseReply);

    let new_part = storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(std::io::Cursor::new(b"bbbbbbbb".to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap();
    storage
        .complete_multipart_upload(BUCKET, KEY, &upload_id, &[(1, new_part.etag)])
        .await
        .unwrap();

    assert_eq!(read(storage, KEY).await, b"bbbbbbbb");
}

#[tokio::test]
async fn failed_part_row_write_keeps_previous_part() {
    let fixture = fixture(false).await;
    let storage = &fixture.storage;
    let (upload_id, old_etag) = upload_first_part(storage, b"aaaa").await;
    fixture
        .plan
        .fail_next_part_write(WriteFault::FailBeforeWrite);

    let reupload = storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(std::io::Cursor::new(b"bbbbbbbb".to_vec())),
            None,
            Default::default(),
        )
        .await;
    assert!(reupload.is_err());
    storage
        .complete_multipart_upload(BUCKET, KEY, &upload_id, &[(1, old_etag)])
        .await
        .unwrap();

    assert_eq!(read(storage, KEY).await, b"aaaa");
}

/// Where the blob layer keeps `KEY`'s version payload named `file_id` in `fixture`'s data dir.
fn version_file(fixture: &Fixture, file_id: &str) -> PathBuf {
    fixture
        .data_dir
        .join("buckets")
        .join(BUCKET)
        .join(".versions")
        .join(KEY)
        .join(format!("{file_id}.data"))
}

#[tokio::test]
async fn deleting_latest_version_promotes_null_with_its_bytes() {
    const LATEST_ID: &str = "9999999999999999-00000001";
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        storage
            .set_versioning_state(BUCKET, VersioningState::Suspended)
            .await
            .unwrap();
        put(storage, KEY, b"null bytes").await.unwrap();
        storage.drain_publish_tasks(Duration::from_secs(10)).await;

        let null_meta = fixture
            .meta
            .get_object_version_meta(BUCKET, KEY, "null")
            .await
            .unwrap();
        let null_path = version_file(&fixture, &null_meta.version_file_id());
        std::fs::create_dir_all(null_path.parent().unwrap()).unwrap();
        std::fs::write(&null_path, b"null bytes").unwrap();

        // A newer version demotes the null row. A normal PUT does not do that until the write path
        // keeps null rows, so the commit is written directly.
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        let latest = ObjectMeta {
            version_id: Some(LATEST_ID.to_string()),
            size: 13,
            ..null_meta
        };
        fixture
            .meta
            .commit_key_write(BUCKET, KeyWrite::Version(&latest))
            .await
            .unwrap();
        std::fs::write(version_file(&fixture, LATEST_ID), b"current bytes").unwrap();

        storage
            .delete_object_version(BUCKET, KEY, LATEST_ID)
            .await
            .unwrap();
        storage.drain_publish_tasks(Duration::from_secs(10)).await;
        assert_eq!(read(storage, KEY).await, b"null bytes");
        // Promotion restores the payload file, so the flat file holds the null's bytes too.
        let flat_path = fixture.data_dir.join("buckets").join(BUCKET).join(KEY);
        assert_eq!(std::fs::read(flat_path).unwrap(), b"null bytes");
    }
}

#[tokio::test]
async fn deleting_null_current_keeps_promoted_bytes_after_background_unlink() {
    // Several keys per fixture give the write-back unlink task more chances to run late.
    const ROUNDS: usize = 10;
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        let mut keys = Vec::new();
        for round in 0..ROUNDS {
            let key = format!("{KEY}-{round}");
            storage
                .set_versioning_state(BUCKET, VersioningState::Enabled)
                .await
                .unwrap();
            put(storage, &key, b"one").await.unwrap();
            storage
                .set_versioning_state(BUCKET, VersioningState::Suspended)
                .await
                .unwrap();
            put(storage, &key, b"null bytes").await.unwrap();
            storage.drain_publish_tasks(Duration::from_secs(10)).await;

            storage
                .delete_object_version(BUCKET, &key, "null")
                .await
                .unwrap();
            keys.push(key);
        }
        storage.drain_publish_tasks(Duration::from_secs(10)).await;
        // The write-back unlink runs in a spawned task, so give it time to finish.
        tokio::time::sleep(Duration::from_millis(200)).await;
        for key in &keys {
            assert_eq!(read(storage, key).await, b"one", "key {key}");
        }
    }
}

#[tokio::test]
async fn request_dropped_during_slow_successful_write_still_commits_consistently() {
    let fixture = fixture(true).await;
    let storage = Arc::clone(&fixture.storage);
    put(&storage, KEY, b"aaaa").await.unwrap();
    fixture
        .plan
        .fail_next_object_write(WriteFault::Slow(Duration::from_secs(1)));

    // The request is cancelled while its row write is still waiting.
    let request_storage = Arc::clone(&storage);
    let request = tokio::spawn(async move { put(&request_storage, KEY, b"bbbbbbbb").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    request.abort();

    storage.drain_publish_tasks(Duration::from_secs(10)).await;
    assert_eq!(read(&storage, KEY).await, b"bbbbbbbb");
}

#[tokio::test]
async fn drain_publish_tasks_waits_for_running_publish() {
    let fixture = fixture(true).await;
    let storage = Arc::clone(&fixture.storage);
    put(&storage, KEY, b"aaaa").await.unwrap();
    fixture
        .plan
        .fail_next_object_write(WriteFault::Slow(Duration::from_secs(1)));

    let put_storage = Arc::clone(&storage);
    let put_task = tokio::spawn(async move { put(&put_storage, KEY, b"bbbbbbbb").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    storage.drain_publish_tasks(Duration::from_secs(10)).await;

    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "drain returned before the publish finished: {:?}",
        started.elapsed()
    );
    assert!(put_task.is_finished());
    assert_eq!(read(&storage, KEY).await, b"bbbbbbbb");
}

#[tokio::test]
async fn lost_reply_leaves_read_cache_stale() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        put(&fixture.storage, KEY, b"aaaa").await.unwrap();
        assert_eq!(read(&fixture.storage, KEY).await, b"aaaa");
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);
        put(&fixture.storage, KEY, b"bbbbbbbb").await.unwrap();
        assert_eq!(
            read(&fixture.storage, KEY).await,
            b"bbbbbbbb",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn lost_reply_on_part_breaks_complete() {
    let fixture = fixture(false).await;
    let upload = fixture
        .storage
        .create_multipart_upload(BUCKET, KEY, "text/plain", None)
        .await
        .unwrap();
    let part = |bytes: &'static [u8]| {
        fixture.storage.upload_part(
            BUCKET,
            &upload.upload_id,
            1,
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            None,
            Default::default(),
        )
    };
    part(b"aaaa").await.unwrap();
    fixture.plan.fail_next_part_write(WriteFault::LoseReply);
    let second = part(b"bbbbbbbb").await.unwrap();
    let done = fixture
        .storage
        .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, second.etag.clone())])
        .await;
    assert!(done.is_ok(), "complete failed: {:?}", done.err());
}

#[tokio::test]
async fn lost_part_reply_keeps_the_other_parts_listed() {
    for fault in [WriteFault::LoseReply, WriteFault::FailBeforeWrite] {
        let fixture = fixture(false).await;
        let storage = &fixture.storage;
        let (upload_id, _old_etag) = upload_first_part(storage, b"aaaa").await;
        storage
            .upload_part(
                BUCKET,
                &upload_id,
                2,
                Box::pin(std::io::Cursor::new(b"cccc".to_vec())),
                None,
                Default::default(),
            )
            .await
            .unwrap();
        fixture.plan.fail_next_part_write(fault);
        let _ = storage
            .upload_part(
                BUCKET,
                &upload_id,
                1,
                Box::pin(std::io::Cursor::new(b"bbbb".to_vec())),
                None,
                Default::default(),
            )
            .await;

        let (parts, _) = storage
            .list_parts(BUCKET, &upload_id, None, 1000)
            .await
            .unwrap();
        let numbers: Vec<u32> = parts.iter().map(|part| part.part_number).collect();
        assert_eq!(numbers, vec![1, 2]);
    }
}

/// A restarted server has no cached upload. The first part it takes must not hide the parts
/// uploaded before the restart, or completing the upload fails with a missing part.
#[tokio::test]
async fn part_uploaded_after_a_restart_keeps_earlier_parts_listed() {
    let (_postgres, database_url) = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let mut stores = Vec::new();
    for _ in 0..2 {
        let pool = maxio::db::create_pool(&database_url, Default::default())
            .await
            .unwrap();
        stores.push(PgMetadataStore::new(
            Arc::new(pool),
            maxio::config::MemoryCacheLimits::default(),
        ));
    }
    let (before_restart, after_restart) = (&stores[0], &stores[1]);
    before_restart
        .create_bucket(&maxio::storage::BucketMeta {
            name: BUCKET.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: false,
            cors_rules: None,
            owner_id: maxio::iam::ROOT_CANONICAL_ID.to_string(),
            owner_display_name: maxio::iam::ROOT_DISPLAY_NAME.to_string(),
            acl: None,
            policy: None,
        })
        .await
        .unwrap();
    let upload = maxio::storage::MultipartUploadMeta {
        upload_id: "restart-upload".to_string(),
        bucket: BUCKET.to_string(),
        key: KEY.to_string(),
        content_type: "text/plain".to_string(),
        initiated: "2026-06-07T00:00:00.000Z".to_string(),
        checksum_algorithm: None,
    };
    let part = |part_number: u32| maxio::storage::PartMeta {
        part_number,
        etag: format!("\"etag-{part_number}\""),
        size: 4,
        last_modified: "2026-06-07T00:00:00.000Z".to_string(),
        checksum_algorithm: None,
        checksum_value: None,
    };
    before_restart
        .create_multipart_upload(&upload)
        .await
        .unwrap();
    before_restart
        .upsert_part(&upload.upload_id, &part(1))
        .await
        .unwrap();

    after_restart
        .get_multipart_upload(&upload.upload_id)
        .await
        .unwrap();
    after_restart
        .upsert_part(&upload.upload_id, &part(2))
        .await
        .unwrap();
    let (_, parts) = after_restart
        .load_multipart_session(&upload.upload_id)
        .await
        .unwrap();
    let numbers: Vec<u32> = parts.iter().map(|part| part.part_number).collect();
    assert_eq!(numbers, vec![1, 2]);
}

/// Uploads a single part of `bytes` and returns its etag.
async fn upload_one_part(storage: &Arc<dyn Storage>, upload_id: &str, bytes: &[u8]) -> String {
    storage
        .upload_part(
            BUCKET,
            upload_id,
            1,
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            None,
            Default::default(),
        )
        .await
        .unwrap()
        .etag
}

/// Polls until `key` reads back as `expected`, for work that finishes after its request ended.
async fn wait_for_bytes(storage: &Arc<dyn Storage>, key: &str, expected: &[u8]) {
    for _ in 0..100 {
        if let Ok((mut body, _meta)) = storage.get_object(BUCKET, key).await {
            let mut bytes = Vec::new();
            body.read_to_end(&mut bytes).await.unwrap();
            if bytes == expected {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{key} never read back as {expected:?}");
}

/// Already-compressed keys skip compression, so a single part moves straight into the object.
const PHOTO_KEY: &str = "photo.jpg";

#[tokio::test]
async fn multipart_single_part_row_failure_then_retry_completes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, PHOTO_KEY, "text/plain", None)
            .await
            .unwrap();
        let etag = upload_one_part(storage, &upload.upload_id, b"cccccccc").await;
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        let failed = storage
            .complete_multipart_upload(BUCKET, PHOTO_KEY, &upload.upload_id, &[(1, etag.clone())])
            .await;
        assert!(failed.is_err(), "writeback={writeback}");

        storage
            .complete_multipart_upload(BUCKET, PHOTO_KEY, &upload.upload_id, &[(1, etag)])
            .await
            .unwrap_or_else(|error| panic!("writeback={writeback}: retry failed: {error:?}"));
        assert_eq!(
            read(storage, PHOTO_KEY).await,
            b"cccccccc",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn multipart_dropped_complete_still_finishes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let etag = upload_one_part(storage, &upload.upload_id, b"cccccccc").await;

        // A zero timeout drops the Complete future after its first poll, as a disconnect would.
        let dropped = tokio::time::timeout(
            Duration::ZERO,
            storage.complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, etag)]),
        )
        .await;
        assert!(dropped.is_err(), "writeback={writeback}");

        wait_for_bytes(storage, KEY, b"cccccccc").await;
    }
}

#[tokio::test]
async fn multipart_repeated_complete_returns_same_result_without_new_version() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let etag = upload_one_part(storage, &upload.upload_id, b"cccccccc").await;
        let parts = [(1, etag)];

        let first = storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &parts)
            .await
            .unwrap();
        let second = storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &parts)
            .await
            .unwrap();

        assert_eq!(second.etag, first.etag, "writeback={writeback}");
        assert_eq!(second.version_id, first.version_id, "writeback={writeback}");
        let versions = storage
            .list_object_versions_page(BUCKET, KEY, None, None, 10)
            .await
            .unwrap();
        assert_eq!(versions.items.len(), 1, "writeback={writeback}");
    }
}

#[tokio::test]
async fn multipart_complete_with_other_parts_or_key_is_no_such_upload() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let etag = upload_one_part(storage, &upload.upload_id, b"cccccccc").await;
        storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, etag.clone())])
            .await
            .unwrap();

        let other_parts = storage
            .complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &[(1, "\"0000\"".into())])
            .await;
        assert!(
            matches!(other_parts, Err(StorageError::UploadNotFound(_))),
            "writeback={writeback}"
        );
        let other_key = storage
            .complete_multipart_upload(BUCKET, "other.txt", &upload.upload_id, &[(1, etag)])
            .await;
        assert!(
            matches!(other_key, Err(StorageError::UploadNotFound(_))),
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn multipart_abort_racing_complete_has_one_winner() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        let upload = storage
            .create_multipart_upload(BUCKET, KEY, "text/plain", None)
            .await
            .unwrap();
        let etag = upload_one_part(storage, &upload.upload_id, b"cccccccc").await;
        let parts = [(1, etag)];

        let (completed, aborted) = tokio::join!(
            storage.complete_multipart_upload(BUCKET, KEY, &upload.upload_id, &parts),
            storage.abort_multipart_upload(BUCKET, &upload.upload_id),
        );

        assert!(
            completed.is_ok() != aborted.is_ok(),
            "writeback={writeback}: complete={:?} abort={:?}",
            completed.err(),
            aborted
        );
    }
}

/// Names of the payload files kept for `KEY` in `fixture`'s data dir, sorted.
fn version_file_names(fixture: &Fixture) -> Vec<String> {
    let versions_dir = fixture
        .data_dir
        .join("buckets")
        .join(BUCKET)
        .join(".versions")
        .join(KEY);
    let mut names: Vec<String> = std::fs::read_dir(versions_dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn failed_versioned_commit_keeps_old_bytes() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        put(storage, KEY, b"aaaa").await.unwrap();
        let files_before = version_file_names(&fixture);
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        assert!(put(storage, KEY, b"bbbbbbbb").await.is_err());

        assert_eq!(read(storage, KEY).await, b"aaaa", "writeback={writeback}");
        assert_eq!(
            version_file_names(&fixture),
            files_before,
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn lost_reply_versioned_commit_keeps_version_file() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        put(storage, KEY, b"aaaa").await.unwrap();
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);

        put(storage, KEY, b"bbbbbbbb").await.unwrap();

        let current = fixture.meta.get_object_meta(BUCKET, KEY).await.unwrap();
        let file_id = current.version_id.unwrap();
        assert_eq!(
            std::fs::read(version_file(&fixture, &file_id)).unwrap(),
            b"bbbbbbbb",
            "writeback={writeback}"
        );
        assert_eq!(
            read(storage, KEY).await,
            b"bbbbbbbb",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn multipart_complete_keeps_the_null_version() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        put(storage, KEY, b"aaaa").await.unwrap();
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        let (upload_id, etag) = upload_first_part(storage, b"cccccccc").await;

        storage
            .complete_multipart_upload(BUCKET, KEY, &upload_id, &[(1, etag)])
            .await
            .unwrap();

        let null_meta = fixture
            .meta
            .get_object_version_meta(BUCKET, KEY, "null")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(version_file(&fixture, &null_meta.version_file_id())).unwrap(),
            b"aaaa",
            "writeback={writeback}"
        );
    }
}

#[tokio::test]
async fn failed_delete_marker_commit_keeps_the_object() {
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        let storage = &fixture.storage;
        storage
            .set_versioning_state(BUCKET, VersioningState::Enabled)
            .await
            .unwrap();
        put(storage, KEY, b"aaaa").await.unwrap();
        let files_before = version_file_names(&fixture);
        fixture
            .plan
            .fail_next_object_write(WriteFault::FailBeforeWrite);

        assert!(storage.delete_object(BUCKET, KEY).await.is_err());

        assert_eq!(read(storage, KEY).await, b"aaaa", "writeback={writeback}");
        assert_eq!(
            version_file_names(&fixture),
            files_before,
            "writeback={writeback}"
        );
    }
}
