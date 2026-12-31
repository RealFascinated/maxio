//! How `CachingIamStore` shares loads between concurrent misses, against a store whose
//! loads can be held open or made to fail.

use async_trait::async_trait;
use maxio::auth::signing_key_cache::SigningKeyCache;
use maxio::iam::policy::PolicyDocument;
use maxio::iam::types::*;
use maxio::iam::{CachingIamStore, IamStore};
use maxio::storage::StorageError;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// `alice`'s policy loads wait for a permit on `gate`; every other user's are immediate.
/// Each returns one document per ARN attached to the snapshot it was given.
struct GatedStore {
    attached: Mutex<Vec<String>>,
    gate: Semaphore,
    policy_loads: AtomicUsize,
    fail: AtomicBool,
}

#[async_trait]
impl IamStore for GatedStore {
    async fn get_user(&self, username: &str) -> Result<Option<IamUser>, StorageError> {
        Ok(Some(IamUser {
            user_id: username.into(),
            username: username.into(),
            created_at: String::new(),
            access_keys: vec![],
            inline_policies: vec![],
            attached_policies: self.attached.lock().unwrap().clone(),
        }))
    }

    async fn effective_policies(
        &self,
        user: &IamUser,
    ) -> Result<Arc<Vec<PolicyDocument>>, StorageError> {
        self.policy_loads.fetch_add(1, Ordering::SeqCst);
        if user.username == "alice" {
            self.gate.acquire().await.unwrap().forget();
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(StorageError::Io(std::io::Error::other("database gone")));
        }
        Ok(Arc::new(
            user.attached_policies
                .iter()
                .map(|_| PolicyDocument { statements: vec![] })
                .collect(),
        ))
    }

    async fn detach_user_policy(&self, _: &str, policy_arn: &str) -> Result<(), String> {
        self.attached
            .lock()
            .unwrap()
            .retain(|arn| arn != policy_arn);
        Ok(())
    }

    async fn lookup_by_access_key(
        &self,
        _: &str,
    ) -> Result<Option<(IamUser, AccessKey)>, StorageError> {
        unimplemented!()
    }
    async fn lookup_by_credentials(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<IamUser>, StorageError> {
        unimplemented!()
    }
    async fn list_users(&self) -> Result<Vec<IamUser>, StorageError> {
        unimplemented!()
    }
    async fn get_managed_policy(&self, _: &str) -> Result<Option<ManagedPolicy>, StorageError> {
        unimplemented!()
    }
    async fn list_managed_policies(&self) -> Result<Vec<ManagedPolicy>, StorageError> {
        unimplemented!()
    }
    async fn create_user(&self, _: &str) -> Result<IamUser, String> {
        unimplemented!()
    }
    async fn delete_user(&self, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn create_access_key(&self, _: &str) -> Result<AccessKey, String> {
        unimplemented!()
    }
    async fn delete_access_key(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn update_access_key_status(&self, _: &str, _: &str, _: KeyStatus) -> Result<(), String> {
        unimplemented!()
    }
    async fn put_user_policy(&self, _: &str, _: &str, _: PolicyDocumentRaw) -> Result<(), String> {
        unimplemented!()
    }
    async fn delete_user_policy(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn attach_user_policy(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn create_managed_policy(
        &self,
        _: &str,
        _: PolicyDocumentRaw,
    ) -> Result<ManagedPolicy, String> {
        unimplemented!()
    }
    async fn delete_managed_policy(&self, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn add_user_with_keys(&self, _: &str, _: &str, _: &str) -> Result<IamUser, String> {
        unimplemented!()
    }
}

fn stores() -> (Arc<GatedStore>, Arc<CachingIamStore>) {
    let inner = Arc::new(GatedStore {
        attached: Mutex::new(vec!["arn".into()]),
        gate: Semaphore::new(0),
        policy_loads: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    });
    let cache = Arc::new(CachingIamStore::new(
        inner.clone(),
        Duration::from_secs(300),
        Arc::new(SigningKeyCache::new(None, 10)),
        None,
        10,
    ));
    (inner, cache)
}

/// Spawns a policy lookup and lets it run until it blocks or finishes.
async fn request(
    cache: &Arc<CachingIamStore>,
    username: &'static str,
) -> JoinHandle<Result<usize, String>> {
    let cache = Arc::clone(cache);
    let handle = tokio::spawn(async move {
        let user = cache.get_user(username).await.unwrap().unwrap();
        cache
            .effective_policies(&user)
            .await
            .map(|documents| documents.len())
            .map_err(|error| error.to_string())
    });
    settle().await;
    handle
}

async fn settle() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn concurrent_misses_share_one_load() {
    let (inner, cache) = stores();
    let mut requests = vec![];
    for _ in 0..8 {
        requests.push(request(&cache, "alice").await);
    }
    inner.gate.add_permits(1);
    for handle in requests {
        assert_eq!(handle.await.unwrap(), Ok(1));
    }
    assert_eq!(inner.policy_loads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn another_user_does_not_wait() {
    let (_inner, cache) = stores();
    let blocked = request(&cache, "alice").await;
    assert_eq!(request(&cache, "bob").await.await.unwrap(), Ok(1));
    assert!(!blocked.is_finished());
}

#[tokio::test]
async fn cancelled_first_caller_does_not_fail_the_others() {
    let (inner, cache) = stores();
    let first = request(&cache, "alice").await;
    let second = request(&cache, "alice").await;
    first.abort();
    settle().await;
    inner.gate.add_permits(1);
    assert_eq!(second.await.unwrap(), Ok(1));
    assert_eq!(inner.policy_loads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn load_abandoned_by_every_caller_is_cancelled() {
    let (inner, cache) = stores();
    request(&cache, "alice").await.abort();
    settle().await;
    inner.gate.add_permits(1);
    settle().await;
    assert_eq!(inner.gate.available_permits(), 1, "the old load still ran");
    assert_eq!(request(&cache, "alice").await.await.unwrap(), Ok(1));
    assert_eq!(inner.policy_loads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_load_is_shared_by_waiters_but_not_cached() {
    let (inner, cache) = stores();
    inner.fail.store(true, Ordering::SeqCst);
    let first = request(&cache, "alice").await;
    let second = request(&cache, "alice").await;
    inner.gate.add_permits(1);
    assert!(first.await.unwrap().is_err());
    assert!(second.await.unwrap().is_err());
    assert_eq!(inner.policy_loads.load(Ordering::SeqCst), 1);

    inner.fail.store(false, Ordering::SeqCst);
    inner.gate.add_permits(1);
    assert_eq!(request(&cache, "alice").await.await.unwrap(), Ok(1));
}

#[tokio::test]
async fn request_after_a_detach_does_not_join_the_older_load() {
    let (inner, cache) = stores();
    let before = request(&cache, "alice").await;
    cache.detach_user_policy("alice", "arn").await.unwrap();
    let after = request(&cache, "alice").await;
    inner.gate.add_permits(2);
    assert_eq!(before.await.unwrap(), Ok(1));
    assert_eq!(after.await.unwrap(), Ok(0));
    assert_eq!(request(&cache, "alice").await.await.unwrap(), Ok(0));
}

#[tokio::test]
async fn user_snapshot_older_than_a_detach_is_not_cached() {
    let (inner, cache) = stores();
    let snapshot = cache.get_user("alice").await.unwrap().unwrap();
    cache.detach_user_policy("alice", "arn").await.unwrap();
    inner.gate.add_permits(1);
    assert!(
        cache
            .effective_policies(&snapshot)
            .await
            .unwrap()
            .is_empty()
    );
}

const KNOWN_KEY: &str = "AKKNOWNFIXTURE0000001";
const NEW_KEY: &str = "AKCREATEDFIXTURE00001";
const UNKNOWN_KEY: &str = "AKUNKNOWNFIXTURE00001";
const REVOKING_USER: &str = "keyholder";

/// Access keys held in a set. Every lookup is counted, each takes a moment so concurrent
/// callers overlap, and a delete commits its write before waiting on `write_gate`.
struct KeyStore {
    keys: Mutex<HashSet<String>>,
    lookups: AtomicUsize,
    lookup_delay: Duration,
    write_gate: Semaphore,
}

fn key_stores() -> (Arc<KeyStore>, Arc<CachingIamStore>) {
    let inner = Arc::new(KeyStore {
        keys: Mutex::new(HashSet::from([KNOWN_KEY.to_string()])),
        lookups: AtomicUsize::new(0),
        lookup_delay: Duration::from_millis(20),
        write_gate: Semaphore::new(0),
    });
    let cache = Arc::new(CachingIamStore::new(
        inner.clone(),
        Duration::from_secs(300),
        Arc::new(SigningKeyCache::new(None, 10)),
        None,
        10,
    ));
    (inner, cache)
}

#[async_trait]
impl IamStore for KeyStore {
    async fn lookup_by_access_key(
        &self,
        access_key_id: &str,
    ) -> Result<Option<(IamUser, AccessKey)>, StorageError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.lookup_delay).await;
        if !self.keys.lock().unwrap().contains(access_key_id) {
            return Ok(None);
        }
        let user = IamUser {
            user_id: "uid".into(),
            username: REVOKING_USER.into(),
            created_at: String::new(),
            access_keys: vec![],
            inline_policies: vec![],
            attached_policies: vec![],
        };
        let key = AccessKey {
            access_key_id: access_key_id.into(),
            secret_access_key: "secret".into(),
            status: KeyStatus::Active,
            created_at: String::new(),
        };
        Ok(Some((user, key)))
    }

    async fn delete_access_key(&self, _: &str, access_key_id: &str) -> Result<(), String> {
        self.keys.lock().unwrap().remove(access_key_id);
        self.write_gate.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn create_access_key(&self, username: &str) -> Result<AccessKey, String> {
        self.keys.lock().unwrap().insert(NEW_KEY.to_string());
        Ok(AccessKey {
            access_key_id: NEW_KEY.into(),
            secret_access_key: "secret".into(),
            status: KeyStatus::Active,
            created_at: username.into(),
        })
    }

    async fn lookup_by_credentials(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<IamUser>, StorageError> {
        unimplemented!()
    }
    async fn get_user(&self, _: &str) -> Result<Option<IamUser>, StorageError> {
        unimplemented!()
    }
    async fn list_users(&self) -> Result<Vec<IamUser>, StorageError> {
        unimplemented!()
    }
    async fn effective_policies(
        &self,
        _: &IamUser,
    ) -> Result<Arc<Vec<PolicyDocument>>, StorageError> {
        unimplemented!()
    }
    async fn get_managed_policy(&self, _: &str) -> Result<Option<ManagedPolicy>, StorageError> {
        unimplemented!()
    }
    async fn list_managed_policies(&self) -> Result<Vec<ManagedPolicy>, StorageError> {
        unimplemented!()
    }
    async fn create_user(&self, _: &str) -> Result<IamUser, String> {
        unimplemented!()
    }
    async fn delete_user(&self, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn update_access_key_status(
        &self,
        _: &str,
        access_key_id: &str,
        status: KeyStatus,
    ) -> Result<(), String> {
        let mut keys = self.keys.lock().unwrap();
        match status {
            KeyStatus::Active => keys.insert(access_key_id.to_string()),
            KeyStatus::Inactive => keys.remove(access_key_id),
        };
        Ok(())
    }
    async fn put_user_policy(&self, _: &str, _: &str, _: PolicyDocumentRaw) -> Result<(), String> {
        unimplemented!()
    }
    async fn delete_user_policy(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn attach_user_policy(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn detach_user_policy(&self, _: &str, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn create_managed_policy(
        &self,
        _: &str,
        _: PolicyDocumentRaw,
    ) -> Result<ManagedPolicy, String> {
        unimplemented!()
    }
    async fn delete_managed_policy(&self, _: &str) -> Result<(), String> {
        unimplemented!()
    }
    async fn add_user_with_keys(&self, _: &str, _: &str, _: &str) -> Result<IamUser, String> {
        unimplemented!()
    }
}

/// A revocation whose caller gives up while the write is in flight must still take effect.
#[tokio::test]
async fn revocation_is_enforced_when_caller_is_dropped_mid_write() {
    let (inner, cache) = key_stores();
    assert!(
        cache
            .lookup_by_access_key(KNOWN_KEY)
            .await
            .unwrap()
            .is_some()
    );

    let revoke = cache.delete_access_key(REVOKING_USER, KNOWN_KEY);
    assert!(
        tokio::time::timeout(Duration::from_millis(5), revoke)
            .await
            .is_err()
    );
    inner.write_gate.add_permits(1);

    let denied = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if cache
                .lookup_by_access_key(KNOWN_KEY)
                .await
                .unwrap()
                .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(denied.is_ok(), "revoked key was still accepted");
}

/// Repeated misses for one unknown key must not each reach the database.
#[tokio::test]
async fn unknown_key_is_looked_up_once() {
    let (inner, cache) = key_stores();
    for _ in 0..10 {
        assert!(
            cache
                .lookup_by_access_key(UNKNOWN_KEY)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(inner.lookups.load(Ordering::SeqCst), 1);
}

/// Concurrent misses for one unknown key share a single load.
#[tokio::test]
async fn concurrent_unknown_key_lookups_share_one_load() {
    let (inner, cache) = key_stores();
    let handles: Vec<_> = (0..64)
        .map(|_| {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move { cache.lookup_by_access_key(UNKNOWN_KEY).await })
        })
        .collect();
    for handle in handles {
        assert!(handle.await.unwrap().unwrap().is_none());
    }
    assert_eq!(inner.lookups.load(Ordering::SeqCst), 1);
}

/// A key created after a miss must be found on the very next lookup.
#[tokio::test]
async fn created_key_is_usable_on_the_next_lookup() {
    let (_inner, cache) = key_stores();
    assert!(cache.lookup_by_access_key(NEW_KEY).await.unwrap().is_none());
    cache.create_access_key(REVOKING_USER).await.unwrap();
    assert!(cache.lookup_by_access_key(NEW_KEY).await.unwrap().is_some());
}

/// Random unknown keys must neither grow the cache without bound nor push out known keys.
#[tokio::test]
async fn unknown_key_flood_is_bounded_and_spares_known_keys() {
    let (inner, cache) = key_stores();
    assert!(
        cache
            .lookup_by_access_key(KNOWN_KEY)
            .await
            .unwrap()
            .is_some()
    );
    // Concurrent, so the first key is still within its TTL when the flood ends.
    let first_flood_key = "AKFLOOD00000000000000";
    cache.lookup_by_access_key(first_flood_key).await.unwrap();
    let flood: Vec<_> = (1..100)
        .map(|index| {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .lookup_by_access_key(&format!("AKFLOOD{index:014}"))
                    .await
            })
        })
        .collect();
    for lookup in flood {
        assert!(lookup.await.unwrap().unwrap().is_none());
    }
    let before_known = inner.lookups.load(Ordering::SeqCst);
    assert!(
        cache
            .lookup_by_access_key(KNOWN_KEY)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(inner.lookups.load(Ordering::SeqCst), before_known);

    let before_first = inner.lookups.load(Ordering::SeqCst);
    assert!(
        cache
            .lookup_by_access_key(first_flood_key)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(inner.lookups.load(Ordering::SeqCst), before_first + 1);
}

/// A miss recorded while a key was inactive must not outlive its reactivation.
#[tokio::test]
async fn reactivated_key_is_usable_on_the_next_lookup() {
    let (_inner, cache) = key_stores();
    for (status, usable) in [(KeyStatus::Inactive, false), (KeyStatus::Active, true)] {
        cache
            .update_access_key_status(REVOKING_USER, KNOWN_KEY, status)
            .await
            .unwrap();
        let found = cache.lookup_by_access_key(KNOWN_KEY).await.unwrap();
        assert_eq!(found.is_some(), usable);
    }
}

/// The id comes from an unauthenticated header, so a huge one must not be kept in memory.
#[tokio::test]
async fn oversized_unknown_key_is_not_remembered() {
    let (inner, cache) = key_stores();
    let oversized_key = "A".repeat(129);
    for _ in 0..2 {
        assert!(
            cache
                .lookup_by_access_key(&oversized_key)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(inner.lookups.load(Ordering::SeqCst), 2);
}

/// A key id re-created with another secret must stop accepting signatures made with the old one.
#[test]
fn signing_key_follows_the_secret() {
    let signing_keys = SigningKeyCache::new(None, 10);
    let derive =
        |secret: &str| signing_keys.get_or_derive(KNOWN_KEY, "20261230", "us-east-1", secret);
    let old_secret = uuid::Uuid::new_v4().to_string();
    let new_secret = uuid::Uuid::new_v4().to_string();
    let old = derive(&old_secret);
    assert_eq!(derive(&old_secret), old);
    assert_ne!(derive(&new_secret), old);
}
