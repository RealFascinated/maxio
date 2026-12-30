pub mod bucket_cache;
pub mod context;
pub mod multipart_cache;
pub mod object_read_cache;
pub mod repos;
pub mod schema;

pub use bucket_cache::{BucketCache, CachedBucketEntry};
pub use context::DbContext;

use std::time::Duration;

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

use crate::config::PoolSettings;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("src/db/migrations");

pub type DbPool = Pool<AsyncPgConnection>;

/// How long one connection attempt may wait for the database to answer its handshake.
const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Opens a connection, failing if the server accepts TCP but never answers.
///
/// `AsyncPgConnection::establish` has no timeout of its own, so a stalled database (e.g. a
/// paused container) would otherwise hang startup and pool checkouts forever.
async fn establish_with_timeout(
    database_url: &str,
    timeout: Duration,
) -> ConnectionResult<AsyncPgConnection> {
    match tokio::time::timeout(timeout, AsyncPgConnection::establish(database_url)).await {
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
    manager_config.custom_setup = Box::new(move |url| {
        async move {
            let mut conn = establish_with_timeout(url, DATABASE_CONNECT_TIMEOUT).await?;
            conn.set_prepared_statement_cache_size(cache_size);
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
        .build()?;
    Ok(pool)
}

pub async fn run_migrations(database_url: &str) -> Result<(), anyhow::Error> {
    let conn = establish_with_timeout(database_url, DATABASE_CONNECT_TIMEOUT).await?;
    tokio::task::spawn_blocking(move || {
        let mut wrapper: AsyncConnectionWrapper<AsyncPgConnection> =
            AsyncConnectionWrapper::from(conn);
        wrapper
            .run_pending_migrations(MIGRATIONS)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("migration failed: {e}"))
    })
    .await??;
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
}
