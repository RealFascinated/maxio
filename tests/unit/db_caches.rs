use maxio::db::object_read_cache::{ObjectReadCache, ReadCacheValue};
use maxio::db::{BucketCache, CachedBucketEntry};
use uuid::Uuid;

use crate::fixtures::object_meta_fixture;

fn sample_bucket_entry() -> CachedBucketEntry {
    CachedBucketEntry {
        id: Uuid::new_v4(),
        versioning: false,
        versioning_suspended: false,
        compression: maxio::storage::compression::Compression::None,
        owner_id: "owner".into(),
        owner_display_name: "Owner".into(),
        policy: None,
        acl: None,
        cors_rules: vec![],
        cors_loaded: true,
    }
}

#[test]
fn bucket_cache_updates_versioning_in_place() {
    let cache = BucketCache::new(None, 256);
    cache.insert("b", sample_bucket_entry());
    cache.set_versioning_state("b", true, false);
    assert!(cache.get("b").unwrap().versioning);
    assert!(!cache.get("b").unwrap().versioning_suspended);
}

#[test]
fn object_read_cache_returns_hit() {
    let cache = ObjectReadCache::new(None, 256);
    let meta = object_meta_fixture("obj.txt", 42);
    cache.insert("bench", "obj.txt", meta.clone());

    assert!(matches!(
        cache.lookup("bench", "obj.txt"),
        Some(ReadCacheValue::Meta(hit)) if hit.key == meta.key && hit.etag == meta.etag
    ));
}

#[test]
fn object_read_cache_absent_tombstone() {
    let cache = ObjectReadCache::new(None, 256);
    cache.mark_absent("bench", "gone.txt");
    assert!(matches!(
        cache.lookup("bench", "gone.txt"),
        Some(ReadCacheValue::Absent)
    ));
}

#[test]
fn object_read_cache_insert_clears_absent() {
    let cache = ObjectReadCache::new(None, 256);
    cache.mark_absent("bench", "obj.txt");
    let meta = object_meta_fixture("obj.txt", 42);
    cache.insert("bench", "obj.txt", meta.clone());
    assert!(matches!(
        cache.lookup("bench", "obj.txt"),
        Some(ReadCacheValue::Meta(hit)) if hit.key == meta.key
    ));
}

#[test]
fn object_read_cache_remove_bucket_purges_keys() {
    let cache = ObjectReadCache::new(None, 256);
    cache.insert("b1", "a", object_meta_fixture("a", 42));
    cache.insert("b1", "b", object_meta_fixture("b", 42));
    cache.insert("b2", "c", object_meta_fixture("c", 42));
    cache.mark_absent("b1", "missing");

    cache.remove_bucket("b1");

    assert!(cache.lookup("b1", "a").is_none());
    assert!(cache.lookup("b1", "b").is_none());
    assert!(cache.lookup("b1", "missing").is_none());
    assert!(matches!(
        cache.lookup("b2", "c"),
        Some(ReadCacheValue::Meta(_))
    ));
}

#[test]
fn object_read_cache_evicts_lru() {
    let cache = ObjectReadCache::new(None, 2);
    cache.insert("b", "first", object_meta_fixture("first", 42));
    cache.insert("b", "second", object_meta_fixture("second", 42));
    let _ = cache.lookup("b", "first");
    cache.insert("b", "third", object_meta_fixture("third", 42));

    assert!(matches!(
        cache.lookup("b", "first"),
        Some(ReadCacheValue::Meta(_))
    ));
    assert!(cache.lookup("b", "second").is_none());
    assert!(matches!(
        cache.lookup("b", "third"),
        Some(ReadCacheValue::Meta(_))
    ));
}
