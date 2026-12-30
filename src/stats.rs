use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use diesel::sql_query;
use diesel::sql_types::{BigInt, Text};
use diesel_async::RunQueryDsl;

use crate::db::DbPool;

#[derive(Debug, Clone, serde::Serialize, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct BucketStat {
    #[diesel(sql_type = Text)]
    pub name: String,
    #[diesel(sql_type = BigInt)]
    pub object_count: i64,
    #[diesel(sql_type = BigInt)]
    pub size_bytes: i64,
    /// Bytes on disk after compression.
    #[diesel(sql_type = BigInt)]
    pub stored_bytes: i64,
}

/// One refresh worth of stats, kept in query order with an index for name lookups.
#[derive(Default)]
struct BucketStatsSnapshot {
    /// Stats in the order the SQL query returned them, so `get_all` keeps its output order.
    ordered: Vec<BucketStat>,
    /// Position of each bucket in `ordered`; avoids a linear scan per `get`.
    position_by_name: HashMap<String, usize>,
}

pub struct BucketStatsCache {
    snapshot: RwLock<BucketStatsSnapshot>,
}

impl BucketStatsCache {
    /// Create the cache and spawn the hourly background refresh task.
    pub fn new(db_pool: Arc<DbPool>) -> Arc<Self> {
        let cache = Arc::new(Self {
            snapshot: RwLock::new(BucketStatsSnapshot::default()),
        });
        let cache2 = Arc::clone(&cache);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(3600));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let t = std::time::Instant::now();
                match fetch_bucket_stats(&db_pool).await {
                    Ok(stats) => {
                        let elapsed = t.elapsed();
                        tracing::debug!(
                            "bucket stats refreshed: {} bucket(s) in {:.1}ms",
                            stats.len(),
                            elapsed.as_secs_f64() * 1000.0,
                        );
                        let position_by_name = stats
                            .iter()
                            .enumerate()
                            .map(|(position, stat)| (stat.name.clone(), position))
                            .collect();
                        *cache2.snapshot.write().unwrap() = BucketStatsSnapshot {
                            ordered: stats,
                            position_by_name,
                        };
                    }
                    Err(e) => {
                        tracing::warn!("bucket stats refresh failed: {}", e);
                    }
                }
            }
        });
        cache
    }

    /// Return a snapshot of all bucket stats in query order (cheap clone behind a read lock).
    pub fn get_all(&self) -> Vec<BucketStat> {
        self.snapshot.read().unwrap().ordered.clone()
    }

    /// Look up stats for a single bucket by name in constant time.
    pub fn get(&self, bucket: &str) -> Option<BucketStat> {
        let snapshot = self.snapshot.read().unwrap();
        snapshot
            .position_by_name
            .get(bucket)
            .map(|&position| snapshot.ordered[position].clone())
    }
}

async fn fetch_bucket_stats(pool: &DbPool) -> anyhow::Result<Vec<BucketStat>> {
    let mut conn = pool.get().await?;
    Ok(sql_query(
        "SELECT b.name, \
         COUNT(o.id)::bigint AS object_count, \
         COALESCE(SUM(o.size), 0)::bigint AS size_bytes, \
         COALESCE(SUM(COALESCE(o.compressed_size, o.size)), 0)::bigint AS stored_bytes \
         FROM buckets b \
         LEFT JOIN objects o \
             ON o.bucket_id = b.id \
             AND o.is_delete_marker = false \
             AND o.is_folder_marker = false \
         GROUP BY b.name \
         ORDER BY b.name",
    )
    .load(&mut conn)
    .await?)
}
