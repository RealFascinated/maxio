use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use crate::storage::blob::TempSweepScope;
use crate::storage::{Storage, StorageError};

use super::{Job, JobContext, JobHandler, JobOutcome};

/// Stale multipart uploads are aborted after this long.
const STALE_UPLOAD_AGE_DAYS: i64 = 7;

/// Aborts stale multipart uploads and removes temp files left by crashed writes. The first run
/// after startup also sweeps bucket roots for leftovers of older versions.
pub struct HousekeepingJob {
    pub storage: Arc<dyn Storage>,
    /// Set until the first run. The schedule's immediate first tick makes that run the startup one.
    pub startup_pending: AtomicBool,
}

#[async_trait]
impl JobHandler for HousekeepingJob {
    fn initial_detail(&self) -> serde_json::Value {
        serde_json::json!({"uploadsRemoved": 0, "tempFilesRemoved": 0})
    }

    async fn run(&self, job: &mut Job, _ctx: &JobContext) -> Result<JobOutcome, StorageError> {
        let (uploads, temp_files) = self
            .storage
            .housekeeping_sweep(
                chrono::Duration::days(STALE_UPLOAD_AGE_DAYS),
                if self.startup_pending.swap(false, Ordering::AcqRel) {
                    TempSweepScope::BucketRootsAndUploads
                } else {
                    TempSweepScope::UploadsOnly
                },
            )
            .await;
        job.processed = (uploads + temp_files) as i64;
        job.detail = serde_json::json!({"uploadsRemoved": uploads, "tempFilesRemoved": temp_files});
        Ok(JobOutcome::Completed)
    }
}
