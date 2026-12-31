use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use maxio::metrics::MetricsRegistry;
use maxio::metrics::cache_name::OBJECT_DISK;
use maxio::storage::blob::{
    BlobStorage, IO_BUFFER_SIZE, PublishedFile, TempPathGuard, TempSweepScope,
    publish_file_over_previous, stream_to_writer,
};
use maxio::storage::cache::{CacheLayer, PayloadRows, decode_index, encode_index};
use maxio::storage::compression::{Compression, PayloadEncoder};
use maxio::storage::disk_cache_state::DiskCacheState;
use maxio::storage::{ByteStream, ObjectMeta, PartMeta, StorageError, validate_bucket_name};
use tempfile::TempDir;
use tokio::io::{AsyncRead, BufWriter, ReadBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::fixtures::object_meta_fixture;

/// Stages and publishes a part the way an upload does; returns its etag and size.
async fn write_test_part(
    blobs: &BlobStorage,
    bucket: &str,
    upload_id: &str,
    part_number: u32,
    body: ByteStream,
) -> (String, u64) {
    let staged = blobs
        .stage_part(bucket, body, None, &Default::default())
        .await
        .unwrap();
    let result = (staged.etag.clone(), staged.size);
    let part_path = blobs.part_path(bucket, upload_id, part_number);
    publish_file_over_previous(staged.temp, part_path, blobs.new_temp_path(bucket))
        .await
        .unwrap()
        .commit(&tokio_util::task::TaskTracker::new());
    result
}

#[test]
fn rejects_path_like_bucket_names() {
    for name in [
        "../evil",
        "a/b",
        "ab",
        "evil..bucket",
        "Uppercase",
        "a.-b",
        "a-.b",
        "192.168.0.1",
    ] {
        assert!(
            validate_bucket_name(name).is_err(),
            "{name} should be invalid"
        );
    }
}

#[test]
fn accepts_s3_style_bucket_name() {
    assert!(validate_bucket_name("prod-logs.2026").is_ok());
}

#[test]
fn cache_index_roundtrip() {
    let entries = vec![
        ("bucket-a".into(), "path/obj.txt".into(), 42u64),
        ("bucket-b".into(), "folder/".into(), 0u64),
    ];
    let mut dirty = HashSet::new();
    dirty.insert(("bucket-a".into(), "path/obj.txt".into()));
    let data = encode_index(&entries, &dirty).unwrap();
    let (decoded_entries, decoded_dirty) = decode_index(&data).unwrap();
    assert_eq!(decoded_entries, entries);
    assert_eq!(decoded_dirty, dirty);
}

#[test]
fn disk_cache_state_pop_clean_lru_after_mark_dirty() {
    let state = DiskCacheState::new();
    for i in 0..100 {
        state.record_hit_sync("bucket-a", &format!("key-{i}"), 100);
    }
    for i in (0..100).step_by(2) {
        state.mark_dirty_sync("bucket-a", &format!("key-{i}"), 100);
    }

    let mut pops = 0usize;
    while state.pop_clean_lru().is_some() {
        pops += 1;
    }
    assert_eq!(pops, 50, "every clean entry should be evictable");
    assert_eq!(state.dirty_count(), 50);
    assert_eq!(state.entry_count(), 50);
}

#[test]
fn disk_cache_state_entry_count_tracks_objects_not_bytes() {
    let state = DiskCacheState::new();
    state.record_hit_sync("bucket-a", "small.txt", 128);
    state.record_hit_sync("bucket-a", "large.bin", 64 * 1024 * 1024);
    assert_eq!(state.entry_count(), 2);
    assert_eq!(state.total_size(), 128 + 64 * 1024 * 1024);

    state.mark_dirty_sync("bucket-a", "small.txt", 256);
    assert_eq!(state.entry_count(), 2);

    state.remove_sync("bucket-a", "large.bin");
    assert_eq!(state.entry_count(), 1);
    assert_eq!(state.total_size(), 256);
}

#[tokio::test]
async fn cache_flush_dirty_after_restart() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();

    let cache_path = cache_root
        .path()
        .join("buckets")
        .join("bucket-a")
        .join("obj.txt");
    tokio::fs::create_dir_all(cache_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&cache_path, b"cached payload")
        .await
        .unwrap();

    let layer = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    layer.clone().spawn_scan_task();

    let data_path = data_buckets.join("bucket-a").join("obj.txt");
    assert!(
        !tokio::fs::try_exists(&data_path).await.unwrap(),
        "data dir should not have the object before flush"
    );

    layer.flush_dirty().await.unwrap();

    let data = tokio::fs::read(&data_path).await.unwrap();
    assert_eq!(data, b"cached payload");
}

#[tokio::test]
async fn cache_flush_dirty_immediately_after_index_load() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();

    let cache_path = cache_root
        .path()
        .join("buckets")
        .join("bucket-a")
        .join("obj.txt");
    let layer = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    // The index is only saved once the startup scan is done, which the flush waits for.
    layer.clone().spawn_scan_task();
    layer.flush_dirty().await.unwrap();
    tokio::fs::create_dir_all(cache_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&cache_path, b"cached payload")
        .await
        .unwrap();
    layer.mark_dirty("bucket-a", "obj.txt", 14).await;
    layer.save_index().await.unwrap();
    drop(layer);

    let layer = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );

    let data_path = data_buckets.join("bucket-a").join("obj.txt");
    layer.flush_dirty().await.unwrap();

    let data = tokio::fs::read(&data_path).await.unwrap();
    assert_eq!(data, b"cached payload");
}

#[tokio::test]
async fn cache_reserve_space_flushes_dirty_when_no_clean_entries() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();

    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            500,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    // Writers go through reserve_space first, which waits out the startup scan; a scan that
    // finishes after the writes below would reset the cache state and drop them.
    cache.reserve_space(0, None).await.unwrap();

    for (key, len) in [("a.txt", 200usize), ("b.txt", 200), ("c.txt", 200)] {
        let payload = vec![b'x'; len];
        let cache_path = cache.object_path("bucket-a", key);
        tokio::fs::create_dir_all(cache_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&cache_path, &payload).await.unwrap();
        cache.mark_dirty("bucket-a", key, len as u64).await;
    }

    cache.reserve_space(100, None).await.unwrap();

    for key in ["a.txt", "b.txt", "c.txt"] {
        let data_path = data_buckets.join("bucket-a").join(key);
        assert!(tokio::fs::try_exists(&data_path).await.unwrap());
    }
}

const SMALL_KEYS: [&str; 3] = ["small-1.txt", "small-2.txt", "small-3.txt"];
const SMALL_PAYLOAD_LEN: usize = 100;
const OVERSIZED_PAYLOAD_LEN: usize = 600;
const OVERSIZED_CACHE_MAX_SIZE: u64 = 500;

/// Stores `payload` as the data-drive copy of `key` in `bucket-a`.
async fn write_data_file(
    data_buckets: &std::path::Path,
    key: &str,
    payload: &[u8],
) -> std::path::PathBuf {
    let path = data_buckets.join("bucket-a").join(key);
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&path, payload).await.unwrap();
    path
}

async fn new_oversized_test_cache(
    cache_root: &TempDir,
    data_buckets: &std::path::Path,
    writeback: bool,
) -> Arc<CacheLayer> {
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.to_path_buf(),
            OVERSIZED_CACHE_MAX_SIZE,
            writeback,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    cache
}

/// Reads `key` through the blob layer; a read miss fills the cache in the background.
async fn read_blob(blobs: &BlobStorage, key: &str, size: u64) -> Vec<u8> {
    let mut stream = blobs
        .open_object(
            "bucket-a",
            key,
            &object_meta_fixture("obj.txt", size),
            false,
        )
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    buf
}

/// Fills the cache with clean entries that together use the whole cache budget.
async fn fill_small_clean_entries(
    blobs: &BlobStorage,
    cache_root: &std::path::Path,
    data_buckets: &std::path::Path,
) {
    let payload = vec![b's'; SMALL_PAYLOAD_LEN];
    for key in SMALL_KEYS {
        write_data_file(data_buckets, key, &payload).await;
        assert_eq!(
            read_blob(blobs, key, SMALL_PAYLOAD_LEN as u64).await,
            payload
        );
        wait_for_cache_file(&cache_root.join("buckets/bucket-a").join(key), &payload).await;
    }
}

async fn assert_small_entries_still_cached(cache_root: &std::path::Path) {
    for key in SMALL_KEYS {
        let cache_path = cache_root.join("buckets/bucket-a").join(key);
        assert_eq!(
            tokio::fs::read(&cache_path).await.unwrap(),
            vec![b's'; SMALL_PAYLOAD_LEN],
            "{key} was evicted by an object larger than the cache"
        );
    }
}

#[tokio::test]
async fn cache_reserve_space_oversized_evicts_nothing() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let payload = vec![b's'; SMALL_PAYLOAD_LEN];
    for key in SMALL_KEYS {
        let data_path = write_data_file(&data_buckets, key, &payload).await;
        cache
            .populate_from_data("bucket-a", key, &data_path, SMALL_PAYLOAD_LEN as u64)
            .await
            .unwrap();
    }

    assert!(
        cache
            .reserve_space(OVERSIZED_PAYLOAD_LEN as u64, None)
            .await
            .is_err()
    );
    assert_small_entries_still_cached(cache_root.path()).await;
}

#[tokio::test]
async fn blob_oversized_read_miss_keeps_small_entries() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    let big_payload = vec![b'b'; OVERSIZED_PAYLOAD_LEN];
    write_data_file(&data_buckets, "big.txt", &big_payload).await;
    assert_eq!(
        read_blob(&blobs, "big.txt", big_payload.len() as u64).await,
        big_payload
    );
    // Give the background fill time to run before checking what it left behind.
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_small_entries_still_cached(cache_root.path()).await;
    assert!(
        !tokio::fs::try_exists(cache_root.path().join("buckets/bucket-a/big.txt"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn blob_compressed_read_miss_fills_with_stored_length() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    // The object is larger than the cache, but its compressed file is not.
    let payload = vec![b'c'; OVERSIZED_PAYLOAD_LEN];
    let mut stored = Vec::new();
    let mut encoder = PayloadEncoder::new(Compression::Lz4);
    encoder.write(&mut stored, &payload).await.unwrap();
    let stored_size = encoder.finish(&mut stored).await.unwrap().unwrap();
    assert!(stored_size < OVERSIZED_CACHE_MAX_SIZE);
    write_data_file(&data_buckets, "packed.txt", &stored).await;
    let mut meta = object_meta_fixture("packed.txt", payload.len() as u64);
    meta.compressed_size = Some(stored_size);

    let mut stream = blobs
        .open_object("bucket-a", "packed.txt", &meta, false)
        .await
        .unwrap();
    let mut read_back = Vec::new();
    stream.read_to_end(&mut read_back).await.unwrap();
    assert_eq!(read_back, payload);

    wait_for_cache_file(
        &cache_root.path().join("buckets/bucket-a/packed.txt"),
        &stored,
    )
    .await;
}

#[tokio::test]
async fn blob_oversized_put_keeps_small_entries_writeback_off() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    let big_payload = vec![b'b'; OVERSIZED_PAYLOAD_LEN];
    let data_path = write_data_file(&data_buckets, "big.txt", &big_payload).await;
    blobs
        .complete_object_write("bucket-a", "big.txt", &data_path, big_payload.len() as u64)
        .await;

    assert_eq!(tokio::fs::read(&data_path).await.unwrap(), big_payload);
    assert_small_entries_still_cached(cache_root.path()).await;
}

#[tokio::test]
async fn blob_oversized_put_keeps_small_entries_writeback_on() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, true).await;
    cache.clone().spawn_eviction_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    // Writeback PUTs stage the bytes in the cache directory before marking them dirty.
    let big_payload = vec![b'b'; OVERSIZED_PAYLOAD_LEN];
    let staged_path = cache.object_path("bucket-a", "big.txt");
    tokio::fs::create_dir_all(staged_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&staged_path, &big_payload).await.unwrap();
    blobs
        .complete_object_write(
            "bucket-a",
            "big.txt",
            &staged_path,
            big_payload.len() as u64,
        )
        .await;

    // One eviction tick runs in this window.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_small_entries_still_cached(cache_root.path()).await;
    wait_for_cache_file(&data_buckets.join("bucket-a/big.txt"), &big_payload).await;
}

#[tokio::test]
async fn cache_populate_oversized_removes_stale_cache_file() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let old_data_path = write_data_file(&data_buckets, "obj.txt", &[b'o'; 100]).await;
    cache
        .populate_from_data("bucket-a", "obj.txt", &old_data_path, 100)
        .await
        .unwrap();
    let stale_cache_path = cache_root.path().join("buckets/bucket-a/obj.txt");
    assert!(tokio::fs::try_exists(&stale_cache_path).await.unwrap());

    let new_payload = vec![b'n'; OVERSIZED_PAYLOAD_LEN];
    let new_data_path = write_data_file(&data_buckets, "obj.txt", &new_payload).await;
    cache
        .populate_from_data(
            "bucket-a",
            "obj.txt",
            &new_data_path,
            new_payload.len() as u64,
        )
        .await
        .unwrap();

    assert!(!tokio::fs::try_exists(&stale_cache_path).await.unwrap());
}

#[tokio::test]
async fn blob_oversized_cache_file_read_does_not_record_hit() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    cache.clone().spawn_eviction_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    // A cache file larger than the cache can be left behind when the cache limit is lowered
    // across a restart; reading it must not count it as a hit that evicts the rest of the cache.
    let big_payload = vec![b'b'; OVERSIZED_PAYLOAD_LEN];
    let big_cache_path = cache_root.path().join("buckets/bucket-a/big.txt");
    tokio::fs::create_dir_all(big_cache_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&big_cache_path, &big_payload)
        .await
        .unwrap();
    assert_eq!(
        read_blob(&blobs, "big.txt", big_payload.len() as u64).await,
        big_payload
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert_small_entries_still_cached(cache_root.path()).await;
}

#[tokio::test]
async fn blob_read_after_cache_file_vanished_serves_data_path() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    let payload = vec![b'p'; SMALL_PAYLOAD_LEN];
    let data_path = write_data_file(&data_buckets, "vanish.txt", &payload).await;
    cache
        .populate_from_data("bucket-a", "vanish.txt", &data_path, payload.len() as u64)
        .await
        .unwrap();
    // The cache entry is still indexed, but its file was removed underneath the read.
    let cache_path = cache_root.path().join("buckets/bucket-a/vanish.txt");
    tokio::fs::remove_file(&cache_path).await.unwrap();

    assert_eq!(
        read_blob(&blobs, "vanish.txt", payload.len() as u64).await,
        payload
    );
}

/// Removes the cache file while a read of it is starting. The data drive holds the same bytes, so
/// every read must succeed whichever side wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_read_racing_a_cache_file_removal_serves_data_path() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    let payload = vec![b'p'; 8];
    for i in 0..2000 {
        let key = format!("race-{i}.txt");
        write_data_file(&data_buckets, &key, &payload).await;
        let cache_path = cache.object_path("bucket-a", &key);
        tokio::fs::create_dir_all(cache_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&cache_path, &payload).await.unwrap();
        let removal = tokio::spawn(async move {
            let _ = tokio::fs::remove_file(&cache_path).await;
        });
        let meta = object_meta_fixture("obj.txt", payload.len() as u64);
        let opened = if i % 2 == 0 {
            blobs.open_object("bucket-a", &key, &meta, false).await
        } else {
            blobs
                .open_object_range("bucket-a", &key, &meta, 0, payload.len() as u64, false)
                .await
        };
        let mut bytes = Vec::new();
        opened
            .unwrap_or_else(|error| panic!("read {i} failed: {error}"))
            .read_to_end(&mut bytes)
            .await
            .unwrap();
        assert_eq!(bytes, payload);
        removal.await.unwrap();
    }
}

#[tokio::test]
async fn blob_flush_failure_still_evicts_clean_entries() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, true).await;
    cache.clone().spawn_eviction_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    // Dirty bytes alone exceed the limit, so the flush is attempted first. Making the bucket's
    // data directory a file makes every flush copy fail.
    let big_payload = vec![b'b'; OVERSIZED_PAYLOAD_LEN];
    let staged_path = cache.object_path("bucket-a", "big.txt");
    tokio::fs::create_dir_all(staged_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&staged_path, &big_payload).await.unwrap();
    cache
        .mark_dirty("bucket-a", "big.txt", big_payload.len() as u64)
        .await;
    tokio::fs::remove_dir_all(data_buckets.join("bucket-a"))
        .await
        .unwrap();
    tokio::fs::write(data_buckets.join("bucket-a"), b"not a dir")
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(1500)).await;
    for key in SMALL_KEYS {
        assert!(
            !tokio::fs::try_exists(cache_root.path().join("buckets/bucket-a").join(key))
                .await
                .unwrap(),
            "{key} should be evicted when the flush cannot free dirty bytes"
        );
    }
    assert!(tokio::fs::try_exists(&staged_path).await.unwrap());
}

#[tokio::test]
async fn blob_writeback_off_eviction_keeps_newest_clean_entry() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let cache = new_oversized_test_cache(&cache_root, &data_buckets, false).await;
    cache.clone().spawn_eviction_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    fill_small_clean_entries(&blobs, cache_root.path(), &data_buckets).await;

    // Three 100-byte entries plus a 300-byte one exceed the 500-byte limit by 100 bytes, so only
    // the least recently used small entry goes.
    let newest_payload = vec![b'x'; 300];
    write_data_file(&data_buckets, "newest.txt", &newest_payload).await;
    assert_eq!(
        read_blob(&blobs, "newest.txt", newest_payload.len() as u64).await,
        newest_payload
    );
    wait_for_cache_file(
        &cache_root.path().join("buckets/bucket-a/newest.txt"),
        &newest_payload,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let evicted = SMALL_KEYS.iter().filter(|key| {
        !std::path::Path::new(&cache_root.path().join("buckets/bucket-a").join(key)).exists()
    });
    assert_eq!(evicted.count(), 1);
    assert!(
        cache_root
            .path()
            .join("buckets/bucket-a/newest.txt")
            .exists()
    );
}

/// Read misses fill the cache in the background; wait for the fill to land.
async fn wait_for_cache_file(path: &std::path::Path, expected: &[u8]) {
    for _ in 0..200 {
        if tokio::fs::read(path)
            .await
            .is_ok_and(|bytes| bytes == expected)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("cache file {} was not filled", path.display());
}

#[tokio::test]
async fn blob_read_miss_populates_cache_and_records_metrics() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let data_path = data_buckets.join("bucket-a").join("obj.txt");
    tokio::fs::create_dir_all(data_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&data_path, b"payload").await.unwrap();

    let metrics = Arc::new(MetricsRegistry::new().unwrap());
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .with_metrics(Arc::clone(&metrics)),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);

    let object_meta = object_meta_fixture("obj.txt", 7);
    blobs
        .open_object("bucket-a", "obj.txt", &object_meta, false)
        .await
        .unwrap();
    wait_for_cache_file(
        &cache_root.path().join("buckets/bucket-a/obj.txt"),
        b"payload",
    )
    .await;
    let disk = metrics
        .snapshot()
        .caches
        .into_iter()
        .find(|c| c.id == OBJECT_DISK)
        .unwrap();
    assert_eq!(disk.misses, 1);
    assert_eq!(disk.hits, 0);

    blobs
        .open_object("bucket-a", "obj.txt", &object_meta, false)
        .await
        .unwrap();
    let disk = metrics
        .snapshot()
        .caches
        .into_iter()
        .find(|c| c.id == OBJECT_DISK)
        .unwrap();
    assert_eq!(disk.misses, 1);
    assert_eq!(disk.hits, 1);
}

#[tokio::test]
async fn blob_stale_cache_file_is_skipped_for_read() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let data_path = data_buckets.join("bucket-a").join("obj.txt");
    tokio::fs::create_dir_all(data_path.parent().unwrap())
        .await
        .unwrap();
    let payload = b"full-payload";
    tokio::fs::write(&data_path, payload).await.unwrap();

    let cache_path = cache_root
        .path()
        .join("buckets")
        .join("bucket-a")
        .join("obj.txt");
    tokio::fs::create_dir_all(cache_path.parent().unwrap())
        .await
        .unwrap();

    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    // Written after the startup scan, which would take the mismatch for an unflushed write and
    // keep the file. Reserving space waits for the scan.
    cache.reserve_space(0, None).await.unwrap();
    tokio::fs::write(&cache_path, b"partial").await.unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);

    let mut stream = blobs
        .open_object(
            "bucket-a",
            "obj.txt",
            &object_meta_fixture("obj.txt", payload.len() as u64),
            false,
        )
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, payload);
    // The read drops the stale partial file; the background fill then replaces it from data.
    wait_for_cache_file(&cache_path, payload).await;
}

/// Builds a write-through read cache of `max_size` bytes under `cache_root`.
async fn new_read_cache(
    cache_root: &TempDir,
    data_buckets: &std::path::Path,
    max_size: u64,
) -> Arc<CacheLayer> {
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.to_path_buf(),
            max_size,
            false,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    cache
}

/// Gives a versioned object its version file: a copy of the flat data file with the same mtime,
/// which is what a versioned read takes as the current object.
async fn write_version_file(
    blobs: &BlobStorage,
    data_buckets: &std::path::Path,
    key: &str,
    meta: &ObjectMeta,
    payload: &[u8],
) {
    let flat_path = data_buckets.join("bucket-a").join(key);
    let version_path = blobs.version_data_path("bucket-a", key, &meta.version_file_id());
    tokio::fs::create_dir_all(version_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&version_path, payload).await.unwrap();
    let modified = tokio::fs::metadata(&flat_path)
        .await
        .unwrap()
        .modified()
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&version_path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// Reads `length` bytes at `offset` of `key` through the blob layer, as a ranged GET does.
async fn read_blob_range(
    blobs: &BlobStorage,
    key: &str,
    meta: &ObjectMeta,
    offset: u64,
    length: u64,
    versioned: bool,
) {
    let mut stream = blobs
        .open_object_range("bucket-a", key, meta, offset, length, versioned)
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
}

/// One range covering half of a 1000-byte object fills the cache at once: a range miss adds a
/// seek's worth of credit, which covers a quarter of a small object, and the cache has room.
async fn assert_range_miss_fills_small_object_at_once(versioned: bool) {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let payload = vec![b'r'; 1000];
    write_data_file(&data_buckets, "obj.txt", &payload).await;
    let cache = new_read_cache(&cache_root, &data_buckets, 1024 * 1024).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    let meta = object_meta_fixture("key", payload.len() as u64);
    if versioned {
        write_version_file(&blobs, &data_buckets, "obj.txt", &meta, &payload).await;
    }
    let cache_path = cache_root.path().join("buckets/bucket-a/obj.txt");

    read_blob_range(&blobs, "obj.txt", &meta, 0, 500, versioned).await;
    wait_for_cache_file(&cache_path, &payload).await;
}

#[tokio::test]
async fn blob_range_miss_fills_small_object_at_once() {
    assert_range_miss_fills_small_object_at_once(false).await;
}

#[tokio::test]
async fn blob_versioned_range_miss_fills_small_object_at_once() {
    assert_range_miss_fills_small_object_at_once(true).await;
}

#[tokio::test]
async fn blob_versioned_full_read_fills_cache_at_once() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let payload = b"full versioned payload".to_vec();
    write_data_file(&data_buckets, "obj.txt", &payload).await;
    let cache = new_read_cache(&cache_root, &data_buckets, 1024 * 1024).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    let meta = object_meta_fixture("key", payload.len() as u64);
    write_version_file(&blobs, &data_buckets, "obj.txt", &meta, &payload).await;

    let mut stream = blobs
        .open_object("bucket-a", "obj.txt", &meta, true)
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();

    wait_for_cache_file(
        &cache_root.path().join("buckets/bucket-a/obj.txt"),
        &payload,
    )
    .await;
}

/// Total bytes of all files under `path`, including temp files in `.uploads` directories. A fill
/// links its temp file into place before removing it, so a file with two names is counted once.
fn dir_size(path: &std::path::Path) -> u64 {
    fn add_files(path: &std::path::Path, sizes: &mut std::collections::HashMap<u64, u64>) {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() {
                add_files(&entry_path, sizes);
            } else if let Ok(metadata) = entry.metadata() {
                sizes.insert(
                    std::os::unix::fs::MetadataExt::ino(&metadata),
                    metadata.len(),
                );
            }
        }
    }
    let mut sizes = std::collections::HashMap::new();
    add_files(path, &mut sizes);
    sizes.values().sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_parallel_large_read_misses_keep_cache_dir_under_limit() {
    const MAX_SIZE: u64 = 1024 * 1024;
    const OBJECT_SIZE: usize = 400 * 1024;
    const OBJECT_COUNT: usize = 16;
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    for index in 0..OBJECT_COUNT {
        write_data_file(
            &data_buckets,
            &format!("large-{index}.bin"),
            &vec![b'L'; OBJECT_SIZE],
        )
        .await;
    }
    let cache = new_read_cache(&cache_root, &data_buckets, MAX_SIZE).await;
    let blobs = Arc::new(
        BlobStorage::new(data_root.path().to_str().unwrap())
            .await
            .unwrap()
            .with_cache(cache),
    );

    let reading = Arc::new(AtomicBool::new(true));
    let sampling_flag = Arc::clone(&reading);
    let sampled_root = cache_root.path().to_path_buf();
    let sampler = tokio::spawn(async move {
        let mut peak = 0;
        while sampling_flag.load(Ordering::Relaxed) {
            peak = peak.max(dir_size(&sampled_root));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        peak
    });
    let mut reads = Vec::new();
    for index in 0..OBJECT_COUNT {
        let blobs = Arc::clone(&blobs);
        reads.push(tokio::spawn(async move {
            let key = format!("large-{index}.bin");
            let mut stream = blobs
                .open_object(
                    "bucket-a",
                    &key,
                    &object_meta_fixture("key", OBJECT_SIZE as u64),
                    false,
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
        }));
    }
    for read in reads {
        read.await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    reading.store(false, Ordering::Relaxed);
    let peak = sampler.await.unwrap();

    assert!(
        peak <= MAX_SIZE,
        "cache directory peaked at {peak} bytes, over the {MAX_SIZE} byte limit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_parallel_small_read_misses_all_fill_cache() {
    const OBJECT_SIZE: usize = 4096;
    const OBJECT_COUNT: usize = 50;
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let payload = vec![b's'; OBJECT_SIZE];
    for index in 0..OBJECT_COUNT {
        write_data_file(&data_buckets, &format!("small-{index}.bin"), &payload).await;
    }
    let cache = new_read_cache(&cache_root, &data_buckets, 1024 * 1024).await;
    let blobs = Arc::new(
        BlobStorage::new(data_root.path().to_str().unwrap())
            .await
            .unwrap()
            .with_cache(cache),
    );

    let mut reads = Vec::new();
    for index in 0..OBJECT_COUNT {
        let blobs = Arc::clone(&blobs);
        reads.push(tokio::spawn(async move {
            let key = format!("small-{index}.bin");
            let mut stream = blobs
                .open_object(
                    "bucket-a",
                    &key,
                    &object_meta_fixture("key", OBJECT_SIZE as u64),
                    false,
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
        }));
    }
    for read in reads {
        read.await.unwrap();
    }

    for index in 0..OBJECT_COUNT {
        wait_for_cache_file(
            &cache_root
                .path()
                .join(format!("buckets/bucket-a/small-{index}.bin")),
            &payload,
        )
        .await;
    }
}

#[tokio::test]
async fn blob_writeback_unlink_clears_cache_immediately() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    let data_path = data_buckets.join("bucket-a").join("obj.txt");
    let cache_path = cache_root
        .path()
        .join("buckets")
        .join("bucket-a")
        .join("obj.txt");
    tokio::fs::create_dir_all(cache_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&cache_path, b"cached-only").await.unwrap();
    tokio::fs::create_dir_all(data_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&data_path, b"cached-only").await.unwrap();

    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets.clone(),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    cache.mark_dirty("bucket-a", "obj.txt", 11).await;
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);

    blobs.unlink_object("bucket-a", "obj.txt").await.unwrap();

    assert!(
        !tokio::fs::try_exists(&cache_path).await.unwrap(),
        "cache file should be removed before returning"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while tokio::fs::try_exists(&data_path).await.unwrap() {
        assert!(
            std::time::Instant::now() < deadline,
            "data file should be removed in background"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn blob_unlink_objects_batch_prunes_empty_parent_dirs() {
    let temp = TempDir::new().unwrap();
    let blobs = BlobStorage::new(temp.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = temp.path().join("buckets").join("bucket");
    tokio::fs::create_dir_all(bucket_dir.join("test/nested"))
        .await
        .unwrap();
    tokio::fs::write(bucket_dir.join("test/nested/file.txt"), b"x")
        .await
        .unwrap();
    tokio::fs::write(bucket_dir.join("test/.folder"), b"")
        .await
        .unwrap();

    blobs
        .unlink_objects_batch(
            "bucket",
            &["test/nested/file.txt".to_string(), "test/".to_string()],
            4,
        )
        .await
        .unwrap();

    assert!(
        !tokio::fs::try_exists(bucket_dir.join("test"))
            .await
            .unwrap(),
        "empty folder tree should be removed from disk"
    );
}

/// Writes `payload` to `key` through the temp-then-publish path that PutObject uses.
async fn put_blob(
    blobs: &BlobStorage,
    bucket: &str,
    key: &str,
    payload: &[u8],
) -> Result<(), maxio::storage::StorageError> {
    let written = blobs
        .write_flat_object_temp(
            bucket,
            key,
            Box::pin(std::io::Cursor::new(payload.to_vec())),
            None,
            Some(payload.len() as u64),
            Compression::None,
            &Default::default(),
        )
        .await?;
    BlobStorage::publish_temp_payload(&written.tmp_path, &written.final_path).await
}

/// Writes `payload` to `key` the way PutObject does: the temp file is published over whatever is
/// at `key` by `publish_file_over_previous`, which `put_blob` does not use. The returned guard
/// must stay alive until the test is done, since dropping it uncommitted removes the new file.
async fn put_blob_over_previous(
    blobs: &BlobStorage,
    bucket: &str,
    key: &str,
    payload: &[u8],
) -> Result<PublishedFile, maxio::storage::StorageError> {
    let written = blobs
        .write_flat_object_temp(
            bucket,
            key,
            Box::pin(std::io::Cursor::new(payload.to_vec())),
            None,
            Some(payload.len() as u64),
            Compression::None,
            &Default::default(),
        )
        .await?;
    publish_file_over_previous(
        TempPathGuard::new(written.tmp_path),
        written.final_path,
        blobs.new_temp_path(bucket),
    )
    .await
}

#[tokio::test]
async fn blob_put_after_single_delete_in_same_folder_succeeds() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    // Deleting the folder's only object prunes `p/`; the next PUT must recreate it.
    blobs.unlink_object("bucket", "p/a").await.unwrap();

    put_blob(&blobs, "bucket", "p/b", b"second").await.unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p/b"))
            .await
            .unwrap(),
        b"second"
    );
}

#[tokio::test]
async fn blob_put_after_batch_delete_in_same_folder_succeeds() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    blobs
        .unlink_objects_batch("bucket", &["p/a".to_string()], 4)
        .await
        .unwrap();

    put_blob(&blobs, "bucket", "p/b", b"second").await.unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p/b"))
            .await
            .unwrap(),
        b"second"
    );
}

#[tokio::test]
async fn blob_put_after_versioned_delete_in_same_folder_succeeds() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    let object_path = blobs.object_path("bucket", "p/a");
    blobs
        .archive_version("bucket", "p/a", "v1", &object_path)
        .await
        .unwrap();
    blobs.unlink_object("bucket", "p/a").await.unwrap();
    blobs
        .unlink_version_blobs("bucket", "p/a", "v1")
        .await
        .unwrap();

    put_blob(&blobs, "bucket", "p/b", b"second").await.unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p/b"))
            .await
            .unwrap(),
        b"second"
    );
}

#[tokio::test]
async fn blob_multipart_publish_after_folder_delete_succeeds() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    blobs
        .unlink_objects_batch("bucket", &["p/a".to_string()], 4)
        .await
        .unwrap();

    let upload_id = "upload-1";
    blobs.ensure_upload_dir("bucket", upload_id).await.unwrap();
    let (etag, size) = write_test_part(
        &blobs,
        "bucket",
        upload_id,
        1,
        Box::pin(std::io::Cursor::new(vec![0x33; 1024])),
    )
    .await;
    let part = PartMeta {
        part_number: 1,
        etag,
        size,
        last_modified: "2025-01-01T00:00:00.000Z".to_string(),
        checksum_algorithm: None,
        checksum_value: None,
    };
    let written = blobs
        .assemble_multipart_temp("bucket", "p/b", upload_id, &[part], Compression::None)
        .await
        .unwrap();
    BlobStorage::publish_temp_payload(&written.tmp_path, &written.final_path)
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p/b"))
            .await
            .unwrap(),
        vec![0x33; 1024]
    );
}

#[tokio::test]
async fn blob_writeback_batch_delete_then_put_in_same_folder_succeeds() {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_root.path().join("buckets"),
            1024 * 1024,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    blobs
        .unlink_objects_batch("bucket", &["p/a".to_string()], 4)
        .await
        .unwrap();

    put_blob(&blobs, "bucket", "p/b", b"second").await.unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_write_path("bucket", "p/b"))
            .await
            .unwrap(),
        b"second"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn blob_puts_racing_deletes_in_one_folder_never_fail() {
    const WRITERS: usize = 8;
    const ROUNDS: usize = 200;
    let data_root = TempDir::new().unwrap();
    let blobs = Arc::new(
        BlobStorage::new(data_root.path().to_str().unwrap())
            .await
            .unwrap(),
    );

    let mut tasks = Vec::new();
    for writer in 0..WRITERS {
        let blobs = Arc::clone(&blobs);
        tasks.push(tokio::spawn(async move {
            let mut kept = Vec::new();
            for round in 0..ROUNDS {
                let key = format!("p/q/w{writer}-{round}");
                put_blob(&blobs, "bucket", &key, key.as_bytes())
                    .await
                    .expect("PUT must not fail while other writers delete in the same folder");
                // Nothing is kept in the first half, so the folders keep emptying and being pruned.
                if round < ROUNDS / 2 || round % 2 == 0 {
                    blobs.unlink_object("bucket", &key).await.unwrap();
                } else {
                    kept.push(key);
                }
            }
            kept
        }));
    }

    let mut kept_keys = Vec::new();
    for task in tasks {
        kept_keys.extend(task.await.unwrap());
    }
    for key in kept_keys {
        assert_eq!(
            tokio::fs::read(blobs.object_path("bucket", &key))
                .await
                .unwrap(),
            key.as_bytes(),
            "acknowledged object {key} must read back"
        );
    }
}

#[tokio::test]
async fn blob_batch_delete_prunes_parent_shared_by_emptied_folders() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let keys = ["d/1/f", "d/2/f", "a/b/c/f", "a/x/f"].map(String::from);
    for key in &keys {
        put_blob(&blobs, "bucket", key, b"x").await.unwrap();
    }

    blobs
        .unlink_objects_batch("bucket", &keys, 4)
        .await
        .unwrap();

    // A leftover empty folder would make a later object with the folder's name fail.
    put_blob(&blobs, "bucket", "d", b"file").await.unwrap();
    put_blob(&blobs, "bucket", "a", b"file").await.unwrap();
}

/// Caches `p/a` by reading it, deletes it, then publishes an object named `p`. The emptied folder
/// `p/` left behind must not block that publish, whichever cache mode is on.
async fn assert_put_at_parent_name_after_delete(writeback: bool) {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_root.path().join("buckets"),
            1024 * 1024,
            writeback,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(cache);
    put_blob(&blobs, "bucket", "p/a", b"first").await.unwrap();
    blobs
        .open_object("bucket", "p/a", &object_meta_fixture("obj.txt", 5), false)
        .await
        .unwrap();
    wait_for_cache_file(&cache_root.path().join("buckets/bucket/p/a"), b"first").await;
    blobs.unlink_object("bucket", "p/a").await.unwrap();

    let _published = put_blob_over_previous(&blobs, "bucket", "p", b"file")
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_write_path("bucket", "p"))
            .await
            .unwrap(),
        b"file"
    );
}

#[tokio::test]
async fn blob_writeback_delete_then_put_at_parent_name() {
    assert_put_at_parent_name_after_delete(true).await;
}

#[tokio::test]
async fn blob_readonly_cache_delete_then_put_at_parent_name() {
    assert_put_at_parent_name_after_delete(false).await;
}

#[tokio::test]
async fn blob_put_replaces_leftover_empty_folder() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    tokio::fs::create_dir_all(data_root.path().join("buckets/bucket/p/x/y"))
        .await
        .unwrap();

    let _published = put_blob_over_previous(&blobs, "bucket", "p", b"file")
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p"))
            .await
            .unwrap(),
        b"file"
    );
}

#[tokio::test]
async fn blob_put_at_folder_name_keeps_folder_holding_a_file() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/x/y/f", b"kept")
        .await
        .unwrap();

    assert!(
        put_blob_over_previous(&blobs, "bucket", "p", b"file")
            .await
            .is_err()
    );

    assert_eq!(
        tokio::fs::read(blobs.object_path("bucket", "p/x/y/f"))
            .await
            .unwrap(),
        b"kept"
    );
}

#[tokio::test]
async fn blob_batch_delete_prunes_emptied_chains_and_keeps_reserved_entries() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    put_blob(&blobs, "bucket", "a/b/c/file.txt", b"x")
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "m/n/o/file.txt", b"x")
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "x/k", b"x").await.unwrap();
    // Reserved names can't be keys, so the folder marker, old version and in-flight temp are
    // written straight to disk.
    tokio::fs::write(bucket_dir.join("a/.folder"), b"")
        .await
        .unwrap();
    tokio::fs::create_dir_all(bucket_dir.join("x/.versions/k"))
        .await
        .unwrap();
    tokio::fs::write(bucket_dir.join("x/.versions/k/v1.data"), b"old")
        .await
        .unwrap();
    tokio::fs::create_dir_all(bucket_dir.join(".uploads"))
        .await
        .unwrap();
    tokio::fs::write(bucket_dir.join(".uploads/inflight"), b"x")
        .await
        .unwrap();

    blobs
        .unlink_objects_batch(
            "bucket",
            &[
                "a/b/c/file.txt".to_string(),
                "m/n/o/file.txt".to_string(),
                "x/k".to_string(),
            ],
            4,
        )
        .await
        .unwrap();

    assert!(!tokio::fs::try_exists(bucket_dir.join("a/b")).await.unwrap());
    assert!(!tokio::fs::try_exists(bucket_dir.join("m")).await.unwrap());
    assert!(
        tokio::fs::try_exists(bucket_dir.join("a/.folder"))
            .await
            .unwrap()
    );
    assert!(
        tokio::fs::try_exists(bucket_dir.join("x/.versions/k/v1.data"))
            .await
            .unwrap()
    );
    assert!(
        tokio::fs::try_exists(bucket_dir.join(".uploads/inflight"))
            .await
            .unwrap()
    );
}

const FIVE_GIB: u64 = 5 * 1024 * 1024 * 1024;

struct LargePartReader {
    remaining: u64,
    max_buf_capacity: Arc<AtomicUsize>,
}

impl AsyncRead for LargePartReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let capacity = buf.remaining();
        self.max_buf_capacity.fetch_max(capacity, Ordering::Relaxed);
        if self.remaining == 0 {
            return Poll::Ready(Ok(()));
        }
        let n = capacity.min(self.remaining as usize);
        buf.put_slice(&[0x42; IO_BUFFER_SIZE][..n]);
        self.remaining -= n as u64;
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn stream_to_writer_does_not_buffer_whole_part() {
    let max_buf_capacity = Arc::new(AtomicUsize::new(0));
    let mut reader = LargePartReader {
        remaining: FIVE_GIB,
        max_buf_capacity: Arc::clone(&max_buf_capacity),
    };
    let dir = TempDir::new().unwrap();
    let out_path = dir.path().join("out.bin");
    let out = tokio::fs::File::create(&out_path).await.unwrap();
    let mut writer = BufWriter::with_capacity(IO_BUFFER_SIZE, out);
    let mut buf = vec![0u8; IO_BUFFER_SIZE];

    let copied = stream_to_writer(
        &mut reader,
        &mut writer,
        &mut PayloadEncoder::new(Compression::None),
        &mut buf,
    )
    .await
    .unwrap();
    writer.flush().await.unwrap();

    assert_eq!(copied, FIVE_GIB);
    assert_eq!(
        tokio::fs::metadata(&out_path).await.unwrap().len(),
        FIVE_GIB
    );
    assert!(
        max_buf_capacity.load(Ordering::Relaxed) <= IO_BUFFER_SIZE,
        "peak read buffer capacity was {} bytes, expected <= {}",
        max_buf_capacity.load(Ordering::Relaxed),
        IO_BUFFER_SIZE
    );
}

async fn write_sparse_part(path: &std::path::Path, size: u64, head: u8, tail: u8) {
    let mut file = tokio::fs::File::create(path).await.unwrap();
    file.set_len(size).await.unwrap();
    file.write_all(&[head]).await.unwrap();
    file.seek(std::io::SeekFrom::Start(size - 1)).await.unwrap();
    file.write_all(&[tail]).await.unwrap();
}

#[tokio::test]
async fn assemble_multipart_streams_five_gib_sparse_parts() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();

    let bucket = "mp-bucket";
    let upload_id = "upload-1";
    blobs.ensure_upload_dir(bucket, upload_id).await.unwrap();

    let part1_path = blobs.part_path(bucket, upload_id, 1);
    write_sparse_part(&part1_path, FIVE_GIB, b'A', b'Z').await;

    let part2_path = blobs.part_path(bucket, upload_id, 2);
    tokio::fs::write(&part2_path, b"tail-part").await.unwrap();

    let parts = vec![
        PartMeta {
            part_number: 1,
            etag: "\"d41d8cd98f00b204e9800998ecf8427e\"".to_string(),
            size: FIVE_GIB,
            last_modified: "2025-01-01T00:00:00.000Z".to_string(),
            checksum_algorithm: None,
            checksum_value: None,
        },
        PartMeta {
            part_number: 2,
            etag: "\"d41d8cd98f00b204e9800998ecf8427e\"".to_string(),
            size: 9,
            last_modified: "2025-01-01T00:00:00.000Z".to_string(),
            checksum_algorithm: None,
            checksum_value: None,
        },
    ];

    let written = blobs
        .assemble_multipart_temp(bucket, "large.bin", upload_id, &parts, Compression::None)
        .await
        .unwrap();

    assert_eq!(written.size, FIVE_GIB + 9);
    assert_eq!(
        tokio::fs::metadata(&written.tmp_path).await.unwrap().len(),
        FIVE_GIB + 9
    );

    let mut assembled = tokio::fs::File::open(&written.tmp_path).await.unwrap();
    let mut head = [0u8; 1];
    assembled.read_exact(&mut head).await.unwrap();
    assert_eq!(head, [b'A']);

    assembled
        .seek(std::io::SeekFrom::Start(FIVE_GIB - 1))
        .await
        .unwrap();
    let mut part1_tail = [0u8; 1];
    assembled.read_exact(&mut part1_tail).await.unwrap();
    assert_eq!(part1_tail, [b'Z']);

    assembled
        .seek(std::io::SeekFrom::Start(FIVE_GIB))
        .await
        .unwrap();
    let mut tail = [0u8; 9];
    assembled.read_exact(&mut tail).await.unwrap();
    assert_eq!(&tail, b"tail-part");

    let _ = tokio::fs::remove_file(&written.tmp_path).await;
}

#[tokio::test]
async fn blob_small_flat_write_uses_buffered_path() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();

    let payload = vec![0xAB; 4096];
    let written = blobs
        .write_flat_object_temp(
            "bucket-a",
            "small.bin",
            Box::pin(std::io::Cursor::new(payload.clone())),
            None,
            Some(4096),
            Compression::None,
            &Default::default(),
        )
        .await
        .unwrap();

    assert_eq!(written.size, 4096);
    assert_eq!(
        written.tmp_path.parent(),
        Some(blobs.uploads_dir("bucket-a").as_path())
    );
    let data = tokio::fs::read(&written.tmp_path).await.unwrap();
    assert_eq!(data, payload);
    let _ = tokio::fs::remove_file(&written.tmp_path).await;
}

#[tokio::test]
async fn assemble_multipart_single_part_links_and_keeps_part() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket = "bucket-a";
    let upload_id = "upload-1";
    let payload = b"single-part-payload".to_vec();

    blobs.ensure_upload_dir(bucket, upload_id).await.unwrap();
    let (etag, size) = write_test_part(
        &blobs,
        bucket,
        upload_id,
        1,
        Box::pin(std::io::Cursor::new(payload.clone())),
    )
    .await;
    assert_eq!(size, payload.len() as u64);

    let part_path = blobs.part_path(bucket, upload_id, 1);
    assert!(tokio::fs::try_exists(&part_path).await.unwrap());

    let part_meta = PartMeta {
        part_number: 1,
        etag,
        size: payload.len() as u64,
        last_modified: "2025-01-01T00:00:00.000Z".to_string(),
        checksum_algorithm: None,
        checksum_value: None,
    };
    let written = blobs
        .assemble_multipart_temp(
            bucket,
            "obj.bin",
            upload_id,
            std::slice::from_ref(&part_meta),
            Compression::None,
        )
        .await
        .unwrap();

    assert_eq!(written.size, payload.len() as u64);
    // The part is kept until the upload's cleanup, so a failed row write can retry from it.
    assert!(tokio::fs::try_exists(&part_path).await.unwrap());
    assert_eq!(
        written.tmp_path.parent(),
        Some(blobs.uploads_dir(bucket).as_path())
    );
    let data = tokio::fs::read(&written.tmp_path).await.unwrap();
    assert_eq!(data, payload);
    let _ = tokio::fs::remove_file(&written.tmp_path).await;
}

#[tokio::test]
async fn blob_sweep_keeps_fresh_bucket_root_temp() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    tokio::fs::create_dir_all(&bucket_dir).await.unwrap();
    let temp_path = bucket_dir.join(".maxio-tmp-in-flight");
    tokio::fs::write(&temp_path, b"partial").await.unwrap();

    let removed = blobs
        .housekeeping_temp_sweep(TempSweepScope::BucketRootsAndUploads)
        .await;

    assert_eq!(removed, 0);
    assert!(
        tokio::fs::try_exists(&temp_path).await.unwrap(),
        "a temp written moments ago may belong to an upload in progress"
    );
}

#[tokio::test]
async fn blob_sweep_removes_old_bucket_root_temp() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    tokio::fs::create_dir_all(&bucket_dir).await.unwrap();
    let temp_path = bucket_dir.join(".maxio-tmp-crashed");
    tokio::fs::write(&temp_path, b"partial").await.unwrap();

    // A threshold after the write makes the temp look older than the sweep's minimum age.
    let removed = blobs
        .housekeeping_temp_sweep_before(
            TempSweepScope::BucketRootsAndUploads,
            SystemTime::now() + Duration::from_secs(60),
        )
        .await;

    assert_eq!(removed, 1);
    assert!(!tokio::fs::try_exists(&temp_path).await.unwrap());
}

#[tokio::test]
async fn blob_periodic_sweep_leaves_bucket_roots_unswept() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    let uploads_dir = bucket_dir.join(".uploads");
    tokio::fs::create_dir_all(&uploads_dir).await.unwrap();
    let root_temp = bucket_dir.join(".maxio-tmp-root-leftover");
    let uploads_temp = uploads_dir.join(".maxio-tmp-upload-leftover");
    tokio::fs::write(&root_temp, b"partial").await.unwrap();
    tokio::fs::write(&uploads_temp, b"partial").await.unwrap();

    let removed = blobs
        .housekeeping_temp_sweep_before(
            TempSweepScope::UploadsOnly,
            SystemTime::now() + Duration::from_secs(60),
        )
        .await;

    assert_eq!(removed, 1);
    assert!(
        tokio::fs::try_exists(&root_temp).await.unwrap(),
        "the hourly sweep must not list bucket roots"
    );
    assert!(!tokio::fs::try_exists(&uploads_temp).await.unwrap());
}

#[tokio::test]
async fn blob_startup_sweep_removes_bucket_root_and_uploads_temps() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    let uploads_dir = bucket_dir.join(".uploads");
    tokio::fs::create_dir_all(&uploads_dir).await.unwrap();
    let root_temp = bucket_dir.join(".maxio-tmp-root-leftover");
    let uploads_temp = uploads_dir.join(".maxio-tmp-upload-leftover");
    tokio::fs::write(&root_temp, b"partial").await.unwrap();
    tokio::fs::write(&uploads_temp, b"partial").await.unwrap();

    let removed = blobs
        .housekeeping_temp_sweep_before(
            TempSweepScope::BucketRootsAndUploads,
            SystemTime::now() + Duration::from_secs(60),
        )
        .await;

    assert_eq!(removed, 2);
    assert!(!tokio::fs::try_exists(&root_temp).await.unwrap());
    assert!(!tokio::fs::try_exists(&uploads_temp).await.unwrap());
}

#[tokio::test]
async fn blob_nested_key_crash_leftover_is_swept_once_old() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();

    let written = blobs
        .write_flat_object_temp(
            "bucket",
            "photos/2024/a.bin",
            Box::pin(std::io::Cursor::new(vec![0xCD; 4096])),
            None,
            Some(4096),
            Compression::None,
            &Default::default(),
        )
        .await
        .unwrap();
    // Dropping `written` without publishing it stands in for a crash mid-write.
    let temp_path = written.tmp_path;
    assert!(tokio::fs::try_exists(&temp_path).await.unwrap());

    assert_eq!(
        blobs
            .housekeeping_temp_sweep(TempSweepScope::UploadsOnly)
            .await,
        0
    );
    assert!(tokio::fs::try_exists(&temp_path).await.unwrap());

    let threshold_after_write = SystemTime::now() + Duration::from_secs(60);
    assert_eq!(
        blobs
            .housekeeping_temp_sweep_before(TempSweepScope::UploadsOnly, threshold_after_write)
            .await,
        1
    );
    assert!(!tokio::fs::try_exists(&temp_path).await.unwrap());
}

#[tokio::test]
async fn blob_fresh_multipart_temp_survives_sweep_and_publishes() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket = "bucket-a";
    let upload_id = "upload-1";
    let first_part = vec![0x11; 1024];
    let second_part = vec![0x22; 1024];

    blobs.ensure_upload_dir(bucket, upload_id).await.unwrap();
    let mut part_metas = Vec::new();
    for (part_number, payload) in [(1, &first_part), (2, &second_part)] {
        let (etag, size) = write_test_part(
            &blobs,
            bucket,
            upload_id,
            part_number,
            Box::pin(std::io::Cursor::new(payload.clone())),
        )
        .await;
        part_metas.push(PartMeta {
            part_number,
            etag,
            size,
            last_modified: "2025-01-01T00:00:00.000Z".to_string(),
            checksum_algorithm: None,
            checksum_value: None,
        });
    }
    let written = blobs
        .assemble_multipart_temp(bucket, "obj.bin", upload_id, &part_metas, Compression::None)
        .await
        .unwrap();

    assert_eq!(
        blobs
            .housekeeping_temp_sweep(TempSweepScope::UploadsOnly)
            .await,
        0
    );
    assert!(tokio::fs::try_exists(&written.tmp_path).await.unwrap());

    BlobStorage::publish_temp_payload(&written.tmp_path, &written.final_path)
        .await
        .unwrap();
    blobs.remove_upload_dir(bucket, upload_id).await.unwrap();

    let mut expected = first_part;
    expected.extend_from_slice(&second_part);
    let published = tokio::fs::read(data_root.path().join("buckets/bucket-a/obj.bin"))
        .await
        .unwrap();
    assert_eq!(published, expected);
}

#[tokio::test]
async fn blob_write_recreates_missing_uploads_dir() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    tokio::fs::create_dir_all(&bucket_dir).await.unwrap();

    let buffered = blobs
        .write_flat_object_temp(
            "bucket",
            "small.bin",
            Box::pin(std::io::Cursor::new(vec![0x01; 4096])),
            None,
            Some(4096),
            Compression::None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert!(tokio::fs::try_exists(&buffered.tmp_path).await.unwrap());

    // Pruning removes an empty `.uploads`; the next write must recreate it, not fail.
    tokio::fs::remove_file(&buffered.tmp_path).await.unwrap();
    tokio::fs::remove_dir(blobs.uploads_dir("bucket"))
        .await
        .unwrap();

    let streamed = blobs
        .write_flat_object_temp(
            "bucket",
            "large.bin",
            Box::pin(std::io::Cursor::new(vec![0x02; 300 * 1024])),
            None,
            Some(300 * 1024),
            Compression::None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(streamed.size, 300 * 1024);
    assert!(tokio::fs::try_exists(&streamed.tmp_path).await.unwrap());
    assert_eq!(
        streamed.tmp_path.parent(),
        Some(blobs.uploads_dir("bucket").as_path())
    );
}

/// Builds a writeback cache with its scan started, over a fresh cache dir and data dir. Returns
/// the temp dirs too, so they live as long as the test.
async fn publish_test_cache(max_size: u64) -> (Arc<CacheLayer>, TempDir, TempDir) {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let layer = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets,
            max_size,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    layer.clone().spawn_scan_task();
    // Waits for the background scan, so it cannot reclassify fixtures written after this returns.
    layer.reserve_space(0, None).await.unwrap();
    (layer, cache_root, data_root)
}

async fn write_cache_file(layer: &CacheLayer, bucket: &str, key: &str, bytes: &[u8]) {
    let path = layer.object_path(bucket, key);
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&path, bytes).await.unwrap();
}

#[tokio::test]
async fn publishing_pin_blocks_eviction_of_cache_file() {
    let (layer, _cache_root, _data_root) = publish_test_cache(100).await;
    write_cache_file(&layer, "bucket-a", "obj.txt", &[7u8; 60]).await;
    layer.mark_dirty("bucket-a", "obj.txt", 60).await;
    // Flushing makes the entry clean, so only the publishing pin keeps it from eviction.
    layer.flush_dirty().await.unwrap();

    let _pin = layer.pin_publishing("bucket-a", "obj.txt").await;
    let result = layer.reserve_space(60, None).await;

    assert!(result.is_err(), "a publishing key must not be evicted");
    assert!(
        tokio::fs::try_exists(layer.object_path("bucket-a", "obj.txt"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn unpinned_flushed_cache_file_is_evicted_for_space() {
    let (layer, _cache_root, _data_root) = publish_test_cache(100).await;
    write_cache_file(&layer, "bucket-a", "obj.txt", &[7u8; 60]).await;
    layer.mark_dirty("bucket-a", "obj.txt", 60).await;

    let evicted = layer.reserve_space(60, None).await.unwrap();

    assert_eq!(evicted, vec![layer.object_path("bucket-a", "obj.txt")]);
}

#[tokio::test]
async fn flush_copies_file_even_when_data_file_has_same_size() {
    let (layer, _cache_root, data_root) = publish_test_cache(1024 * 1024).await;
    write_cache_file(&layer, "bucket-a", "obj.txt", b"abcd").await;
    layer.mark_dirty("bucket-a", "obj.txt", 4).await;
    let data_path = data_root.path().join("buckets/bucket-a/obj.txt");
    tokio::fs::create_dir_all(data_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&data_path, b"wxyz").await.unwrap();

    layer.flush_dirty().await.unwrap();

    assert_eq!(tokio::fs::read(&data_path).await.unwrap(), b"abcd");
}

#[tokio::test]
async fn flush_skips_publishing_key_until_unpinned() {
    let (layer, _cache_root, data_root) = publish_test_cache(1024 * 1024).await;
    write_cache_file(&layer, "bucket-a", "obj.txt", b"abcd").await;
    layer.mark_dirty("bucket-a", "obj.txt", 4).await;
    let data_path = data_root.path().join("buckets/bucket-a/obj.txt");

    let pin = layer.pin_publishing("bucket-a", "obj.txt").await;
    layer.flush_dirty().await.unwrap();
    assert!(!tokio::fs::try_exists(&data_path).await.unwrap());

    drop(pin);
    layer.flush_dirty().await.unwrap();
    assert_eq!(tokio::fs::read(&data_path).await.unwrap(), b"abcd");
}

#[tokio::test]
async fn stale_discard_keeps_dirty_cache_file() {
    let (layer, _cache_root, _data_root) = publish_test_cache(1024 * 1024).await;
    write_cache_file(&layer, "bucket-a", "obj.txt", b"abc").await;
    layer.mark_dirty("bucket-a", "obj.txt", 3).await;

    let dropped = layer.discard_stale_entry("bucket-a", "obj.txt").await;

    assert!(!dropped, "a dirty file holds the only copy of its bytes");
    assert_eq!(
        tokio::fs::read(layer.object_path("bucket-a", "obj.txt"))
            .await
            .unwrap(),
        b"abc"
    );
}

#[tokio::test]
async fn publish_keeps_swapped_out_file_past_temp_sweep() {
    // The previous file keeps its two-day-old mtime when swapped out, so the sweep must judge it
    // by its ctime, which the swap updates.
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    let bucket_dir = data_root.path().join("buckets").join("bucket");
    tokio::fs::create_dir_all(&bucket_dir).await.unwrap();
    let final_path = bucket_dir.join("obj.txt");
    let temp_path = bucket_dir.join(".maxio-tmp-new");
    tokio::fs::write(&final_path, b"old").await.unwrap();
    tokio::fs::write(&temp_path, b"new").await.unwrap();
    let two_days_ago = SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&final_path)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();

    let published = publish_file_over_previous(
        TempPathGuard::new(temp_path),
        final_path.clone(),
        bucket_dir.join(".maxio-tmp-backup"),
    )
    .await
    .unwrap();

    assert_eq!(
        blobs
            .housekeeping_temp_sweep(TempSweepScope::BucketRootsAndUploads)
            .await,
        0
    );
    // Dropping the uncommitted publish restores the previous bytes, which proves they survived.
    drop(published);
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"old");
}

/// Names of the `.maxio-tmp-*` files directly inside `directory`.
fn temp_file_names(directory: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".maxio-tmp-"))
        .collect()
}

#[tokio::test]
async fn publish_new_file_moves_temp_inode_into_place() {
    use std::os::unix::fs::MetadataExt;
    let root = TempDir::new().unwrap();
    let final_path = root.path().join("obj.txt");
    let temp_path = root.path().join(".maxio-tmp-new");
    tokio::fs::write(&temp_path, b"new").await.unwrap();
    let temp_inode = std::fs::metadata(&temp_path).unwrap().ino();

    let published = publish_file_over_previous(
        TempPathGuard::new(temp_path.clone()),
        final_path.clone(),
        root.path().join(".maxio-tmp-backup"),
    )
    .await
    .unwrap();

    assert_eq!(std::fs::metadata(&final_path).unwrap().ino(), temp_inode);
    assert!(temp_file_names(root.path()).is_empty());
    let tasks = tokio_util::task::TaskTracker::new();
    published.commit(&tasks);
    tasks.close();
    tasks.wait().await;
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"new");
}

#[tokio::test]
async fn publish_overwrite_not_committed_restores_previous_bytes() {
    let root = TempDir::new().unwrap();
    let final_path = root.path().join("obj.txt");
    let temp_path = root.path().join(".maxio-tmp-new");
    tokio::fs::write(&final_path, b"old").await.unwrap();
    tokio::fs::write(&temp_path, b"new").await.unwrap();

    let published = publish_file_over_previous(
        TempPathGuard::new(temp_path),
        final_path.clone(),
        root.path().join(".maxio-tmp-backup"),
    )
    .await
    .unwrap();
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"new");
    drop(published);

    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"old");
    assert!(temp_file_names(root.path()).is_empty());
}

#[tokio::test]
async fn publish_overwrite_committed_keeps_new_bytes_and_removes_old() {
    let root = TempDir::new().unwrap();
    let final_path = root.path().join("obj.txt");
    let temp_path = root.path().join(".maxio-tmp-new");
    tokio::fs::write(&final_path, b"old").await.unwrap();
    tokio::fs::write(&temp_path, b"new").await.unwrap();

    let published = publish_file_over_previous(
        TempPathGuard::new(temp_path),
        final_path.clone(),
        root.path().join(".maxio-tmp-backup"),
    )
    .await
    .unwrap();
    let tasks = tokio_util::task::TaskTracker::new();
    published.commit(&tasks);
    tasks.close();
    tasks.wait().await;

    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"new");
    assert!(temp_file_names(root.path()).is_empty());
}

/// Replaces the cache file the way a writeback publish does (pin, swap, mark dirty, unpin).
async fn publish_round(layer: &Arc<CacheLayer>, round: u64) {
    let pin = layer.pin_publishing("bucket-a", "obj").await;
    let path = layer.object_path("bucket-a", "obj");
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    let temp = path.with_extension("new");
    tokio::fs::write(&temp, format!("{round:060}"))
        .await
        .unwrap();
    tokio::fs::rename(&temp, &path).await.unwrap();
    layer.mark_dirty("bucket-a", "obj", 60).await;
    drop(pin);
}

async fn newest_bytes(layer: &Arc<CacheLayer>, data: &TempDir) -> String {
    match tokio::fs::read_to_string(layer.object_path("bucket-a", "obj")).await {
        Ok(text) => text,
        Err(_) => tokio::fs::read_to_string(data.path().join("buckets/bucket-a/obj"))
            .await
            .unwrap_or_else(|error| format!("MISSING: {error}")),
    }
}

async fn run_publish_race(kind: &str) {
    let (layer, _cache_root, data_root) = publish_test_cache(100).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut tasks = Vec::new();
    for _ in 0..if kind == "stale" { 1 } else { 3 } {
        let (layer, stop, kind) = (layer.clone(), stop.clone(), kind.to_string());
        tasks.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                match kind.as_str() {
                    "evict" => drop(layer.reserve_space(90, None).await),
                    "stale" => {
                        layer.discard_stale_entry("bucket-a", "obj").await;
                    }
                    _ => layer.flush_dirty().await.unwrap(),
                }
                tokio::task::yield_now().await;
            }
        }));
    }
    let mut lost = Vec::new();
    for round in 0..20_000u64 {
        publish_round(&layer, round).await;
        if kind == "stale" || kind == "evict" {
            // Clean the entry again so the next round starts from a flushed object; an evictor
            // can only remove clean entries.
            layer.flush_dirty().await.unwrap();
        }
        tokio::time::sleep(Duration::from_micros(round % 1500)).await;
        let seen = newest_bytes(&layer, &data_root).await;
        if seen != format!("{round:060}") {
            lost.push((round, seen));
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    for task in tasks {
        task.await.unwrap();
    }
    assert!(lost.is_empty(), "{kind}: newest bytes lost: {lost:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn concurrent_eviction_keeps_newest_publish() {
    run_publish_race("evict").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn concurrent_flush_keeps_newest_publish() {
    run_publish_race("flush").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn stale_discard_keeps_newest_publish() {
    run_publish_race("stale").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn overlapping_flushes_keep_newest_publish() {
    let (layer, _cache_root, data_root) = publish_test_cache(100).await;
    for round in 0..4_000u64 {
        publish_round(&layer, round * 2).await;
        layer.reserve_space(0, None).await.unwrap();
        let first = tokio::spawn({
            let layer = layer.clone();
            async move { layer.flush_dirty().await }
        });
        tokio::time::sleep(Duration::from_micros(round % 300)).await;
        publish_round(&layer, round * 2 + 1).await;
        layer.reserve_space(0, None).await.unwrap();
        let second = tokio::spawn({
            let layer = layer.clone();
            async move { layer.flush_dirty().await }
        });
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        layer.flush_dirty().await.unwrap();
        let data = tokio::fs::read_to_string(data_root.path().join("buckets/bucket-a/obj"))
            .await
            .unwrap();
        assert_eq!(
            data,
            format!("{:060}", round * 2 + 1),
            "data disk stale after flush"
        );
    }
}

#[tokio::test]
async fn publish_overwrite_ignores_backup_location() {
    // The overwrite swaps in place, so a backup on another filesystem is never used. The copy
    // fallback that needs it is covered by `move_previous_aside` tests in blob.rs.
    let root = TempDir::new().unwrap();
    let backup_path =
        std::path::PathBuf::from("/dev/shm").join(format!("maxio-backup-{}", uuid::Uuid::new_v4()));
    {
        use std::os::unix::fs::MetadataExt;
        let root_device = std::fs::metadata(root.path()).unwrap().dev();
        let shm_device = std::fs::metadata("/dev/shm").unwrap().dev();
        assert_ne!(
            root_device, shm_device,
            "test needs /dev/shm on another filesystem"
        );
    }
    let final_path = root.path().join("obj.txt");
    let temp_path = root.path().join(".maxio-tmp-new");
    tokio::fs::write(&final_path, b"old").await.unwrap();
    tokio::fs::write(&temp_path, b"new").await.unwrap();

    let published = publish_file_over_previous(
        maxio::storage::blob::TempPathGuard::new(temp_path),
        final_path.clone(),
        backup_path.clone(),
    )
    .await
    .unwrap();

    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"new");
    assert!(
        !backup_path.exists(),
        "an in-place overwrite never writes a backup"
    );
    let tasks = tokio_util::task::TaskTracker::new();
    published.commit(&tasks);
    tasks.close();
    tasks.wait().await;
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"new");
}

#[tokio::test]
async fn restore_over_a_hard_linked_current_file_keeps_the_version_bytes() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"version bytes")
        .await
        .unwrap();
    let object_path = blobs.object_path("bucket", "p/a");
    let version_path = blobs.version_data_path("bucket", "p/a", "v1");
    tokio::fs::create_dir_all(version_path.parent().unwrap())
        .await
        .unwrap();
    std::fs::hard_link(&object_path, &version_path).unwrap();

    blobs
        .restore_current_from_version("bucket", "p/a", "v1")
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(&object_path).await.unwrap(),
        b"version bytes"
    );
    assert_eq!(
        tokio::fs::read(&version_path).await.unwrap(),
        b"version bytes"
    );
}

#[tokio::test]
async fn unlinking_a_folder_key_version_keeps_the_sibling_object_versions() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "a/b", b"object bytes")
        .await
        .unwrap();
    let object_path = blobs.object_path("bucket", "a/b");
    blobs
        .archive_version("bucket", "a/b", "v1", &object_path)
        .await
        .unwrap();
    let version_path = blobs.version_data_path("bucket", "a/b", "v1");

    blobs
        .unlink_version_blobs("bucket", "a/b/", "v1")
        .await
        .unwrap();
    assert!(version_path.exists(), "single unlink removed the sibling");

    blobs
        .unlink_version_blobs_batch("bucket", &[("a/b/".to_string(), "v1".to_string())], 4)
        .await
        .unwrap();
    assert!(version_path.exists(), "batch unlink removed the sibling");
}

#[tokio::test]
async fn restore_keeps_the_version_file() {
    let data_root = TempDir::new().unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"version bytes")
        .await
        .unwrap();
    let object_path = blobs.object_path("bucket", "p/a");
    blobs
        .archive_version("bucket", "p/a", "v1", &object_path)
        .await
        .unwrap();
    put_blob(&blobs, "bucket", "p/a", b"newer bytes")
        .await
        .unwrap();

    blobs
        .restore_current_from_version("bucket", "p/a", "v1")
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(&object_path).await.unwrap(),
        b"version bytes"
    );
    assert_eq!(
        tokio::fs::read(blobs.version_data_path("bucket", "p/a", "v1"))
            .await
            .unwrap(),
        b"version bytes"
    );
}

fn crash_payload(byte: u8) -> Vec<u8> {
    vec![byte; 60]
}

async fn writeback_layer(
    cache_root: &std::path::Path,
    data_buckets: &std::path::Path,
    max_size: u64,
) -> Arc<CacheLayer> {
    Arc::new(
        CacheLayer::new(
            cache_root.to_str().unwrap(),
            data_buckets.to_path_buf(),
            max_size,
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    )
}

/// Waits for the background merge scan to finish. Indexed restarts report their dirty scan as
/// complete from the start, so flushing first would not wait for the merge.
async fn wait_for_merge_scan(layer: &CacheLayer) {
    for _ in 0..500 {
        if layer.merge_scan_finished() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("merge scan did not finish");
}

/// Gives `to` the mtime of `from`, as a copy made with timestamps preserved would have.
fn copy_mtime(from: &std::path::Path, to: &std::path::Path) {
    let modified = std::fs::metadata(from).unwrap().modified().unwrap();
    std::fs::File::options()
        .write(true)
        .open(to)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// Leaves `bucket-a/obj` holding 'o' bytes on the data disk and a dirty cache file with 'n' bytes
/// that was never flushed. With `index`, the index was saved while the 'o' copy was clean.
async fn crash_after_overwrite(cache_root: &TempDir, data_root: &TempDir, index: bool) {
    crash_after_overwrite_with(cache_root, data_root, index, crash_payload(b'n')).await;
}

/// Like `crash_after_overwrite`, with `new_payload` as the overwrite's bytes.
async fn crash_after_overwrite_with(
    cache_root: &TempDir,
    data_root: &TempDir,
    index: bool,
    new_payload: Vec<u8>,
) {
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.clone().spawn_scan_task();
    layer.reserve_space(0, None).await.unwrap();
    write_cache_file(&layer, "bucket-a", "obj", &crash_payload(b'o')).await;
    layer.mark_dirty("bucket-a", "obj", 60).await;
    layer.flush_dirty().await.unwrap();
    if index {
        layer.save_index().await.unwrap();
    }
    // Coarse filesystem timestamps could give the overwrite the same mtime as the flushed copy.
    tokio::time::sleep(Duration::from_millis(20)).await;
    write_cache_file(&layer, "bucket-a", "obj", &new_payload).await;
    layer
        .mark_dirty("bucket-a", "obj", new_payload.len() as u64)
        .await;
}

/// Row source for restart tests. Reports an object of `row_size` bytes, or no row, and fails its
/// first `failing_calls` reads.
struct FakePayloadRows {
    row_size: Option<u64>,
    failing_calls: usize,
    calls: AtomicUsize,
}

impl FakePayloadRows {
    fn new(row_size: Option<u64>, failing_calls: usize) -> Arc<Self> {
        Arc::new(Self {
            row_size,
            failing_calls,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl PayloadRows for FakePayloadRows {
    async fn current_row(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Result<Option<ObjectMeta>, StorageError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.failing_calls {
            return Err(StorageError::Io(std::io::Error::other("row read failed")));
        }
        Ok(self
            .row_size
            .map(|size| object_meta_fixture("obj.txt", size)))
    }
}

/// Reads the data-disk copy of `bucket-a/obj`.
async fn data_object_bytes(data_root: &TempDir) -> Vec<u8> {
    tokio::fs::read(data_root.path().join("buckets/bucket-a/obj"))
        .await
        .unwrap()
}

#[tokio::test]
async fn cache_crash_overwrite_keeps_new_bytes_after_merge_scan() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite(&cache_root, &data_root, true).await;
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    // Flushes whatever the merge scan marked dirty.
    layer.flush_dirty().await.unwrap();
    layer.reserve_space(60, None).await.unwrap();

    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/obj"))
            .await
            .unwrap(),
        crash_payload(b'n')
    );
}

#[tokio::test]
async fn cache_crash_overwrite_keeps_new_bytes_when_evicted_before_merge() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite(&cache_root, &data_root, true).await;
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    // No merge scan yet: eviction must not drop the copy that holds the only new bytes.
    layer.reserve_space(60, None).await.unwrap();

    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/obj"))
            .await
            .unwrap(),
        crash_payload(b'n')
    );
}

#[tokio::test]
async fn cache_crash_overwrite_without_index_keeps_new_bytes() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite(&cache_root, &data_root, false).await;
    // The first layer's startup scan saved an empty index; remove it so this is a real fresh scan.
    tokio::fs::remove_file(cache_root.path().join(".lru-index.bin"))
        .await
        .unwrap();
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.clone().spawn_scan_task();
    // Waits for the fresh scan's dirty pass.
    layer.flush_dirty().await.unwrap();
    layer.reserve_space(60, None).await.unwrap();

    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/obj"))
            .await
            .unwrap(),
        crash_payload(b'n')
    );
}

#[tokio::test]
async fn cache_clean_restart_does_not_reflush_flushed_or_filled_files() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let layer = writeback_layer(cache_root.path(), &data_buckets, 1024 * 1024).await;
    layer.clone().spawn_scan_task();
    layer.reserve_space(0, None).await.unwrap();

    write_cache_file(&layer, "bucket-a", "flushed.txt", b"cached!").await;
    layer.mark_dirty("bucket-a", "flushed.txt", 7).await;
    let filled_source = data_buckets.join("bucket-a/filled.txt");
    tokio::fs::create_dir_all(filled_source.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&filled_source, b"source!").await.unwrap();
    layer.fill_in_background("bucket-a", "filled.txt", filled_source, 7, 7);
    wait_for_cache_file(&layer.object_path("bucket-a", "filled.txt"), b"source!").await;
    layer.flush_dirty().await.unwrap();
    layer.save_index().await.unwrap();
    drop(layer);

    // Same length and mtime as the cache copy but different bytes: a re-flush would overwrite them.
    for (key, sentinel) in [
        ("flushed.txt", &b"xxxxxxx"[..]),
        ("filled.txt", &b"tampere"[..]),
    ] {
        let data_path = data_buckets.join("bucket-a").join(key);
        let cache_path = cache_root.path().join("buckets/bucket-a").join(key);
        tokio::fs::write(&data_path, sentinel).await.unwrap();
        copy_mtime(&cache_path, &data_path);
    }

    let layer = writeback_layer(cache_root.path(), &data_buckets, 1024 * 1024).await;
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    layer.flush_dirty().await.unwrap();

    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/flushed.txt"))
            .await
            .unwrap(),
        b"xxxxxxx"
    );
    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/filled.txt"))
            .await
            .unwrap(),
        b"tampere"
    );
}

#[tokio::test]
async fn cache_save_index_waits_for_merge_scan() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite(&cache_root, &data_root, true).await;
    let data_buckets = data_root.path().join("buckets");
    let index_path = cache_root.path().join(".lru-index.bin");
    let index_before = tokio::fs::read(&index_path).await.unwrap();

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.mark_dirty("bucket-a", "other", 1).await;
    layer.save_index().await.unwrap();

    assert_eq!(tokio::fs::read(&index_path).await.unwrap(), index_before);
}

#[tokio::test]
async fn cache_save_index_without_an_index_waits_for_the_startup_scan() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let layer = writeback_layer(cache_root.path(), &data_root.path().join("buckets"), 100).await;

    layer.save_index().await.unwrap();

    assert!(!cache_root.path().join(".lru-index.bin").exists());
}

#[tokio::test]
async fn cache_failed_bucket_walk_keeps_dirty_entries() {
    use std::os::unix::fs::PermissionsExt;

    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let layer = writeback_layer(cache_root.path(), &data_buckets, 1024 * 1024).await;
    layer.clone().spawn_scan_task();
    // Waits for the startup scan, which the index save below needs.
    layer.flush_dirty().await.unwrap();
    write_cache_file(&layer, "bucket-a", "dirty.txt", b"dirty bytes").await;
    layer.mark_dirty("bucket-a", "dirty.txt", 11).await;
    let locked_dir = layer.buckets_dir().join("bucket-a/locked");
    tokio::fs::create_dir_all(&locked_dir).await.unwrap();
    tokio::fs::write(locked_dir.join("file.txt"), b"x")
        .await
        .unwrap();
    layer.save_index().await.unwrap();
    drop(layer);

    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked_dir).is_ok() {
        // Root ignores directory permissions, so the walk cannot fail here.
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipping: directory permissions have no effect for this user");
        return;
    }

    let layer = writeback_layer(cache_root.path(), &data_buckets, 1024 * 1024).await;
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    layer.flush_dirty().await.unwrap();
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        tokio::fs::read(data_buckets.join("bucket-a/dirty.txt"))
            .await
            .unwrap(),
        b"dirty bytes"
    );
}

#[test]
fn disk_cache_state_record_hit_adjusts_dirty_bytes_on_resize() {
    let state = DiskCacheState::new();
    state.mark_dirty_sync("bucket-a", "k", 10);

    state.record_hit_sync("bucket-a", "k", 25);

    assert_eq!(state.dirty_bytes(), 25);
}

#[test]
fn disk_cache_state_merge_reconcile_keeps_dirty_entries() {
    let state = DiskCacheState::new();
    state.mark_dirty_sync("bucket-a", "k", 10);
    let pre_scan_keys = state.all_keys();

    state.merge_reconcile(&pre_scan_keys, &std::collections::HashMap::new());

    assert_eq!(state.entry_count(), 1);
    assert_eq!(state.dirty_count(), 1);
}

#[tokio::test]
async fn cache_flush_keeps_committed_data_file_when_the_cached_overwrite_never_committed() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    // The 80-byte overwrite never committed; the row still names the 60-byte 'o' object.
    crash_after_overwrite_with(&cache_root, &data_root, true, vec![b'n'; 80]).await;
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.set_payload_rows(FakePayloadRows::new(Some(60), 0));
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    layer.flush_dirty().await.unwrap();

    assert_eq!(data_object_bytes(&data_root).await, crash_payload(b'o'));
}

#[tokio::test]
async fn cache_flush_after_restart_flushes_a_committed_overwrite() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite(&cache_root, &data_root, true).await;
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    // The row names the 60-byte 'n' overwrite, so the cache file is the committed copy.
    layer.set_payload_rows(FakePayloadRows::new(Some(60), 0));
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    layer.flush_dirty().await.unwrap();

    assert_eq!(data_object_bytes(&data_root).await, crash_payload(b'n'));
}

#[tokio::test]
async fn cache_flush_after_restart_keeps_key_dirty_when_the_row_cannot_be_read() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    crash_after_overwrite_with(&cache_root, &data_root, true, vec![b'n'; 80]).await;
    let data_buckets = data_root.path().join("buckets");

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    let rows = FakePayloadRows::new(Some(60), 1);
    layer.set_payload_rows(rows.clone());
    layer.clone().spawn_scan_task();
    wait_for_merge_scan(&layer).await;
    assert!(layer.flush_dirty().await.is_err());
    assert_eq!(data_object_bytes(&data_root).await, crash_payload(b'o'));

    // Still dirty, so the second flush asks the row again and drops the uncommitted copy.
    layer.flush_dirty().await.unwrap();
    assert_eq!(rows.calls.load(Ordering::SeqCst), 2);
    assert_eq!(data_object_bytes(&data_root).await, crash_payload(b'o'));
}

/// Reads the saved index until it lists `bucket-a/obj` as dirty, or fails after a while.
async fn wait_for_dirty_index_entry(cache_root: &TempDir) {
    for _ in 0..500 {
        if let Ok(bytes) = std::fs::read(cache_root.path().join(".lru-index.bin")) {
            let (_, dirty) = decode_index(&bytes).unwrap();
            if dirty.contains(&("bucket-a".to_string(), "obj".to_string())) {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("saved index never listed the dirty entry");
}

/// Guard: the fresh-scan index must end up with the entries the dirty scan found. The index is
/// saved after the LRU scan too, but that save is clean and is replaced by the post-dirty save.
#[tokio::test]
async fn cache_fresh_scan_index_lists_entries_from_the_dirty_scan() {
    let cache_root = TempDir::new().unwrap();
    let data_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let cache_path = cache_root.path().join("buckets/bucket-a/obj");
    tokio::fs::create_dir_all(cache_path.parent().unwrap())
        .await
        .unwrap();
    // No data file, so the dirty scan must mark this entry dirty.
    tokio::fs::write(&cache_path, crash_payload(b'n'))
        .await
        .unwrap();

    let layer = writeback_layer(cache_root.path(), &data_buckets, 100).await;
    layer.clone().spawn_scan_task();
    wait_for_dirty_index_entry(&cache_root).await;
}

/// Blob storage with a read cache over fresh data and cache dirs, writeback on or off. Metrics
/// count the cache's hits. The startup scan is awaited so fixtures written later are not
/// reclassified. The temp dirs are returned so they live as long as the test.
async fn versioned_read_fixture(
    writeback: bool,
) -> (
    BlobStorage,
    Arc<CacheLayer>,
    Arc<MetricsRegistry>,
    TempDir,
    TempDir,
) {
    let data_root = TempDir::new().unwrap();
    let cache_root = TempDir::new().unwrap();
    let data_buckets = data_root.path().join("buckets");
    tokio::fs::create_dir_all(&data_buckets).await.unwrap();
    let metrics = Arc::new(MetricsRegistry::new().unwrap());
    let cache = Arc::new(
        CacheLayer::new(
            cache_root.path().to_str().unwrap(),
            data_buckets,
            1024 * 1024,
            writeback,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .with_metrics(Arc::clone(&metrics)),
    );
    cache.clone().spawn_scan_task();
    cache.reserve_space(0, None).await.unwrap();
    let blobs = BlobStorage::new(data_root.path().to_str().unwrap())
        .await
        .unwrap()
        .with_cache(Arc::clone(&cache));
    (blobs, cache, metrics, data_root, cache_root)
}

/// Metadata of a versioned object `obj.txt` whose version file is named `v1`.
fn versioned_read_meta(size: u64) -> ObjectMeta {
    let mut meta = object_meta_fixture("obj.txt", size);
    meta.version_id = Some("v1".to_string());
    meta
}

/// A fixed mtime for version files, so a test can give a file the mtime of its copy.
fn version_file_mtime() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// Writes `bytes` as the version file and the object file of `meta`, both stamped with `modified`.
async fn write_version_payload(
    blobs: &BlobStorage,
    meta: &ObjectMeta,
    bytes: &[u8],
    modified: SystemTime,
) {
    for path in [
        blobs.version_data_path("bucket-a", "obj.txt", &meta.version_file_id()),
        blobs.object_path("bucket-a", "obj.txt"),
    ] {
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, bytes).await.unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
}

/// Reads the bytes of a versioned object through `open_object`.
async fn read_versioned_object(blobs: &BlobStorage, meta: &ObjectMeta) -> Vec<u8> {
    let mut stream = blobs
        .open_object("bucket-a", "obj.txt", meta, true)
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    buf
}

fn object_disk_hits(metrics: &MetricsRegistry) -> u64 {
    metrics
        .snapshot()
        .caches
        .into_iter()
        .find(|c| c.id == OBJECT_DISK)
        .unwrap()
        .hits
}

#[tokio::test]
async fn versioned_read_is_served_from_cache_when_the_copy_matches_version_file() {
    for writeback in [false, true] {
        let (blobs, cache, metrics, _data_root, _cache_root) =
            versioned_read_fixture(writeback).await;
        let meta = versioned_read_meta(11);
        write_version_payload(&blobs, &meta, b"version-one", version_file_mtime()).await;

        assert_eq!(read_versioned_object(&blobs, &meta).await, b"version-one");
        let cache_path = cache.object_path("bucket-a", "obj.txt");
        wait_for_cache_file(&cache_path, b"version-one").await;

        // Same length and mtime as the cache copy, so the cache file is the one served.
        write_version_payload(&blobs, &meta, b"version-two", version_file_mtime()).await;
        assert_eq!(
            read_versioned_object(&blobs, &meta).await,
            b"version-one",
            "writeback {writeback}: second read should be served from the cache"
        );
        assert_eq!(object_disk_hits(&metrics), 1, "writeback {writeback}");
    }
}

#[tokio::test]
async fn versioned_read_replaces_same_length_cache_file_with_other_mtime() {
    for writeback in [false, true] {
        let (blobs, cache, metrics, _data_root, _cache_root) =
            versioned_read_fixture(writeback).await;
        let meta = versioned_read_meta(11);
        write_version_payload(&blobs, &meta, b"version-one", version_file_mtime()).await;
        let cache_path = cache.object_path("bucket-a", "obj.txt");
        write_cache_file(&cache, "bucket-a", "obj.txt", b"cache-file!").await;

        assert_eq!(
            read_versioned_object(&blobs, &meta).await,
            b"version-one",
            "writeback {writeback}"
        );
        wait_for_cache_file(&cache_path, b"version-one").await;
        assert_eq!(object_disk_hits(&metrics), 0, "writeback {writeback}");
    }
}

#[tokio::test]
async fn versioned_read_after_writeback_put_hits_cache() {
    let (blobs, cache, metrics, _data_root, _cache_root) = versioned_read_fixture(true).await;
    let meta = versioned_read_meta(11);
    // A writeback PUT writes its payload to the cache dir, archives it as the new version, then
    // marks the cache file dirty.
    write_cache_file(&cache, "bucket-a", "obj.txt", b"version-one").await;
    let cache_path = cache.object_path("bucket-a", "obj.txt");
    cache.mark_dirty("bucket-a", "obj.txt", 11).await;
    blobs
        .archive_version("bucket-a", "obj.txt", "v1", &cache_path)
        .await
        .unwrap();

    assert_eq!(read_versioned_object(&blobs, &meta).await, b"version-one");
    assert_eq!(object_disk_hits(&metrics), 1);
}

#[tokio::test]
async fn versioned_read_after_write_through_put_hits_cache() {
    let (blobs, cache, metrics, _data_root, _cache_root) = versioned_read_fixture(false).await;
    let meta = versioned_read_meta(11);
    // A write-through PUT archives the payload, publishes it, then copies it into the cache.
    let object_path = blobs.object_path("bucket-a", "obj.txt");
    tokio::fs::create_dir_all(object_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&object_path, b"version-one")
        .await
        .unwrap();
    blobs
        .archive_version("bucket-a", "obj.txt", "v1", &object_path)
        .await
        .unwrap();
    // The cache copy is made later than the payload, so only a kept mtime can match.
    tokio::time::sleep(Duration::from_millis(20)).await;
    blobs
        .complete_object_write("bucket-a", "obj.txt", &object_path, 11)
        .await;
    assert!(cache.object_path("bucket-a", "obj.txt").exists());

    assert_eq!(read_versioned_object(&blobs, &meta).await, b"version-one");
    assert_eq!(object_disk_hits(&metrics), 1);
}

#[tokio::test]
async fn versioned_read_keeps_dirty_cache_file_when_it_mismatches_version_file() {
    let (blobs, cache, _metrics, _data_root, _cache_root) = versioned_read_fixture(true).await;
    let meta = versioned_read_meta(11);
    write_version_payload(&blobs, &meta, b"version-one", version_file_mtime()).await;
    let cache_path = cache.object_path("bucket-a", "obj.txt");
    write_cache_file(&cache, "bucket-a", "obj.txt", b"cache-new!").await;
    cache.mark_dirty("bucket-a", "obj.txt", 11).await;

    assert_eq!(read_versioned_object(&blobs, &meta).await, b"version-one");
    assert_eq!(tokio::fs::read(&cache_path).await.unwrap(), b"cache-new!");
}

#[tokio::test]
async fn versioned_read_of_a_replaced_version_never_enters_the_cache() {
    for cached in [true, false] {
        let (blobs, cache, _metrics, _data_root, _cache_root) = versioned_read_fixture(false).await;
        let replaced = versioned_read_meta(11);
        write_version_payload(&blobs, &replaced, b"version-one", version_file_mtime()).await;

        // A PUT while versioning is suspended: a null object of the same size, no version file.
        let object_path = blobs.object_path("bucket-a", "obj.txt");
        tokio::fs::write(&object_path, b"null-object")
            .await
            .unwrap();
        if cached {
            blobs
                .complete_object_write("bucket-a", "obj.txt", &object_path, 11)
                .await;
        }

        // A read that looked up its row before that PUT still gets its own bytes.
        assert_eq!(
            read_versioned_object(&blobs, &replaced).await,
            b"version-one"
        );
        // Long enough for a background fill to land, had one been started.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            cache.object_path("bucket-a", "obj.txt").exists(),
            cached,
            "cached {cached}"
        );
        assert_eq!(
            read_versioned_object(&blobs, &object_meta_fixture("obj.txt", 11)).await,
            b"null-object",
            "cached {cached}"
        );
    }
}
