//! End-to-end overwrite tests with scripted row-write faults. Each test runs against a writeback
//! cache and a write-through cache where the scenario applies to both.

use maxio::storage::ObjectSideRows;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use diesel_async::RunQueryDsl;
use maxio::db::repos::KeyWrite;
use maxio::storage::blob::BlobStorage;
use maxio::storage::cache::CacheLayer;
use maxio::storage::compression::Compression;
use maxio::storage::compression_job::CompressOutcome;
use maxio::storage::{
    BatchDeleteObject, MetadataStore, ObjectMeta, ObjectStorage, PgMetadataStore, PutResult,
    Storage, StorageError, VersioningState,
};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use crate::common::*;
use crate::faulty_metadata::{
    COMPRESSION_JOB, FaultPlan, FaultyMetadataStore, HeldJobCall, WriteFault,
};

const BUCKET: &str = "fault-bucket";
const KEY: &str = "obj.txt";

/// A storage stack over a fresh database, with the row-write fault plan attached.
struct Fixture {
    storage: Arc<dyn Storage>,
    meta: Arc<dyn MetadataStore>,
    data_dir: PathBuf,
    plan: Arc<FaultPlan>,
    database_url: String,
    _tmp: TempDir,
}

async fn fixture(writeback: bool) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let database_url = start_postgres().await;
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
        database_url,
        _tmp: tmp,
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
            ObjectSideRows::default(),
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

/// A lost reply on the batched marker commit must still report every key as deleted, with one
/// marker per key rather than a second marker from a retry.
#[tokio::test]
async fn lost_batch_marker_reply_writes_one_marker_per_key() {
    const VERSIONED_BUCKET: &str = "fault-versioned";
    const KEYS: [&str; 3] = ["a.txt", "b.txt", "c.txt"];
    for writeback in MODES {
        let fixture = fixture(writeback).await;
        fixture
            .storage
            .create_bucket(&maxio::storage::BucketMeta {
                name: VERSIONED_BUCKET.to_string(),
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
        for key in KEYS {
            fixture
                .storage
                .put_object(
                    VERSIONED_BUCKET,
                    key,
                    "text/plain",
                    Box::pin(std::io::Cursor::new(b"data".to_vec())),
                    None,
                    None,
                    Default::default(),
                    Default::default(),
                )
                .await
                .unwrap();
        }
        fixture.plan.fail_next_object_write(WriteFault::LoseReply);
        let objects: Vec<maxio::storage::BatchDeleteObject> = KEYS
            .iter()
            .map(|key| maxio::storage::BatchDeleteObject {
                key: key.to_string(),
                version_id: None,
            })
            .collect();

        let results = fixture
            .storage
            .delete_objects_batch(VERSIONED_BUCKET, &objects)
            .await
            .unwrap();

        for (object, result) in &results {
            let deleted = result
                .as_ref()
                .unwrap_or_else(|error| panic!("{}: {error:?}", object.key));
            assert!(
                deleted.is_delete_marker,
                "{} writeback={writeback}",
                object.key
            );
        }
        let listed = fixture
            .storage
            .list_object_versions_page(VERSIONED_BUCKET, "", None, None, 100)
            .await
            .unwrap();
        for key in KEYS {
            let markers = listed
                .items
                .iter()
                .filter(|item| item.meta.key == key && item.meta.is_delete_marker)
                .count();
            assert_eq!(markers, 1, "{key} writeback={writeback}");
        }
    }
}

/// Objects written before versioning are the only copies of their bytes. A batch marker delete
/// after versioning is enabled must keep each one as its null version, with a writeback cache.
#[tokio::test]
async fn batch_delete_keeps_every_pre_versioning_null_with_writeback_cache() {
    let fixture = fixture(true).await;
    let keys: Vec<String> = (0..10)
        .map(|index| format!("cached-{index:02}.txt"))
        .collect();
    for key in &keys {
        put(&fixture.storage, key, format!("bytes of {key}").as_bytes())
            .await
            .unwrap();
    }
    fixture
        .storage
        .set_versioning_state(BUCKET, maxio::storage::VersioningState::Enabled)
        .await
        .unwrap();
    let objects: Vec<maxio::storage::BatchDeleteObject> = keys
        .iter()
        .map(|key| maxio::storage::BatchDeleteObject {
            key: key.clone(),
            version_id: None,
        })
        .collect();

    let results = fixture
        .storage
        .delete_objects_batch(BUCKET, &objects)
        .await
        .unwrap();

    for (object, result) in &results {
        result
            .as_ref()
            .unwrap_or_else(|error| panic!("{}: {error:?}", object.key));
    }
    for key in &keys {
        let (mut body, _meta) = fixture
            .storage
            .get_object_version(BUCKET, key, "null")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, format!("bytes of {key}").as_bytes(), "{key}");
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
        .create_multipart_upload(
            BUCKET,
            KEY,
            "text/plain",
            None,
            maxio::storage::ObjectSideRows::default(),
        )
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

/// A PUT on a key whose DELETE is paused inside its metadata call must wait for the key lock, so
/// the new bytes survive the delete's file removal.
#[tokio::test]
async fn put_waits_for_delete_paused_in_its_metadata_call() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    write_key(Arc::clone(&storage), payload(1)).await.unwrap();
    let paused = fixture.plan.hold_first_delete_object_meta();
    let delete = tokio::spawn({
        let storage = Arc::clone(&storage);
        async move { storage.delete_object(BUCKET, KEY).await }
    });
    reached(&paused, "the DELETE's metadata call").await;

    let mut put = tokio::spawn(write_key(Arc::clone(&storage), payload(2)));
    let put_finished = tokio::time::timeout(Duration::from_millis(300), &mut put).await;
    assert!(
        put_finished.is_err(),
        "the PUT finished while the DELETE still held the key lock"
    );

    paused.release();
    finished(delete, "the DELETE").await.unwrap();
    finished(put, "the PUT").await.unwrap();
    assert_eq!(read(&storage, KEY).await, payload(2));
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
        .create_multipart_upload(
            BUCKET,
            KEY,
            "text/plain",
            None,
            maxio::storage::ObjectSideRows::default(),
        )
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
    let database_url = start_postgres().await;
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
        side_rows: Default::default(),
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
            .create_multipart_upload(
                BUCKET,
                PHOTO_KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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
            .create_multipart_upload(
                BUCKET,
                KEY,
                "text/plain",
                None,
                maxio::storage::ObjectSideRows::default(),
            )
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

/// Size of the compressible objects; large enough that compressing one takes a while.
const PAYLOAD_LEN: usize = 8 * 1024 * 1024;
/// How long a competing task may stay blocked before the test calls it stuck behind the job.
const STUCK_AFTER: Duration = Duration::from_secs(10);

/// `PAYLOAD_LEN` bytes that compress well. `seed` changes the content, never the length.
fn payload(seed: u8) -> Vec<u8> {
    let line = format!("seed {seed:03} the quick brown fox jumps over the lazy dog\n");
    line.repeat(PAYLOAD_LEN / line.len() + 1).into_bytes()[..PAYLOAD_LEN].to_vec()
}

/// Writes `bytes` to `KEY` and returns the write's result, so tests can compare etags and versions.
async fn write_key(storage: Arc<dyn Storage>, bytes: Vec<u8>) -> Result<PutResult, StorageError> {
    storage
        .put_object(
            BUCKET,
            KEY,
            "application/octet-stream",
            Box::pin(std::io::Cursor::new(bytes)),
            None,
            None,
            Default::default(),
            Default::default(),
        )
        .await
}

/// Stores an uncompressed `payload(seed)` under `KEY`, so the compression job has work to do.
async fn raw_object(storage: &Arc<dyn Storage>, seed: u8) -> PutResult {
    storage
        .set_compression(BUCKET, Compression::None)
        .await
        .unwrap();
    write_key(Arc::clone(storage), payload(seed)).await.unwrap()
}

/// Runs the compression job on `KEY`, or on `version_id` if given, as its own task. The task
/// is scoped so the fault plan pauses only its metadata calls.
fn spawn_compression(
    storage: Arc<dyn Storage>,
    version_id: Option<String>,
) -> JoinHandle<Result<CompressOutcome, StorageError>> {
    tokio::spawn(COMPRESSION_JOB.scope((), async move {
        match version_id {
            Some(version_id) => storage.compress_version(BUCKET, KEY, &version_id).await,
            None => storage.compress_object(BUCKET, KEY).await,
        }
    }))
}

/// The job's held calls. The first read runs under the key lock. The second read is taken under
/// the lock again, just before the swap. The size record is the last call before the swap.
struct PausedJob {
    first_read: HeldJobCall,
    second_read: HeldJobCall,
    size_record: HeldJobCall,
}

fn pause_job(fixture: &Fixture, version_id: Option<&str>) -> PausedJob {
    let (read_method, record_method) = match version_id {
        Some(_) => ("get_object_version_meta", "set_version_compressed_size"),
        None => ("get_object_meta", "set_object_compressed_size"),
    };
    PausedJob {
        first_read: fixture.plan.hold_job_call(read_method, 1),
        second_read: fixture.plan.hold_job_call(read_method, 2),
        size_record: fixture.plan.hold_job_call(record_method, 1),
    }
}

/// Waits until the job has reached `step`, or fails the test.
async fn reached(held: &HeldJobCall, step: &str) {
    tokio::time::timeout(STUCK_AFTER, held.arrived())
        .await
        .unwrap_or_else(|_| panic!("compression job never reached {step}"));
}

/// Waits for a competing task to finish. A task still blocked behind the job's key lock fails.
async fn finished<T>(task: JoinHandle<T>, what: &str) -> T {
    tokio::time::timeout(STUCK_AFTER, task)
        .await
        .unwrap_or_else(|_| {
            panic!("{what} stayed blocked while the compression job held the key lock")
        })
        .expect("task panicked")
}

/// Polls until `condition` holds, failing the test after a deadline.
async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..400 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A write writes its temp file before it waits for the key lock, so a temp file means it is
/// queued behind the job.
async fn wait_for_queued_write(fixture: &Fixture) {
    wait_until("a competing write to queue behind the key lock", || {
        count_leftover_temp_files(fixture._tmp.path()) > 0
    })
    .await;
}

/// Overwrites `KEY` while the job is paused before its second read. The job must skip the object.
async fn overwrite_during_compression(writeback: bool) {
    let fixture = fixture(writeback).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let overwrite = tokio::spawn(write_key(Arc::clone(&storage), payload(2)));
    wait_for_queued_write(&fixture).await;
    paused.first_read.release();
    let written = finished(overwrite, "the overwrite").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped,
        "writeback={writeback}"
    );
    let (mut body, meta) = storage.get_object(BUCKET, KEY).await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, payload(2), "writeback={writeback}");
    assert_eq!(meta.etag, written.etag, "writeback={writeback}");
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn compression_job_does_not_block_a_put_on_the_key() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let put = tokio::spawn(write_key(Arc::clone(&storage), payload(2)));
    wait_for_queued_write(&fixture).await;
    paused.first_read.release();
    let written = finished(put, "the PUT").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    let (_, meta) = storage.get_object(BUCKET, KEY).await.unwrap();
    assert_eq!(meta.etag, written.etag);
    assert_eq!(read(&storage, KEY).await, payload(2));
}

#[tokio::test]
async fn compression_job_does_not_block_a_delete_on_the_key() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let delete = tokio::spawn({
        let storage = Arc::clone(&storage);
        async move { storage.delete_object(BUCKET, KEY).await }
    });
    paused.first_read.release();
    finished(delete, "the DELETE").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    assert!(matches!(
        storage.get_object(BUCKET, KEY).await,
        Err(StorageError::NotFound(_))
    ));
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn compression_job_does_not_block_a_bulk_delete_on_the_key() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let contexts_before = fixture.plan.put_context_calls();
    let bulk = tokio::spawn({
        let storage = Arc::clone(&storage);
        async move {
            let object = BatchDeleteObject {
                key: KEY.to_string(),
                version_id: None,
            };
            storage.delete_objects_batch(BUCKET, &[object]).await
        }
    });
    wait_until("the bulk delete to start", || {
        fixture.plan.put_context_calls() > contexts_before
    })
    .await;
    paused.first_read.release();
    let results = finished(bulk, "the bulk delete").await.unwrap();
    assert!(results.iter().all(|(_, outcome)| outcome.is_ok()));

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    assert!(matches!(
        storage.get_object(BUCKET, KEY).await,
        Err(StorageError::NotFound(_))
    ));
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn compression_job_skips_an_overwrite_with_the_same_length() {
    overwrite_during_compression(false).await;
}

#[tokio::test]
async fn compression_job_skips_an_overwrite_with_write_back_cache() {
    overwrite_during_compression(true).await;
}

#[tokio::test]
async fn compression_job_does_not_resurrect_a_deleted_object() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let delete = tokio::spawn({
        let storage = Arc::clone(&storage);
        async move { storage.delete_object(BUCKET, KEY).await }
    });
    paused.first_read.release();
    finished(delete, "the DELETE").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    assert!(matches!(
        storage.get_object(BUCKET, KEY).await,
        Err(StorageError::NotFound(_))
    ));
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn compression_job_skips_an_old_version_deleted_mid_compression() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    storage
        .set_compression(BUCKET, Compression::None)
        .await
        .unwrap();
    storage
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let old = write_key(Arc::clone(&storage), payload(1)).await.unwrap();
    write_key(Arc::clone(&storage), payload(2)).await.unwrap();
    let old_version = old.version_id.unwrap();
    let paused = pause_job(&fixture, Some(&old_version));
    let job = spawn_compression(Arc::clone(&storage), Some(old_version.clone()));
    reached(&paused.first_read, "its first metadata read").await;

    let delete = tokio::spawn({
        let storage = Arc::clone(&storage);
        let old_version = old_version.clone();
        async move {
            storage
                .delete_object_version(BUCKET, KEY, &old_version)
                .await
        }
    });
    paused.first_read.release();
    finished(delete, "the version DELETE").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    assert_eq!(read(&storage, KEY).await, payload(2));
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn compression_job_serves_the_promoted_version_after_current_is_deleted() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    storage
        .set_compression(BUCKET, Compression::None)
        .await
        .unwrap();
    storage
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    write_key(Arc::clone(&storage), payload(1)).await.unwrap();
    let current = write_key(Arc::clone(&storage), payload(2)).await.unwrap();
    let current_version = current.version_id.unwrap();
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;

    let delete = tokio::spawn({
        let storage = Arc::clone(&storage);
        async move {
            storage
                .delete_object_version(BUCKET, KEY, &current_version)
                .await
        }
    });
    paused.first_read.release();
    finished(delete, "the version DELETE").await.unwrap();

    reached(&paused.second_read, "its second metadata read").await;
    paused.second_read.release();
    paused.size_record.release();
    assert_eq!(
        finished(job, "the compression job").await.unwrap(),
        CompressOutcome::Skipped
    );
    assert_eq!(read(&storage, KEY).await, payload(1));
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

#[tokio::test]
async fn aborting_compression_at_its_second_read_removes_the_temp_file() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let paused = pause_job(&fixture, None);
    let job = spawn_compression(Arc::clone(&storage), None);
    reached(&paused.first_read, "its first metadata read").await;
    paused.first_read.release();

    reached(&paused.second_read, "its second metadata read").await;
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 1);
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    assert_eq!(count_leftover_temp_files(fixture._tmp.path()), 0);
}

/// A row stored as `dir//obj.txt` before such keys were refused shares its file with
/// `dir/obj.txt`, whose writes the job cannot see, so the job must leave the file alone.
#[tokio::test]
async fn compression_job_skips_rows_with_a_non_canonical_key() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    storage
        .put_object(
            BUCKET,
            "dir/obj.txt",
            "application/octet-stream",
            Box::pin(std::io::Cursor::new(payload(1))),
            None,
            None,
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let pool = maxio::db::create_pool(&fixture.database_url, Default::default())
        .await
        .unwrap();
    let mut connection = pool.get().await.unwrap();
    let renamed =
        diesel::sql_query("UPDATE objects SET key = 'dir//obj.txt' WHERE key = 'dir/obj.txt'")
            .execute(&mut *connection)
            .await
            .unwrap();
    assert_eq!(renamed, 1);

    assert_eq!(
        storage
            .compress_object(BUCKET, "dir//obj.txt")
            .await
            .unwrap(),
        CompressOutcome::Skipped
    );
}

/// Runs the compression job on `KEY`, or on `version_id` if given, to completion.
async fn compress_to_completion(
    storage: &Arc<dyn Storage>,
    version_id: Option<&str>,
) -> CompressOutcome {
    COMPRESSION_JOB
        .scope((), async {
            match version_id {
                Some(version_id) => storage.compress_version(BUCKET, KEY, version_id).await,
                None => storage.compress_object(BUCKET, KEY).await,
            }
        })
        .await
        .unwrap()
}

/// Reads a whole body into memory.
async fn body_bytes(mut body: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    bytes
}

/// A reader holding the row from before the compression swap still gets the plain bytes.
#[tokio::test]
async fn open_range_with_a_pre_compression_row_serves_plain_bytes() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    let old_meta = storage.head_object(BUCKET, KEY).await.unwrap();

    assert!(matches!(
        compress_to_completion(&storage, None).await,
        CompressOutcome::Compressed { .. }
    ));
    assert!(
        storage
            .head_object(BUCKET, KEY)
            .await
            .unwrap()
            .compressed_size
            .is_some()
    );

    let body = storage
        .open_range(BUCKET, KEY, &old_meta, 0, old_meta.size)
        .await
        .unwrap();
    assert_eq!(body_bytes(body).await, payload(1));
}

/// Version counterpart of `open_range_with_a_pre_compression_row_serves_plain_bytes`.
#[tokio::test]
async fn open_version_range_with_a_pre_compression_row_serves_plain_bytes() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    storage
        .set_compression(BUCKET, Compression::None)
        .await
        .unwrap();
    storage
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let old = write_key(Arc::clone(&storage), payload(1)).await.unwrap();
    write_key(Arc::clone(&storage), payload(2)).await.unwrap();
    let old_version = old.version_id.unwrap();
    let old_meta = storage
        .head_object_version(BUCKET, KEY, &old_version)
        .await
        .unwrap();

    assert!(matches!(
        compress_to_completion(&storage, Some(&old_version)).await,
        CompressOutcome::Compressed { .. }
    ));

    let body = storage
        .open_version_range(BUCKET, KEY, &old_meta, 0, old_meta.size)
        .await
        .unwrap();
    assert_eq!(body_bytes(body).await, payload(1));
}

/// A GET after the swap must not fail when the object read cache held the raw row.
#[tokio::test]
async fn get_object_after_compression_with_a_cached_raw_row_serves_plain_bytes() {
    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    raw_object(&storage, 1).await;
    assert_eq!(read(&storage, KEY).await, payload(1));

    assert!(matches!(
        compress_to_completion(&storage, None).await,
        CompressOutcome::Compressed { .. }
    ));

    assert_eq!(read(&storage, KEY).await, payload(1));
}

/// Stores `bytes` under `key` in the versioned test bucket.
async fn put_bytes(storage: &Arc<dyn Storage>, key: &str, bytes: Vec<u8>) -> PutResult {
    storage
        .put_object(
            BUCKET,
            key,
            "application/octet-stream",
            Box::pin(std::io::Cursor::new(bytes)),
            None,
            None,
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap()
}

/// Full, range and versioned GETs keep returning exact bytes while the job compresses the
/// current objects and their old versions. Nothing sleeps: the readers and the job run as
/// concurrent tasks for the whole test.
#[tokio::test]
async fn reads_stay_exact_while_objects_are_compressed() {
    const KEYS: [&str; 2] = ["stress-0.bin", "stress-1.bin"];
    const ROUNDS: usize = 3;
    const READERS: usize = 3;
    const RANGE_OFFSET: u64 = 1000;
    const RANGE_LENGTH: u64 = 100_000;

    let fixture = fixture(false).await;
    let storage = Arc::clone(&fixture.storage);
    storage
        .set_compression(BUCKET, Compression::None)
        .await
        .unwrap();
    storage
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    // Each entry: key, old version id, old bytes, current bytes.
    let mut objects = Vec::new();
    for (index, key) in KEYS.iter().enumerate() {
        let seed = index as u8 * 10;
        let old = put_bytes(&storage, key, payload(seed + 1)).await;
        put_bytes(&storage, key, payload(seed + 2)).await;
        objects.push((
            *key,
            old.version_id.unwrap(),
            payload(seed + 1),
            payload(seed + 2),
        ));
    }
    let objects = Arc::new(objects);

    let compressor = tokio::spawn({
        let storage = Arc::clone(&storage);
        let objects = Arc::clone(&objects);
        async move {
            for (key, old_version, _, _) in objects.iter() {
                COMPRESSION_JOB
                    .scope((), async {
                        storage.compress_object(BUCKET, key).await.unwrap();
                        storage
                            .compress_version(BUCKET, key, old_version)
                            .await
                            .unwrap();
                    })
                    .await;
            }
        }
    });
    let mut readers = Vec::new();
    for _ in 0..READERS {
        readers.push(tokio::spawn({
            let storage = Arc::clone(&storage);
            let objects = Arc::clone(&objects);
            async move {
                for _ in 0..ROUNDS {
                    for (key, old_version, old_bytes, current_bytes) in objects.iter() {
                        let (body, _) = storage.get_object(BUCKET, key).await.unwrap();
                        assert!(
                            body_bytes(body).await == *current_bytes,
                            "full GET of {key}"
                        );

                        let (body, _) = storage
                            .get_object_range(BUCKET, key, RANGE_OFFSET, RANGE_LENGTH)
                            .await
                            .unwrap();
                        let range_end = (RANGE_OFFSET + RANGE_LENGTH) as usize;
                        assert!(
                            body_bytes(body).await
                                == current_bytes[RANGE_OFFSET as usize..range_end],
                            "range GET of {key}"
                        );

                        let (body, _) = storage
                            .get_object_version(BUCKET, key, old_version)
                            .await
                            .unwrap();
                        assert!(
                            body_bytes(body).await == *old_bytes,
                            "versioned GET of {key}"
                        );
                    }
                }
            }
        }));
    }

    compressor.await.expect("compressor panicked");
    for reader in readers {
        reader.await.expect("reader saw a failed or wrong read");
    }
    for (key, _, _, _) in objects.iter() {
        assert!(
            storage
                .head_object(BUCKET, key)
                .await
                .unwrap()
                .compressed_size
                .is_some(),
            "{key} was never compressed"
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
