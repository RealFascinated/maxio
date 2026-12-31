//! Recovery from prepared statements that outlive a schema change.
//!
//! When a migration changes a column's type or collation, every server session that prepared a
//! query on that column before the change fails it with "cached plan must not change result type",
//! and keeps failing it. PgBouncer in transaction mode keeps such sessions alive across MaxIO
//! restarts, so a restart does not clear them. Terminating the idle sessions does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::anyhow;
use diesel::connection::InstrumentationEvent;
use diesel::result::Error;
use diesel_async::{AsyncConnection, AsyncPgConnection};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use super::{DATABASE_CONNECT_TIMEOUT, connection_config};

/// Message of the error a stale cached plan raises. Diesel exposes no SQLSTATE for it, so the
/// message is matched exactly.
const STALE_PLAN_MESSAGE: &str = "cached plan must not change result type";

/// Terminates the idle sessions of this database user, then the session running this batch.
///
/// Sent as one simple-protocol batch, so PgBouncer runs all of it on one server connection rather
/// than handing the statements to different ones. The last statement ends its own session, so the
/// server answers with ADMIN_SHUTDOWN (57P01); that is the success result. Terminated sessions
/// reconnect on demand. Each termination waits up to a second for the session to end, so a query
/// sent after this returns does not land on one that is still closing.
pub async fn close_idle_sessions(database_url: &str) -> Result<(), anyhow::Error> {
    let config = connection_config(database_url)?;
    let close = async {
        let (client, connection) = config.connect(NoTls).await?;
        tokio::spawn(connection);
        client
            .batch_execute(
                "SELECT pg_terminate_backend(pid, 1000) FROM pg_stat_activity \
                 WHERE datname = current_database() AND usename = current_user \
                 AND state = 'idle' AND pid <> pg_backend_pid(); \
                 SELECT pg_terminate_backend(pg_backend_pid());",
            )
            .await
    };
    let outcome = tokio::time::timeout(DATABASE_CONNECT_TIMEOUT, close)
        .await
        .map_err(|_elapsed| {
            anyhow!("closing idle sessions did not finish within {DATABASE_CONNECT_TIMEOUT:?}")
        })?;
    match outcome {
        Err(error) if error.code() == Some(&SqlState::ADMIN_SHUTDOWN) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(anyhow!("the batch did not end its own session")),
    }
}

/// Starts a recovery whenever a query on this connection fails with a stale cached plan.
///
/// `recovery_in_flight` is shared by every connection of one pool, so a burst of stale errors
/// starts one recovery rather than one per connection. It is cleared when the recovery ends,
/// whether or not it succeeded.
pub fn watch_for_stale_plans(
    conn: &mut AsyncPgConnection,
    database_url: String,
    recovery_in_flight: Arc<AtomicBool>,
) {
    conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        let InstrumentationEvent::FinishQuery {
            error: Some(Error::DatabaseError(_, information)),
            ..
        } = event
        else {
            return;
        };
        if information.message() != STALE_PLAN_MESSAGE {
            return;
        }
        if recovery_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        tracing::warn!("query hit a stale cached plan; closing idle database sessions to recover");
        let database_url = database_url.clone();
        let recovery_in_flight = Arc::clone(&recovery_in_flight);
        tokio::spawn(async move {
            if let Err(error) = close_idle_sessions(&database_url).await {
                tracing::warn!("closing idle sessions failed: {error:#}");
            }
            recovery_in_flight.store(false, Ordering::Release);
        });
    });
}
