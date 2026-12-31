pub mod bucket_cache;
pub mod context;
pub mod multipart_cache;
pub mod object_read_cache;
pub mod repos;
pub mod schema;
mod stale_plans;

pub use bucket_cache::{BucketCache, CachedBucketEntry};
pub use context::DbContext;

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use deadpool::Runtime;
use deadpool::managed::Timeouts;
use diesel::connection::CacheSize;
use diesel::{ConnectionError, ConnectionResult};
use diesel_async::async_connection_wrapper::AsyncConnectionWrapper;
use diesel_async::pooled_connection::deadpool::Pool;
use diesel_async::pooled_connection::{
    AsyncDieselConnectionManager, ManagerConfig, RecyclingMethod,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};
use futures::FutureExt;
use tokio_postgres::NoTls;

use crate::config::PoolSettings;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("src/db/migrations");

pub type DbPool = Pool<AsyncPgConnection>;

/// How long one connection attempt may wait for the database to answer its handshake.
const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Idle time before TCP keepalive probes start on a connection.
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
/// Gap between TCP keepalive probes.
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// Unanswered keepalive probes before the kernel declares the connection dead.
const TCP_KEEPALIVE_RETRIES: u32 = 3;
/// How long sent data may stay unacknowledged before the kernel aborts the connection.
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(15);

/// Names of the `?key=value` parameters in `database_url`, so explicit URL settings win over the defaults.
fn url_query_keys(database_url: &str) -> Vec<&str> {
    let Some((_, query)) = database_url.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .map(|pair| pair.split_once('=').map_or(pair, |(key, _)| key))
        .collect()
}

/// Parses `database_url` and applies TCP dead-peer detection the URL does not already set.
///
/// Without these, a connection whose packets are silently dropped (no FIN or RST) stays open until
/// the kernel gives up: many minutes with a query in flight, about two hours when idle. These
/// bound the stall to about 15 seconds; they only act on dead peers, so a slow query on a live
/// connection is never cut.
fn connection_config(database_url: &str) -> ConnectionResult<tokio_postgres::Config> {
    let mut config = tokio_postgres::Config::from_str(database_url)
        .map_err(|error| ConnectionError::InvalidConnectionUrl(error.to_string()))?;
    let url_keys = url_query_keys(database_url);
    if !url_keys.contains(&"keepalives") {
        config.keepalives(true);
    }
    if !url_keys.contains(&"keepalives_idle") {
        config.keepalives_idle(TCP_KEEPALIVE_IDLE);
    }
    if !url_keys.contains(&"keepalives_interval") {
        config.keepalives_interval(TCP_KEEPALIVE_INTERVAL);
    }
    if !url_keys.contains(&"keepalives_retries") {
        config.keepalives_retries(TCP_KEEPALIVE_RETRIES);
    }
    if !url_keys.contains(&"tcp_user_timeout") {
        config.tcp_user_timeout(TCP_USER_TIMEOUT);
    }
    Ok(config)
}

/// Opens a connection, failing if the server accepts TCP but never answers.
///
/// Replaces `AsyncPgConnection::establish` so every connection the server opens gets
/// [`connection_config`]'s settings; `establish` has no timeout of its own, so a stalled
/// database (e.g. a paused container) would otherwise hang startup and pool checkouts forever.
async fn establish_with_timeout(
    database_url: &str,
    timeout: Duration,
) -> ConnectionResult<AsyncPgConnection> {
    let config = connection_config(database_url)?;
    let connect = async {
        let (client, connection) = config
            .connect(NoTls)
            .await
            .map_err(|error| ConnectionError::BadConnection(error.to_string()))?;
        AsyncPgConnection::try_from_client_and_connection(client, connection).await
    };
    match tokio::time::timeout(timeout, connect).await {
        Ok(connection) => connection,
        Err(_elapsed) => Err(ConnectionError::BadConnection(format!(
            "database did not respond within {timeout:?}"
        ))),
    }
}

pub async fn create_pool(
    database_url: &str,
    settings: PoolSettings,
) -> Result<DbPool, anyhow::Error> {
    let cache_size = if settings.prepared_statement_cache {
        CacheSize::Unbounded
    } else {
        CacheSize::Disabled
    };

    let mut manager_config = ManagerConfig::<AsyncPgConnection>::default();
    // The default `Verified` runs `SELECT 1` on every checkout, doubling DB round trips per operation.
    manager_config.recycling_method = RecyclingMethod::Fast;
    let recovery_in_flight = Arc::new(AtomicBool::new(false));
    manager_config.custom_setup = Box::new(move |url| {
        let recovery_in_flight = Arc::clone(&recovery_in_flight);
        async move {
            let mut conn = establish_with_timeout(url, DATABASE_CONNECT_TIMEOUT).await?;
            conn.set_prepared_statement_cache_size(cache_size);
            stale_plans::watch_for_stale_plans(&mut conn, url.to_owned(), recovery_in_flight);
            Ok(conn)
        }
        .boxed()
    });

    let config = AsyncDieselConnectionManager::<AsyncPgConnection>::new_with_config(
        database_url,
        manager_config,
    );
    let pool = Pool::builder(config)
        .max_size(settings.max_size as usize)
        .runtime(Runtime::Tokio1)
        .timeouts(Timeouts {
            wait: Some(settings.wait_timeout),
            ..Timeouts::default()
        })
        .build()?;
    Ok(pool)
}

pub async fn run_migrations(database_url: &str) -> Result<(), anyhow::Error> {
    let conn = establish_with_timeout(database_url, DATABASE_CONNECT_TIMEOUT).await?;
    let applied_migrations = tokio::task::spawn_blocking(move || {
        let mut wrapper: AsyncConnectionWrapper<AsyncPgConnection> =
            AsyncConnectionWrapper::from(conn);
        wrapper
            .run_pending_migrations(MIGRATIONS)
            .map(|versions| !versions.is_empty())
            .map_err(|e| anyhow::anyhow!("migration failed: {e}"))
    })
    .await??;
    if !applied_migrations {
        return Ok(());
    }
    // A migration can change column types that sessions kept from before it still have cached
    // plans for. Recovery is best effort: the migrations themselves have succeeded.
    if let Err(error) = stale_plans::close_idle_sessions(database_url).await {
        tracing::warn!("closing idle sessions after migrations failed: {error:#}");
    }
    Ok(())
}

pub async fn health_check(pool: &DbPool) -> bool {
    use diesel::sql_query;

    let Ok(mut conn) = pool.get().await else {
        return false;
    };
    RunQueryDsl::execute(sql_query("SELECT 1"), &mut conn)
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn establish_fails_when_database_accepts_but_never_responds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Keep accepted sockets open without ever replying, like a stalled database.
        tokio::spawn(async move {
            let mut held_sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held_sockets.push(socket);
            }
        });

        let database_url = format!("postgres://maxio:maxio@{address}/maxio");
        let error = establish_with_timeout(&database_url, Duration::from_millis(200))
            .await
            .err()
            .expect("connecting to a silent server must fail");

        assert!(
            error
                .to_string()
                .contains("database did not respond within 200ms"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn connection_config_applies_dead_peer_defaults() {
        let config = connection_config("postgres://maxio:maxio@db.example:5432/maxio").unwrap();

        assert!(config.get_keepalives());
        assert_eq!(config.get_keepalives_idle(), TCP_KEEPALIVE_IDLE);
        assert_eq!(
            config.get_keepalives_interval(),
            Some(TCP_KEEPALIVE_INTERVAL)
        );
        assert_eq!(config.get_keepalives_retries(), Some(TCP_KEEPALIVE_RETRIES));
        assert_eq!(config.get_tcp_user_timeout(), Some(&TCP_USER_TIMEOUT));
    }

    #[test]
    fn connection_config_keeps_settings_given_in_url() {
        let config = connection_config(
            "postgres://maxio:maxio@db.example/maxio?keepalives_idle=60&tcp_user_timeout=30000",
        )
        .unwrap();

        assert_eq!(config.get_keepalives_idle(), Duration::from_secs(60));
        assert_eq!(
            config.get_tcp_user_timeout(),
            Some(&Duration::from_secs(30))
        );
        assert_eq!(
            config.get_keepalives_interval(),
            Some(TCP_KEEPALIVE_INTERVAL)
        );
    }

    #[test]
    fn connection_config_accepts_unix_socket_and_multi_host_urls() {
        let unix_socket =
            connection_config("postgres://maxio:maxio@/maxio?host=/var/run/postgresql").unwrap();
        assert_eq!(unix_socket.get_keepalives_idle(), TCP_KEEPALIVE_IDLE);

        connection_config("postgres://maxio:maxio@db1:5432,db2:5432/maxio").unwrap();
    }

    #[tokio::test]
    async fn pool_checkout_fails_when_no_connection_frees_up() {
        use testcontainers::ImageExt;
        use testcontainers::runners::AsyncRunner;
        use testcontainers_modules::postgres::Postgres;

        let postgres = Postgres::default()
            .with_tag("18-alpine")
            .start()
            .await
            .unwrap();
        let port = postgres.get_host_port_ipv4(5432).await.unwrap();
        let database_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let settings = PoolSettings {
            max_size: 1,
            prepared_statement_cache: true,
            wait_timeout: Duration::from_millis(200),
        };
        let pool = create_pool(&database_url, settings).await.unwrap();
        let _held_connection = pool.get().await.unwrap();

        let checkout = tokio::time::timeout(Duration::from_secs(5), pool.get())
            .await
            .expect("checkout must fail at the wait timeout instead of hanging");

        assert!(matches!(
            checkout,
            Err(deadpool::managed::PoolError::Timeout(_))
        ));
    }
}
