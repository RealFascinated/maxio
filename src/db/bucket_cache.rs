use std::sync::Arc;

use uuid::Uuid;

use crate::cache::MetricsLruCache;
use crate::iam::Acl;
use crate::metrics::{MetricsRegistry, cache_name};
use crate::storage::compression::Compression;
use crate::storage::{CorsRule, VersioningState};

/// Cached bucket metadata for hot paths (PutObject, auth, bucket id resolution, CORS).
#[derive(Debug, Clone)]
pub struct CachedBucketEntry {
    pub id: Uuid,
    pub versioning: bool,
    pub versioning_suspended: bool,
    pub compression: Compression,
    pub owner_id: String,
    pub owner_display_name: String,
    pub policy: Option<String>,
    pub acl: Option<Acl>,
    pub cors_rules: Vec<CorsRule>,
    pub cors_loaded: bool,
}

impl CachedBucketEntry {
    /// The bucket's versioning state. Suspension is stored apart from `versioning` so a suspended
    /// bucket can still be told from one that was never versioned.
    pub fn versioning_state(&self) -> VersioningState {
        if self.versioning {
            VersioningState::Enabled
        } else if self.versioning_suspended {
            VersioningState::Suspended
        } else {
            VersioningState::Unversioned
        }
    }
}

/// In-memory bucket → metadata cache to avoid repeated Postgres lookups.
pub struct BucketCache {
    map: MetricsLruCache<String, CachedBucketEntry>,
}

impl BucketCache {
    pub fn new(metrics: Option<Arc<MetricsRegistry>>, max_entries: usize) -> Self {
        Self {
            map: MetricsLruCache::new(metrics, cache_name::BUCKET, max_entries),
        }
    }

    pub fn get(&self, name: &str) -> Option<CachedBucketEntry> {
        self.map.get(name)
    }

    pub fn record_miss(&self) {
        self.map.record_miss();
    }

    pub fn insert(&self, name: impl Into<String>, entry: CachedBucketEntry) {
        self.map.insert(name.into(), entry);
    }

    pub fn remove(&self, name: &str) {
        self.map.remove(name);
    }

    pub fn set_versioning_state(&self, name: &str, enabled: bool, suspended: bool) {
        self.map.get_mut(name, |entry| {
            entry.versioning = enabled;
            entry.versioning_suspended = suspended;
        });
    }

    pub fn set_compression(&self, name: &str, compression: Compression) {
        self.map
            .get_mut(name, |entry| entry.compression = compression);
    }

    pub fn set_policy(&self, name: &str, policy: Option<String>) {
        self.map.get_mut(name, |entry| entry.policy = policy);
    }

    pub fn set_acl(&self, name: &str, acl: Option<Acl>) {
        self.map.get_mut(name, |entry| entry.acl = acl);
    }

    pub fn set_cors(&self, name: &str, rules: Vec<CorsRule>) {
        self.map.get_mut(name, |entry| {
            entry.cors_rules = rules;
            entry.cors_loaded = true;
        });
    }
}
