use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, WeakShared};

use crate::auth::signing_key_cache::SigningKeyCache;
use crate::cache::MetricsLruCache;
use crate::iam::iam_store::IamStore;
use crate::iam::policy::PolicyDocument;
use crate::iam::types::*;
use crate::metrics::{MetricsRegistry, cache_name};
use crate::storage::StorageError;

/// Upper bound on one shared load, so a hung query cannot hold every later request for its key.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a server keeps users and their policies cached, so also the longest an access change
/// made by another process takes to apply.
pub const IAM_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// How long an unknown access key stays cached as missing. Short, so a flood of bad keys
/// costs one query per key per window; creating a key clears the cache at once.
const UNKNOWN_KEY_TTL: Duration = Duration::from_secs(5);

/// Longer unknown keys are not remembered: the id comes from an unauthenticated header, so its
/// length would otherwise decide how much memory the cache holds.
const MAX_UNKNOWN_KEY_LENGTH: usize = 128;

type KeyValue = (Arc<IamUser>, AccessKey);
type Policies = Arc<Vec<PolicyDocument>>;
type Loaded<T> = Result<Option<T>, Arc<StorageError>>;
type Load<T> = Shared<BoxFuture<'static, Loaded<T>>>;
type WeakLoad<T> = WeakShared<BoxFuture<'static, Loaded<T>>>;

/// TTL cache in which concurrent misses for one key share a single load.
struct CoalescingCache<T> {
    entries: MetricsLruCache<String, (T, Instant)>,
    /// Loads in progress, tagged with the generation they started in. Only the waiting
    /// callers own a load, so it is cancelled once all of them have gone.
    loads: Mutex<HashMap<String, (u64, WeakLoad<T>)>>,
}

impl<T: Clone> CoalescingCache<T> {
    fn new(metrics: Option<Arc<MetricsRegistry>>, name: &'static str, max_entries: usize) -> Self {
        Self {
            entries: MetricsLruCache::new(metrics, name, max_entries),
            loads: Mutex::new(HashMap::new()),
        }
    }

    fn cached(&self, key: &str) -> Option<T> {
        self.entries
            .get_if(key, |(_, expires_at)| *expires_at > Instant::now())
            .map(|(value, _)| value)
    }
}

/// Removes a finished or abandoned load so the next miss starts a new one.
struct FinishLoad<T: Clone + 'static> {
    state: Arc<CacheState>,
    cache: fn(&CacheState) -> &CoalescingCache<T>,
    key: String,
    generation: u64,
}

impl<T: Clone + 'static> Drop for FinishLoad<T> {
    fn drop(&mut self) {
        let mut loads = lock(&(self.cache)(&self.state).loads);
        if loads
            .get(&self.key)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            loads.remove(&self.key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn load_failed(reason: impl ToString) -> StorageError {
    StorageError::Io(std::io::Error::other(reason.to_string()))
}

struct CacheState {
    inner: Arc<dyn IamStore>,
    ttl: Duration,
    /// Bumped by every invalidation. A load started in an older generation is neither cached
    /// nor joined, so it cannot bring back a revoked key or policy.
    generation: Mutex<u64>,
    keys: CoalescingCache<KeyValue>,
    /// Access keys that were looked up and found missing. Bounded separately so a flood of
    /// random keys cannot evict known ones.
    unknown_keys: MetricsLruCache<String, Instant>,
    users: CoalescingCache<Arc<IamUser>>,
    policies: CoalescingCache<Policies>,
}

impl CacheState {
    /// Returns the cached value for `key`, or joins (else starts) the load for it. Whichever
    /// callers are still waiting drive the load, so one going away does not stop it.
    /// Errors are handed to the waiting callers but never cached. `Ok(None)` is passed to
    /// `publish` so the caller can decide whether a miss is worth remembering. `publish` also gets
    /// the time the load started, so a slow query cannot stretch how long its result is trusted.
    async fn load<T: Clone + Send + Sync + 'static>(
        self: &Arc<Self>,
        cache: fn(&Self) -> &CoalescingCache<T>,
        publish: fn(&Self, String, Option<T>, Instant),
        key: &str,
        fetch: impl Future<Output = Result<Option<T>, StorageError>> + Send + 'static,
    ) -> Result<Option<T>, StorageError> {
        if let Some(value) = cache(self).cached(key) {
            return Ok(Some(value));
        }
        cache(self).entries.record_miss();

        let load = {
            let mut loads = lock(&cache(self).loads);
            let generation = *lock(&self.generation);
            let joinable = loads
                .get(key)
                .filter(|(started_in, _)| *started_in == generation)
                .and_then(|(_, load)| load.upgrade());
            match joinable {
                Some(load) => load,
                None => {
                    // A load may have finished between the check above and taking the lock.
                    if let Some(value) = cache(self).cached(key) {
                        return Ok(Some(value));
                    }
                    let finish = FinishLoad {
                        state: Arc::clone(self),
                        cache,
                        key: key.to_string(),
                        generation,
                    };
                    let started_at = Instant::now();
                    let load: Load<T> = async move {
                        let result = tokio::time::timeout(LOAD_TIMEOUT, fetch)
                            .await
                            .unwrap_or_else(|elapsed| Err(load_failed(elapsed)));
                        if let Ok(value) = &result {
                            let current = lock(&finish.state.generation);
                            if *current == finish.generation {
                                publish(
                                    &finish.state,
                                    finish.key.clone(),
                                    value.clone(),
                                    started_at,
                                );
                            }
                        }
                        result.map_err(Arc::new)
                    }
                    .boxed()
                    .shared();
                    if let Some(handle) = load.downgrade() {
                        loads.insert(key.to_string(), (generation, handle));
                    }
                    load
                }
            }
        };
        load.await.map_err(load_failed)
    }

    async fn user(self: &Arc<Self>, username: &str) -> Result<Option<Arc<IamUser>>, StorageError> {
        let state = Arc::clone(self);
        let owned_username = username.to_string();
        self.load(
            |state| &state.users,
            |state, username, user, started_at| {
                if let Some(user) = user {
                    state
                        .users
                        .entries
                        .insert(username, (user, started_at + state.ttl));
                }
            },
            username,
            async move { Ok(state.inner.get_user(&owned_username).await?.map(Arc::new)) },
        )
        .await
    }

    /// Applies `evict` and stops loads already in flight from being cached or joined.
    fn invalidate(&self, evict: impl FnOnce(&Self)) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        evict(self);
    }
}

/// What a mutation invalidates. Applied by `EvictOnDrop` once the write has returned.
enum Eviction {
    AccessKey(String),
    UserPolicies(String),
    /// Deletions that cascade to entries this cache cannot enumerate.
    AllEntries,
    /// Creations: the new key is unknown to the cache, so every recorded miss is dropped.
    UnknownKeys,
}

impl Eviction {
    fn apply(&self, state: &CacheState, signing_keys: &SigningKeyCache) {
        match self {
            Self::AccessKey(access_key_id) => {
                state.invalidate(|state| {
                    state.keys.entries.remove(access_key_id);
                    state.unknown_keys.remove(access_key_id);
                });
                signing_keys.evict(access_key_id);
            }
            Self::UserPolicies(username) => state.invalidate(|state| {
                state.policies.entries.remove(username);
                state.users.entries.remove(username);
            }),
            Self::AllEntries => state.invalidate(|state| {
                state.keys.entries.remove_where(|_| true);
                state.unknown_keys.remove_where(|_| true);
                state.users.entries.remove_where(|_| true);
                state.policies.entries.remove_where(|_| true);
            }),
            Self::UnknownKeys => state.invalidate(|state| {
                state.unknown_keys.remove_where(|_| true);
            }),
        }
    }
}

/// Applies an `Eviction` on drop, so a mutation cannot skip it by panicking or by being
/// cancelled at runtime shutdown.
struct EvictOnDrop {
    state: Arc<CacheState>,
    signing_keys: Arc<SigningKeyCache>,
    eviction: Eviction,
}

impl Drop for EvictOnDrop {
    fn drop(&mut self) {
        self.eviction.apply(&self.state, &self.signing_keys);
    }
}

/// Caches `lookup_by_access_key`, `get_user`, and `effective_policies` results with a
/// configurable TTL to avoid Postgres round-trips on every authenticated S3 request.
/// Concurrent misses for one access key or user share a single load, and unknown access keys
/// are remembered as missing for `UNKNOWN_KEY_TTL`.
///
/// Every mutation that can take access away invalidates the affected entries once its write
/// has returned, including loads still in flight. The mutation runs on its own task, so this
/// still happens when the caller's future is dropped (for example when a client disconnects).
///
/// Key eviction also clears the companion `SigningKeyCache` so that a deactivated
/// or deleted key stops working within one TTL window.
pub struct CachingIamStore {
    state: Arc<CacheState>,
    signing_keys: Arc<SigningKeyCache>,
}

impl CachingIamStore {
    pub fn new(
        inner: Arc<dyn IamStore>,
        ttl: Duration,
        signing_keys: Arc<SigningKeyCache>,
        metrics: Option<Arc<MetricsRegistry>>,
        max_entries: usize,
    ) -> Self {
        Self {
            state: Arc::new(CacheState {
                inner,
                ttl,
                generation: Mutex::new(0),
                keys: CoalescingCache::new(
                    metrics.clone(),
                    cache_name::IAM_ACCESS_KEY,
                    max_entries,
                ),
                unknown_keys: MetricsLruCache::new(None, cache_name::IAM_ACCESS_KEY, max_entries),
                users: CoalescingCache::new(metrics.clone(), cache_name::IAM_USER, max_entries),
                policies: CoalescingCache::new(metrics, cache_name::IAM_POLICIES, max_entries),
            }),
            signing_keys,
        }
    }

    /// Runs `operation` on its own task and returns its result. The task applies `eviction`
    /// after the write, so the eviction runs even if the caller's future is dropped mid-write.
    async fn mutate<R, Fut>(
        &self,
        eviction: Eviction,
        operation: impl FnOnce(Arc<dyn IamStore>) -> Fut,
    ) -> Result<R, String>
    where
        R: Send + 'static,
        Fut: Future<Output = Result<R, String>> + Send + 'static,
    {
        let guard = EvictOnDrop {
            state: Arc::clone(&self.state),
            signing_keys: Arc::clone(&self.signing_keys),
            eviction,
        };
        let write = operation(Arc::clone(&self.state.inner));
        match tokio::spawn(async move {
            let _guard = guard;
            write.await
        })
        .await
        {
            Ok(result) => result,
            Err(join_error) => {
                tracing::error!(error = %join_error, "IAM change did not finish");
                Err("internal error".to_string())
            }
        }
    }
}

#[async_trait]
impl IamStore for CachingIamStore {
    async fn lookup_by_access_key(
        &self,
        access_key_id: &str,
    ) -> Result<Option<(IamUser, AccessKey)>, StorageError> {
        if self
            .state
            .unknown_keys
            .get_if(access_key_id, |expires_at| *expires_at > Instant::now())
            .is_some()
        {
            return Ok(None);
        }
        let inner = Arc::clone(&self.state.inner);
        let owned_id = access_key_id.to_string();
        let loaded = self
            .state
            .load(
                |state| &state.keys,
                |state, access_key_id, loaded, started_at| match loaded {
                    Some((user, key)) => {
                        let expires_at = started_at + state.ttl;
                        state
                            .users
                            .entries
                            .insert(user.username.clone(), (Arc::clone(&user), expires_at));
                        state
                            .keys
                            .entries
                            .insert(access_key_id, ((user, key), expires_at));
                    }
                    None if access_key_id.len() <= MAX_UNKNOWN_KEY_LENGTH => state
                        .unknown_keys
                        .insert(access_key_id, started_at + UNKNOWN_KEY_TTL),
                    None => {}
                },
                access_key_id,
                async move {
                    Ok(inner
                        .lookup_by_access_key(&owned_id)
                        .await?
                        .map(|(user, key)| (Arc::new(user), key)))
                },
            )
            .await?;
        Ok(loaded.map(|(user, key)| (Arc::unwrap_or_clone(user), key)))
    }

    async fn lookup_by_credentials(
        &self,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<Option<IamUser>, StorageError> {
        self.state
            .inner
            .lookup_by_credentials(access_key_id, secret_access_key)
            .await
    }

    async fn get_user(&self, username: &str) -> Result<Option<IamUser>, StorageError> {
        Ok(self.state.user(username).await?.map(Arc::unwrap_or_clone))
    }

    async fn list_users(&self) -> Result<Vec<IamUser>, StorageError> {
        self.state.inner.list_users().await
    }

    /// Only `user.username` is read. The load fetches the user from the inner store rather than
    /// the user cache, because a cached user can be up to one TTL old and an external change
    /// (such as the `maxio` CLI writing to Postgres) does not invalidate it.
    async fn effective_policies(&self, user: &IamUser) -> Result<Policies, StorageError> {
        let state = Arc::clone(&self.state);
        let username = user.username.clone();
        let loaded = self
            .state
            .load(
                |state| &state.policies,
                |state, username, policies, started_at| {
                    if let Some(policies) = policies {
                        state
                            .policies
                            .entries
                            .insert(username, (policies, started_at + state.ttl));
                    }
                },
                &user.username,
                async move {
                    let Some(user) = state.inner.get_user(&username).await? else {
                        return Ok(None);
                    };
                    state.inner.effective_policies(&user).await.map(Some)
                },
            )
            .await?;
        Ok(loaded.unwrap_or_default())
    }

    async fn get_managed_policy(&self, name: &str) -> Result<Option<ManagedPolicy>, StorageError> {
        self.state.inner.get_managed_policy(name).await
    }

    async fn list_managed_policies(&self) -> Result<Vec<ManagedPolicy>, StorageError> {
        self.state.inner.list_managed_policies().await
    }

    async fn create_user(&self, username: &str) -> Result<IamUser, String> {
        self.state.inner.create_user(username).await
    }

    async fn delete_user(&self, username: &str) -> Result<(), String> {
        let username = username.to_string();
        self.mutate(Eviction::AllEntries, move |inner| async move {
            inner.delete_user(&username).await
        })
        .await
    }

    async fn create_access_key(&self, username: &str) -> Result<AccessKey, String> {
        let username = username.to_string();
        self.mutate(Eviction::UnknownKeys, move |inner| async move {
            inner.create_access_key(&username).await
        })
        .await
    }

    async fn delete_access_key(&self, username: &str, access_key_id: &str) -> Result<(), String> {
        let username = username.to_string();
        let access_key_id = access_key_id.to_string();
        self.mutate(
            Eviction::AccessKey(access_key_id.clone()),
            move |inner| async move { inner.delete_access_key(&username, &access_key_id).await },
        )
        .await
    }

    async fn update_access_key_status(
        &self,
        username: &str,
        access_key_id: &str,
        status: KeyStatus,
    ) -> Result<(), String> {
        let username = username.to_string();
        let access_key_id = access_key_id.to_string();
        self.mutate(
            Eviction::AccessKey(access_key_id.clone()),
            move |inner| async move {
                inner
                    .update_access_key_status(&username, &access_key_id, status)
                    .await
            },
        )
        .await
    }

    async fn put_user_policy(
        &self,
        username: &str,
        policy_name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<(), String> {
        let username = username.to_string();
        let policy_name = policy_name.to_string();
        self.mutate(
            Eviction::UserPolicies(username.clone()),
            move |inner| async move {
                inner
                    .put_user_policy(&username, &policy_name, document)
                    .await
            },
        )
        .await
    }

    async fn delete_user_policy(&self, username: &str, policy_name: &str) -> Result<(), String> {
        let username = username.to_string();
        let policy_name = policy_name.to_string();
        self.mutate(
            Eviction::UserPolicies(username.clone()),
            move |inner| async move { inner.delete_user_policy(&username, &policy_name).await },
        )
        .await
    }

    async fn attach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String> {
        let username = username.to_string();
        let policy_arn = policy_arn.to_string();
        self.mutate(
            Eviction::UserPolicies(username.clone()),
            move |inner| async move { inner.attach_user_policy(&username, &policy_arn).await },
        )
        .await
    }

    async fn detach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String> {
        let username = username.to_string();
        let policy_arn = policy_arn.to_string();
        self.mutate(
            Eviction::UserPolicies(username.clone()),
            move |inner| async move { inner.detach_user_policy(&username, &policy_arn).await },
        )
        .await
    }

    async fn create_managed_policy(
        &self,
        name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<ManagedPolicy, String> {
        self.state.inner.create_managed_policy(name, document).await
    }

    async fn delete_managed_policy(&self, name: &str) -> Result<(), String> {
        let name = name.to_string();
        self.mutate(Eviction::AllEntries, move |inner| async move {
            inner.delete_managed_policy(&name).await
        })
        .await
    }

    async fn add_user_with_keys(
        &self,
        username: &str,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<IamUser, String> {
        let username = username.to_string();
        let access_key_id = access_key_id.to_string();
        let secret_access_key = secret_access_key.to_string();
        self.mutate(Eviction::UnknownKeys, move |inner| async move {
            inner
                .add_user_with_keys(&username, &access_key_id, &secret_access_key)
                .await
        })
        .await
    }
}
