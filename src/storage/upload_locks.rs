use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Locks keyed by multipart upload id. UploadPart takes one shared, while Complete and Abort take
/// one exclusive, so a part's file and row are never seen apart by them. Each upload has its own
/// lock, so a slow Complete never delays other uploads.
#[derive(Default)]
pub(super) struct UploadLocks {
    /// Holds an entry only while some guard holds or waits for that upload's lock.
    locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
}

impl UploadLocks {
    /// Shared guard for one upload; shared holders never wait on each other.
    pub(super) async fn read(self: &Arc<Self>, upload_id: &str) -> UploadGuard {
        let mut guard = UploadGuard::new(Arc::clone(self), upload_id);
        guard.held = Some(Held::Shared(Arc::clone(&guard.lock).read_owned().await));
        guard
    }

    /// Exclusive guard for one upload.
    pub(super) async fn write(self: &Arc<Self>, upload_id: &str) -> UploadGuard {
        let mut guard = UploadGuard::new(Arc::clone(self), upload_id);
        guard.held = Some(Held::Exclusive(Arc::clone(&guard.lock).write_owned().await));
        guard
    }

    /// Number of uploads that currently have a table entry.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks.lock().unwrap().len()
    }
}

/// The lock a guard holds, kept as an owned guard so it can be held across awaits. The guards are
/// only held for their drop, so their fields are never read.
#[allow(dead_code)]
enum Held {
    Shared(OwnedRwLockReadGuard<()>),
    Exclusive(OwnedRwLockWriteGuard<()>),
}

/// Holds one upload's lock. Dropping it releases the lock and removes the upload's table entry
/// once no other guard or waiter still refers to it.
pub(super) struct UploadGuard {
    table: Arc<UploadLocks>,
    upload_id: String,
    lock: Arc<RwLock<()>>,
    /// Empty only while the guard waits for the lock, so a cancelled wait still cleans up.
    held: Option<Held>,
}

impl UploadGuard {
    /// Registers the upload's entry without taking the lock, so the entry exists while waiting.
    fn new(table: Arc<UploadLocks>, upload_id: &str) -> Self {
        let lock = {
            let mut locks = table.locks.lock().unwrap();
            Arc::clone(locks.entry(upload_id.to_string()).or_default())
        };
        Self {
            table,
            upload_id: upload_id.to_string(),
            lock,
            held: None,
        }
    }
}

impl Drop for UploadGuard {
    /// Releases the lock first, then removes the entry. The count is 2 when only the table and
    /// this guard hold it. Clones are only made under the table mutex, so the check cannot race.
    fn drop(&mut self) {
        self.held = None;
        let mut locks = self.table.locks.lock().unwrap();
        if Arc::strong_count(&self.lock) == 2 {
            locks.remove(&self.upload_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::UploadLocks;

    #[tokio::test]
    async fn different_uploads_do_not_block_each_other() {
        let locks = Arc::new(UploadLocks::default());
        let _first = locks.write("upload-a").await;

        let second =
            tokio::time::timeout(Duration::from_millis(200), locks.write("upload-b")).await;

        assert!(second.is_ok());
    }

    #[tokio::test]
    async fn exclusive_waits_for_shared_holder_of_same_upload() {
        let locks = Arc::new(UploadLocks::default());
        let _shared = locks.read("upload-a").await;

        let exclusive =
            tokio::time::timeout(Duration::from_millis(200), locks.write("upload-a")).await;

        assert!(exclusive.is_err());
    }

    #[tokio::test]
    async fn table_is_empty_once_guards_are_released() {
        let locks = Arc::new(UploadLocks::default());
        {
            let _first = locks.read("upload-a").await;
            let _second = locks.read("upload-a").await;
            let _other = locks.write("upload-b").await;
            assert_eq!(locks.len(), 2);
        }

        assert_eq!(locks.len(), 0);
    }

    #[tokio::test]
    async fn cancelled_wait_leaves_no_entry() {
        let locks = Arc::new(UploadLocks::default());
        let _shared = locks.read("upload-a").await;

        let _ = tokio::time::timeout(Duration::from_millis(50), locks.write("upload-a")).await;
        drop(_shared);

        assert_eq!(locks.len(), 0);
    }
}
