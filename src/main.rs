mod cli;
#[cfg(unix)]
mod fd_limit;

use maxio::{app, config, db, iam, server, storage};

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use clap::Parser;
use tracing_subscriber::EnvFilter;

/// Total time from a shutdown signal to exit. Kept under docker's default 10 s stop grace period.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(9);
/// How long in-flight requests may keep running after a shutdown signal before their
/// connections are closed. Leaves `MIN_PUBLISH_WAIT` of `SHUTDOWN_DEADLINE` for publish tasks.
const SHUTDOWN_DRAIN_DEADLINE: Duration = Duration::from_secs(8);
/// The least time shutdown gives running publish tasks before flushing the cache anyway.
const MIN_PUBLISH_WAIT: Duration = Duration::from_secs(1);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    let config = match cli::execute(cli).await? {
        Some(config) => config,
        None => return Ok(()),
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    #[cfg(unix)]
    fd_limit::raise_open_file_limit();

    if config.access_key == "maxioadmin" && config.secret_key == "maxioadmin" {
        anyhow::ensure!(
            config.allow_insecure_dev,
            "refusing to start with default credentials in production; set MAXIO_ACCESS_KEY/MAXIO_SECRET_KEY or use --allow-insecure-dev for local development"
        );
        tracing::warn!(
            "WARNING: Using default credentials because insecure development mode is enabled."
        );
    }

    let state = app::build_app_state(config.clone()).await?;
    let cache_for_shutdown = state.cache.clone();
    let storage_for_shutdown = Arc::clone(&state.storage);

    if let Err(e) = state.jobs.resume().await {
        tracing::warn!("resuming jobs failed: {e}");
    }
    state.jobs.spawn_schedules();

    let app = server::build_router(state);

    let addr = format!("{}:{}", config.address, config.port);
    let listener = server::bind_nodelay_listener(&addr).await?;
    if config.access_key == "maxioadmin" && config.secret_key == "maxioadmin" {
        tracing::warn!(
            "WARNING: Using default credentials because insecure development mode is enabled."
        );
    }

    tracing::info!("MaxIO v{} listening on {}", env!("CARGO_PKG_VERSION"), addr);
    tracing::info!("Access Key: {}", config.access_key);
    tracing::info!("Secret Key: [REDACTED]");
    tracing::info!("Data dir:   {}", config.data_dir);
    let display_host = if config.address == "0.0.0.0" {
        "localhost"
    } else {
        &config.address
    };
    tracing::info!("Web UI:     http://{}:{}/ui/", display_host, config.port);

    // The request drain and the publish wait both count down from this instant.
    let shutdown_started = Arc::new(OnceLock::<Instant>::new());
    let signal_started = Arc::clone(&shutdown_started);
    let (drain_started_sender, drain_started_receiver) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = signal_started.set(Instant::now());
        let _ = drain_started_sender.send(());
    });

    // Graceful shutdown waits for every open connection, so a stalled upload would hold the
    // process forever. Past the deadline the server future is dropped, which closes what is left.
    let drain_deadline = async {
        let _ = drain_started_receiver.await;
        tokio::time::sleep(SHUTDOWN_DRAIN_DEADLINE).await;
    };
    let serve_result = tokio::select! {
        result = serve => result,
        () = drain_deadline => {
            tracing::warn!(
                "shutdown drain deadline of {}s reached, closing remaining connections",
                SHUTDOWN_DRAIN_DEADLINE.as_secs()
            );
            Ok(())
        }
    };

    // Publish tasks outlive their requests, so wait for them before the cache is flushed. They get
    // whatever the drain left of the shared deadline, but never less than MIN_PUBLISH_WAIT.
    let shutdown_elapsed = shutdown_started
        .get()
        .map_or(Duration::ZERO, Instant::elapsed);
    let publish_wait = SHUTDOWN_DEADLINE
        .saturating_sub(shutdown_elapsed)
        .max(MIN_PUBLISH_WAIT);
    storage_for_shutdown.drain_publish_tasks(publish_wait).await;

    // Flush only after the drain so writes that landed during it are persisted.
    if let Some(cache) = cache_for_shutdown {
        if let Err(e) = cache.save_index().await {
            tracing::warn!("shutdown cache index save: {}", e);
        }
        if let Err(e) = cache.flush_dirty().await {
            tracing::warn!("shutdown writeback flush: {}", e);
        }
    }

    serve_result?;
    Ok(())
}

/// Resolves on the first shutdown request. SIGTERM (sent by `docker stop`) is handled like
/// Ctrl+C on unix so both drain instead of killing the process.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate_signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM signal handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.expect("failed to install CTRL+C signal handler");
            }
            _ = terminate_signal.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install CTRL+C signal handler");
    }
    tracing::info!("Shutdown signal received, draining connections...");
}
