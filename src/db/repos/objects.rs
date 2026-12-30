use std::collections::HashMap;
use std::sync::Arc;

use crate::db::DbContext;
use crate::db::object_read_cache::ReadCacheLookup;
use crate::db::schema::{object_acl_grants, object_checksums, object_tags, objects};
use crate::iam::Acl;
use crate::storage::{ChecksumAlgorithm, ObjectMeta, StorageError};
use chrono::Utc;
use diesel::pg::Pg;
use diesel::prelude::*;
use diesel::query_builder::{AstPass, QueryFragment};
use diesel::result::QueryResult;
use diesel::sql_types::{Array, Text, Uuid as SqlUuid};
use diesel_async::methods::ExecuteDsl;
use diesel_async::{AsyncConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    AclGrantRow, PutBucketContext, db_err, encode_grantee, format_ts, get_conn, grants_to_acl,
    parse_ts, part_sizes_from_db, part_sizes_to_db, permission_to_db, resolve_bucket_id,
};

/// Tags and ACL grants need one row per entry, so those PUTs skip the batcher. A checksum is a
/// single row the batcher can insert itself.
fn has_tags_or_acl(meta: &ObjectMeta) -> bool {
    meta.tags.as_ref().is_some_and(|t| !t.is_empty()) || meta.acl.is_some()
}

pub async fn upsert_object(
    ctx: &DbContext,
    bucket_name: &str,
    meta: &ObjectMeta,
    put_ctx: Option<&PutBucketContext>,
) -> Result<(), StorageError> {
    let bucket_id = if let Some(put) = put_ctx {
        put.bucket_id
    } else if let Some(entry) = ctx.bucket_cache().get(bucket_name) {
        entry.id
    } else {
        let mut conn = get_conn(ctx.pool()).await?;
        resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?
    };
    let last_modified = parse_ts(&meta.last_modified)?;
    if has_tags_or_acl(meta) {
        let mut conn = get_conn(ctx.pool()).await?;
        do_upsert_object(&mut conn, bucket_id, meta, last_modified).await?;
    } else {
        ctx.upsert_batcher()
            .upsert(bucket_id, meta, last_modified)
            .await?;
    }
    write_through_read_cache(ctx, bucket_name, meta);
    Ok(())
}

/// Writes the object row and the side rows it supplies in a transaction of its own. Callers that
/// already hold a transaction use `upsert_object_in_transaction` instead.
pub(super) async fn do_upsert_object(
    conn: &mut diesel_async::AsyncPgConnection,
    bucket_id: Uuid,
    meta: &ObjectMeta,
    last_modified: chrono::DateTime<chrono::Utc>,
) -> Result<(), StorageError> {
    conn.transaction::<_, diesel::result::Error, _>(async |conn| {
        upsert_object_in_transaction(conn, bucket_id, meta, last_modified).await
    })
    .await
    .map_err(db_err)
}

/// The body of `do_upsert_object`, run on an open transaction. Side rows the new object does not
/// supply are cleared in that transaction, so an overwrite never keeps the old tags, ACL or
/// checksum. Running it inside the caller's transaction avoids a nested savepoint.
pub(super) async fn upsert_object_in_transaction(
    conn: &mut diesel_async::AsyncPgConnection,
    bucket_id: Uuid,
    meta: &ObjectMeta,
    last_modified: chrono::DateTime<chrono::Utc>,
) -> Result<(), diesel::result::Error> {
    let values = (
        objects::id.eq(Uuid::now_v7()),
        objects::bucket_id.eq(bucket_id),
        objects::key.eq(&meta.key),
        objects::size.eq(meta.size as i64),
        objects::etag.eq(&meta.etag),
        objects::content_type.eq(&meta.content_type),
        objects::last_modified.eq(last_modified),
        objects::owner_id.eq(&meta.owner_id),
        objects::owner_display_name.eq(&meta.owner_display_name),
        objects::version_id.eq(&meta.version_id),
        objects::is_delete_marker.eq(meta.is_delete_marker),
        objects::is_folder_marker.eq(meta.key.ends_with('/')),
        objects::part_sizes.eq(part_sizes_to_db(meta.part_sizes.as_deref())),
        objects::compressed_size.eq(meta.compressed_size.map(|s| s as i64)),
    );
    let update = (
        objects::size.eq(meta.size as i64),
        objects::etag.eq(&meta.etag),
        objects::content_type.eq(&meta.content_type),
        objects::last_modified.eq(last_modified),
        objects::owner_id.eq(&meta.owner_id),
        objects::owner_display_name.eq(&meta.owner_display_name),
        objects::version_id.eq(&meta.version_id),
        objects::is_delete_marker.eq(meta.is_delete_marker),
        objects::is_folder_marker.eq(meta.key.ends_with('/')),
        objects::part_sizes.eq(part_sizes_to_db(meta.part_sizes.as_deref())),
        objects::compressed_size.eq(meta.compressed_size.map(|s| s as i64)),
    );

    let object_id: Uuid = diesel::insert_into(objects::table)
        .values(values)
        .on_conflict((objects::bucket_id, objects::key))
        .do_update()
        .set(update)
        .returning(objects::id)
        .get_result(conn)
        .await?;
    // After the upsert: its row lock keeps a concurrent writer of this key from adding side
    // rows between the clear and the commit.
    clear_object_side_rows(conn, &[(bucket_id, meta.key.as_str())]).await?;
    insert_object_tags(conn, object_id, meta.tags.as_ref()).await?;
    insert_object_acl(conn, object_id, meta.acl.as_ref()).await?;
    insert_object_checksum(
        conn,
        object_id,
        meta.checksum_algorithm,
        meta.checksum_value.as_deref(),
    )
    .await
}

/// Deletes the tag, ACL and checksum rows of each `(bucket_id, key)` target in one statement.
/// Callers must run it after the upsert that replaces those objects, in the same transaction, so
/// the row lock orders concurrent writers and a failure never leaves stale side rows.
pub(super) async fn clear_object_side_rows(
    conn: &mut diesel_async::AsyncPgConnection,
    targets: &[(Uuid, &str)],
) -> Result<(), diesel::result::Error> {
    ExecuteDsl::execute(
        ClearObjectSideRows {
            bucket_ids: targets.iter().map(|(bucket_id, _)| *bucket_id).collect(),
            keys: targets.iter().map(|(_, key)| *key).collect(),
        },
        conn,
    )
    .await?;
    Ok(())
}

/// The clear as a typed fragment rather than `sql_query`: diesel never caches raw SQL as a prepared
/// statement, so every flush would re-parse it. The static query id lets diesel-async cache it.
#[derive(diesel::QueryId)]
struct ClearObjectSideRows<'a> {
    bucket_ids: Vec<Uuid>,
    keys: Vec<&'a str>,
}

/// The SQL is split around its bind parameters: the arrays are bound, never spliced into the text.
impl QueryFragment<Pg> for ClearObjectSideRows<'_> {
    fn walk_ast<'b>(&'b self, mut pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        // Joins the parallel bucket-id and key arrays to existing objects on both columns, so only
        // the named objects are touched and no bucket/key cross product is matched.
        pass.push_sql(
            "
    WITH targets AS (
        SELECT objects.id
        FROM objects
        JOIN unnest(",
        );
        pass.push_bind_param::<Array<SqlUuid>, _>(&self.bucket_ids)?;
        pass.push_sql(", ");
        pass.push_bind_param::<Array<Text>, _>(&self.keys)?;
        pass.push_sql(
            ") AS target(bucket_id, key)
            ON objects.bucket_id = target.bucket_id AND objects.key = target.key
    ),
    cleared_tags AS (
        DELETE FROM object_tags WHERE object_id IN (SELECT id FROM targets)
    ),
    cleared_acl AS (
        DELETE FROM object_acl_grants WHERE object_id IN (SELECT id FROM targets)
    ),
    cleared_checksums AS (
        DELETE FROM object_checksums WHERE object_id IN (SELECT id FROM targets)
    )
    SELECT 1",
        );
        Ok(())
    }
}

/// Load object metadata for GET/HEAD without tags or ACL side tables.
pub async fn get_object_for_read(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<ObjectMeta, StorageError> {
    match ctx.object_read_cache().lookup(bucket_name, key) {
        ReadCacheLookup::Hit(meta) => return Ok(Arc::unwrap_or_clone(meta)),
        ReadCacheLookup::Absent => return Err(StorageError::NotFound(key.to_string())),
        ReadCacheLookup::Miss => {}
    }

    ctx.object_read_cache().record_miss();
    let started = crate::perf::start();
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = if let Some(entry) = ctx.bucket_cache().get(bucket_name) {
        entry.id
    } else {
        resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?
    };

    let row: ObjectReadRow = objects::table
        .left_join(object_checksums::table.on(objects::id.eq(object_checksums::object_id)))
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(ObjectReadRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|e| match e {
            diesel::result::Error::NotFound => {
                ctx.object_read_cache().mark_absent(bucket_name, key);
                StorageError::NotFound(key.to_string())
            }
            other => db_err(other),
        })?;

    let mut meta = row_into_read_meta(row.object);
    if let (Some(algo), Some(value)) = (row.checksum_algorithm, row.checksum_value) {
        meta.checksum_algorithm = ChecksumAlgorithm::from_header_str(&algo);
        meta.checksum_value = Some(value);
    }
    ctx.object_read_cache()
        .insert(bucket_name, key, meta.clone());
    crate::perf::done_detail("get_object_for_read", started, bucket_name);
    Ok(meta)
}

/// Returns the keys in `keys` that have a current row. Reads the database directly, so the read
/// cache cannot hide a row another writer just inserted.
pub async fn existing_object_keys(
    ctx: &DbContext,
    bucket_name: &str,
    keys: &[String],
) -> Result<Vec<String>, StorageError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq_any(keys))
        .select(objects::key)
        .load(&mut conn)
        .await
        .map_err(db_err)
}

pub async fn get_object_meta(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<ObjectMeta, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let row: ObjectRow = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(ObjectRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|e| match e {
            diesel::result::Error::NotFound => StorageError::NotFound(key.to_string()),
            other => db_err(other),
        })?;

    row_into_meta(&mut conn, row).await
}

pub async fn delete_object(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<(), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    diesel::delete(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .filter(objects::key.eq(key)),
    )
    .execute(&mut conn)
    .await
    .map_err(db_err)?;
    ctx.object_read_cache().mark_absent(bucket_name, key);
    Ok(())
}

/// Delete many current-object rows in one round-trip. Returns keys that existed.
pub async fn delete_objects_by_keys(
    ctx: &DbContext,
    bucket_name: &str,
    keys: &[String],
) -> Result<Vec<String>, StorageError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let deleted_keys: Vec<String> = diesel::delete(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .filter(objects::key.eq_any(keys)),
    )
    .returning(objects::key)
    .load(&mut conn)
    .await
    .map_err(db_err)?;

    ctx.object_read_cache().mark_absent_many(bucket_name, keys);
    Ok(deleted_keys)
}

pub async fn put_object_acl(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
    acl: Acl,
) -> Result<(), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let object_id: Uuid = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(objects::id)
        .first(&mut conn)
        .await
        .map_err(|e| match e {
            diesel::result::Error::NotFound => StorageError::NotFound(key.to_string()),
            other => db_err(other),
        })?;
    replace_object_acl(&mut conn, object_id, Some(&acl)).await
}

pub async fn get_object_acl(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<Acl, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let (object_id, owner_id, owner_display_name): (Uuid, String, String) = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select((objects::id, objects::owner_id, objects::owner_display_name))
        .first::<(Uuid, String, String)>(&mut conn)
        .await
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| StorageError::NotFound(key.to_string()))?;

    let acl_rows: Vec<AclGrantRow> = object_acl_grants::table
        .filter(object_acl_grants::object_id.eq(object_id))
        .select((
            object_acl_grants::grantee_type,
            object_acl_grants::grantee_id,
            object_acl_grants::grantee_uri,
            object_acl_grants::grantee_display_name,
            object_acl_grants::permission,
        ))
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    if acl_rows.is_empty() {
        return Ok(Acl::private(&owner_id, &owner_display_name));
    }
    grants_to_acl(&owner_id, &owner_display_name, &acl_rows)
}

pub async fn put_object_tags(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
    tags: HashMap<String, String>,
) -> Result<(), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let object_id: Uuid = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(objects::id)
        .first(&mut conn)
        .await
        .map_err(|e| match e {
            diesel::result::Error::NotFound => StorageError::NotFound(key.to_string()),
            other => db_err(other),
        })?;
    let tags_opt = if tags.is_empty() { None } else { Some(tags) };
    replace_object_tags(&mut conn, object_id, tags_opt.as_ref()).await
}

pub async fn get_object_tags(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<HashMap<String, String>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let object_id = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq(key))
        .select(objects::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| StorageError::NotFound(key.to_string()))?;

    let tags: Vec<(String, String)> = object_tags::table
        .filter(object_tags::object_id.eq(object_id))
        .select((object_tags::tag_key, object_tags::tag_value))
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    Ok(tags.into_iter().collect())
}

pub async fn delete_object_tags(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<(), StorageError> {
    put_object_tags(ctx, bucket_name, key, HashMap::new()).await
}

fn meta_for_read_cache(meta: &ObjectMeta) -> ObjectMeta {
    ObjectMeta {
        key: meta.key.clone(),
        size: meta.size,
        etag: meta.etag.clone(),
        content_type: meta.content_type.clone(),
        last_modified: meta.last_modified.clone(),
        owner_id: meta.owner_id.clone(),
        owner_display_name: meta.owner_display_name.clone(),
        acl: None,
        version_id: meta.version_id.clone(),
        is_delete_marker: meta.is_delete_marker,
        checksum_algorithm: meta.checksum_algorithm,
        checksum_value: meta.checksum_value.clone(),
        tags: None,
        part_sizes: meta.part_sizes.clone(),
        compressed_size: meta.compressed_size,
    }
}

pub(super) fn write_through_read_cache(ctx: &DbContext, bucket_name: &str, meta: &ObjectMeta) {
    ctx.object_read_cache()
        .insert(bucket_name, &meta.key, meta_for_read_cache(meta));
}

pub(crate) fn row_into_read_meta(row: ObjectRow) -> ObjectMeta {
    ObjectMeta {
        key: row.key,
        size: row.size as u64,
        etag: row.etag,
        content_type: row.content_type,
        last_modified: format_ts(row.last_modified),
        owner_id: row.owner_id,
        owner_display_name: row.owner_display_name,
        acl: None,
        version_id: row.version_id,
        is_delete_marker: row.is_delete_marker,
        checksum_algorithm: None,
        checksum_value: None,
        tags: None,
        part_sizes: part_sizes_from_db(row.part_sizes),
        compressed_size: row.compressed_size.map(|s| s as u64),
    }
}

pub(crate) async fn row_into_meta(
    conn: &mut diesel_async::AsyncPgConnection,
    row: ObjectRow,
) -> Result<ObjectMeta, StorageError> {
    let tags: Vec<(String, String)> = object_tags::table
        .filter(object_tags::object_id.eq(row.id))
        .select((object_tags::tag_key, object_tags::tag_value))
        .load(conn)
        .await
        .map_err(db_err)?;

    let acl_rows: Vec<AclGrantRow> = object_acl_grants::table
        .filter(object_acl_grants::object_id.eq(row.id))
        .select((
            object_acl_grants::grantee_type,
            object_acl_grants::grantee_id,
            object_acl_grants::grantee_uri,
            object_acl_grants::grantee_display_name,
            object_acl_grants::permission,
        ))
        .load(conn)
        .await
        .map_err(db_err)?;

    let checksum: Option<(String, String)> = object_checksums::table
        .filter(object_checksums::object_id.eq(row.id))
        .select((object_checksums::algorithm, object_checksums::value))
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
        version_id: row.version_id,
        is_delete_marker: row.is_delete_marker,
        checksum_algorithm,
        checksum_value,
        tags: tags_map,
        part_sizes: part_sizes_from_db(row.part_sizes),
        compressed_size: row.compressed_size.map(|s| s as u64),
    })
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = objects)]
pub(crate) struct ObjectRow {
    pub id: Uuid,
    pub key: String,
    pub size: i64,
    pub etag: String,
    pub content_type: String,
    pub last_modified: chrono::DateTime<Utc>,
    pub owner_id: String,
    pub owner_display_name: String,
    pub version_id: Option<String>,
    pub is_delete_marker: bool,
    pub part_sizes: Option<Vec<i64>>,
    pub compressed_size: Option<i64>,
}

#[derive(Queryable, Selectable)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct ObjectReadRow {
    #[diesel(embed)]
    object: ObjectRow,
    #[diesel(select_expression = object_checksums::algorithm.nullable())]
    checksum_algorithm: Option<String>,
    #[diesel(select_expression = object_checksums::value.nullable())]
    checksum_value: Option<String>,
}

async fn replace_object_tags(
    conn: &mut diesel_async::AsyncPgConnection,
    object_id: Uuid,
    tags: Option<&HashMap<String, String>>,
) -> Result<(), StorageError> {
    diesel::delete(object_tags::table.filter(object_tags::object_id.eq(object_id)))
        .execute(conn)
        .await
        .map_err(db_err)?;
    insert_object_tags(conn, object_id, tags)
        .await
        .map_err(db_err)
}

/// Inserts the tag rows of an object whose old tag rows are already gone. `None` or empty inserts nothing.
async fn insert_object_tags(
    conn: &mut diesel_async::AsyncPgConnection,
    object_id: Uuid,
    tags: Option<&HashMap<String, String>>,
) -> Result<(), diesel::result::Error> {
    if let Some(tags) = tags {
        if !tags.is_empty() {
            let rows: Vec<_> = tags
                .iter()
                .map(|(k, v)| {
                    (
                        object_tags::object_id.eq(object_id),
                        object_tags::tag_key.eq(k.as_str()),
                        object_tags::tag_value.eq(v.as_str()),
                    )
                })
                .collect();
            diesel::insert_into(object_tags::table)
                .values(rows)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

async fn replace_object_acl(
    conn: &mut diesel_async::AsyncPgConnection,
    object_id: Uuid,
    acl: Option<&Acl>,
) -> Result<(), StorageError> {
    diesel::delete(object_acl_grants::table.filter(object_acl_grants::object_id.eq(object_id)))
        .execute(conn)
        .await
        .map_err(db_err)?;
    insert_object_acl(conn, object_id, acl)
        .await
        .map_err(db_err)
}

/// Inserts the ACL grant rows of an object whose old grant rows are already gone. `None` or no grants inserts nothing.
async fn insert_object_acl(
    conn: &mut diesel_async::AsyncPgConnection,
    object_id: Uuid,
    acl: Option<&Acl>,
) -> Result<(), diesel::result::Error> {
    if let Some(acl) = acl {
        if !acl.grants.is_empty() {
            let rows: Vec<_> = acl
                .grants
                .iter()
                .map(|grant| {
                    let (gt, gid, guri, gdn) = encode_grantee(&grant.grantee);
                    (
                        object_acl_grants::id.eq(Uuid::new_v4()),
                        object_acl_grants::object_id.eq(object_id),
                        object_acl_grants::grantee_type.eq(gt),
                        object_acl_grants::grantee_id.eq(gid),
                        object_acl_grants::grantee_uri.eq(guri),
                        object_acl_grants::grantee_display_name.eq(gdn),
                        object_acl_grants::permission.eq(permission_to_db(grant.permission)),
                    )
                })
                .collect();
            diesel::insert_into(object_acl_grants::table)
                .values(rows)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

/// Inserts the checksum row of an object whose old checksum row is already gone. Needs both algorithm and value.
async fn insert_object_checksum(
    conn: &mut diesel_async::AsyncPgConnection,
    object_id: Uuid,
    algorithm: Option<crate::storage::ChecksumAlgorithm>,
    value: Option<&str>,
) -> Result<(), diesel::result::Error> {
    if let (Some(algo), Some(val)) = (algorithm, value) {
        diesel::insert_into(object_checksums::table)
            .values((
                object_checksums::object_id.eq(object_id),
                object_checksums::algorithm.eq(algo.db_name()),
                object_checksums::value.eq(val),
            ))
            .execute(conn)
            .await?;
    }
    Ok(())
}
