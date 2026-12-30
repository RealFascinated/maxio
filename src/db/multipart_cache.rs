use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cache::MetricsLruCache;
use crate::metrics::{MetricsRegistry, cache_name};
use crate::storage::{MultipartUploadMeta, PartMeta};

#[derive(Debug, Clone)]
struct MultipartSession {
    meta: MultipartUploadMeta,
    /// Every part of the upload, or `None` until they are loaded from the database. A partial set
    /// is never kept, because completing the upload would then report the others as missing.
    parts: Option<BTreeMap<u32, PartMeta>>,
    /// Changes with every part write, so a list read before one is not installed after it.
    revision: u64,
}

/// In-memory multipart upload sessions (upload meta + uploaded parts).
pub struct MultipartCache {
    sessions: MetricsLruCache<String, MultipartSession>,
    next_revision: AtomicU64,
}

impl MultipartCache {
    pub fn new(metrics: Option<Arc<MetricsRegistry>>, max_entries: usize) -> Self {
        Self {
            sessions: MetricsLruCache::new(metrics, cache_name::MULTIPART_SESSION, max_entries),
            next_revision: AtomicU64::new(0),
        }
    }

    fn new_revision(&self) -> u64 {
        self.next_revision.fetch_add(1, Ordering::Relaxed)
    }

    pub fn get_upload(&self, upload_id: &str) -> Option<MultipartUploadMeta> {
        self.sessions
            .get(upload_id)
            .map(|session| session.meta.clone())
    }

    pub fn record_upload_miss(&self) {
        self.sessions.record_miss();
    }

    /// Caches an upload that was just created, so it is known to have no parts.
    pub fn insert_new_upload(&self, meta: MultipartUploadMeta) {
        self.insert_session(meta, Some(BTreeMap::new()));
    }

    /// Caches an upload read from the database. Its parts are loaded on the first listing.
    pub fn insert_existing_upload(&self, meta: MultipartUploadMeta) {
        self.insert_session(meta, None);
    }

    fn insert_session(&self, meta: MultipartUploadMeta, parts: Option<BTreeMap<u32, PartMeta>>) {
        self.sessions.insert(
            meta.upload_id.clone(),
            MultipartSession {
                meta,
                parts,
                revision: self.new_revision(),
            },
        );
    }

    pub fn upsert_part(&self, upload_id: &str, part: PartMeta) {
        let revision = self.new_revision();
        self.sessions.get_mut(upload_id, |session| {
            session.revision = revision;
            if let Some(parts) = &mut session.parts {
                parts.insert(part.part_number, part);
            }
        });
    }

    /// Drops the cached parts so the next listing reloads them. Used after a failed part write,
    /// which may still have committed the row.
    pub fn forget_parts(&self, upload_id: &str) {
        let revision = self.new_revision();
        self.sessions.get_mut(upload_id, |session| {
            session.revision = revision;
            session.parts = None;
        });
    }

    pub fn list_parts(&self, upload_id: &str) -> Option<Vec<PartMeta>> {
        self.sessions
            .get(upload_id)
            .and_then(|session| Some(session.parts?.into_values().collect()))
    }

    pub fn record_parts_miss(&self) {
        self.sessions.record_miss();
    }

    /// The upload's current revision. Read it before loading the parts from the database.
    pub fn revision(&self, upload_id: &str) -> Option<u64> {
        self.sessions.get_mut(upload_id, |session| session.revision)
    }

    /// Caches parts loaded from the database, unless a part changed or the upload went away since
    /// `revision` was read.
    pub fn install_parts(&self, upload_id: &str, revision: Option<u64>, parts: &[PartMeta]) {
        self.sessions.get_mut(upload_id, |session| {
            if Some(session.revision) == revision {
                session.parts = Some(
                    parts
                        .iter()
                        .map(|part| (part.part_number, part.clone()))
                        .collect(),
                );
            }
        });
    }

    pub fn remove(&self, upload_id: &str) {
        self.sessions.remove(upload_id);
    }

    pub fn remove_many(&self, upload_ids: &[String]) {
        for upload_id in upload_ids {
            self.sessions.remove(upload_id);
        }
    }
}
