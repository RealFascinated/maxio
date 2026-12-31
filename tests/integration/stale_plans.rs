use std::sync::Arc;
use std::time::{Duration, Instant};

use diesel::result::QueryResult;
use diesel::{ExpressionMethods, QueryDsl, sql_query};
use diesel_async::async_connection_wrapper::AsyncConnectionWrapper;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use diesel_migrations::MigrationHarness;
use futures::future::join_all;
use maxio::db::schema::objects;
use maxio::db::{DbPool, MIGRATIONS, create_pool, run_migrations};
use tokio::sync::Barrier;

use crate::postgres::{TEST_POOL_SETTINGS, start_pgbouncer, start_postgres};

const LISTING_CONCURRENCY: usize = 30;
/// Collation the migrations never use, so switching to it changes the column's result type.
const ALTERED_COLLATION: &str = "default";
const RECOVERY_WINDOW: Duration = Duration::from_secs(10);

/// The listing as a typed diesel query: diesel only caches typed queries as prepared statements,
/// and a stale cached plan can only happen to a cached statement.
async fn load_listing(conn: &mut AsyncPgConnection) -> QueryResult<Vec<String>> {
    objects::table
        .select(objects::key)
        .filter(objects::key.gt(""))
        .order(objects::key.asc())
        .limit(10)
        .load::<String>(conn)
        .await
}

/// Runs the listing once on a pool connection, returning the error text when it fails.
async fn list_once(pool: &DbPool) -> Result<Vec<String>, String> {
    let mut conn = pool.get().await.map_err(|error| error.to_string())?;
    load_listing(&mut conn)
        .await
        .map_err(|error| error.to_string())
}

async fn list_concurrently(pool: &DbPool, count: usize) -> Vec<Result<Vec<String>, String>> {
    join_all((0..count).map(|_| list_once(pool))).await
}

/// Holds one connection per pool slot at the same time, so every connection prepares the listing.
async fn prime_every_connection(pool: &DbPool) {
    let slots = TEST_POOL_SETTINGS.max_size as usize;
    let barrier = Arc::new(Barrier::new(slots));
    let primings: Vec<_> = (0..slots)
        .map(|_| {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                let mut conn = pool.get().await.unwrap();
                barrier.wait().await;
                load_listing(&mut conn).await.unwrap();
            })
        })
        .collect();
    for priming in primings {
        priming.await.unwrap();
    }
}

async fn alter_key_collation(database_url: &str) {
    let mut conn = AsyncPgConnection::establish(database_url).await.unwrap();
    sql_query(format!(
        "ALTER TABLE objects ALTER COLUMN key TYPE TEXT COLLATE \"{ALTERED_COLLATION}\""
    ))
    .execute(&mut conn)
    .await
    .unwrap();
}

async fn revert_last_migration(database_url: &str) {
    let connection = AsyncPgConnection::establish(database_url).await.unwrap();
    let mut wrapper: AsyncConnectionWrapper<AsyncPgConnection> =
        AsyncConnectionWrapper::from(connection);
    tokio::task::spawn_blocking(move || {
        wrapper.revert_last_migration(MIGRATIONS).unwrap();
    })
    .await
    .unwrap();
}

/// Checks that the change breaks listings on a primed pool, then that they recover within the window.
async fn assert_listings_recover(pool: &DbPool) {
    let first_wave = list_concurrently(pool, LISTING_CONCURRENCY).await;
    assert!(
        first_wave.iter().any(|result| result.is_err()),
        "the change must break a primed plan: {first_wave:?}"
    );

    // A session that was busy when recovery ran can keep its stale plan a little longer, so
    // recovered means one whole concurrent wave passes.
    let deadline = Instant::now() + RECOVERY_WINDOW;
    loop {
        let wave = list_concurrently(pool, LISTING_CONCURRENCY).await;
        if wave.iter().all(|result| result.is_ok()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "listings still failing {RECOVERY_WINDOW:?} after the change: {wave:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn listings_work_through_pgbouncer_after_migration_changes_key_collation() {
    let database_url = start_postgres().await;
    let (_pgbouncer, pgbouncer_url) = start_pgbouncer(&database_url).await;
    let old_pool = create_pool(&pgbouncer_url, TEST_POOL_SETTINGS)
        .await
        .unwrap();
    prime_every_connection(&old_pool).await;

    revert_last_migration(&database_url).await;
    alter_key_collation(&database_url).await;
    run_migrations(&pgbouncer_url).await.unwrap();

    let new_pool = create_pool(&pgbouncer_url, TEST_POOL_SETTINGS)
        .await
        .unwrap();
    for result in list_concurrently(&new_pool, LISTING_CONCURRENCY).await {
        result.expect("listing must not fail after the migration");
    }
}

#[tokio::test]
async fn listings_recover_through_pgbouncer_after_key_collation_changes() {
    let database_url = start_postgres().await;
    let (_pgbouncer, pgbouncer_url) = start_pgbouncer(&database_url).await;
    let pool = create_pool(&pgbouncer_url, TEST_POOL_SETTINGS)
        .await
        .unwrap();
    prime_every_connection(&pool).await;

    alter_key_collation(&database_url).await;

    assert_listings_recover(&pool).await;
}

#[tokio::test]
async fn listings_recover_without_pgbouncer_after_key_collation_changes() {
    let database_url = start_postgres().await;
    let pool = create_pool(&database_url, TEST_POOL_SETTINGS)
        .await
        .unwrap();
    prime_every_connection(&pool).await;

    alter_key_collation(&database_url).await;

    assert_listings_recover(&pool).await;
}
