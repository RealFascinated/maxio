//! Postgres for the test binaries: one container per binary, one database per test.
//!
//! The first test in a binary starts a Postgres container and migrates a template database on it.
//! Every test then clones that template into a fresh database, which keeps tests isolated without
//! starting a container each. The container is removed when the process exits: the `atexit` hook
//! covers normal returns, and testcontainers' `watchdog` feature covers SIGINT, SIGTERM and SIGQUIT.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use diesel::sql_types::{BigInt, Text};
use diesel::{QueryableByName, sql_query};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use maxio::config::PoolSettings;
use testcontainers::bollard::query_parameters::RemoveContainerOptions;
use testcontainers::core::{IntoContainerPort, Mount};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use testcontainers_modules::postgres::Postgres;

const TEMPLATE_DATABASE: &str = "maxio_template";

/// Pool size for test pools. Each test opens a few pools, so this keeps the total under the server's `max_connections=500`.
pub const TEST_POOL_SETTINGS: PoolSettings = PoolSettings {
    max_size: 4,
    prepared_statement_cache: true,
    wait_timeout: std::time::Duration::from_secs(30),
};

struct SharedPostgres {
    /// Held only so the container is never dropped; the `atexit` hook removes it.
    _container: ContainerAsync<Postgres>,
    port: u16,
}

static SHARED: tokio::sync::OnceCell<SharedPostgres> = tokio::sync::OnceCell::const_new();
static CONTAINER_ID: OnceLock<String> = OnceLock::new();
static NEXT_DATABASE: AtomicU64 = AtomicU64::new(0);

#[derive(QueryableByName)]
struct SessionCount {
    #[diesel(sql_type = BigInt)]
    sessions: i64,
}

/// Returns the URL of a fresh database with the current migrations applied.
///
/// Each call creates a new database, so the caller owns it exclusively.
pub async fn start_postgres() -> String {
    let shared = SHARED.get_or_init(start_shared).await;
    let name = format!(
        "maxio_test_{}",
        NEXT_DATABASE.fetch_add(1, Ordering::Relaxed)
    );
    let mut admin = establish(&admin_url(shared.port)).await;
    sql_query(format!(
        "CREATE DATABASE {name} TEMPLATE {TEMPLATE_DATABASE}"
    ))
    .execute(&mut admin)
    .await
    .unwrap();
    database_url(shared.port, &name)
}

/// Starts PgBouncer in transaction mode in front of the shared Postgres and returns it with a URL
/// for the database named in `direct_url`. Dropping the returned container removes it.
///
/// PgBouncer runs in its own container, so it reaches Postgres through the shared container's
/// bridge IP rather than the host-mapped port.
// The unit test crate includes this module but only the integration tests start PgBouncer.
#[allow(dead_code)]
pub async fn start_pgbouncer(direct_url: &str) -> (ContainerAsync<GenericImage>, String) {
    let shared = SHARED
        .get()
        .expect("start_postgres must run before start_pgbouncer");
    let bridge_ip = shared._container.get_bridge_ip_address().await.unwrap();
    let container = GenericImage::new("edoburu/pgbouncer", "v1.26.2-p0")
        .with_exposed_port(5432.tcp())
        .with_env_var("DB_HOST", bridge_ip.to_string())
        .with_env_var("DB_PORT", "5432")
        .with_env_var("DB_USER", "postgres")
        .with_env_var("DB_PASSWORD", "postgres")
        .with_env_var("AUTH_TYPE", "scram-sha-256")
        .with_env_var("LISTEN_PORT", "5432")
        .with_env_var("POOL_MODE", "transaction")
        .with_env_var("MAX_PREPARED_STATEMENTS", "200")
        .with_env_var("DEFAULT_POOL_SIZE", "3")
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let database = direct_url.rsplit('/').next().unwrap();
    let url = database_url(port, database);
    // The image's startup output is not a reliable signal, so poll until PgBouncer accepts a login.
    for _ in 0..100 {
        if AsyncPgConnection::establish(&url).await.is_ok() {
            return (container, url);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("PgBouncer did not accept connections");
}

async fn start_shared() -> SharedPostgres {
    let container = Postgres::default()
        .with_tag("18-alpine")
        // The image declares /var/lib/postgresql as a volume, so the tmpfs covers PGDATA (18 nests it below).
        .with_mount(Mount::tmpfs_mount("/var/lib/postgresql"))
        .with_label("maxio.test", "shared")
        .with_cmd([
            "postgres",
            "-c",
            "fsync=off",
            "-c",
            "full_page_writes=off",
            "-c",
            "synchronous_commit=off",
            "-c",
            "max_connections=500",
        ])
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    CONTAINER_ID
        .set(container.id().to_string())
        .expect("the shared container is started once per process");
    // SAFETY: the callback is a plain `extern "C"` fn that only reads a static and builds its own runtime.
    unsafe {
        libc::atexit(remove_shared_container);
    }

    let mut admin = establish(&admin_url(port)).await;
    sql_query(format!("CREATE DATABASE {TEMPLATE_DATABASE}"))
        .execute(&mut admin)
        .await
        .unwrap();
    maxio::db::run_migrations(&database_url(port, TEMPLATE_DATABASE))
        .await
        .unwrap();
    // The migration connection closes asynchronously on the server; cloning before it exits fails.
    while template_sessions(&mut admin).await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    SharedPostgres {
        _container: container,
        port,
    }
}

async fn template_sessions(admin: &mut AsyncPgConnection) -> i64 {
    sql_query("SELECT count(*) AS sessions FROM pg_stat_activity WHERE datname = $1")
        .bind::<Text, _>(TEMPLATE_DATABASE)
        .get_result::<SessionCount>(admin)
        .await
        .unwrap()
        .sessions
}

/// Removes the shared container when the process exits normally. `atexit` runs with no runtime,
/// so this builds a short-lived one and talks to the Docker daemon directly.
extern "C" fn remove_shared_container() {
    let Some(container_id) = CONTAINER_ID.get() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async {
        let Ok(docker) = testcontainers::bollard::Docker::connect_with_defaults() else {
            return;
        };
        let options = RemoveContainerOptions {
            force: true,
            ..Default::default()
        };
        let _ = docker.remove_container(container_id, Some(options)).await;
    });
}

async fn establish(url: &str) -> AsyncPgConnection {
    AsyncPgConnection::establish(url).await.unwrap()
}

fn admin_url(port: u16) -> String {
    database_url(port, "postgres")
}

fn database_url(port: u16, database: &str) -> String {
    format!("postgres://postgres:postgres@127.0.0.1:{port}/{database}")
}
