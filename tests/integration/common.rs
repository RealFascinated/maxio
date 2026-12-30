pub use crate::postgres::start_postgres;
use maxio::config::Config;
use maxio::iam::{IamStore, PgIamStore};
use maxio::server::{self, AppState};
use maxio::storage::blob::BlobStorage;
use maxio::storage::{MetadataStore, ObjectStorage, PgMetadataStore, Storage};
use std::sync::Arc;
use tempfile::TempDir;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub type HmacSha256 = Hmac<Sha256>;

const S3_URI_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn canonical_query_string(qs: &str) -> String {
    if qs.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = qs
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = percent_encoding::percent_decode_str(parts.next().unwrap_or(""))
                .decode_utf8_lossy()
                .into_owned();
            let val = percent_encoding::percent_decode_str(parts.next().unwrap_or(""))
                .decode_utf8_lossy()
                .into_owned();
            (key, val)
        })
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                percent_encoding::utf8_percent_encode(k, S3_URI_ENCODE),
                percent_encoding::utf8_percent_encode(v, S3_URI_ENCODE)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

pub fn url_encode_query_value(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, S3_URI_ENCODE).to_string()
}

pub const ACCESS_KEY: &str = "maxioadmin";
pub const SECRET_KEY: &str = "maxioadmin";
pub const REGION: &str = "us-east-1";

pub struct ServerHandle {
    url: String,
    data_dir: String,
    _keep_alive: TestKeepAlive,
}

impl ServerHandle {
    pub fn data_dir(&self) -> &str {
        &self.data_dir
    }
}

pub struct TestKeepAlive {
    _dir: TempDir,
}

impl std::ops::Deref for ServerHandle {
    type Target = str;

    fn deref(&self) -> &str {
        &self.url
    }
}

impl std::fmt::Display for ServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.url)
    }
}

pub async fn create_storage(data_dir: &str, database_url: &str) -> Arc<dyn Storage> {
    let pool = maxio::db::create_pool(database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let blobs = BlobStorage::new(data_dir).await.unwrap();
    Arc::new(ObjectStorage::new(blobs, meta))
}

pub fn test_config(data_dir: String, database_url: String, default_buckets: &str) -> Config {
    Config {
        port: 0,
        address: "127.0.0.1".to_string(),
        data_dir,
        database_url,
        access_key: ACCESS_KEY.to_string(),
        secret_key: SECRET_KEY.to_string(),
        allow_insecure_dev: true,
        secure_cookies: false,
        default_buckets: default_buckets.to_string(),
        max_console_body_bytes: 1024 * 1024,
        metrics_token: String::new(),
        cache_dir: None,
        cache_max_size: 10 * 1024 * 1024 * 1024,
        cache_writeback: false,
        cache_flush_interval: 30,
        object_read_cache_max_entries: 262_144,
        bucket_cache_max_entries: 10_000,
        multipart_cache_max_entries: 32_768,
        signing_key_cache_max_entries: 10_000,
        iam_cache_max_entries: 10_000,
        public_url: None,
        db_pool_size: 64,
        db_prepared_statement_cache: true,
    }
}

pub async fn test_app_state(storage: Arc<dyn Storage>, config: Arc<Config>) -> AppState {
    let pool = maxio::db::create_pool(&config.database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let pool = Arc::new(pool);
    let user_store: Arc<dyn IamStore> = Arc::new(PgIamStore::new(pool.clone()));
    let metrics = Arc::new(maxio::metrics::MetricsRegistry::new().unwrap());
    let stats = maxio::stats::BucketStatsCache::new(Arc::clone(&pool));
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::clone(&pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let jobs =
        maxio::app::build_job_manager(Arc::clone(&storage), meta, Arc::clone(&pool), &config);
    AppState {
        storage,
        config,
        jobs,
        login_rate_limiter: Arc::new(maxio::api::console::LoginRateLimiter::new()),
        revoked_sessions: Arc::new(maxio::api::console::RevokedSessions::new()),
        user_store,
        db_pool: pool,
        metrics,
        stats,
        cache: None,
        signing_key_cache: Arc::new(maxio::auth::signing_key_cache::SigningKeyCache::new(
            None,
            maxio::config::MemoryCacheLimits::default().signing_key_max_entries,
        )),
    }
}

/// Spin up a test server on a random port.
pub async fn start_server() -> ServerHandle {
    start_server_with_storage().await.0
}

/// Like `start_server`, but also returns the server's storage so a test can seed metadata directly, bypassing the API's write checks.
pub async fn start_server_with_storage() -> (ServerHandle, Arc<dyn Storage>) {
    let (handle, storage, _meta) = start_server_with_metadata().await;
    (handle, storage)
}

/// Like `start_server_with_storage`, and also returns the metadata store the server uses, so a
/// test can seed rows the API cannot write yet. Both handles share one connection pool.
pub async fn start_server_with_metadata() -> (ServerHandle, Arc<dyn Storage>, Arc<dyn MetadataStore>)
{
    let (handle, storage, meta, _database_url) = start_server_with_database().await;
    (handle, storage, meta)
}

/// Like `start_server_with_metadata`, and also returns the database URL, so a test can read the
/// metadata rows directly while the server writes them.
pub async fn start_server_with_database() -> (
    ServerHandle,
    Arc<dyn Storage>,
    Arc<dyn MetadataStore>,
    String,
) {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let blobs = BlobStorage::new(&data_dir).await.unwrap();
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, Arc::clone(&meta)));
    let config = test_config(data_dir.clone(), database_url.clone(), "");

    let state = test_app_state(Arc::clone(&storage), Arc::new(config)).await;

    let app = server::build_router(state);
    let listener = server::bind_nodelay_listener("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let handle = ServerHandle {
        url: base_url,
        data_dir,
        _keep_alive: TestKeepAlive { _dir: tmp },
    };
    (handle, storage, meta, database_url)
}

/// Like `start_server`, with the write-back object cache on. Returns the cache directory too,
/// so tests can check temp payloads left in the cache as well as in the data directory.
pub async fn start_server_with_writeback_cache() -> (ServerHandle, String) {
    let (handle, cache_dir, _database_url) = start_server_with_writeback_database().await;
    (handle, cache_dir)
}

/// Like `start_server_with_writeback_cache`, and also returns the database URL, so a test can read
/// the metadata rows directly while the write-back cache is on.
pub async fn start_server_with_writeback_database() -> (ServerHandle, String, String) {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let cache = Arc::new(
        maxio::storage::cache::CacheLayer::new(
            &cache_dir,
            std::path::PathBuf::from(&data_dir).join("buckets"),
            1024 * 1024 * 1024,
            true,
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(&data_dir).await.unwrap().with_cache(cache);
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));

    let mut config = test_config(data_dir.clone(), database_url.clone(), "");
    config.cache_dir = Some(cache_dir.clone());
    config.cache_writeback = true;
    let state = test_app_state(storage, Arc::new(config)).await;

    let app = server::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let handle = ServerHandle {
        url: format!("http://{}", addr),
        data_dir,
        _keep_alive: TestKeepAlive { _dir: tmp },
    };
    (handle, cache_dir, database_url)
}

pub async fn start_server_with_metrics_token() -> ServerHandle {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;
    let mut config = test_config(data_dir.clone(), database_url, "");
    config.metrics_token = "metrics-test-token".into();

    let state = test_app_state(storage, Arc::new(config)).await;

    let app = server::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    ServerHandle {
        url: base_url,
        data_dir,
        _keep_alive: TestKeepAlive { _dir: tmp },
    }
}

pub async fn start_server_with_default_buckets(default_buckets: &str) -> ServerHandle {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;

    maxio::storage::provision_default_buckets(storage.as_ref(), default_buckets).await;

    let config = test_config(data_dir.clone(), database_url, default_buckets);

    let state = test_app_state(storage, Arc::new(config)).await;

    let app = server::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    ServerHandle {
        url: base_url,
        data_dir,
        _keep_alive: TestKeepAlive { _dir: tmp },
    }
}

/// Serves `state`'s router on a random local port in the background and returns its base URL.
pub async fn serve(state: AppState) -> String {
    let app = server::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    format!("http://{}", addr)
}

/// Sign a request with AWS Signature V4.
pub fn sign_request(method: &str, url: &str, headers: &mut Vec<(String, String)>, body: &[u8]) {
    sign_request_with_creds(method, url, headers, body, ACCESS_KEY, SECRET_KEY);
}

pub fn sign_request_with_creds(
    method: &str,
    url: &str,
    headers: &mut Vec<(String, String)>,
    body: &[u8],
    access_key: &str,
    secret_key: &str,
) {
    add_sigv4_headers(
        method,
        url,
        &hex::encode(Sha256::digest(body)),
        headers,
        access_key,
        secret_key,
    );
}

/// Appends the `host`, `x-amz-date`, `x-amz-content-sha256` and `authorization` headers for a SigV4
/// request. Every header already in `headers` is signed, so callers add the headers they want covered first.
/// `payload_hash` is the hex SHA-256 of the body, or a `STREAMING-*` literal for chunked uploads.
fn add_sigv4_headers(
    method: &str,
    url: &str,
    payload_hash: &str,
    headers: &mut Vec<(String, String)>,
    access_key: &str,
    secret_key: &str,
) {
    let parsed = reqwest::Url::parse(url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port().unwrap();
    let host_header = format!("{}:{}", host, port);
    let path = parsed.path();
    let query = parsed.query().unwrap_or("");

    let now = chrono::Utc::now();
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();

    headers.push(("host".to_string(), host_header));
    headers.push(("x-amz-date".to_string(), amz_date.clone()));
    headers.push(("x-amz-content-sha256".to_string(), payload_hash.to_string()));

    headers.sort_by(|a, b| a.0.cmp(&b.0));

    let signed_headers: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    let signed_headers_str = signed_headers.join(";");

    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k, v.trim()))
        .collect();

    let canonical_qs = canonical_query_string(query);

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, path, canonical_qs, canonical_headers, signed_headers_str, payload_hash
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, REGION);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let signature = sigv4_signature(secret_key, &date_stamp, &string_to_sign);

    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
        access_key, scope, signed_headers_str, signature
    );
    headers.push(("authorization".to_string(), auth));
}

/// Derives the SigV4 signing key and signs `string_to_sign` (region `REGION`, service `s3`).
/// Kept independent of `maxio::auth` so the tests never sign with the code under test.
pub fn sigv4_signature(secret_key: &str, date_stamp: &str, string_to_sign: &str) -> String {
    let key = format!("AWS4{}", secret_key);
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).unwrap();
    mac.update(date_stamp.as_bytes());
    let date_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&date_key).unwrap();
    mac.update(REGION.as_bytes());
    let date_region_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&date_region_key).unwrap();
    mac.update(b"s3");
    let date_region_service_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&date_region_service_key).unwrap();
    mac.update(b"aws4_request");
    let signing_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&signing_key).unwrap();
    mac.update(string_to_sign.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn client() -> reqwest::Client {
    reqwest::Client::new()
}

/// Sign a request using comma-only separators (no spaces), like mc does.
pub fn sign_request_compact(
    method: &str,
    url: &str,
    headers: &mut Vec<(String, String)>,
    body: &[u8],
) {
    // Reuse the same signing logic but produce compact auth header
    let parsed = reqwest::Url::parse(url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port().unwrap();
    let host_header = format!("{}:{}", host, port);
    let path = parsed.path();
    let query = parsed.query().unwrap_or("");

    let now = chrono::Utc::now();
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();

    let payload_hash = hex::encode(Sha256::digest(body));

    headers.push(("host".to_string(), host_header.clone()));
    headers.push(("x-amz-date".to_string(), amz_date.clone()));
    headers.push(("x-amz-content-sha256".to_string(), payload_hash.clone()));

    headers.sort_by(|a, b| a.0.cmp(&b.0));

    let signed_headers: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    let signed_headers_str = signed_headers.join(";");

    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k, v.trim()))
        .collect();

    let canonical_qs = canonical_query_string(query);

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, path, canonical_qs, canonical_headers, signed_headers_str, payload_hash
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, REGION);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );

    let key = format!("AWS4{}", SECRET_KEY);
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).unwrap();
    mac.update(date_stamp.as_bytes());
    let date_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_key).unwrap();
    mac.update(REGION.as_bytes());
    let date_region_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_key).unwrap();
    mac.update(b"s3");
    let date_region_service_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_service_key).unwrap();
    mac.update(b"aws4_request");
    let signing_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&signing_key).unwrap();
    mac.update(string_to_sign.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());

    // Compact format: no spaces after commas (like mc sends)
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{},SignedHeaders={},Signature={}",
        ACCESS_KEY, scope, signed_headers_str, signature
    );
    headers.push(("authorization".to_string(), auth));
}

/// Build a signed request and send it.
pub async fn s3_request(method: &str, url: &str, body: Vec<u8>) -> reqwest::Response {
    let mut headers = Vec::new();
    sign_request(method, url, &mut headers, &body);

    let client = client();
    let mut builder = match method {
        "GET" => client.get(url),
        "PUT" => client.put(url),
        "HEAD" => client.head(url),
        "DELETE" => client.delete(url),
        "POST" => client.post(url),
        _ => panic!("unsupported method"),
    };

    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }

    if !body.is_empty() {
        builder = builder.body(body);
    }

    builder.send().await.unwrap()
}

/// Sign and send a request with extra headers (e.g. x-amz-copy-source).
pub async fn s3_request_with_headers(
    method: &str,
    url: &str,
    body: Vec<u8>,
    extra_headers: Vec<(&str, &str)>,
) -> reqwest::Response {
    let mut headers: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    sign_request(method, url, &mut headers, &body);

    let client = client();
    let mut builder = match method {
        "GET" => client.get(url),
        "PUT" => client.put(url),
        "HEAD" => client.head(url),
        "DELETE" => client.delete(url),
        "POST" => client.post(url),
        _ => panic!("unsupported method"),
    };

    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }

    if !body.is_empty() {
        builder = builder.body(body);
    }

    builder.send().await.unwrap()
}

/// Build a signed request with compact auth header (no spaces after commas).
pub async fn s3_request_compact(method: &str, url: &str, body: Vec<u8>) -> reqwest::Response {
    let mut headers = Vec::new();
    sign_request_compact(method, url, &mut headers, &body);

    let client = client();
    let mut builder = match method {
        "GET" => client.get(url),
        "PUT" => client.put(url),
        "HEAD" => client.head(url),
        "DELETE" => client.delete(url),
        "POST" => client.post(url),
        _ => panic!("unsupported method"),
    };

    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }

    if !body.is_empty() {
        builder = builder.body(body);
    }

    builder.send().await.unwrap()
}

/// Signed headers for a PUT whose body is AWS chunked with STREAMING-AWS4-HMAC-SHA256-PAYLOAD.
/// Includes the unsigned content-type; callers attach their own chunked body.
pub fn streaming_auth_headers(url: &str, decoded_length: usize) -> Vec<(String, String)> {
    let mut headers = vec![(
        "x-amz-decoded-content-length".to_string(),
        decoded_length.to_string(),
    )];
    add_sigv4_headers(
        "PUT",
        url,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        &mut headers,
        ACCESS_KEY,
        SECRET_KEY,
    );
    headers.push((
        "content-type".to_string(),
        "application/octet-stream".to_string(),
    ));
    headers
}

/// Build a PUT request with STREAMING-AWS4-HMAC-SHA256-PAYLOAD (AWS chunked encoding).
pub async fn s3_put_chunked(url: &str, data: &[u8]) -> reqwest::Response {
    let parsed = reqwest::Url::parse(url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port().unwrap();
    let host_header = format!("{}:{}", host, port);
    let path = parsed.path();
    let query = parsed.query().unwrap_or("");

    let now = chrono::Utc::now();
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();

    // For streaming, the payload hash is the literal string
    let payload_hash = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";

    let mut sign_headers = vec![
        ("host".to_string(), host_header.clone()),
        ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
        (
            "x-amz-decoded-content-length".to_string(),
            data.len().to_string(),
        ),
    ];
    sign_headers.sort_by(|a, b| a.0.cmp(&b.0));

    let signed_headers: Vec<&str> = sign_headers.iter().map(|(k, _)| k.as_str()).collect();
    let signed_headers_str = signed_headers.join(";");

    let canonical_headers: String = sign_headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k, v.trim()))
        .collect();

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        "PUT", path, query, canonical_headers, signed_headers_str, payload_hash
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, REGION);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );

    let key = format!("AWS4{}", SECRET_KEY);
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).unwrap();
    mac.update(date_stamp.as_bytes());
    let date_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_key).unwrap();
    mac.update(REGION.as_bytes());
    let date_region_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_key).unwrap();
    mac.update(b"s3");
    let date_region_service_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_service_key).unwrap();
    mac.update(b"aws4_request");
    let signing_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&signing_key).unwrap();
    mac.update(string_to_sign.as_bytes());
    let seed_signature = hex::encode(mac.finalize().into_bytes());

    // Compact auth header (no spaces)
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{},SignedHeaders={},Signature={}",
        ACCESS_KEY, scope, signed_headers_str, seed_signature
    );

    // Build AWS chunked body: "<hex_size>;chunk-signature=<sig>\r\n<data>\r\n0;chunk-signature=<sig>\r\n"
    // For simplicity, compute chunk signatures with a dummy (real mc would chain them)
    let chunk_sig = "0".repeat(64); // placeholder — server doesn't verify chunk sigs
    let mut chunked_body = Vec::new();
    chunked_body.extend_from_slice(
        format!("{:x};chunk-signature={}\r\n", data.len(), chunk_sig).as_bytes(),
    );
    chunked_body.extend_from_slice(data);
    chunked_body.extend_from_slice(b"\r\n");
    chunked_body.extend_from_slice(format!("0;chunk-signature={}\r\n\r\n", chunk_sig).as_bytes());

    client()
        .put(url)
        .header("host", &host_header)
        .header("x-amz-date", &amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("x-amz-decoded-content-length", data.len().to_string())
        .header("authorization", &auth)
        .header("content-type", "application/octet-stream")
        .body(chunked_body)
        .send()
        .await
        .unwrap()
}

/// Build a PUT with STREAMING-UNSIGNED-PAYLOAD-TRAILER (mcli --checksum format).
pub async fn s3_put_chunked_trailer(url: &str, data: &[u8], trailer: &str) -> reqwest::Response {
    let mut chunked_body = Vec::new();
    chunked_body.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
    chunked_body.extend_from_slice(data);
    chunked_body.extend_from_slice(b"\r\n");
    chunked_body.extend_from_slice(b"0\r\n");
    chunked_body.extend_from_slice(format!("{trailer}\r\n").as_bytes());
    chunked_body.extend_from_slice(b"\r\n");
    s3_put_aws_chunked_raw(
        url,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some(trailer),
        data.len(),
        chunked_body,
    )
    .await
}

/// PUTs `body` exactly as given, signed with the streaming `payload_hash`. `trailer_header`
/// becomes the `x-amz-trailer` header when set; `decoded_length` is the declared payload size.
pub async fn s3_put_aws_chunked_raw(
    url: &str,
    payload_hash: &str,
    trailer_header: Option<&str>,
    decoded_length: usize,
    body: Vec<u8>,
) -> reqwest::Response {
    let parsed = reqwest::Url::parse(url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port().unwrap();
    let host_header = format!("{}:{}", host, port);
    let path = parsed.path();
    let query = parsed.query().unwrap_or("");

    let now = chrono::Utc::now();
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();

    let mut sign_headers = vec![
        ("content-encoding".to_string(), "aws-chunked".to_string()),
        (
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        ),
        ("host".to_string(), host_header.clone()),
        ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
        (
            "x-amz-decoded-content-length".to_string(),
            decoded_length.to_string(),
        ),
    ];
    if let Some(value) = trailer_header {
        sign_headers.push(("x-amz-trailer".to_string(), value.to_string()));
    }
    sign_headers.sort_by(|a, b| a.0.cmp(&b.0));

    let signed_headers: Vec<&str> = sign_headers.iter().map(|(k, _)| k.as_str()).collect();
    let signed_headers_str = signed_headers.join(";");

    let canonical_headers: String = sign_headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k, v.trim()))
        .collect();

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        "PUT", path, query, canonical_headers, signed_headers_str, payload_hash
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, REGION);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );

    let key = format!("AWS4{}", SECRET_KEY);
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).unwrap();
    mac.update(date_stamp.as_bytes());
    let date_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_key).unwrap();
    mac.update(REGION.as_bytes());
    let date_region_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_key).unwrap();
    mac.update(b"s3");
    let date_region_service_key = mac.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&date_region_service_key).unwrap();
    mac.update(b"aws4_request");
    let signing_key = mac.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&signing_key).unwrap();
    mac.update(string_to_sign.as_bytes());
    let seed_signature = hex::encode(mac.finalize().into_bytes());

    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{},SignedHeaders={},Signature={}",
        ACCESS_KEY, scope, signed_headers_str, seed_signature
    );

    let mut request = client()
        .put(url)
        .header("host", &host_header)
        .header("x-amz-date", &amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("x-amz-decoded-content-length", decoded_length.to_string())
        .header("content-encoding", "aws-chunked")
        .header("authorization", &auth)
        .header("content-type", "application/octet-stream");
    if let Some(value) = trailer_header {
        request = request.header("x-amz-trailer", value);
    }
    request.body(body).send().await.unwrap()
}

/// Sends a signed PUT whose Content-Length declares `declared_body.len()` bytes but writes only
/// the first `sent_bytes`, then half-closes the connection. Returns the status and body of the
/// response the server sends back (status 0 when it sends none).
pub async fn s3_put_short_body(
    url: &str,
    declared_body: &[u8],
    sent_bytes: usize,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let parsed = reqwest::Url::parse(url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port().unwrap();
    let mut headers = Vec::new();
    sign_request("PUT", url, &mut headers, declared_body);

    let mut request = format!(
        "PUT {}{} HTTP/1.1\r\ncontent-length: {}\r\nconnection: close\r\n",
        parsed.path(),
        parsed
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default(),
        declared_body.len()
    );
    for (name, value) in &headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    let mut stream = tokio::net::TcpStream::connect((host, port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
        .write_all(&declared_body[..sent_bytes])
        .await
        .unwrap();
    stream.shutdown().await.unwrap();

    let mut response = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read_to_end(&mut response),
    )
    .await
    .unwrap()
    .unwrap();

    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

pub async fn s3_request_as(
    method: &str,
    url: &str,
    body: Vec<u8>,
    access_key: &str,
    secret_key: &str,
) -> reqwest::Response {
    let mut headers = Vec::new();
    sign_request_with_creds(method, url, &mut headers, &body, access_key, secret_key);

    let client = client();
    let mut builder = match method {
        "GET" => client.get(url),
        "PUT" => client.put(url),
        "HEAD" => client.head(url),
        "DELETE" => client.delete(url),
        "POST" => client.post(url),
        _ => panic!("unsupported method"),
    };

    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }

    if !body.is_empty() {
        builder = builder
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body);
    }

    builder.send().await.unwrap()
}

pub async fn iam_action(base_url: &str, pairs: &[(&str, &str)]) -> reqwest::Response {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const FORM: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`');
    let body: String = pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                utf8_percent_encode(k, FORM),
                utf8_percent_encode(v, FORM)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    s3_request_as(
        "POST",
        &format!("{base_url}/iam"),
        body.into_bytes(),
        ACCESS_KEY,
        SECRET_KEY,
    )
    .await
}

pub async fn console_login(base_url: &str) -> String {
    console_login_with_creds(base_url, ACCESS_KEY, SECRET_KEY).await
}

pub async fn console_login_with_creds(
    base_url: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let resp = client()
        .post(format!("{base_url}/api/auth/login"))
        .json(&serde_json::json!({"accessKey": access_key, "secretKey": secret_key}))
        .send()
        .await
        .unwrap();
    if resp.status() != 200 {
        let status = resp.status();
        let body = resp.text().await.unwrap();
        panic!("login failed with status {status}: {body}");
    }
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .expect("login should set cookie")
        .to_str()
        .unwrap();
    set_cookie
        .strip_prefix("maxio_session=")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

/// Creates IAM user `name` with one access key and returns `(access_key_id, secret)`.
pub async fn create_user_with_key(base_url: &str, name: &str) -> (String, String) {
    let resp = iam_action(base_url, &[("Action", "CreateUser"), ("UserName", name)]).await;
    assert_eq!(resp.status(), 200);

    let resp = iam_action(
        base_url,
        &[("Action", "CreateAccessKey"), ("UserName", name)],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    (
        extract_xml_tag(&body, "AccessKeyId").unwrap(),
        extract_xml_tag(&body, "SecretAccessKey").unwrap(),
    )
}

/// Sends a console API request, logging in first. The body is `null` when the response isn't JSON.
pub async fn console_request(
    base_url: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let session = console_login(base_url).await;
    console_request_with_session(base_url, &session, method, path, body).await
}

pub async fn console_request_with_session(
    base_url: &str,
    session: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let mut request = client()
        .request(method, format!("{base_url}{path}"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let resp = request.send().await.unwrap();
    let status = resp.status();
    (status, resp.json().await.unwrap_or_default())
}

/// Polls `/api/jobs/{id}` until the job leaves `running` and returns it. Panics if it takes over ~20s.
pub async fn wait_for_job(base_url: &str, id: &str) -> serde_json::Value {
    // Log in once: logging in on every poll hits the login rate limit when the job is slow.
    let session = console_login(base_url).await;
    for _ in 0..200 {
        let (_, body) = console_request_with_session(
            base_url,
            &session,
            reqwest::Method::GET,
            &format!("/api/jobs/{id}"),
            None,
        )
        .await;
        if body["job"]["status"] != "running" {
            return body["job"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("job did not finish");
}

/// Creates a console user through the API, asserting success, and returns the response body.
pub async fn create_console_user(
    base_url: &str,
    session: &str,
    username: &str,
) -> serde_json::Value {
    let response = client()
        .post(format!("{base_url}/api/users"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({ "username": username }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

/// Returns the `(access key id, secret access key)` pair from a created user's response body.
pub fn console_access_key(user: &serde_json::Value) -> (String, String) {
    let access_key = user["accessKey"]["accessKeyId"]
        .as_str()
        .unwrap()
        .to_string();
    let secret = user["accessKey"]["secretAccessKey"]
        .as_str()
        .unwrap()
        .to_string();
    (access_key, secret)
}

/// Creates a console user with `policy` attached as `read-access`, returning its access key and secret.
pub async fn create_console_user_with_policy(
    base_url: &str,
    session: &str,
    username: &str,
    policy: &str,
) -> (String, String) {
    let user = create_console_user(base_url, session, username).await;
    let put_policy = client()
        .put(format!(
            "{base_url}/api/users/{username}/policies/read-access"
        ))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({ "document": policy }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_policy.status(), 200);
    console_access_key(&user)
}

/// Collects the items of a JSON array of strings. Panics on any item that isn't a string.
pub fn strings(list: &serde_json::Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect()
}

/// Collects `field` from each object in a JSON array. Panics if an item lacks the field or it isn't a string.
pub fn field_strings(list: &serde_json::Value, field: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item[field].as_str().unwrap().to_string())
        .collect()
}

/// Enables versioning on `bucket` via the S3 API and asserts success.
pub async fn enable_versioning(base_url: &str, bucket: &str) {
    let body =
        br#"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"#.to_vec();
    let response = s3_request("PUT", &format!("{}/{bucket}?versioning", base_url), body).await;
    assert_eq!(response.status(), 200);
}

/// Enables compression on `bucket` through the console API and asserts success.
pub async fn enable_compression(base_url: &str, bucket: &str) {
    let session = console_login(base_url).await;
    let set = client()
        .put(format!("{base_url}/api/buckets/{bucket}/compression"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
}

pub fn extract_xml_tag(body: &str, tag: &str) -> Option<String> {
    let start = format!("<{}>", tag);
    let end = format!("</{}>", tag);
    let from = body.find(&start)? + start.len();
    let to = body[from..].find(&end)? + from;
    Some(body[from..to].to_string())
}

/// Content-MD5 that never matches a real payload, for rejected-upload tests.
pub const WRONG_CONTENT_MD5: &str = "AAAAAAAAAAAAAAAAAAAAAA==";

/// Counts `.maxio-tmp-*` files left anywhere under `directory`.
pub fn count_leftover_temp_files(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                count_leftover_temp_files(&path)
            } else {
                usize::from(
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".maxio-tmp-"),
                )
            }
        })
        .sum()
}

/// Creates `bucket` (versioned when asked), stores `original` at `key`, and returns its ETag.
pub async fn seed_existing_object(
    base_url: &str,
    bucket: &str,
    key: &str,
    original: &[u8],
    versioned: bool,
) -> String {
    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    if versioned {
        let enable = s3_request(
            "PUT",
            &format!("{}/{bucket}?versioning", base_url),
            br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#.to_vec(),
        )
        .await;
        assert_eq!(enable.status(), 200);
    }
    let put = s3_request(
        "PUT",
        &format!("{}/{bucket}/{key}", base_url),
        original.to_vec(),
    )
    .await;
    assert_eq!(put.status(), 200);
    put.headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// The object an overwrite test seeds before sending the rejected upload.
#[derive(Clone, Copy)]
pub struct ExistingObject<'a> {
    pub base_url: &'a str,
    pub data_dir: &'a str,
    pub bucket: &'a str,
    pub key: &'a str,
    pub original: &'a [u8],
    pub etag: &'a str,
    pub versioned: bool,
}

/// Asserts a rejected overwrite left the original object, its ETag, and (when versioned) its
/// version history untouched, and left no temp payload behind.
pub async fn assert_rejected_overwrite_keeps_existing_object(
    existing: ExistingObject<'_>,
    rejected_put: reqwest::Response,
    expected_error_code: &str,
) {
    let ExistingObject {
        base_url,
        data_dir,
        bucket,
        key,
        original,
        etag: original_etag,
        versioned,
    } = existing;
    assert_eq!(rejected_put.status(), 400);
    let body = rejected_put.text().await.unwrap();
    assert!(body.contains(expected_error_code), "{}", body);

    let get = s3_request("GET", &format!("{}/{bucket}/{key}", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    assert_eq!(get.headers().get("etag").unwrap(), original_etag);
    assert_eq!(get.bytes().await.unwrap().as_ref(), original);

    if versioned {
        let versions = s3_request("GET", &format!("{}/{bucket}?versions", base_url), vec![]).await;
        let listing = versions.text().await.unwrap();
        assert_eq!(listing.matches("<Version>").count(), 1, "{}", listing);
        assert!(!listing.contains("<DeleteMarker>"), "{}", listing);
    }

    assert_eq!(
        count_leftover_temp_files(std::path::Path::new(data_dir)),
        0,
        "rejected upload left a temp payload behind"
    );
}
