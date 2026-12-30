use std::collections::{BTreeSet, HashMap, HashSet};

use crate::db::DbContext;
use crate::db::schema::{
    object_version_acl_grants, object_version_checksums, object_version_tags, object_versions,
    objects,
};
use crate::storage::{ChecksumAlgorithm, ObjectMeta, StorageError};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::objects::write_through_read_cache;
use super::{
    AclGrantRow, db_err, encode_grantee, format_ts, get_conn, grants_to_acl, parse_ts,
    part_sizes_from_db, part_sizes_to_db, permission_to_db, prefix_upper_bound, resolve_bucket_id,
};

#[derive(Debug, Clone)]
pub struct VersionsPage {
    pub items: Vec<ObjectMeta>,
    pub is_truncated: bool,
    pub next_key_marker: Option<String>,
    pub next_version_id_marker: Option<String>,
}

pub async fn insert_version(
    ctx: &DbContext,
    bucket_name: &str,
    meta: &ObjectMeta,
    is_current: bool,
) -> Result<Uuid, StorageError> {
    let version_id = meta
        .version_id
        .as_ref()
        .ok_or_else(|| db_err("version insert requires version_id"))?;

    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let last_modified = parse_ts(&meta.last_modified)?;
    let now = Utc::now();

    if is_current {
        diesel::update(
            object_versions::table
                .filter(object_versions::bucket_id.eq(bucket_id))
                .filter(object_versions::key.eq(&meta.key))
                .filter(object_versions::is_current.eq(true)),
        )
        .set((
            object_versions::is_current.eq(false),
            object_versions::noncurrent_since.eq(Some(now)),
        ))
        .execute(&mut conn)
        .await
        .map_err(db_err)?;
    }

    let noncurrent_since = if is_current { None } else { Some(now) };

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
        .get_result(&mut conn)
        .await
        .map_err(db_err)?;

    if meta.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        replace_version_tags(&mut conn, row_id, meta.tags.as_ref()).await?;
    }
    if meta.acl.is_some() {
        replace_version_acl(&mut conn, row_id, meta.acl.as_ref()).await?;
    }
    if meta.checksum_algorithm.is_some() && meta.checksum_value.is_some() {
        replace_version_checksum(
            &mut conn,
            row_id,
            meta.checksum_algorithm,
            meta.checksum_value.as_deref(),
        )
        .await?;
    }

    Ok(row_id)
}

pub async fn get_object_version_meta(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
    version_id: &str,
) -> Result<ObjectMeta, StorageError> {
    if version_id == "null" {
        return super::get_object_meta(ctx, bucket_name, key).await;
    }

    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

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

pub async fn list_object_versions(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
) -> Result<Vec<ObjectMeta>, StorageError> {
    const MAX_KEYS: usize = 10_000;
    let page = list_object_versions_page(ctx, bucket_name, prefix, None, None, MAX_KEYS).await?;
    Ok(page.items)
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
            items: objects,
            is_truncated,
            next_key_marker: next,
            next_version_id_marker: None,
        });
    }

    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let mut version_query = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .order((
            object_versions::key.asc(),
            object_versions::version_id.desc(),
        ))
        .into_boxed();

    if !prefix.is_empty() {
        version_query = version_query.filter(object_versions::key.ge(prefix.to_string()));
        if let Some(upper) = prefix_upper_bound(prefix) {
            version_query = version_query.filter(object_versions::key.lt(upper));
        }
    }

    if let Some(marker) = key_marker {
        if !marker.is_empty() {
            let vid = version_id_marker.unwrap_or("");
            version_query = version_query.filter(
                object_versions::key.gt(marker).or(object_versions::key
                    .eq(marker)
                    .and(object_versions::version_id.lt(vid))),
            );
        }
    }

    let fetch_limit = max_keys.saturating_add(1) as i64;
    let version_rows: Vec<VersionRow> = version_query
        .limit(fetch_limit)
        .select(VersionRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    let versions_exhausted = version_rows.len() > max_keys;

    let mut items: Vec<ObjectMeta> = version_rows
        .into_iter()
        .take(max_keys)
        .map(version_row_into_read_meta)
        .collect();

    // Null-version current objects sort after the versions of their key (see `version_sort_key`),
    // so they are past a marker on the same key unless the marker is itself a null version.
    // They are filtered on every page, otherwise a page cut before them would drop them.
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
    if let Some(marker) = key_marker.filter(|m| !m.is_empty()) {
        current_query = if version_id_marker.unwrap_or("").is_empty() {
            current_query.filter(objects::key.gt(marker))
        } else {
            current_query.filter(objects::key.ge(marker))
        };
    }
    let current_rows: Vec<super::objects::ObjectRow> = current_query
        .select(super::objects::ObjectRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    items.extend(
        current_rows
            .into_iter()
            .map(super::objects::row_into_read_meta),
    );
    items.sort_by(version_sort_key);

    let truncated = items.len() > max_keys || versions_exhausted;
    items.truncate(max_keys);
    let next = if truncated {
        items.last().map(|last| {
            (
                last.key.clone(),
                last.version_id.clone().unwrap_or_default(),
            )
        })
    } else {
        None
    };

    Ok(VersionsPage {
        items,
        is_truncated: truncated,
        next_key_marker: next.as_ref().map(|(k, _)| k.clone()),
        next_version_id_marker: next.map(|(_, v)| v),
    })
}

fn version_sort_key(a: &ObjectMeta, b: &ObjectMeta) -> std::cmp::Ordering {
    a.key.cmp(&b.key).then_with(|| {
        let va = a.version_id.as_deref().unwrap_or("");
        let vb = b.version_id.as_deref().unwrap_or("");
        vb.cmp(va)
    })
}

/// Read-cache change recorded inside a transaction and applied only after it commits, so a
/// rolled-back transaction never leaves the cache ahead of the database.
enum ReadCacheUpdate {
    Current(Box<ObjectMeta>),
    Absent(String),
}

fn apply_read_cache_updates(ctx: &DbContext, bucket_name: &str, updates: Vec<ReadCacheUpdate>) {
    for update in updates {
        match update {
            ReadCacheUpdate::Current(meta) => write_through_read_cache(ctx, bucket_name, &meta),
            ReadCacheUpdate::Absent(key) => ctx.object_read_cache().mark_absent(bucket_name, &key),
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
        .map(|(_, _, current_changed)| *current_changed)
        .ok_or_else(|| StorageError::VersionNotFound(version_id.to_string()))
}

/// Deletes explicit versions in one transaction. Returns `(key, version_id, current_changed)` for
/// rows that existed; missing rows are skipped. Keys whose current entry was removed are repointed
/// to their newest remaining entry in the same transaction.
pub async fn delete_object_versions_batch(
    ctx: &DbContext,
    bucket_name: &str,
    pairs: &[(String, String)],
) -> Result<Vec<(String, String, bool)>, StorageError> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let requested: HashSet<(&str, &str)> = pairs
        .iter()
        .map(|(key, version_id)| (key.as_str(), version_id.as_str()))
        .collect();
    let keys: Vec<String> = pairs
        .iter()
        .map(|(key, _)| key.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let (removed, updates) = conn
        .transaction::<_, StorageError, _>(async |conn| {
            let mut updates = Vec::new();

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
                .order((
                    object_versions::key.asc(),
                    object_versions::version_id.desc(),
                ))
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
                    Some(current) => current.as_deref() == Some(version_id.as_str()),
                    None => is_delete_marker && newest_versions.get(&key) == Some(&version_id),
                };
                if current_changed {
                    repoint_keys.insert(key.clone());
                }
                removed_ids.push(row_id);
                removed.push((key, version_id, current_changed));
            }
            if removed.is_empty() {
                return Ok((removed, updates));
            }

            diesel::delete(object_versions::table.filter(object_versions::id.eq_any(&removed_ids)))
                .execute(conn)
                .await
                .map_err(db_err)?;
            for key in &repoint_keys {
                repoint_current(conn, bucket_id, key, &mut updates).await?;
            }
            Ok((removed, updates))
        })
        .await?;

    apply_read_cache_updates(ctx, bucket_name, updates);
    Ok(removed)
}

/// Removes the current object row for `key` (the unversioned or null-version object) and repoints
/// the current object to the newest remaining entry, in one transaction.
pub async fn remove_current_object(
    ctx: &DbContext,
    bucket_name: &str,
    key: &str,
) -> Result<(), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;
    let updates = conn
        .transaction::<_, StorageError, _>(async |conn| {
            let mut updates = Vec::new();
            repoint_current(conn, bucket_id, key, &mut updates).await?;
            Ok(updates)
        })
        .await?;
    apply_read_cache_updates(ctx, bucket_name, updates);
    Ok(())
}

/// Points the current object at the newest entry for `key`, delete markers included. A regular
/// version is written to the objects row; a delete marker or no entry leaves the key absent.
async fn repoint_current(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    key: &str,
    updates: &mut Vec<ReadCacheUpdate>,
) -> Result<(), StorageError> {
    let newest: Option<VersionRow> = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .filter(object_versions::key.eq(key))
        .order(object_versions::version_id.desc())
        .select(VersionRow::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(db_err)?;

    match newest {
        Some(row) if !row.is_delete_marker => {
            let newest_row_id = row.id;
            let meta = version_row_into_meta(conn, row).await?;
            let last_modified = parse_ts(&meta.last_modified)?;
            super::objects::do_upsert_object(conn, bucket_id, &meta, last_modified).await?;
            set_current_entry(conn, bucket_id, key, newest_row_id).await?;
            updates.push(ReadCacheUpdate::Current(Box::new(meta)));
        }
        Some(marker) => {
            clear_object_row(conn, bucket_id, key).await?;
            set_current_entry(conn, bucket_id, key, marker.id).await?;
            updates.push(ReadCacheUpdate::Absent(key.to_string()));
        }
        None => {
            clear_object_row(conn, bucket_id, key).await?;
            updates.push(ReadCacheUpdate::Absent(key.to_string()));
        }
    }
    Ok(())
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

/// Makes `current_row_id` the only current entry for `key`. Rows that stop being current record
/// when they did; the new current row clears its `noncurrent_since`.
async fn set_current_entry(
    conn: &mut AsyncPgConnection,
    bucket_id: Uuid,
    key: &str,
    current_row_id: Uuid,
) -> Result<(), StorageError> {
    diesel::update(
        object_versions::table
            .filter(object_versions::bucket_id.eq(bucket_id))
            .filter(object_versions::key.eq(key))
            .filter(object_versions::id.ne(current_row_id)),
    )
    .set((
        object_versions::is_current.eq(false),
        object_versions::noncurrent_since.eq(diesel::dsl::sql::<
            diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>,
        >("COALESCE(noncurrent_since, now())")),
    ))
    .execute(conn)
    .await
    .map_err(db_err)?;
    diesel::update(object_versions::table.filter(object_versions::id.eq(current_row_id)))
        .set((
            object_versions::is_current.eq(true),
            object_versions::noncurrent_since.eq(None::<chrono::DateTime<Utc>>),
        ))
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
