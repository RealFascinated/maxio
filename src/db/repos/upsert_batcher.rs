use std::collections::HashMap;
use std::sync::Arc;

use crate::db::DbPool;
use crate::db::schema::objects;
use crate::storage::{ObjectMeta, StorageError};
use diesel::pg::Pg;
use diesel::prelude::*;
use diesel::query_builder::{AstPass, QueryFragment};
use diesel::result::QueryResult;
use diesel::sql_types::{Array, Text, Uuid as SqlUuid};
use diesel::upsert::excluded;
use diesel_async::methods::ExecuteDsl;
use diesel_async::{AsyncConnection, RunQueryDsl};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

use super::{clear_object_side_rows, db_err, do_upsert_object, get_conn, part_sizes_to_db};

/// Inserts one checksum row per `(bucket_id, key, algorithm, value)` entry. Callers run it after
/// the upsert and clear in the same transaction, so the previous checksum rows are already gone.
async fn insert_object_checksums(
    conn: &mut diesel_async::AsyncPgConnection,
    checksums: &[(Uuid, &str, &str, &str)],
) -> Result<(), diesel::result::Error> {
    if checksums.is_empty() {
        return Ok(());
    }
    ExecuteDsl::execute(
        InsertObjectChecksums {
            bucket_ids: checksums.iter().map(|(bucket_id, ..)| *bucket_id).collect(),
            keys: checksums.iter().map(|(_, key, _, _)| *key).collect(),
            algorithms: checksums
                .iter()
                .map(|(_, _, algorithm, _)| *algorithm)
                .collect(),
            values: checksums.iter().map(|(_, _, _, value)| *value).collect(),
        },
        conn,
    )
    .await?;
    Ok(())
}

/// The checksum insert as a typed fragment rather than `sql_query`, so diesel-async can cache its
/// prepared statement. `sql_query` is never cached and would be re-parsed on every flush.
#[derive(diesel::QueryId)]
struct InsertObjectChecksums<'a> {
    bucket_ids: Vec<Uuid>,
    keys: Vec<&'a str>,
    algorithms: Vec<&'a str>,
    values: Vec<&'a str>,
}

/// Inserts the checksum rows of a flushed batch in one statement. Joining on bucket and key finds
/// the objects the upsert just wrote, so no ids need to come back from it. The arrays are bound,
/// never spliced into the SQL text.
impl QueryFragment<Pg> for InsertObjectChecksums<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql(
            "
    INSERT INTO object_checksums (object_id, algorithm, value)
    SELECT objects.id, target.algorithm, target.value
    FROM unnest(",
        );
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.bucket_ids)?;
        pass.push_sql(", ");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(", ");
        pass.push_bind_param::<Array<Text>, _>(&self.algorithms)?;
        pass.push_sql(", ");
        pass.push_bind_param::<Array<Text>, _>(&self.values)?;
        pass.push_sql(
            ")
        AS target(bucket_id, key, algorithm, value)
    JOIN objects ON objects.bucket_id = target.bucket_id AND objects.key = target.key",
        );
        Ok(())
    }
}

/// Upper bound on rows per statement; keeps bind parameters far below Postgres' 65535 limit.
const MAX_BATCH: usize = 128;

/// Concurrent flushers. Batches stay parallel across connections while each still gets one commit.
const WORKERS: usize = 8;

struct PendingUpsert {
    bucket_id: Uuid,
    meta: ObjectMeta,
    last_modified: chrono::DateTime<chrono::Utc>,
    reply: oneshot::Sender<Result<(), StorageError>>,
}

/// Group commit for plain object upserts.
///
/// Every PUT used to be its own transaction, so concurrent writers serialized on one WAL flush
/// each. Concurrent upserts are now coalesced into a single multi-row `INSERT .. ON CONFLICT`
/// (one round trip, one commit). Callers still wait for the commit, so durability is unchanged.
/// Each flush clears the tag, ACL and checksum rows of its keys in the same transaction as the
/// upsert, so an overwrite never keeps the previous object's side rows. Batched objects carry no
/// tags or ACL, so the clear is one statement for the whole batch, and the checksums they do carry
/// are inserted by one more statement in that transaction.
pub struct UpsertBatcher {
    queue: mpsc::UnboundedSender<PendingUpsert>,
}

impl UpsertBatcher {
    pub fn spawn(pool: Arc<DbPool>) -> Self {
        let (queue, receiver) = mpsc::unbounded_channel();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..WORKERS {
            tokio::spawn(run_worker(Arc::clone(&pool), Arc::clone(&receiver)));
        }
        Self { queue }
    }

    pub async fn upsert(
        &self,
        bucket_id: Uuid,
        meta: &ObjectMeta,
        last_modified: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StorageError> {
        let (reply, response) = oneshot::channel();
        self.queue
            .send(PendingUpsert {
                bucket_id,
                meta: meta.clone(),
                last_modified,
                reply,
            })
            .map_err(|_| db_err("object upsert worker stopped"))?;
        response
            .await
            .map_err(|_| db_err("object upsert worker stopped"))?
    }
}

async fn run_worker(
    pool: Arc<DbPool>,
    receiver: Arc<Mutex<mpsc::UnboundedReceiver<PendingUpsert>>>,
) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    loop {
        // The lock is released before flushing so other workers can collect the next batch.
        if receiver.lock().await.recv_many(&mut batch, MAX_BATCH).await == 0 {
            return;
        }
        flush(&pool, &mut batch).await;
    }
}

async fn flush(pool: &DbPool, batch: &mut Vec<PendingUpsert>) {
    let mut conn = match get_conn(pool).await {
        Ok(conn) => conn,
        Err(e) => {
            let message = e.to_string();
            for pending in batch.drain(..) {
                let _ = pending.reply.send(Err(db_err(&message)));
            }
            return;
        }
    };

    // ON CONFLICT cannot touch the same row twice in one statement: the last write per key wins.
    let latest: HashMap<(Uuid, &str), usize> = batch
        .iter()
        .enumerate()
        .map(|(index, p)| ((p.bucket_id, p.meta.key.as_str()), index))
        .collect();
    let winners: Vec<&PendingUpsert> = batch
        .iter()
        .enumerate()
        .filter(|(index, p)| latest[&(p.bucket_id, p.meta.key.as_str())] == *index)
        .map(|(_, p)| p)
        .collect();
    let rows: Vec<_> = winners
        .iter()
        .map(|p| {
            (
                objects::id.eq(Uuid::now_v7()),
                objects::bucket_id.eq(p.bucket_id),
                objects::key.eq(&p.meta.key),
                objects::size.eq(p.meta.size as i64),
                objects::etag.eq(&p.meta.etag),
                objects::content_type.eq(&p.meta.content_type),
                objects::last_modified.eq(p.last_modified),
                objects::owner_id.eq(&p.meta.owner_id),
                objects::owner_display_name.eq(&p.meta.owner_display_name),
                objects::version_id.eq(&p.meta.version_id),
                objects::is_delete_marker.eq(p.meta.is_delete_marker),
                objects::is_folder_marker.eq(p.meta.key.ends_with('/')),
                objects::part_sizes.eq(part_sizes_to_db(p.meta.part_sizes.as_deref())),
                objects::compressed_size.eq(p.meta.compressed_size.map(|s| s as i64)),
            )
        })
        .collect();

    let targets: Vec<(Uuid, &str)> = batch
        .iter()
        .map(|p| (p.bucket_id, p.meta.key.as_str()))
        .collect();
    let checksums: Vec<(Uuid, &str, &str, &str)> = winners
        .iter()
        .filter_map(
            |p| match (p.meta.checksum_algorithm, p.meta.checksum_value.as_deref()) {
                (Some(algorithm), Some(value)) => {
                    Some((p.bucket_id, p.meta.key.as_str(), algorithm.db_name(), value))
                }
                _ => None,
            },
        )
        .collect();
    let result = conn
        .transaction::<_, diesel::result::Error, _>(async |conn| {
            diesel::insert_into(objects::table)
                .values(&rows)
                .on_conflict((objects::bucket_id, objects::key))
                .do_update()
                .set((
                    objects::size.eq(excluded(objects::size)),
                    objects::etag.eq(excluded(objects::etag)),
                    objects::content_type.eq(excluded(objects::content_type)),
                    objects::last_modified.eq(excluded(objects::last_modified)),
                    objects::owner_id.eq(excluded(objects::owner_id)),
                    objects::owner_display_name.eq(excluded(objects::owner_display_name)),
                    objects::version_id.eq(excluded(objects::version_id)),
                    objects::is_delete_marker.eq(excluded(objects::is_delete_marker)),
                    objects::is_folder_marker.eq(excluded(objects::is_folder_marker)),
                    objects::part_sizes.eq(excluded(objects::part_sizes)),
                    objects::compressed_size.eq(excluded(objects::compressed_size)),
                ))
                .execute(conn)
                .await?;
            // After the upsert, so its row locks order concurrent writers of the same keys.
            clear_object_side_rows(conn, &targets).await?;
            insert_object_checksums(conn, &checksums).await?;
            Ok(())
        })
        .await;
    drop(rows);

    match result {
        Ok(()) => {
            for pending in batch.drain(..) {
                let _ = pending.reply.send(Ok(()));
            }
        }
        Err(e) => {
            // One bad row must not fail its neighbours: retry each upsert on its own.
            tracing::warn!("batched object upsert failed, retrying individually: {e}");
            for pending in batch.drain(..) {
                let outcome = do_upsert_object(
                    &mut conn,
                    pending.bucket_id,
                    &pending.meta,
                    pending.last_modified,
                )
                .await;
                let _ = pending.reply.send(outcome);
            }
        }
    }
}
