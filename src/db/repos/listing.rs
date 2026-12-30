use super::console_list_sort;

use std::collections::{BTreeSet, HashMap};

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

/// True when `key` is a direct file at `prefix` with `delimiter` (not a folder marker or nested path).
pub fn delimited_direct_file(key: &str, prefix: &str, delimiter: &str) -> bool {
    if !key.starts_with(prefix) {
        return false;
    }
    let suffix = &key[prefix.len()..];
    if suffix.is_empty() || key.ends_with('/') {
        return false;
    }
    !suffix.contains(delimiter)
}

/// Common prefix for `key` at `prefix` depth, or `None` when the key is not a folder entry.
pub fn delimited_common_prefix(key: &str, prefix: &str, delimiter: &str) -> Option<String> {
    if !key.starts_with(prefix) {
        return None;
    }
    if key.ends_with('/') {
        if key != prefix {
            return Some(key.to_string());
        }
        return None;
    }
    let suffix = &key[prefix.len()..];
    if let Some(pos) = suffix.find(delimiter) {
        let common = format!("{}{}", prefix, &suffix[..pos + delimiter.len()]);
        if common != prefix {
            return Some(common);
        }
    }
    None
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
            SortOrder::Asc,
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

/// Where the next page resumes (exclusive): the furthest of the last handled key and the largest
/// key of the last emitted folder, so a folder split across pages is never emitted twice.
fn resume_after(handled: Option<&str>, covered: Option<&str>) -> Option<String> {
    match (handled, covered) {
        (Some(handled), Some(covered)) => Some(handled.max(covered).to_string()),
        (handled, covered) => handled.or(covered).map(str::to_string),
    }
}

async fn list_objects_delimited_page_key_scan(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
    search: Option<&str>,
    order: SortOrder,
) -> Result<DelimitedListPage, StorageError> {
    let mut files = Vec::new();
    let mut prefix_set = BTreeSet::new();
    let mut prefix_max_keys: HashMap<String, String> = HashMap::new();
    let mut cursor = start_after.map(str::to_string);
    let mut covered_through: Option<String> = None;
    let mut next_continuation = None;

    'outer: loop {
        let (batch, batch_truncated, _) = list_objects_page(
            ctx,
            bucket_name,
            prefix,
            cursor.as_deref(),
            DELIMITED_SCAN_BATCH,
            search,
            order,
        )
        .await?;

        if batch.is_empty() {
            break;
        }

        let mut i = 0;
        while i < batch.len() {
            if files.len() + prefix_set.len() >= max_keys {
                // batch[i] is unread, so the page resumes right after the last handled key.
                let handled = if i == 0 {
                    cursor.as_deref()
                } else {
                    Some(batch[i - 1].key.as_str())
                };
                next_continuation = resume_after(handled, covered_through.as_deref());
                break 'outer;
            }

            let obj = &batch[i];
            if delimited_direct_file(&obj.key, prefix, delimiter) {
                files.push(obj.clone());
                i += 1;
                continue;
            }

            if let Some(common) = delimited_common_prefix(&obj.key, prefix, delimiter) {
                prefix_set.insert(common.clone());
                let max_key = match prefix_max_keys.get(&common) {
                    Some(key) => key.clone(),
                    None => {
                        let key = max_key_under_prefix(ctx, bucket_name, &common)
                            .await?
                            .unwrap_or_else(|| obj.key.clone());
                        prefix_max_keys.insert(common.clone(), key.clone());
                        key
                    }
                };
                covered_through = Some(max_key.clone());
                i += 1;
                while i < batch.len() && batch[i].key <= max_key {
                    i += 1;
                }
                continue;
            }

            i += 1;
        }

        if files.len() + prefix_set.len() >= max_keys {
            let last_key = batch.last().map(|o| o.key.as_str());
            let resume = resume_after(last_key, covered_through.as_deref());
            // A truncated batch proves more keys only if the resume point is its last key.
            let more = if batch_truncated && resume.as_deref() == last_key {
                true
            } else {
                has_keys_after(ctx, bucket_name, prefix, resume.as_deref(), search, order).await?
            };
            if more {
                next_continuation = resume;
            }
            break;
        }

        if !batch_truncated {
            break;
        }
        cursor = batch.last().map(|o| o.key.clone());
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
    order: SortOrder,
) -> Result<bool, StorageError> {
    let (objects, _, _) =
        list_objects_page(ctx, bucket_name, prefix, after, 1, search, order).await?;
    Ok(!objects.is_empty())
}
