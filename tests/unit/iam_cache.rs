//! How `CachingIamStore` shares loads between concurrent misses, against a store whose
//! loads can be held open or made to fail.

use async_trait::async_trait;
use maxio::auth::signing_key_cache::SigningKeyCache;
use maxio::iam::policy::PolicyDocument;
use maxio::iam::types::*;
use maxio::iam::{CachingIamStore, IamStore};
use maxio::storage::StorageError;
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
    async fn lookup_by_credentials(&self, _: &str, _: &str) -> Option<IamUser> {
        unimplemented!()
    }
    async fn list_users(&self) -> Vec<IamUser> {
        unimplemented!()
    }
    async fn get_managed_policy(&self, _: &str) -> Option<ManagedPolicy> {
        unimplemented!()
    }
    async fn list_managed_policies(&self) -> Vec<ManagedPolicy> {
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
