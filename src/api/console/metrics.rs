use axum::{
    Json,
    extract::{Query, State},
    response::IntoResponse,
};
use serde::Deserialize;

use crate::metrics::history::HistoryRange;
use crate::server::AppState;

use super::error::ConsoleError;

/// Root-only (registered under the admin routes), so the unfiltered bucket stats are visible.
pub async fn get_metrics_api(State(state): State<AppState>) -> impl IntoResponse {
    let mut snapshot = state.metrics.snapshot();
    let mut stats = state.stats.get_all();
    snapshot.storage_totals = crate::metrics::StorageTotalsSnapshot::from_bucket_stats(&stats);
    stats.sort_by_key(|stat| std::cmp::Reverse(stat.size_bytes));
    snapshot.buckets = stats;
    Json(snapshot)
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    range: Option<String>,
}

/// Root-only (registered under the admin routes): history is server-wide.
pub async fn get_metrics_history_api(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<impl IntoResponse, ConsoleError> {
    let range = query.range.as_deref().unwrap_or("1h");
    let range = HistoryRange::parse(range).ok_or_else(|| {
        ConsoleError::BadRequest("range must be one of 15m, 1h, 6h, 24h, 7d, 30d".to_string())
    })?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    Ok(Json(
        state
            .metrics
            .history()
            .query(&state.db_pool, range, now_ms)
            .await,
    ))
}
