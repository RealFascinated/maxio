use std::collections::{BTreeSet, HashMap, HashSet};

use crate::db::DbContext;
use crate::db::schema::{
    object_version_acl_grants, object_version_checksums, object_version_tags, object_versions,
    objects,
};
use crate::storage::{ChecksumAlgorithm, ObjectMeta, StorageError, VersioningState};
use chrono::{DateTime, Utc};
use diesel::dsl::sql;
use diesel::pg::Pg;
use diesel::prelude::*;
use diesel::query_builder::{AstPass, QueryFragment};
use diesel::result::QueryResult;
use diesel::sql_types::{Array, Text, Timestamptz, Uuid as SqlUuid};
use diesel_async::methods::ExecuteDsl;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::objects::{
    ObjectRow, row_into_meta, row_into_read_meta, upsert_object_in_transaction,
    write_through_read_cache,
};
use super::{
    AclGrantRow, db_err, encode_grantee, format_ts, get_conn, grants_to_acl, parse_ts,
    part_sizes_from_db, part_sizes_to_db, permission_to_db, prefix_upper_bound, resolve_bucket_id,
};

#[derive(Debug, Clone)]
pub struct VersionsPage {
    pub items: Vec<ListedVersion>,
    pub is_truncated: bool,
    pub next_key_marker: Option<String>,
    pub next_version_id_marker: Option<String>,
}

/// One entry of a ListObjectVersions page. `is_latest` marks the key's current entry.
#[derive(Debug, Clone)]
pub struct ListedVersion {
    pub meta: ObjectMeta,
    pub is_latest: bool,
}

/// A write to one key, committed by `commit_key_write`. A real-id delete marker is a `Version`
/// whose meta has `is_delete_marker` set: it takes the same path as a regular version.
#[derive(Debug, Clone, Copy)]
pub enum KeyWrite<'a> {
    Version(&'a ObjectMeta),
    /// The current null object: a PUT in an unversioned or suspended bucket. Its version id is `None`.
    NullObject(&'a ObjectMeta),
    /// The `null` delete marker a DELETE leaves in a suspended bucket.
    NullDeleteMarker(&'a ObjectMeta),
}

impl KeyWrite<'_> {
    fn meta(&self) -> &ObjectMeta {
        match *self {
            KeyWrite::Version(meta)
            | KeyWrite::NullObject(meta)
            | KeyWrite::NullDeleteMarker(meta) => meta,
        }
    }
}

/// What the blob side of a committed write must do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitOutcome {
    /// A noncurrent `null` version was removed, so its `null.data` file is no longer referenced.
    pub removed_null_version: bool,
}

/// A row removed by `delete_object_versions_batch`.
#[derive(Debug, Clone)]
pub struct DeletedVersion {
    pub key: String,
    pub version_id: String,
    /// The removed row was the key's current entry, so the key was repointed.
    pub current_changed: bool,
    pub is_delete_marker: bool,
}

/// Where an entry sorts among its key's entries. The derived order puts `CurrentNull` above every
/// `Entry`, so the current null object heads its key, as a current row does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VersionOrder {
    Entry(String),
    CurrentNull,
}

/// Newest-first order of a key's `object_versions` rows, in SQL. Matches the expression of
/// `object_versions_bucket_key_order_idx`, so lookups by it use that index.
fn version_order_sql() -> diesel::expression::SqlLiteral<Text> {
    sql::<Text>(r#"COALESCE(null_order, version_id COLLATE "C")"#)
}

/// `null_order` for a null row whose data was written at `last_modified`. It has the same shape as
/// a version id, so it sorts among real versions by time.
fn null_order_for(last_modified: DateTime<Utc>) -> String {
    format!("{:016}-00000000", last_modified.timestamp_micros())
}

/// Which entries of a marker's key come after the marker in a listing.
enum KeyFollowers {
    /// The marker has no version id, so the rest of its key is skipped.
    Nothing,
    /// The entries whose order is below this value.
    Below(String),
    /// Every entry of the key. Used when the marker is the current null object, which heads its key.
    All,
}

/// Inserts a version row with its tag, ACL and checksum rows. `version_id` is passed separately
/// because a null object carries no version id on its `objects` row.
async fn insert_version_row(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    meta: &ObjectMeta,
    version_id: &str,
    is_current: bool,
    null_order: Option<&str>,
) -> Result<Uuid, StorageError> {
    let last_modified = parse_ts(&meta.last_modified)?;
    let noncurrent_since = if is_current { None } else { Some(Utc::now()) };

    let row_id: Uuid = diesel::insert_into(object_versions::table)
        .values((
            object_versions::id.eq(Uuid::new_v4()),
            object_versions::bucket_id.eq(bucket_id),
            object_versions::key.eq(&meta.key),
            object_versions::version_id.eq(version_id),
            object_versions::size.eq(meta.size as i64),
            object_versions::etag.eq(&meta.etag),
            object_versions::content_type.eq(&meta.content_type),
            object_versions::last_modified.eq(last_modified),
            object_versions::owner_id.eq(&meta.owner_id),
            object_versions::owner_display_name.eq(&meta.owner_display_name),
            object_versions::is_delete_marker.eq(meta.is_delete_marker),
            object_versions::is_folder_marker.eq(meta.key.ends_with('/')),
            object_versions::part_sizes.eq(part_sizes_to_db(meta.part_sizes.as_deref())),
            object_versions::compressed_size.eq(meta.compressed_size.map(|s| s as i64)),
            object_versions::is_current.eq(is_current),
            object_versions::noncurrent_since.eq(noncurrent_since),
            object_versions::null_order.eq(null_order),
        ))
        .on_conflict((
            object_versions::bucket_id,
            object_versions::key,
            object_versions::version_id,
        ))
        .do_update()
        .set((
            object_versions::size.eq(meta.size as i64),
            object_versions::etag.eq(&meta.etag),
            object_versions::content_type.eq(&meta.content_type),
            object_versions::last_modified.eq(last_modified),
            object_versions::owner_id.eq(&meta.owner_id),
            object_versions::owner_display_name.eq(&meta.owner_display_name),
            object_versions::is_delete_marker.eq(meta.is_delete_marker),
            object_versions::is_folder_marker.eq(meta.key.ends_with('/')),
            object_versions::part_sizes.eq(part_sizes_to_db(meta.part_sizes.as_deref())),
            object_versions::compressed_size.eq(meta.compressed_size.map(|s| s as i64)),
            object_versions::is_current.eq(is_current),
        ))
        .returning(object_versions::id)
        .get_result(conn)
        .await
        .map_err(db_err)?;

    if meta.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        replace_version_tags(conn, row_id, meta.tags.as_ref()).await?;
    }
    if meta.acl.is_some() {
        replace_version_acl(conn, row_id, meta.acl.as_ref()).await?;
    }
    if meta.checksum_algorithm.is_some() && meta.checksum_value.is_some() {
        replace_version_checksum(
            conn,
            row_id,
            meta.checksum_algorithm,
            meta.checksum_value.as_deref(),
        )
        .await?;
    }

    Ok(row_id)
}

/// Clears the current flag on the version rows of `keys`. The `objects` rows are not touched.
async fn demote_current_entries(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    keys: Vec<&str>,
) -> Result<(), StorageError> {
    ExecuteDsl::execute(
        DemoteCurrentEntries {
            bucket_id,
            keys,
            noncurrent_since: Utc::now(),
        },
        conn,
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The demotion as a typed fragment rather than a diesel `update`: diesel never caches an update
/// as a prepared statement, so every write would re-plan it. The static query id lets diesel-async
/// cache it.
#[derive(diesel::QueryId)]
struct DemoteCurrentEntries<'a> {
    bucket_id: Uuid,
    keys: Vec<&'a str>,
    noncurrent_since: DateTime<Utc>,
}

/// The SQL is split around its bind parameters: every value is bound, never spliced into the text.
impl QueryFragment<Pg> for DemoteCurrentEntries<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql("UPDATE object_versions SET is_current = FALSE, noncurrent_since = ");
        pass.push_bind_param::<Timestamptz, _>(&self.noncurrent_since)?;
        pass.push_sql(" WHERE bucket_id = ");
        pass.push_bind_param::<SqlUuid, _>(&self.bucket_id)?;
        pass.push_sql(" AND key = ANY(");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(") AND is_current = TRUE");
        Ok(())
    }
}

/// Keeps the current null object as the key's `null` row before a versioned write replaces it.
/// Its tags, ACL and checksum move with it. An older `null` row for the key is replaced, so the
/// new row's order and `noncurrent_since` are its own. The caller overwrites the `objects` row.
async fn demote_null_object(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    row: ObjectRow,
) -> Result<(), StorageError> {
    let null_order = null_order_for(row.last_modified);
    let meta = row_into_meta(conn, row).await?;
    delete_null_version_row(conn, bucket_id, &meta.key).await?;
    insert_version_row(conn, bucket_id, &meta, "null", false, Some(&null_order)).await?;
    Ok(())
}

/// Takes the transaction-scoped advisory lock of each key, in the order given. Unlike the `objects`
/// row lock, it also serializes writes to a key that has no `objects` row yet. Callers locking
/// several keys pass them sorted, so two transactions cannot deadlock.
async fn lock_keys(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    keys: Vec<&str>,
) -> Result<(), StorageError> {
    ExecuteDsl::execute(
        LockKeys {
            bucket_id: bucket_id.to_string(),
            keys,
        },
        conn,
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The advisory locks as a typed fragment, for the same reason as `DemoteCurrentEntries`: a raw
/// `sql_query` is never cached as a prepared statement.
#[derive(diesel::QueryId)]
struct LockKeys<'a> {
    bucket_id: String,
    keys: Vec<&'a str>,
}

/// The SQL is split around its bind parameters: the bucket and the key array are bound, never
/// spliced into the text.
impl QueryFragment<Pg> for LockKeys<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql("SELECT pg_advisory_xact_lock(hashtextextended(");
        pass.push_bind_param::<Text, _>(&self.bucket_id)?;
        pass.push_sql(" || '/' || key, 0)) FROM unnest(");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(") AS locked(key)");
        Ok(())
    }
}

/// Removes the key's `null` row, if any, and reports whether one existed.
async fn delete_null_version_row(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    key: &str,
) -> Result<bool, StorageError> {
    let deleted = diesel::delete(
        object_versions::table
            .filter(object_versions::bucket_id.eq(bucket_id))
            .filter(object_versions::key.eq(key))
            .filter(object_versions::version_id.eq("null")),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(deleted > 0)
}

/// Applies one write to a key in one transaction. The `objects` row is locked first, so the
/// current entry read here is the one the write replaces.
pub async fn commit_key_write(
    ctx: &DbContext,
    bucket_name: &str,
    write: KeyWrite<'_>,
) -> Result<CommitOutcome, StorageError> {
    let key = write.meta().key.as_str();
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let (outcome, updates) = conn
        .transaction::<_, StorageError, _>(async |conn| {
            let mut updates = Vec::new();
            lock_keys(conn, bucket_id, vec![key]).await?;
            let current: Option<ObjectRow> = objects::table
                .filter(objects::bucket_id.eq(bucket_id))
                .filter(objects::key.eq(key))
                .for_update()
                .select(ObjectRow::as_select())
                .first(conn)
                .await
                .optional()
                .map_err(db_err)?;

            let outcome = match write {
                KeyWrite::Version(meta) => {
                    let version_id = meta
                        .version_id
                        .as_deref()
                        .ok_or_else(|| db_err("version write requires version_id"))?;
                    if let Some(row) = current.filter(|row| row.version_id.is_none()) {
                        demote_null_object(conn, bucket_id, row).await?;
                    }
                    demote_current_entries(conn, bucket_id, vec![key]).await?;
                    insert_version_row(conn, bucket_id, meta, version_id, true, None).await?;
                    if meta.is_delete_marker {
                        clear_object_row(conn, bucket_id, key).await?;
                        updates.push(ReadCacheUpdate::Absent(key.to_string()));
                    } else {
                        let last_modified = parse_ts(&meta.last_modified)?;
                        upsert_object_in_transaction(conn, bucket_id, meta, last_modified)
                            .await
                            .map_err(db_err)?;
                        updates.push(ReadCacheUpdate::Current(Box::new(meta.clone())));
                    }
                    CommitOutcome {
                        removed_null_version: false,
                    }
                }
                KeyWrite::NullObject(meta) => {
                    let removed_null_version =
                        delete_null_version_row(conn, bucket_id, key).await?;
                    demote_current_entries(conn, bucket_id, vec![key]).await?;
                    let last_modified = parse_ts(&meta.last_modified)?;
                    upsert_object_in_transaction(conn, bucket_id, meta, last_modified)
                        .await
                        .map_err(db_err)?;
                    updates.push(ReadCacheUpdate::Current(Box::new(meta.clone())));
                    CommitOutcome {
                        removed_null_version,
                    }
                }
                KeyWrite::NullDeleteMarker(meta) => {
                    let removed_null_version =
                        delete_null_version_row(conn, bucket_id, key).await?;
                    demote_current_entries(conn, bucket_id, vec![key]).await?;
                    clear_object_row(conn, bucket_id, key).await?;
                    let last_modified = parse_ts(&meta.last_modified)?;
                    let null_order = null_order_for(last_modified);
                    insert_version_row(conn, bucket_id, meta, "null", true, Some(&null_order))
                        .await?;
                    updates.push(ReadCacheUpdate::Absent(key.to_string()));
                    CommitOutcome {
                        removed_null_version,
                    }
                }
            };
            Ok((outcome, updates))
        })
        .await?;

    apply_read_cache_updates(ctx, bucket_name, updates);
    Ok(outcome)
}

/// A delete marker row for `commit_delete_markers`.
#[derive(Insertable)]
#[diesel(table_name = object_versions)]
struct NewDeleteMarker<'a> {
    id: Uuid,
    bucket_id: Uuid,
    key: &'a str,
    version_id: &'a str,
    size: i64,
    etag: &'static str,
    content_type: &'static str,
    last_modified: DateTime<Utc>,
    owner_id: &'a str,
    owner_display_name: &'a str,
    is_delete_marker: bool,
    is_folder_marker: bool,
    is_current: bool,
    null_order: Option<String>,
}

/// Writes one delete marker per key of a DeleteObjects batch, in one transaction: the batch form
/// of the marker branches of `commit_key_write`. `markers` are sorted by key with unique keys, and
/// each carries its version id and `last_modified`. Enabled buckets keep each key's null version,
/// first moving a current null object to a `null` row. Suspended buckets replace each key's null
/// version with the `null` marker. Callers pass a non-empty batch of an enabled or suspended bucket.
pub async fn commit_delete_markers(
    ctx: &DbContext,
    bucket_name: &str,
    markers: &[ObjectMeta],
    versioning: VersioningState,
) -> Result<(), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let mut rows = Vec::with_capacity(markers.len());
    for marker in markers {
        let version_id = marker
            .version_id
            .as_deref()
            .ok_or_else(|| db_err("delete marker requires version_id"))?;
        let last_modified = parse_ts(&marker.last_modified)?;
        rows.push(NewDeleteMarker {
            id: Uuid::new_v4(),
            bucket_id,
            key: &marker.key,
            version_id,
            size: 0,
            etag: "",
            content_type: "",
            last_modified,
            owner_id: &marker.owner_id,
            owner_display_name: &marker.owner_display_name,
            is_delete_marker: true,
            is_folder_marker: marker.key.ends_with('/'),
            is_current: true,
            null_order: (version_id == "null").then(|| null_order_for(last_modified)),
        });
    }
    let keys: Vec<&str> = markers.iter().map(|marker| marker.key.as_str()).collect();
    let now = Utc::now();

    conn.transaction::<_, StorageError, _>(async |conn| {
        lock_keys(conn, bucket_id, keys.clone()).await?;
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .filter(objects::key.eq_any(&keys))
            .order(objects::key.asc())
            .for_update()
            .select(objects::key)
            .load::<String>(conn)
            .await
            .map_err(db_err)?;

        match versioning {
            VersioningState::Enabled => {
                ExecuteDsl::execute(
                    DropShadowedNullRows {
                        bucket_id,
                        keys: keys.clone(),
                    },
                    conn,
                )
                .await
                .map_err(db_err)?;
                ExecuteDsl::execute(
                    DemoteCurrentNulls {
                        bucket_id,
                        keys: keys.clone(),
                        noncurrent_since: now,
                    },
                    conn,
                )
                .await
                .map_err(db_err)?;
            }
            VersioningState::Suspended => {
                diesel::delete(
                    object_versions::table
                        .filter(object_versions::bucket_id.eq(bucket_id))
                        .filter(object_versions::key.eq_any(&keys))
                        .filter(object_versions::version_id.eq("null")),
                )
                .execute(conn)
                .await
                .map_err(db_err)?;
            }
            VersioningState::Unversioned => {
                return Err(db_err("delete markers need a versioned bucket"));
            }
        }

        demote_current_entries(conn, bucket_id, keys.clone()).await?;
        diesel::insert_into(object_versions::table)
            .values(&rows)
            .execute(conn)
            .await
            .map_err(db_err)?;
        diesel::delete(
            objects::table
                .filter(objects::bucket_id.eq(bucket_id))
                .filter(objects::key.eq_any(&keys)),
        )
        .execute(conn)
        .await
        .map_err(db_err)?;
        Ok(())
    })
    .await?;

    for marker in markers {
        ctx.object_read_cache()
            .mark_absent(bucket_name, &marker.key);
    }
    Ok(())
}

/// Drops the `null` row of each key whose current object is the null object, which the current
/// object replaces. A typed fragment for the same reason as `DemoteCurrentEntries`: the join is
/// written in SQL.
#[derive(diesel::QueryId)]
struct DropShadowedNullRows<'a> {
    bucket_id: Uuid,
    keys: Vec<&'a str>,
}

/// The SQL is split around its bind parameters, as in `DemoteCurrentEntries`.
impl QueryFragment<Pg> for DropShadowedNullRows<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql("DELETE FROM object_versions v USING objects o WHERE o.bucket_id = ");
        pass.push_bind_param::<SqlUuid, _>(&self.bucket_id)?;
        pass.push_sql(" AND o.key = ANY(");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(
            ") AND o.version_id IS NULL AND v.bucket_id = o.bucket_id AND v.key = o.key AND v.version_id = 'null'",
        );
        Ok(())
    }
}

/// Moves the current null object of each key to a `null` row, with its tags, ACL and checksum,
/// as `demote_null_object` does for one key. A typed fragment: one statement inserts into four
/// tables through data-modifying CTEs.
#[derive(diesel::QueryId)]
struct DemoteCurrentNulls<'a> {
    bucket_id: Uuid,
    keys: Vec<&'a str>,
    noncurrent_since: DateTime<Utc>,
}

/// The SQL is split around its bind parameters, in the order they appear in the text.
impl QueryFragment<Pg> for DemoteCurrentNulls<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql(
            "WITH source AS MATERIALIZED (SELECT o.id AS object_id, o.bucket_id, o.key, o.size, \
             o.etag, o.content_type, o.last_modified, o.owner_id, o.owner_display_name, \
             o.is_delete_marker, o.is_folder_marker, o.part_sizes, o.compressed_size, \
             gen_random_uuid() AS version_row_id FROM objects o WHERE o.bucket_id = ",
        );
        pass.push_bind_param::<SqlUuid, _>(&self.bucket_id)?;
        pass.push_sql(" AND o.key = ANY(");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(
            ") AND o.version_id IS NULL), \
             inserted AS (INSERT INTO object_versions (id, bucket_id, key, version_id, size, etag, \
             content_type, last_modified, owner_id, owner_display_name, is_delete_marker, \
             is_folder_marker, part_sizes, compressed_size, is_current, noncurrent_since, null_order) \
             SELECT version_row_id, bucket_id, key, 'null', size, etag, content_type, last_modified, \
             owner_id, owner_display_name, is_delete_marker, is_folder_marker, part_sizes, \
             compressed_size, FALSE, ",
        );
        pass.push_bind_param::<Timestamptz, _>(&self.noncurrent_since)?;
        pass.push_sql(
            ", lpad((extract(epoch FROM last_modified) * 1000000)::bigint::text, 16, '0') \
             || '-00000000' FROM source), \
             tags AS (INSERT INTO object_version_tags (object_version_id, tag_key, tag_value) \
             SELECT s.version_row_id, t.tag_key, t.tag_value FROM source s \
             JOIN object_tags t ON t.object_id = s.object_id), \
             grants AS (INSERT INTO object_version_acl_grants (object_version_id, grantee_type, \
             grantee_id, grantee_uri, grantee_display_name, permission) \
             SELECT s.version_row_id, g.grantee_type, g.grantee_id, g.grantee_uri, \
             g.grantee_display_name, g.permission FROM source s \
             JOIN object_acl_grants g ON g.object_id = s.object_id), \
             checksums AS (INSERT INTO object_version_checksums (object_version_id, algorithm, value) \
             SELECT s.version_row_id, c.algorithm, c.value FROM source s \
             JOIN object_checksums c ON c.object_id = s.object_id) \
             SELECT 1",
        );
        Ok(())
    }
}

pub async fn get_object_version_meta(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
    version_id: &str,
) -> Result<ObjectMeta, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    if version_id == "null" {
        let current_null: Option<ObjectRow> = objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .filter(objects::key.eq(key))
            .filter(objects::version_id.is_null())
            .select(ObjectRow::as_select())
            .first(&mut conn)
            .await
            .optional()
            .map_err(db_err)?;
        if let Some(row) = current_null {
            return row_into_meta(&mut conn, row).await;
        }
    }

    let row: VersionRow = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .filter(object_versions::key.eq(key))
        .filter(object_versions::version_id.eq(version_id))
        .select(VersionRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|e| match e {
            diesel::result::Error::NotFound => {
                StorageError::VersionNotFound(version_id.to_string())
            }
            other => db_err(other),
        })?;

    version_row_into_meta(&mut conn, row).await
}

/// The entries a versioned write or delete of one key replaces. They carry no tags, ACL or
/// checksum, because callers only read their version id, timestamp and payload size.
#[derive(Debug)]
pub struct ReplacedEntries {
    pub current: Option<ObjectMeta>,
    pub null: Option<ObjectMeta>,
}

/// Reads the key's current object and its `null` version in one call, so a versioned write or
/// delete does not need separate lookups. The `null` version is the current object when that
/// object is the null one; otherwise it is the key's `null` row, and that second query only runs
/// when the current object is not itself null.
pub async fn get_replaced_entries(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<ReplacedEntries, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let current_row: Option<ObjectRow> = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(ObjectRow::as_select())
        .first(&mut conn)
        .await
        .optional()
        .map_err(db_err)?;
    let current = current_row.map(row_into_read_meta);
    let null = match current.as_ref() {
        Some(current) if current.version_id.is_none() => Some(current.clone()),
        _ => {
            let null_row: Option<VersionRow> = object_versions::table
                .filter(object_versions::bucket_id.eq(bucket_id))
                .filter(object_versions::key.eq(key))
                .filter(object_versions::version_id.eq("null"))
                .select(VersionRow::as_select())
                .first(&mut conn)
                .await
                .optional()
                .map_err(db_err)?;
            null_row.map(version_row_into_read_meta)
        }
    };
    Ok(ReplacedEntries { current, null })
}

/// `get_replaced_entries` for many keys, in two queries. `keys` must be unique. Every key gets an
/// entry, even when it has neither a current object nor a null version.
pub async fn get_replaced_entries_batch(
    ctx: &DbContext,
    bucket_name: &str,
    keys: &[String],
) -> Result<HashMap<String, ReplacedEntries>, StorageError> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let current_rows: Vec<ObjectRow> = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq_any(keys))
        .select(ObjectRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    let mut currents: HashMap<String, ObjectMeta> = current_rows
        .into_iter()
        .map(row_into_read_meta)
        .map(|meta| (meta.key.clone(), meta))
        .collect();

    // A current null object is its own null version, so only the other keys need a `null` row.
    let null_keys: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|key| !matches!(currents.get(*key), Some(current) if current.version_id.is_none()))
        .collect();
    let null_rows: Vec<VersionRow> = if null_keys.is_empty() {
        Vec::new()
    } else {
        object_versions::table
            .filter(object_versions::bucket_id.eq(bucket_id))
            .filter(object_versions::key.eq_any(null_keys))
            .filter(object_versions::version_id.eq("null"))
            .select(VersionRow::as_select())
            .load(&mut conn)
            .await
            .map_err(db_err)?
    };
    let mut nulls: HashMap<String, ObjectMeta> = null_rows
        .into_iter()
        .map(version_row_into_read_meta)
        .map(|meta| (meta.key.clone(), meta))
        .collect();

    Ok(keys
        .iter()
        .map(|key| {
            let current = currents.remove(key);
            let null = match current.as_ref() {
                Some(current) if current.version_id.is_none() => Some(current.clone()),
                _ => nulls.remove(key),
            };
            (key.clone(), ReplacedEntries { current, null })
        })
        .collect())
}

pub async fn list_object_versions_page(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    key_marker: Option<&str>,
    version_id_marker: Option<&str>,
    max_keys: usize,
) -> Result<VersionsPage, StorageError> {
    if max_keys == 0 {
        return Ok(VersionsPage {
            items: Vec::new(),
            is_truncated: false,
            next_key_marker: None,
            next_version_id_marker: None,
        });
    }

    let versioning_state = super::get_versioning_state(ctx, bucket_name).await?;
    let versioned = versioning_state != crate::storage::VersioningState::Unversioned;
    if !versioned {
        let (objects, is_truncated, next) = super::list_objects_page(
            ctx,
            bucket_name,
            prefix,
            key_marker,
            max_keys,
            None,
            super::SortOrder::Asc,
        )
        .await?;
        return Ok(VersionsPage {
            items: objects
                .into_iter()
                .map(|meta| ListedVersion {
                    meta,
                    is_latest: true,
                })
                .collect(),
            is_truncated,
            next_key_marker: next,
            next_version_id_marker: None,
        });
    }

    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let key_marker = key_marker.filter(|marker| !marker.is_empty());

    let mut version_query = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .order((object_versions::key.asc(), version_order_sql().desc()))
        .into_boxed();

    if !prefix.is_empty() {
        version_query = version_query.filter(object_versions::key.ge(prefix.to_string()));
        if let Some(upper) = prefix_upper_bound(prefix) {
            version_query = version_query.filter(object_versions::key.lt(upper));
        }
    }

    if let Some(marker) = key_marker {
        let followers = resolve_key_followers(
            &mut conn,
            bucket_id,
            marker,
            version_id_marker.unwrap_or(""),
        )
        .await?;
        version_query = match followers {
            KeyFollowers::Nothing => version_query.filter(object_versions::key.gt(marker)),
            KeyFollowers::All => version_query.filter(object_versions::key.ge(marker)),
            // `key >= marker` is implied by the cursor filter; it lets the planner start the index
            // range at the marker's key rather than at the bucket's first key.
            KeyFollowers::Below(order) => version_query
                .filter(object_versions::key.ge(marker))
                .filter(
                    object_versions::key.gt(marker).or(object_versions::key
                        .eq(marker)
                        .and(version_order_sql().lt(order))),
                ),
        };
    }

    let fetch_limit = max_keys.saturating_add(1) as i64;
    let version_rows: Vec<VersionRow> = version_query
        .limit(fetch_limit)
        .select(VersionRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    let versions_exhausted = version_rows.len() > max_keys;
    // When the version query is truncated, every kept version row sorts at or before this key, so
    // the page's last entry is at or before it and no current null object after it can be listed.
    let last_kept_key = versions_exhausted.then(|| version_rows[max_keys - 1].key.clone());

    let mut entries: Vec<(VersionOrder, ListedVersion)> = version_rows
        .into_iter()
        .take(max_keys)
        .map(|row| {
            let order = VersionOrder::Entry(
                row.null_order
                    .clone()
                    .unwrap_or_else(|| row.version_id.clone()),
            );
            let is_latest = row.is_current;
            (
                order,
                ListedVersion {
                    meta: version_row_into_read_meta(row),
                    is_latest,
                },
            )
        })
        .collect();

    // The current null object lives in `objects`, so it is listed from there. It is filtered on every
    // page with `key > marker`: it heads its key, so any marker on that key lies after it.
    let mut current_query = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::version_id.is_null())
        .order(objects::key.asc())
        .limit(fetch_limit)
        .into_boxed();
    if !prefix.is_empty() {
        current_query = current_query.filter(objects::key.ge(prefix.to_string()));
        if let Some(upper) = prefix_upper_bound(prefix) {
            current_query = current_query.filter(objects::key.lt(upper));
        }
    }
    if let Some(marker) = key_marker {
        current_query = current_query.filter(objects::key.gt(marker));
    }
    // Without truncation the version rows already cover the rest of the page, and the scan is bounded
    // because every object with a version id has a version row. Only a truncated version query needs
    // the bound, to stop the scan from walking the rest of the bucket.
    if let Some(last_kept_key) = last_kept_key {
        current_query = current_query.filter(objects::key.le(last_kept_key));
    }
    let current_rows: Vec<ObjectRow> = current_query
        .select(ObjectRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    entries.extend(current_rows.into_iter().map(|row| {
        (
            VersionOrder::CurrentNull,
            ListedVersion {
                meta: row_into_read_meta(row),
                is_latest: true,
            },
        )
    }));
    entries.sort_by(|(order_a, entry_a), (order_b, entry_b)| {
        entry_a
            .meta
            .key
            .cmp(&entry_b.meta.key)
            .then_with(|| order_b.cmp(order_a))
    });

    let truncated = entries.len() > max_keys || versions_exhausted;
    entries.truncate(max_keys);
    let next = if truncated {
        entries.last().map(|(_, entry)| {
            (
                entry.meta.key.clone(),
                entry
                    .meta
                    .version_id
                    .clone()
                    .unwrap_or_else(|| "null".to_string()),
            )
        })
    } else {
        None
    };

    Ok(VersionsPage {
        items: entries.into_iter().map(|(_, entry)| entry).collect(),
        is_truncated: truncated,
        next_key_marker: next.as_ref().map(|(key, _)| key.clone()),
        next_version_id_marker: next.map(|(_, version_id)| version_id),
    })
}

/// Works out which entries of the marker's key follow it. A `null` marker is the current null
/// object when `objects` holds one, otherwise the `null` row.
async fn resolve_key_followers(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    key: &str,
    version_id: &str,
) -> Result<KeyFollowers, StorageError> {
    if version_id.is_empty() {
        return Ok(KeyFollowers::Nothing);
    }
    if version_id != "null" {
        return Ok(KeyFollowers::Below(version_id.to_string()));
    }

    let current_null_exists = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .filter(objects::version_id.is_null())
        .select(objects::id)
        .first::<Uuid>(conn)
        .await
        .optional()
        .map_err(db_err)?
        .is_some();
    if current_null_exists {
        return Ok(KeyFollowers::All);
    }

    let null_order: Option<Option<String>> = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .filter(object_versions::key.eq(key))
        .filter(object_versions::version_id.eq("null"))
        .select(object_versions::null_order)
        .first(conn)
        .await
        .optional()
        .map_err(db_err)?;
    // A marker whose row a concurrent write removed falls back to the literal "null", so the page
    // restarts from the top of its key rather than skipping it.
    Ok(KeyFollowers::Below(
        null_order.flatten().unwrap_or_else(|| "null".to_string()),
    ))
}

/// Read-cache change recorded inside a transaction and applied only after it commits, so a
/// rolled-back transaction never leaves the cache ahead of the database.
enum ReadCacheUpdate {
    Current(Box<ObjectMeta>),
    Absent(String),
    /// The key's current object changed in a way the batch does not carry metadata for, so the
    /// next read loads it from Postgres.
    Stale(String),
}

fn apply_read_cache_updates(ctx: &DbContext, bucket_name: &str, updates: Vec<ReadCacheUpdate>) {
    for update in updates {
        match update {
            ReadCacheUpdate::Current(meta) => write_through_read_cache(ctx, bucket_name, &meta),
            ReadCacheUpdate::Absent(key) => ctx.object_read_cache().mark_absent(bucket_name, &key),
            ReadCacheUpdate::Stale(key) => ctx.object_read_cache().remove(bucket_name, &key),
        }
    }
}

/// Deletes one explicit version. If it was the current object, the newest remaining entry takes
/// over. Returns whether the current object changed.
pub async fn delete_object_version(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
    version_id: &str,
) -> Result<bool, StorageError> {
    let removed = delete_object_versions_batch(
        ctx,
        bucket_name,
        &[(key.to_string(), version_id.to_string())],
    )
    .await?;
    removed
        .first()
        .map(|deleted| deleted.current_changed)
        .ok_or_else(|| StorageError::VersionNotFound(version_id.to_string()))
}

/// Deletes explicit versions in one transaction. Returns the rows that existed; missing rows are
/// skipped. Keys whose current entry was removed are repointed to their newest remaining entry in
/// the same transaction. The `null` version is either the key's `null` row or the current null
/// object in `objects`.
pub async fn delete_object_versions_batch(
    ctx: &DbContext,
    bucket_name: &str,
    pairs: &[(String, String)],
) -> Result<Vec<DeletedVersion>, StorageError> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let requested: HashSet<(&str, &str)> = pairs
        .iter()
        .map(|(key, version_id)| (key.as_str(), version_id.as_str()))
        .collect();
    // Sorted so concurrent batches take the key locks in one order and cannot deadlock.
    let keys: Vec<String> = pairs
        .iter()
        .map(|(key, _)| key.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (removed, updates) = conn
        .transaction::<_, StorageError, _>(async |conn| {
            let mut updates = Vec::new();
            let sorted_keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            lock_keys(conn, bucket_id, sorted_keys).await?;

            // Pre-delete state of the affected keys decides which removed rows were current.
            let rows: Vec<(Uuid, String, String, bool)> = object_versions::table
                .filter(object_versions::bucket_id.eq(bucket_id))
                .filter(object_versions::key.eq_any(&keys))
                .select((
                    object_versions::id,
                    object_versions::key,
                    object_versions::version_id,
                    object_versions::is_delete_marker,
                ))
                .load(conn)
                .await
                .map_err(db_err)?;
            // `None` inside the map is a current null object (objects.version_id IS NULL).
            let objects_versions: HashMap<String, Option<String>> = objects::table
                .filter(objects::bucket_id.eq(bucket_id))
                .filter(objects::key.eq_any(&keys))
                .select((objects::key, objects::version_id))
                .load::<(String, Option<String>)>(conn)
                .await
                .map_err(db_err)?
                .into_iter()
                .collect();
            let newest_versions: HashMap<String, String> = object_versions::table
                .filter(object_versions::bucket_id.eq(bucket_id))
                .filter(object_versions::key.eq_any(&keys))
                .distinct_on(object_versions::key)
                .order((object_versions::key.asc(), version_order_sql().desc()))
                .select((object_versions::key, object_versions::version_id))
                .load::<(String, String)>(conn)
                .await
                .map_err(db_err)?
                .into_iter()
                .collect();

            let mut removed_ids = Vec::new();
            let mut removed = Vec::new();
            // Ordered so repointing, and any failure inside it, is deterministic.
            let mut repoint_keys: BTreeSet<String> = BTreeSet::new();
            for (row_id, key, version_id, is_delete_marker) in rows {
                if !requested.contains(&(key.as_str(), version_id.as_str())) {
                    continue;
                }
                // No current row means the key is absent. Only removing the newest delete marker
                // reveals an entry beneath it; removing a regular newest entry must not resurrect
                // the object that was deleted while the bucket was suspended.
                let current_changed = match objects_versions.get(&key) {
                    Some(current) => current.as_deref().unwrap_or("null") == version_id,
                    None => is_delete_marker && newest_versions.get(&key) == Some(&version_id),
                };
                if current_changed {
                    repoint_keys.insert(key.clone());
                }
                removed_ids.push(row_id);
                removed.push(DeletedVersion {
                    key,
                    version_id,
                    current_changed,
                    is_delete_marker,
                });
            }

            // The current null object has no version row to delete, so it leaves `objects` in one
            // statement below.
            let mut null_current_keys: Vec<String> = Vec::new();
            for key in &keys {
                if objects_versions.get(key) == Some(&None)
                    && requested.contains(&(key.as_str(), "null"))
                {
                    null_current_keys.push(key.clone());
                    repoint_keys.insert(key.clone());
                    removed.push(DeletedVersion {
                        key: key.clone(),
                        version_id: "null".to_string(),
                        current_changed: true,
                        is_delete_marker: false,
                    });
                }
            }
            if removed.is_empty() {
                return Ok((removed, updates));
            }

            if !null_current_keys.is_empty() {
                diesel::delete(
                    objects::table
                        .filter(objects::bucket_id.eq(bucket_id))
                        .filter(objects::key.eq_any(&null_current_keys)),
                )
                .execute(conn)
                .await
                .map_err(db_err)?;
            }
            if !removed_ids.is_empty() {
                diesel::delete(
                    object_versions::table.filter(object_versions::id.eq_any(&removed_ids)),
                )
                .execute(conn)
                .await
                .map_err(db_err)?;
            }
            let repoint_keys: Vec<String> = repoint_keys.into_iter().collect();
            repoint_current_many(conn, bucket_id, repoint_keys, &mut updates).await?;
            Ok((removed, updates))
        })
        .await?;

    apply_read_cache_updates(ctx, bucket_name, updates);
    Ok(removed)
}

/// Points the current object of each key at its newest remaining entry, in one set of statements
/// for all `keys`. A regular version is copied into `objects` with its tags, ACL and checksum; a
/// `null` row becomes the current null object and leaves `object_versions`; a delete marker or no
/// entry leaves the key absent. The newest entry is the one `version_order_sql` ranks first.
async fn repoint_current_many(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    keys: Vec<String>,
    updates: &mut Vec<ReadCacheUpdate>,
) -> Result<(), StorageError> {
    if keys.is_empty() {
        return Ok(());
    }
    let newest_rows: Vec<(String, Uuid, String, bool)> = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .filter(object_versions::key.eq_any(&keys))
        .distinct_on(object_versions::key)
        .order((object_versions::key.asc(), version_order_sql().desc()))
        .select((
            object_versions::key,
            object_versions::id,
            object_versions::version_id,
            object_versions::is_delete_marker,
        ))
        .load(conn)
        .await
        .map_err(db_err)?;

    let keys_with_rows: HashSet<&str> = newest_rows.iter().map(|(key, ..)| key.as_str()).collect();
    let absent_keys: Vec<String> = keys
        .iter()
        .filter(|key| !keys_with_rows.contains(key.as_str()))
        .cloned()
        .collect();
    // Keys whose `objects` row goes: no entry left, or a delete marker on top.
    let mut cleared_keys = absent_keys.clone();
    let mut flagged_keys = Vec::new();
    let mut flagged_row_ids = Vec::new();
    let mut promoted_row_ids = Vec::new();
    let mut promoted_object_ids = Vec::new();
    let mut null_row_ids = Vec::new();
    for absent_key in absent_keys {
        updates.push(ReadCacheUpdate::Absent(absent_key));
    }
    for (key, row_id, version_id, is_delete_marker) in newest_rows {
        if is_delete_marker {
            cleared_keys.push(key.clone());
            flagged_keys.push(key.clone());
            flagged_row_ids.push(row_id);
            updates.push(ReadCacheUpdate::Absent(key));
            continue;
        }
        promoted_row_ids.push(row_id);
        promoted_object_ids.push(Uuid::now_v7());
        if version_id == "null" {
            null_row_ids.push(row_id);
        } else {
            flagged_keys.push(key.clone());
            flagged_row_ids.push(row_id);
        }
        updates.push(ReadCacheUpdate::Stale(key));
    }

    if !cleared_keys.is_empty() {
        diesel::delete(
            objects::table
                .filter(objects::bucket_id.eq(bucket_id))
                .filter(objects::key.eq_any(&cleared_keys)),
        )
        .execute(conn)
        .await
        .map_err(db_err)?;
    }
    if !promoted_row_ids.is_empty() {
        ExecuteDsl::execute(
            PromoteToObjects {
                row_ids: promoted_row_ids.clone(),
                object_ids: promoted_object_ids,
            },
            conn,
        )
        .await
        .map_err(db_err)?;
        ExecuteDsl::execute(
            CopyPromotedSideRows {
                row_ids: promoted_row_ids,
            },
            conn,
        )
        .await
        .map_err(db_err)?;
        if !null_row_ids.is_empty() {
            diesel::delete(
                object_versions::table.filter(object_versions::id.eq_any(&null_row_ids)),
            )
            .execute(conn)
            .await
            .map_err(db_err)?;
        }
    }
    if !flagged_row_ids.is_empty() {
        ExecuteDsl::execute(
            SetCurrentEntries {
                bucket_id,
                keys: flagged_keys,
                current_row_ids: flagged_row_ids,
            },
            conn,
        )
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// Copies the newest regular entry of each promoted key into `objects`. The object keeps its id
/// when the key already has one. The upsert assigns `etag`, and the `objects` etag trigger fires on
/// every etag assignment, even an unchanged value, so it drops the old side rows either way. A typed
/// fragment, as `DemoteCurrentEntries` is.
#[derive(diesel::QueryId)]
struct PromoteToObjects {
    row_ids: Vec<Uuid>,
    object_ids: Vec<Uuid>,
}

/// The SQL is split around its bind parameters, in the order they appear in the text.
impl QueryFragment<Pg> for PromoteToObjects {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql(
            "INSERT INTO objects (id, bucket_id, key, size, etag, content_type, last_modified, \
             owner_id, owner_display_name, version_id, is_delete_marker, is_folder_marker, \
             part_sizes, compressed_size) \
             SELECT p.object_id, v.bucket_id, v.key, v.size, v.etag, v.content_type, v.last_modified, \
             v.owner_id, v.owner_display_name, NULLIF(v.version_id, 'null'), v.is_delete_marker, \
             v.is_folder_marker, v.part_sizes, v.compressed_size \
             FROM unnest(",
        );
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.row_ids)?;
        pass.push_sql(", ");
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.object_ids)?;
        pass.push_sql(
            ") AS p(row_id, object_id) \
             JOIN object_versions v ON v.id = p.row_id ORDER BY v.key \
             ON CONFLICT (bucket_id, key) DO UPDATE SET size = EXCLUDED.size, etag = EXCLUDED.etag, \
             content_type = EXCLUDED.content_type, last_modified = EXCLUDED.last_modified, \
             owner_id = EXCLUDED.owner_id, owner_display_name = EXCLUDED.owner_display_name, \
             version_id = EXCLUDED.version_id, is_delete_marker = EXCLUDED.is_delete_marker, \
             is_folder_marker = EXCLUDED.is_folder_marker, part_sizes = EXCLUDED.part_sizes, \
             compressed_size = EXCLUDED.compressed_size",
        );
        Ok(())
    }
}

/// Copies the tags, ACL grants and checksum of each promoted version row to its `objects` row. Runs
/// after `PromoteToObjects`, which creates the `objects` rows it copies into. The caller drops the
/// promoted `null` rows in a separate statement afterwards. A typed fragment, as
/// `DemoteCurrentNulls` is.
#[derive(diesel::QueryId)]
struct CopyPromotedSideRows {
    row_ids: Vec<Uuid>,
}

/// The SQL is split around its bind parameter.
impl QueryFragment<Pg> for CopyPromotedSideRows {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql(
            "WITH source AS (SELECT v.id AS version_row_id, o.id AS object_id FROM object_versions v \
             JOIN objects o ON o.bucket_id = v.bucket_id AND o.key = v.key WHERE v.id = ANY(",
        );
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.row_ids)?;
        pass.push_sql(
            ")), \
             tags AS (INSERT INTO object_tags (object_id, tag_key, tag_value) \
             SELECT s.object_id, t.tag_key, t.tag_value FROM source s \
             JOIN object_version_tags t ON t.object_version_id = s.version_row_id), \
             grants AS (INSERT INTO object_acl_grants (object_id, grantee_type, grantee_id, \
             grantee_uri, grantee_display_name, permission) \
             SELECT s.object_id, g.grantee_type, g.grantee_id, g.grantee_uri, \
             g.grantee_display_name, g.permission FROM source s \
             JOIN object_version_acl_grants g ON g.object_version_id = s.version_row_id), \
             checksums AS (INSERT INTO object_checksums (object_id, algorithm, value) \
             SELECT s.object_id, c.algorithm, c.value FROM source s \
             JOIN object_version_checksums c ON c.object_version_id = s.version_row_id) \
             SELECT 1",
        );
        Ok(())
    }
}

/// Makes `current_row_ids` the only current entries of `keys`. Rows that stop being current record
/// when they did, and rows already noncurrent with a date keep it. A typed fragment, as
/// `DemoteCurrentEntries` is.
#[derive(diesel::QueryId)]
struct SetCurrentEntries {
    bucket_id: Uuid,
    keys: Vec<String>,
    current_row_ids: Vec<Uuid>,
}

/// The SQL is split around its bind parameters, in the order they appear in the text.
impl QueryFragment<Pg> for SetCurrentEntries {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        pass.push_sql("UPDATE object_versions SET is_current = (id = ANY(");
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.current_row_ids)?;
        pass.push_sql(")), noncurrent_since = CASE WHEN id = ANY(");
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.current_row_ids)?;
        pass.push_sql(
            ") THEN NULL ELSE COALESCE(noncurrent_since, now()) END \
             WHERE bucket_id = ",
        );
        pass.push_bind_param::<SqlUuid, _>(&self.bucket_id)?;
        pass.push_sql(" AND key = ANY(");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(") AND (id = ANY(");
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.current_row_ids)?;
        pass.push_sql(") OR is_current OR noncurrent_since IS NULL)");
        Ok(())
    }
}

async fn clear_object_row(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    key: &str,
) -> Result<(), StorageError> {
    diesel::delete(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .filter(objects::key.eq(key)),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

#[derive(Queryable, Selectable, Clone)]
#[diesel(table_name = object_versions)]
struct VersionRow {
    id: Uuid,
    key: String,
    version_id: String,
    size: i64,
    etag: String,
    content_type: String,
    last_modified: chrono::DateTime<Utc>,
    owner_id: String,
    owner_display_name: String,
    is_delete_marker: bool,
    part_sizes: Option<Vec<i64>>,
    compressed_size: Option<i64>,
    is_current: bool,
    null_order: Option<String>,
}

fn version_row_into_read_meta(row: VersionRow) -> ObjectMeta {
    ObjectMeta {
        key: row.key,
        size: row.size as u64,
        etag: row.etag,
        content_type: row.content_type,
        last_modified: format_ts(row.last_modified),
        owner_id: row.owner_id,
        owner_display_name: row.owner_display_name,
        acl: None,
        version_id: Some(row.version_id),
        is_delete_marker: row.is_delete_marker,
        checksum_algorithm: None,
        checksum_value: None,
        tags: None,
        part_sizes: part_sizes_from_db(row.part_sizes),
        compressed_size: row.compressed_size.map(|s| s as u64),
    }
}

async fn version_row_into_meta(
    conn: &mut diesel_async::AsyncPgConnection,
    row: VersionRow,
) -> Result<ObjectMeta, StorageError> {
    let tags: Vec<(String, String)> = object_version_tags::table
        .filter(object_version_tags::object_version_id.eq(row.id))
        .select((object_version_tags::tag_key, object_version_tags::tag_value))
        .load(conn)
        .await
        .map_err(db_err)?;

    let acl_rows: Vec<AclGrantRow> = object_version_acl_grants::table
        .filter(object_version_acl_grants::object_version_id.eq(row.id))
        .select((
            object_version_acl_grants::grantee_type,
            object_version_acl_grants::grantee_id,
            object_version_acl_grants::grantee_uri,
            object_version_acl_grants::grantee_display_name,
            object_version_acl_grants::permission,
        ))
        .load(conn)
        .await
        .map_err(db_err)?;

    let checksum: Option<(String, String)> = object_version_checksums::table
        .filter(object_version_checksums::object_version_id.eq(row.id))
        .select((
            object_version_checksums::algorithm,
            object_version_checksums::value,
        ))
        .first(conn)
        .await
        .optional()
        .map_err(db_err)?;

    let acl = if acl_rows.is_empty() {
        None
    } else {
        Some(grants_to_acl(
            &row.owner_id,
            &row.owner_display_name,
            &acl_rows,
        )?)
    };

    let tags_map = if tags.is_empty() {
        None
    } else {
        Some(tags.into_iter().collect())
    };

    let (checksum_algorithm, checksum_value) = match checksum {
        Some((algo, value)) => (ChecksumAlgorithm::from_header_str(&algo), Some(value)),
        None => (None, None),
    };

    Ok(ObjectMeta {
        key: row.key,
        size: row.size as u64,
        etag: row.etag,
        content_type: row.content_type,
        last_modified: format_ts(row.last_modified),
        owner_id: row.owner_id,
        owner_display_name: row.owner_display_name,
        acl,
        version_id: Some(row.version_id),
        is_delete_marker: row.is_delete_marker,
        checksum_algorithm,
        checksum_value,
        tags: tags_map,
        part_sizes: part_sizes_from_db(row.part_sizes),
        compressed_size: row.compressed_size.map(|s| s as u64),
    })
}

async fn replace_version_tags(
    conn: &mut diesel_async::AsyncPgConnection,
    version_id: Uuid,
    tags: Option<&HashMap<String, String>>,
) -> Result<(), StorageError> {
    diesel::delete(
        object_version_tags::table.filter(object_version_tags::object_version_id.eq(version_id)),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;

    if let Some(tags) = tags {
        if !tags.is_empty() {
            let rows: Vec<_> = tags
                .iter()
                .map(|(k, v)| {
                    (
                        object_version_tags::object_version_id.eq(version_id),
                        object_version_tags::tag_key.eq(k.as_str()),
                        object_version_tags::tag_value.eq(v.as_str()),
                    )
                })
                .collect();
            diesel::insert_into(object_version_tags::table)
                .values(rows)
                .execute(conn)
                .await
                .map_err(db_err)?;
        }
    }
    Ok(())
}

async fn replace_version_acl(
    conn: &mut diesel_async::AsyncPgConnection,
    version_id: Uuid,
    acl: Option<&crate::iam::Acl>,
) -> Result<(), StorageError> {
    diesel::delete(
        object_version_acl_grants::table
            .filter(object_version_acl_grants::object_version_id.eq(version_id)),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;

    if let Some(acl) = acl {
        if !acl.grants.is_empty() {
            let rows: Vec<_> = acl
                .grants
                .iter()
                .map(|grant| {
                    let (gt, gid, guri, gdn) = encode_grantee(&grant.grantee);
                    (
                        object_version_acl_grants::id.eq(Uuid::new_v4()),
                        object_version_acl_grants::object_version_id.eq(version_id),
                        object_version_acl_grants::grantee_type.eq(gt),
                        object_version_acl_grants::grantee_id.eq(gid),
                        object_version_acl_grants::grantee_uri.eq(guri),
                        object_version_acl_grants::grantee_display_name.eq(gdn),
                        object_version_acl_grants::permission
                            .eq(permission_to_db(grant.permission)),
                    )
                })
                .collect();
            diesel::insert_into(object_version_acl_grants::table)
                .values(rows)
                .execute(conn)
                .await
                .map_err(db_err)?;
        }
    }
    Ok(())
}

async fn replace_version_checksum(
    conn: &mut diesel_async::AsyncPgConnection,
    version_id: Uuid,
    algorithm: Option<crate::storage::ChecksumAlgorithm>,
    value: Option<&str>,
) -> Result<(), StorageError> {
    diesel::delete(
        object_version_checksums::table
            .filter(object_version_checksums::object_version_id.eq(version_id)),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;

    if let (Some(algo), Some(val)) = (algorithm, value) {
        diesel::insert_into(object_version_checksums::table)
            .values((
                object_version_checksums::object_version_id.eq(version_id),
                object_version_checksums::algorithm.eq(algo.db_name()),
                object_version_checksums::value.eq(val),
            ))
            .execute(conn)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}
