use std::sync::Arc;

use async_trait::async_trait;

use crate::db::DbPool;
use crate::storage::blob::BlobStorage;
use crate::storage::orphans;
use crate::storage::{Storage, StorageError};

use super::{Job, JobContext, JobHandler, JobOutcome};

/// Deletes metadata rows whose bytes are missing from the data directory and cache. Repairs go
/// through the shared storage so they take the same key locks as live writes.
pub struct OrphanMetaRepairJob {
    pub pool: Arc<DbPool>,
    pub storage: Arc<dyn Storage>,
    pub data_dir: String,
    pub cache_dir: Option<String>,
}

#[async_trait]
impl JobHandler for OrphanMetaRepairJob {
    fn initial_detail(&self) -> serde_json::Value {
        serde_json::json!({"removed": 0})
    }

    async fn run(&self, job: &mut Job, _ctx: &JobContext) -> Result<JobOutcome, StorageError> {
        let blobs = BlobStorage::new(&self.data_dir)
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        let found =
            orphans::scan_orphaned_meta(Arc::clone(&self.pool), &blobs, self.cache_dir.as_deref())
                .await?;
        job.total = Some(found.len() as i64);
        let removed = self
            .storage
            .repair_orphaned_meta(self.cache_dir.as_deref(), &found)
            .await?;
        job.processed = removed as i64;
        job.detail = serde_json::json!({"removed": removed});
        Ok(JobOutcome::Completed)
    }
}
