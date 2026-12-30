#![allow(
    clippy::collapsible_if,
    clippy::redundant_closure,
    clippy::redundant_pattern_matching,
    clippy::needless_borrows_for_generic_args,
    clippy::io_other_error,
    clippy::if_same_then_else,
    clippy::manual_pattern_char_comparison,
    clippy::derivable_impls,
    clippy::items_after_test_module,
    clippy::overly_complex_bool_expr,
    clippy::too_many_arguments,
    clippy::new_without_default,
    clippy::needless_bool,
    clippy::collapsible_else_if
)]

mod api;
mod app;
mod auth;
mod cache;
mod cli;
mod config;
mod db;
mod embedded;
mod error;
#[cfg(unix)]
mod fd_limit;
mod iam;
mod jobs;
mod metrics;
mod perf;
mod server;
mod stats;
mod storage;
mod xml;

use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;
use tracing_subscriber::EnvFilter;

/// How long in-flight requests may keep running after a shutdown signal before their
/// connections are closed. Kept under docker's default 10 s stop grace period.
const SHUTDOWN_DRAIN_DEADLINE: Duration = Duration::from_secs(8);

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

    if config.access_key == "maxioadmin"
        && config.secret_key == "maxioadmin"
        && !config.allow_insecure_dev
    {
        anyhow::bail!(
            "refusing to start with default credentials in production; set MAXIO_ACCESS_KEY/MAXIO_SECRET_KEY or use --allow-insecure-dev for local development"
        );
    }

    let state = app::build_app_state(config.clone()).await?;
    let cache_for_shutdown = state.cache.clone();

    if let Err(e) = state.jobs.resume().await {
        tracing::warn!("resuming jobs failed: {e}");
    }
    state.jobs.spawn_schedules();

    let app = server::build_router(state);

    let addr = format!("{}:{}", config.address, config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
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

    let (drain_started_sender, drain_started_receiver) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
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
