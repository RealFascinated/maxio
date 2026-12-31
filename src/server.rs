use axum::Router;
use axum::extract::State;
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, Version, header};
use axum::routing::get;
use axum::routing::post;
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate};

use crate::api::console::{LoginRateLimiter, RevokedSessions, console_router};
use crate::api::cors::cors_middleware;
use crate::api::iam::iam_handler;
use crate::api::router::s3_router;
use crate::auth::middleware::auth_middleware;
use crate::auth::signature_v4;
use crate::auth::signing_key_cache::SigningKeyCache;
use crate::config::Config;
use crate::db::DbPool;
use crate::embedded::ui_handler;
use crate::iam::IamStore;
use crate::jobs::JobManager;
use crate::metrics::MetricsRegistry;
use crate::stats::BucketStatsCache;
use crate::storage::Storage;
use crate::storage::cache::CacheLayer;

#[derive(Clone)]
pub struct AppState {
    pub storage: Arc<dyn Storage>,
    pub config: Arc<Config>,
    pub login_rate_limiter: Arc<LoginRateLimiter>,
    pub revoked_sessions: Arc<RevokedSessions>,
    pub user_store: Arc<dyn IamStore>,
    pub db_pool: Arc<DbPool>,
    pub metrics: Arc<MetricsRegistry>,
    pub stats: Arc<BucketStatsCache>,
    pub jobs: Arc<JobManager>,
    pub cache: Option<Arc<CacheLayer>>,
    pub signing_key_cache: Arc<SigningKeyCache>,
}

pub fn build_router(state: AppState) -> Router {
    let s3_routes = s3_router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            active_s3_clients_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            cors_middleware,
        ));

    let iam_routes: Router<AppState> =
        Router::new()
            .route("/iam", post(iam_handler))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));

    let console_api = console_router(state.clone()).layer(response_compression_layer());
    let ui_routes = Router::new()
        .route("/ui", get(ui_handler))
        .route("/ui/", get(ui_handler))
        .route("/ui/{*path}", get(ui_handler))
        .layer(response_compression_layer());

    Router::new()
        .nest("/api", console_api)
        .merge(iam_routes)
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics_handler))
        .merge(ui_routes)
        .merge(s3_routes)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            http_metrics_middleware,
        ))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .layer(axum::middleware::from_fn(request_id_middleware))
        .with_state(state)
}

/// Binds `address` for `axum::serve` with TCP_NODELAY on the listening socket.
///
/// Without it, Nagle's algorithm holds a response body written after its headers until the
/// client ACKs the headers, and delayed ACKs stall that on kept-alive connections by ~40 ms.
/// If setting the option fails, the listener is still returned, just without the fix.
pub async fn bind_nodelay_listener(address: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(address).await?;
    // Accepted connections inherit the option on Linux.
    if let Err(error) = socket2::SockRef::from(&listener).set_tcp_nodelay(true) {
        tracing::warn!("failed to set TCP_NODELAY on listening socket: {error}");
    }
    Ok(listener)
}

/// Gzip/brotli for the UI and console API only. S3 responses are left alone so clients get
/// exact bytes, and attachment downloads are skipped because object bytes are streamed as-is.
/// Range (206) responses are never compressed by tower-http itself, since they carry Content-Range.
fn response_compression_layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(DefaultPredicate::new().and(not_attachment_response))
}

fn not_attachment_response(
    _status: StatusCode,
    _version: Version,
    headers: &HeaderMap,
    _extensions: &Extensions,
) -> bool {
    !headers.contains_key(header::CONTENT_DISPOSITION)
}

async fn healthz() -> StatusCode {
    StatusCode::OK
}

async fn readyz(State(state): State<AppState>) -> StatusCode {
    if crate::db::health_check(&state.db_pool).await {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn metrics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let token = &state.config.metrics_token;
    if token.is_empty() {
        return (StatusCode::FORBIDDEN, "metrics endpoint is disabled\n").into_response();
    }

    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");

    if !signature_v4::constant_time_eq(provided.as_bytes(), token.as_bytes()) {
        return (StatusCode::UNAUTHORIZED, "invalid metrics token\n").into_response();
    }

    let body = state.metrics.gather_text(&state.stats);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// Counts one in-flight S3 request. Ending it in `Drop` keeps the count right when the client
/// disconnects and the request future is dropped before it completes.
struct ActiveS3RequestGuard<'a> {
    metrics: &'a MetricsRegistry,
}

impl<'a> ActiveS3RequestGuard<'a> {
    fn begin(metrics: &'a MetricsRegistry) -> Self {
        metrics.begin_s3_request();
        Self { metrics }
    }
}

impl Drop for ActiveS3RequestGuard<'_> {
    fn drop(&mut self) {
        self.metrics.end_s3_request();
    }
}

async fn active_s3_clients_middleware(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let _active_request = ActiveS3RequestGuard::begin(&state.metrics);
    next.run(req).await
}

async fn http_metrics_middleware(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let start = std::time::Instant::now();
    let method = req.method().to_string();
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let response = next.run(req).await;

    let elapsed = start.elapsed();
    state
        .metrics
        .record_http(&method, &route, response.status(), elapsed);
    crate::perf::log(
        "http_request",
        elapsed,
        &format!("{method} {route} {}", response.status()),
    );

    response
}

async fn request_id_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    // S3 error responses already set the id that their XML body reports; keep that one.
    if response.headers().contains_key("x-amz-request-id") {
        return response;
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    if let Ok(value) = request_id.parse() {
        response.headers_mut().insert("x-amz-request-id", value);
    }
    response
}

async fn security_headers_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.entry(header::CONTENT_SECURITY_POLICY).or_insert_with(|| {
        HeaderValue::from_static("default-src 'self'; base-uri 'self'; object-src 'none'; frame-ancestors 'none'; img-src 'self' https: data: blob:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-src 'self' blob:; form-action 'self'")
    });
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("strict-origin-when-cross-origin"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry("permissions-policy")
        .or_insert(HeaderValue::from_static(
            "camera=(), microphone=(), geolocation=()",
        ));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_request_guard_ends_request_when_dropped_early() {
        let metrics = MetricsRegistry::new().unwrap();
        let guard = ActiveS3RequestGuard::begin(&metrics);
        assert_eq!(metrics.active_clients(), 1);
        drop(guard);
        assert_eq!(metrics.active_clients(), 0);
    }
}
