use std::sync::Arc;

use crate::cache::MetricsLruCache;
use crate::metrics::{MetricsRegistry, cache_name};

/// What a signing key was derived from, and the key itself.
#[derive(Clone)]
struct CacheEntry {
    date: String,
    region: String,
    secret_key: String,
    derived: Vec<u8>,
}

/// Per-access-key signing key cache. The signing key derived from
/// (secret_key, date, region) only changes once per day, so caching it
/// eliminates 4 sequential HMAC-SHA256 operations on every authenticated request.
pub struct SigningKeyCache {
    entries: MetricsLruCache<String, CacheEntry>,
}

impl SigningKeyCache {
    pub fn new(metrics: Option<Arc<MetricsRegistry>>, max_entries: usize) -> Self {
        Self {
            entries: MetricsLruCache::new(metrics, cache_name::SIGNING_KEY, max_entries),
        }
    }

    /// Returns the cached signing key when date, region and secret match; otherwise
    /// derives it, stores it, and returns it. Comparing the secret stops a key id that was
    /// re-created with a new secret from still accepting the old one.
    pub fn get_or_derive(
        &self,
        access_key_id: &str,
        date: &str,
        region: &str,
        secret_key: &str,
    ) -> Vec<u8> {
        let key = access_key_id.to_string();
        if let Some(entry) = self.entries.lookup(&key) {
            if entry.date == date && entry.region == region && entry.secret_key == secret_key {
                self.entries.record_hit();
                return entry.derived;
            }
        }
        self.entries.record_miss();
        let derived = super::signature_v4::derive_signing_key(secret_key, date, region);
        self.entries.insert(
            key,
            CacheEntry {
                date: date.to_string(),
                region: region.to_string(),
                secret_key: secret_key.to_string(),
                derived: derived.clone(),
            },
        );
        derived
    }

    /// Removes the entry for an access key (call on key deletion/deactivation).
    pub fn evict(&self, access_key_id: &str) {
        self.entries.remove(access_key_id);
    }
}
