use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::api::console::{LoginRateLimiter, RevokedSessions};
use crate::auth::signing_key_cache::SigningKeyCache;
use crate::config::{Config, MemoryCacheLimits, PoolSettings};
use crate::db;
use crate::iam::{CachingIamStore, IamStore, PgIamStore};
use crate::jobs::{
    CompressBucketJob, HousekeepingJob, JobHandler, JobKind, JobManager, LifecycleJob,
    OrphanMetaRepairJob,
};
use crate::metrics::MetricsRegistry;
use crate::server::AppState;
use crate::stats::BucketStatsCache;
use crate::storage::blob::BlobStorage;
use crate::storage::cache::{CacheLayer, MetadataPayloadRows};
use crate::storage::{MetadataStore, ObjectStorage, PgMetadataStore, Storage};

pub async fn build_app_state(config: Config) -> anyhow::Result<AppState> {
    tokio::fs::create_dir_all(&config.data_dir).await?;

    db::run_migrations(&config.database_url).await?;
    let pool = Arc::new(db::create_pool(&config.database_url, PoolSettings::from(&config)).await?);

    let metrics = Arc::new(MetricsRegistry::new()?);
    let cache_limits = MemoryCacheLimits::from(&config);

    let meta: Arc<dyn MetadataStore> = Arc::new(
        PgMetadataStore::new(pool.clone(), cache_limits).with_metrics(Arc::clone(&metrics)),
    );
    let blobs = BlobStorage::new(&config.data_dir)
        .await?
        .with_metrics(Arc::clone(&metrics));
    let mut cache_handle = None;
    let blobs = if let Some(cache_dir) = &config.cache_dir {
        let data_buckets_dir = blobs.buckets_dir.clone();
        let cache = CacheLayer::new(
            cache_dir,
            data_buckets_dir,
            config.cache_max_size,
            config.cache_writeback,
            Duration::from_secs(config.cache_flush_interval),
        )
        .await?
        .with_metrics(Arc::clone(&metrics));
        metrics.init_object_disk_cache(config.cache_max_size);
        let cache = Arc::new(cache);
        cache.set_payload_rows(Arc::new(MetadataPayloadRows::new(Arc::clone(&meta))));
        cache_handle = Some(Arc::clone(&cache));
        cache.clone().spawn_scan_task();
        cache.clone().spawn_gauge_task();
        cache.clone().spawn_eviction_task();
        cache.clone().spawn_index_save_task();
        cache.clone().spawn_flush_task();
        blobs.with_cache(cache)
    } else {
        blobs
    };
    let storage: Arc<dyn Storage> =
        Arc::new(ObjectStorage::new(blobs, Arc::clone(&meta)).with_metrics(Arc::clone(&metrics)));

    crate::storage::provision_default_buckets(storage.as_ref(), &config.default_buckets).await;

    let signing_key_cache = Arc::new(SigningKeyCache::new(
        Some(Arc::clone(&metrics)),
        cache_limits.signing_key_max_entries,
    ));
    let pg_iam = Arc::new(PgIamStore::new(pool.clone()));
    let user_store: Arc<dyn IamStore> = Arc::new(CachingIamStore::new(
        pg_iam,
        crate::iam::IAM_CACHE_TTL,
        Arc::clone(&signing_key_cache),
        Some(Arc::clone(&metrics)),
        cache_limits.iam_max_entries,
    ));
    let stats = BucketStatsCache::new(Arc::clone(&pool));

    crate::metrics::sampler::spawn_sampler(
        Arc::clone(&metrics),
        Arc::clone(&stats),
        Arc::clone(&pool),
    );

    let jobs = build_job_manager(Arc::clone(&storage), meta, pool.clone(), &config);

    Ok(AppState {
        storage,
        config: Arc::new(config),
        login_rate_limiter: Arc::new(LoginRateLimiter::new()),
        revoked_sessions: Arc::new(RevokedSessions::new()),
        user_store,
        db_pool: pool,
        metrics,
        stats,
        jobs,
        cache: cache_handle,
        signing_key_cache,
    })
}

/// Wires one handler per [`JobKind`] to the shared storage and metadata.
pub fn build_job_manager(
    storage: Arc<dyn Storage>,
    meta: Arc<dyn MetadataStore>,
    pool: Arc<db::DbPool>,
    config: &Config,
) -> Arc<JobManager> {
    JobManager::new(
        Arc::clone(&meta),
        HashMap::from([
            (
                JobKind::CompressBucket,
                Arc::new(CompressBucketJob {
                    storage: Arc::clone(&storage),
                    meta: Arc::clone(&meta),
                }) as Arc<dyn JobHandler>,
            ),
            (
                JobKind::Housekeeping,
                Arc::new(HousekeepingJob {
                    storage: Arc::clone(&storage),
                    startup_pending: AtomicBool::new(true),
                }),
            ),
            (
                JobKind::Lifecycle,
                Arc::new(LifecycleJob {
                    storage: Arc::clone(&storage),
                }),
            ),
            (
                JobKind::OrphanMetaRepair,
                Arc::new(OrphanMetaRepairJob {
                    pool,
                    storage: Arc::clone(&storage),
                    data_dir: config.data_dir.clone(),
                    cache_dir: config.cache_dir.clone(),
                }),
            ),
        ]),
    )
}
