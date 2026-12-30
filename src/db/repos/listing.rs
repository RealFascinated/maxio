use super::console_list_sort;

use std::collections::BTreeSet;

use crate::db::DbContext;
use crate::db::schema::objects;
use crate::storage::traits::DelimitedListPage;
use crate::storage::{ObjectMeta, StorageError};
use diesel::dsl::{count_star, sql};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Bool, Text};
use diesel_async::RunQueryDsl;

use super::objects::{ObjectRow, row_into_read_meta};
use super::{db_err, get_conn, resolve_bucket_id};

pub use console_list_sort::{ConsoleListSort, SortOrder, is_file_cursor};

pub(crate) const DELIMITED_SCAN_BATCH: usize = 200;

/// Where a key-ordered batch begins: strictly after a key (a continuation token) or at a key (a
/// seek past a folder to the first key that follows it).
pub(super) enum KeyStart {
    After(String),
    From(String),
}

/// True when `key` is a direct entry at `prefix` with `delimiter`: a key equal to `prefix` itself
/// (S3 lists it in Contents, including a folder marker such as `dir/` under `dir/`), or a file with
/// no delimiter after `prefix`. Nested folder markers are common prefixes, not entries.
pub fn delimited_direct_file(key: &str, prefix: &str, delimiter: &str) -> bool {
    if !key.starts_with(prefix) {
        return false;
    }
    if key == prefix {
        return true;
    }
    let suffix = &key[prefix.len()..];
    if key.ends_with('/') {
        return false;
    }
    !suffix.contains(delimiter)
}

/// Common prefix for `key` at `prefix` depth, or `None` when the key is not a folder entry.
pub fn delimited_common_prefix(key: &str, prefix: &str, delimiter: &str) -> Option<String> {
    if !key.starts_with(prefix) {
        return None;
    }
    let suffix = &key[prefix.len()..];
    if let Some(pos) = suffix.find(delimiter) {
        let common = format!("{}{}", prefix, &suffix[..pos + delimiter.len()]);
        if common != prefix {
            return Some(common);
        }
    }
    // A folder marker without a delimiter below `prefix` is its own entry.
    if key.ends_with('/') && key != prefix {
        return Some(key.to_string());
    }
    None
}

/// True when the common prefix `folder` covers the keys under it, i.e. it ends with `delimiter`. A bare
/// folder marker (`foo/` under `::`) is one entry only: the keys after it are ordinary entries, so
/// scans must not skip past it.
pub(super) fn folder_covers_keys(folder: &str, delimiter: &str) -> bool {
    folder.ends_with(delimiter)
}

/// Smallest string greater than every string that starts with `prefix`, or `None` when no such
/// string exists (the prefix is empty or only largest-code-point characters). Serves as the
/// exclusive end of a prefix range scan.
pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut characters: Vec<char> = prefix.chars().collect();
    while let Some(last) = characters.pop() {
        if let Some(next) = next_code_point(last) {
            characters.push(next);
            return Some(characters.into_iter().collect());
        }
    }
    None
}

/// The following Unicode scalar value, skipping the surrogate range which `char` cannot hold.
fn next_code_point(character: char) -> Option<char> {
    let mut code = character as u32 + 1;
    if code == 0xD800 {
        code = 0xE000;
    }
    char::from_u32(code)
}

/// Restricts `query` to keys starting with `prefix` as the half-open range
/// `key >= prefix AND key < upper`, so the `(bucket_id, key)` index bounds the scan.
fn filter_key_prefix<'a>(
    query: diesel::dsl::IntoBoxed<'a, objects::table, diesel::pg::Pg>,
    prefix: &str,
) -> diesel::dsl::IntoBoxed<'a, objects::table, diesel::pg::Pg> {
    if prefix.is_empty() {
        return query;
    }
    let query = query.filter(objects::key.ge(prefix.to_string()));
    match prefix_upper_bound(prefix) {
        Some(upper) => query.filter(objects::key.lt(upper)),
        None => query,
    }
}

/// Matches keys containing `search`, ignoring case. Keys are COLLATE "C", where ILIKE folds ASCII
/// only; the default collation keeps Unicode folding.
pub(super) fn key_contains(
    search: &str,
) -> Box<dyn BoxableExpression<objects::table, diesel::pg::Pg, SqlType = Bool>> {
    let pattern = format!("%{}%", super::escape_like(search));
    Box::new(sql::<Bool>("key COLLATE \"default\" ILIKE ").bind::<Text, _>(pattern))
}

/// Largest key under `key_prefix`, used as the continuation token when a page stops right after a
/// folder: every key the folder covers is then at or before the token.
pub async fn max_key_under_prefix(
    ctx: &DbContext,
    bucket_name: &str,
    key_prefix: &str,
) -> Result<Option<String>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    filter_key_prefix(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .into_boxed(),
        key_prefix,
    )
    .order(objects::key.desc())
    .select(objects::key)
    .first::<String>(&mut conn)
    .await
    .optional()
    .map_err(db_err)
}

pub async fn list_objects_page(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    start_after: Option<&str>,
    max_keys: usize,
    search: Option<&str>,
    order: SortOrder,
) -> Result<(Vec<ObjectMeta>, bool, Option<String>), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let limit = max_keys.saturating_add(1) as i64;
    let mut query = filter_key_prefix(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .into_boxed(),
        prefix,
    );

    if let Some(marker) = start_after.filter(|m| !m.is_empty()) {
        query = match order {
            SortOrder::Asc => query.filter(objects::key.gt(marker)),
            SortOrder::Desc => query.filter(objects::key.lt(marker)),
        };
    }

    if let Some(q) = search.filter(|s| !s.is_empty()) {
        query = query.filter(key_contains(q));
    }

    query = match order {
        SortOrder::Asc => query.order(objects::key.asc()),
        SortOrder::Desc => query.order(objects::key.desc()),
    };

    let rows: Vec<ObjectRow> = query
        .limit(limit)
        .select(ObjectRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    let truncated = rows.len() > max_keys;
    let page_rows: Vec<ObjectRow> = rows.into_iter().take(max_keys).collect();
    let next_key = truncated
        .then(|| page_rows.last().map(|r| r.key.clone()))
        .flatten();
    let metas = page_rows.into_iter().map(row_into_read_meta).collect();

    Ok((metas, truncated, next_key))
}

/// Count and total size of objects whose key starts with `prefix`, using the same key range as
/// `list_objects_page` so both see the same rows.
pub async fn count_objects_under_prefix(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
) -> Result<(i64, i64), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    filter_key_prefix(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .into_boxed(),
        prefix,
    )
    .select((
        count_star(),
        sql::<BigInt>("COALESCE(SUM(size), 0)::bigint"),
    ))
    .first(&mut conn)
    .await
    .map_err(db_err)
}

/// Reads up to `max_keys` objects in ascending key order from `start` (or the start of `prefix`),
/// with `search` applied. Returns the objects and whether more matching keys follow them.
pub(super) async fn list_key_batch(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    start: Option<&KeyStart>,
    max_keys: usize,
    search: Option<&str>,
) -> Result<(Vec<ObjectMeta>, bool), StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket_name).await?;

    let mut query = filter_key_prefix(
        objects::table
            .filter(objects::bucket_id.eq(bucket_id))
            .into_boxed(),
        prefix,
    );
    query = match start {
        Some(KeyStart::After(marker)) => query.filter(objects::key.gt(marker.as_str())),
        Some(KeyStart::From(lower)) => query.filter(objects::key.ge(lower.as_str())),
        None => query,
    };
    if let Some(q) = search.filter(|s| !s.is_empty()) {
        query = query.filter(key_contains(q));
    }

    let rows: Vec<ObjectRow> = query
        .order(objects::key.asc())
        .limit(max_keys.saturating_add(1) as i64)
        .select(ObjectRow::as_select())
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    let truncated = rows.len() > max_keys;
    let metas = rows
        .into_iter()
        .take(max_keys)
        .map(row_into_read_meta)
        .collect();
    Ok((metas, truncated))
}

/// Where the batch after a fully read `batch` starts, or `None` when no key can follow it. When the
/// last key is inside a folder, the folder's remaining keys are skipped by seeking to its end.
pub(super) fn next_batch_start(
    batch: &[ObjectMeta],
    prefix: &str,
    delimiter: &str,
) -> Option<KeyStart> {
    let last_key = &batch.last()?.key;
    match delimited_common_prefix(last_key, prefix, delimiter) {
        Some(folder) if folder_covers_keys(&folder, delimiter) => {
            prefix_upper_bound(&folder).map(KeyStart::From)
        }
        _ => Some(KeyStart::After(last_key.clone())),
    }
}

/// Index of the first entry at or after `from` whose key is not under `folder`. Keys under a
/// folder are contiguous in byte order, so this is where the folder's keys in `batch` end.
pub(super) fn first_key_past_folder(batch: &[ObjectMeta], from: usize, folder: &str) -> usize {
    batch[from..]
        .iter()
        .position(|object| !object.key.starts_with(folder))
        .map_or(batch.len(), |offset| from + offset)
}

/// List objects collapsed by `delimiter`, skipping entire subtrees after each common prefix.
pub async fn list_objects_delimited_page(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
    search: Option<&str>,
    sort: ConsoleListSort,
    order: SortOrder,
) -> Result<DelimitedListPage, StorageError> {
    if sort == ConsoleListSort::Name && order == SortOrder::Asc && !is_file_cursor(start_after) {
        return list_objects_delimited_page_key_scan(
            ctx,
            bucket_name,
            prefix,
            delimiter,
            start_after,
            max_keys,
            search,
        )
        .await;
    }

    console_list_sort::list_objects_delimited_page_composed(
        ctx,
        bucket_name,
        prefix,
        delimiter,
        start_after,
        max_keys,
        search,
        sort,
        order,
    )
    .await
}

/// Ascending key scan that emits files and folders in key order. Each folder is skipped by seeking
/// past its last key, so the cost follows the entries returned, not the objects inside folders.
async fn list_objects_delimited_page_key_scan(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
    search: Option<&str>,
) -> Result<DelimitedListPage, StorageError> {
    let mut files = Vec::new();
    let mut prefix_set = BTreeSet::new();
    let mut start = start_after
        .filter(|marker| !marker.is_empty())
        .map(|marker| KeyStart::After(marker.to_string()));
    // The folder whose keys were just skipped. Until a file is handled, a continuation token must
    // land after the folder's last key, not after the last key read.
    let mut open_folder: Option<String> = None;
    let mut next_continuation = None;

    loop {
        let (batch, batch_truncated) = list_key_batch(
            ctx,
            bucket_name,
            prefix,
            start.as_ref(),
            DELIMITED_SCAN_BATCH,
            search,
        )
        .await?;

        if batch.is_empty() {
            break;
        }

        let mut index = 0;
        while index < batch.len() && files.len() + prefix_set.len() < max_keys {
            let key = batch[index].key.as_str();
            if delimited_direct_file(key, prefix, delimiter) {
                files.push(batch[index].clone());
                open_folder = None;
                index += 1;
            } else if let Some(common) = delimited_common_prefix(key, prefix, delimiter) {
                if folder_covers_keys(&common, delimiter) {
                    index = first_key_past_folder(&batch, index, &common);
                    open_folder = Some(common.clone());
                } else {
                    index += 1;
                    open_folder = None;
                }
                prefix_set.insert(common);
            } else {
                index += 1;
            }
        }

        if files.len() + prefix_set.len() >= max_keys {
            // batch[index] is unread (or the batch is spent), so the page resumes right after the
            // last handled key, or after the open folder's last key.
            let handled = match index.checked_sub(1) {
                Some(last_index) => Some(batch[last_index].key.clone()),
                None => match &start {
                    Some(KeyStart::After(marker)) => Some(marker.clone()),
                    _ => None,
                },
            };
            let resume = match &open_folder {
                Some(folder) => Some(
                    max_key_under_prefix(ctx, bucket_name, folder)
                        .await?
                        .unwrap_or_else(|| folder.clone()),
                ),
                None => handled,
            };
            // A pending entry proves more keys; otherwise the batch's truncation or a probe does.
            let more = if index < batch.len() {
                true
            } else if open_folder.is_none() {
                batch_truncated
            } else {
                has_keys_after(ctx, bucket_name, prefix, resume.as_deref(), search).await?
            };
            if more {
                next_continuation = resume;
            }
            break;
        }

        if !batch_truncated {
            break;
        }
        start = match next_batch_start(&batch, prefix, delimiter) {
            Some(next) => Some(next),
            None => break,
        };
    }

    Ok(DelimitedListPage {
        files,
        prefixes: prefix_set.into_iter().collect(),
        next_continuation,
    })
}

async fn has_keys_after(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    after: Option<&str>,
    search: Option<&str>,
) -> Result<bool, StorageError> {
    let start = after.map(|key| KeyStart::After(key.to_string()));
    let (objects, _) = list_key_batch(ctx, bucket_name, prefix, start.as_ref(), 1, search).await?;
    Ok(!objects.is_empty())
}
