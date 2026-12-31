use super::console_list_sort;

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

/// Appended to a folder to form the cursor that resumes after every key the folder covers. U+10FFFF
/// is the largest code point, so `folder + FOLDER_END` sorts after every `folder...` key in byte order.
/// Keys added under the folder between two pages are then skipped instead of re-listing the folder.
pub const FOLDER_END: char = '\u{10FFFF}';

/// Where a key-ordered batch begins: strictly after a key (a continuation token) or at a key (a
/// seek past a folder to the first key that follows it).
#[derive(Clone)]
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

/// Rows the first flat batch of a delimited page reads at most, the same cap the key scan always had.
const FLAT_BATCH_MAX_ROWS: usize = 201;

/// One entry of a delimited listing, in key order: a file (`object` set) or a common prefix (`object`
/// unset). Rows from `WALK_SQL` decode into this through `(w.obj).*`, which is all NULL for a prefix.
#[derive(QueryableByName)]
pub(super) struct ScanEntry {
    #[diesel(sql_type = Text)]
    pub name: String,
    #[diesel(embed)]
    pub object: Option<ObjectRow>,
}

/// One delimited listing request. The statements that serve a page all read through it.
pub(super) struct DelimitedScope<'a> {
    pub ctx: &'a DbContext,
    pub bucket_name: &'a str,
    pub prefix: &'a str,
    pub delimiter: &'a str,
    pub search: Option<&'a str>,
}

impl DelimitedScope<'_> {
    /// Reads up to `rows` objects from `start` in key order with one statement and turns them into
    /// entries. Returns the entries, the rows read and whether the key range holds rows after them.
    async fn flat_batch(
        &self,
        start: &KeyStart,
        rows: usize,
    ) -> Result<(Vec<ScanEntry>, usize, bool), StorageError> {
        let mut conn = get_conn(self.ctx.pool()).await?;
        let bucket_id =
            resolve_bucket_id(self.ctx.bucket_cache(), &mut conn, self.bucket_name).await?;

        let mut query = filter_key_prefix(
            objects::table
                .filter(objects::bucket_id.eq(bucket_id))
                .into_boxed(),
            self.prefix,
        );
        query = match start {
            KeyStart::After(marker) => query.filter(objects::key.gt(marker.as_str())),
            KeyStart::From(lower) => query.filter(objects::key.ge(lower.as_str())),
        };
        if let Some(search) = self.search.filter(|s| !s.is_empty()) {
            query = query.filter(key_contains(search));
        }

        let fetched: Vec<ObjectRow> = query
            .order(objects::key.asc())
            .limit(i64::try_from(rows.saturating_add(1)).unwrap_or(i64::MAX))
            .select(ObjectRow::as_select())
            .load(&mut conn)
            .await
            .map_err(db_err)?;
        let truncated = fetched.len() > rows;
        let batch: Vec<ObjectRow> = fetched.into_iter().take(rows).collect();
        let rows_read = batch.len();
        Ok((
            classify_flat_batch(batch, self.prefix, self.delimiter),
            rows_read,
            truncated,
        ))
    }

    /// Walks up to `limit` entries from `start` in one statement: one index probe per entry, and each
    /// covering common prefix is jumped over. `folders_only` returns common prefixes only, probing past
    /// files without returning them.
    pub(super) async fn walk(
        &self,
        start: &KeyStart,
        limit: i64,
        folders_only: bool,
    ) -> Result<Vec<ScanEntry>, StorageError> {
        let mut conn = get_conn(self.ctx.pool()).await?;
        let bucket_id =
            resolve_bucket_id(self.ctx.bucket_cache(), &mut conn, self.bucket_name).await?;
        let lower = scan_floor(self.prefix, start);

        // $1-$5 are fixed. Optional values take the next placeholders, in the order they are added.
        let mut optional_values = Vec::new();
        let upper_filter = match prefix_upper_bound(self.prefix) {
            Some(upper) => format!(
                "AND o.key < {}",
                push_placeholder(&mut optional_values, upper)
            ),
            None => String::new(),
        };
        // The CASE hides the predicate's selectivity from the planner. A selective ILIKE makes it expect
        // almost no matches, and then it picks a bitmap scan plus sort for every probe instead of the
        // ordered index scan that stops at the first match.
        let search_filter = match self.search.filter(|s| !s.is_empty()) {
            Some(search) => format!(
                "AND CASE WHEN o.key COLLATE \"default\" ILIKE {} THEN true ELSE false END",
                push_placeholder(
                    &mut optional_values,
                    format!("%{}%", super::escape_like(search))
                )
            ),
            None => String::new(),
        };
        // A delimiter with no upper bound (only largest code points) cannot be jumped over, so the walk
        // stays on the covering prefix and skips its keys with the `covered` filter.
        let (skip_bound, covered_filter) = match prefix_upper_bound(self.delimiter) {
            Some(succ) => (
                format!(
                    "left(c.entry, char_length(c.entry) - char_length($3::text)) || {}",
                    push_placeholder(&mut optional_values, succ)
                ),
                "",
            ),
            None => (
                "c.entry".to_string(),
                "AND (w.covered IS NULL OR NOT starts_with(o.key, w.covered))",
            ),
        };
        // Folders-only probes never read the row, so the index scan can answer from the key alone.
        let probed_object = if folders_only { "NULL::objects" } else { "o" };
        let folders_filter = if folders_only {
            "AND o.key <> $2::text AND (strpos(substr(o.key, char_length($2::text) + 1), $3::text) > 0 OR right(o.key, 1) = '/')"
        } else {
            ""
        };

        let sql = format!(
            "WITH RECURSIVE walk(n, entry, next_bound, covered, obj) AS (
                SELECT 0, NULL::text COLLATE \"C\", $4::text COLLATE \"C\", NULL::text COLLATE \"C\", NULL::objects
                UNION ALL
                SELECT w.n + 1, c.entry,
                       CASE WHEN c.covers THEN {skip_bound} ELSE f.key || chr(1) END,
                       CASE WHEN c.covers THEN c.entry END,
                       CASE WHEN c.is_file THEN f.obj END
                FROM walk w
                CROSS JOIN LATERAL (
                    SELECT o.key, {probed_object} AS obj FROM objects o
                    WHERE o.bucket_id = $1 AND o.key >= w.next_bound {upper_filter} {search_filter} {folders_filter}
                      {covered_filter}
                    ORDER BY o.key
                    LIMIT 1
                ) f
                CROSS JOIN LATERAL (SELECT strpos(substr(f.key, char_length($2::text) + 1), $3::text) AS position) s
                CROSS JOIN LATERAL (
                    SELECT CASE WHEN s.position > 0
                                THEN left(f.key, char_length($2::text) + s.position - 1 + char_length($3::text))
                                ELSE f.key END AS entry,
                           s.position = 0 AND (f.key = $2::text OR right(f.key, 1) <> '/') AS is_file,
                           s.position > 0 OR (f.key <> $2::text AND right(f.key, 1) = '/'
                                              AND right(f.key, char_length($3::text)) = $3::text) AS covers
                ) c
                WHERE w.n < $5
            )
            SELECT w.entry AS name, (w.obj).* FROM walk w WHERE w.n > 0 ORDER BY w.n"
        );

        let mut query = diesel::sql_query(sql)
            .into_boxed::<diesel::pg::Pg>()
            .bind::<diesel::sql_types::Uuid, _>(bucket_id)
            .bind::<Text, _>(self.prefix.to_string())
            .bind::<Text, _>(self.delimiter.to_string())
            .bind::<Text, _>(lower)
            .bind::<BigInt, _>(limit);
        for value in optional_values {
            query = query.bind::<Text, _>(value);
        }
        query.load::<ScanEntry>(&mut conn).await.map_err(db_err)
    }
}

/// Adds `value` to the optional binds of `DelimitedScope::walk` and returns its placeholder. The five
/// fixed placeholders come first, so the first optional one is `$6`.
fn push_placeholder(values: &mut Vec<String>, value: String) -> String {
    values.push(value);
    format!("${}", values.len() + 5)
}

/// Smallest key a scan from `start` may return. A key after `marker` is at least `marker` plus U+0001,
/// since keys are non-empty and hold no NUL, and it never falls before `prefix`.
fn scan_floor(prefix: &str, start: &KeyStart) -> String {
    let lower = match start {
        KeyStart::After(marker) => format!("{marker}\u{1}"),
        KeyStart::From(lower) => lower.clone(),
    };
    if lower.as_str() < prefix {
        prefix.to_string()
    } else {
        lower
    }
}

/// True for a common prefix that covers the keys under it, so a scan jumps past all of them.
fn is_covering_prefix(entry: &ScanEntry, delimiter: &str) -> bool {
    entry.object.is_none() && folder_covers_keys(&entry.name, delimiter)
}

/// Where a scan continues after `entry`, or `None` when no key can follow it. A covering common prefix
/// continues at its upper bound; any other entry continues after its own key.
fn next_start(entry: &ScanEntry, delimiter: &str) -> Option<KeyStart> {
    if is_covering_prefix(entry, delimiter) {
        prefix_upper_bound(&entry.name).map(KeyStart::From)
    } else {
        Some(KeyStart::After(entry.name.clone()))
    }
}

/// Where a scan continues after `entries`, or `None` when no key can follow them. With no entries it
/// continues at `start`.
fn resume_point(entries: &[ScanEntry], start: &KeyStart, delimiter: &str) -> Option<KeyStart> {
    match entries.last() {
        Some(last) => next_start(last, delimiter),
        None => Some(start.clone()),
    }
}

/// Where a key scan resumes from `start_after`. A token naming a covering folder (see
/// `continuation_token`) resumes at the folder's upper bound: resuming after the token would re-list the
/// folder's keys that sort after U+10FFFF. `None` when nothing can follow the folder.
fn scan_start(start_after: Option<&str>, delimiter: &str) -> Option<KeyStart> {
    let marker = start_after.unwrap_or_default();
    match marker.strip_suffix(FOLDER_END) {
        Some(folder) if folder_covers_keys(folder, delimiter) => {
            prefix_upper_bound(folder).map(KeyStart::From)
        }
        _ => Some(KeyStart::After(marker.to_string())),
    }
}

/// Continuation token that resumes a listing after `entry`. A covering common prefix resumes after every
/// key under it, so keys added under it between pages are skipped instead of listed again.
fn continuation_token(entry: &ScanEntry, delimiter: &str) -> String {
    if is_covering_prefix(entry, delimiter) {
        format!("{}{FOLDER_END}", entry.name)
    } else {
        entry.name.clone()
    }
}

/// Turns rows in key order into entries: files, and common prefixes that skip the rows they cover.
fn classify_flat_batch(batch: Vec<ObjectRow>, prefix: &str, delimiter: &str) -> Vec<ScanEntry> {
    let mut entries = Vec::new();
    let mut rows = batch.into_iter().peekable();
    while let Some(row) = rows.next() {
        if delimited_direct_file(&row.key, prefix, delimiter) {
            entries.push(ScanEntry {
                name: row.key.clone(),
                object: Some(row),
            });
        } else if let Some(folder) = delimited_common_prefix(&row.key, prefix, delimiter) {
            if folder_covers_keys(&folder, delimiter) {
                while rows
                    .peek()
                    .is_some_and(|next| next.key.starts_with(&folder))
                {
                    rows.next();
                }
            }
            entries.push(ScanEntry {
                name: folder,
                object: None,
            });
        }
    }
    entries
}

/// Builds a page from `entries` in key order, keeping `max_keys` of them. One entry past `max_keys`
/// proves the listing is truncated, and the token resumes after the last kept entry.
fn delimited_page(
    entries: Vec<ScanEntry>,
    max_keys: usize,
    delimiter: &str,
    start_after: Option<&str>,
) -> DelimitedListPage {
    let more = entries.len() > max_keys;
    let next_continuation = match (more, max_keys.checked_sub(1)) {
        (false, _) => None,
        (true, Some(last_index)) => Some(continuation_token(&entries[last_index], delimiter)),
        // With `max-keys=0` nothing is returned, so the marker is the only place to resume.
        (true, None) => start_after
            .filter(|marker| !marker.is_empty())
            .map(str::to_string),
    };
    let mut files = Vec::new();
    let mut prefixes = Vec::new();
    for entry in entries.into_iter().take(max_keys) {
        match entry.object {
            Some(row) => files.push(row_into_read_meta(row)),
            None => prefixes.push(entry.name),
        }
    }
    DelimitedListPage {
        files,
        prefixes,
        next_continuation,
    }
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

/// Ascending key scan that emits files and folders in key order. Each page takes at most three
/// statements: a flat batch (the whole page when the keys are mostly files), one more flat batch sized
/// to what is missing when the first was mostly files, then one walk for folder-heavy pages.
async fn list_objects_delimited_page_key_scan(
    ctx: &DbContext,
    bucket_name: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
    search: Option<&str>,
) -> Result<DelimitedListPage, StorageError> {
    let scope = DelimitedScope {
        ctx,
        bucket_name,
        prefix,
        delimiter,
        search,
    };
    let wanted = max_keys.saturating_add(1);
    // An empty marker sorts before every key, so it stands for the start of the listing.
    let Some(start) = scan_start(start_after, delimiter) else {
        return Ok(DelimitedListPage {
            files: Vec::new(),
            prefixes: Vec::new(),
            next_continuation: None,
        });
    };

    // Statement 1: a flat batch, as the scan always read first.
    let (mut entries, rows_read, mut more) = scope
        .flat_batch(&start, wanted.min(FLAT_BATCH_MAX_ROWS))
        .await?;

    // Statement 2: the batch was mostly files, so one more flat read sized to the entries still missing.
    if entries.len() < wanted && more && entries.len() * 2 >= rows_read {
        let Some(resume) = resume_point(&entries, &start, delimiter) else {
            return Ok(delimited_page(entries, max_keys, delimiter, start_after));
        };
        let (found, _, found_more) = scope.flat_batch(&resume, wanted - entries.len()).await?;
        entries.extend(found);
        more = found_more;
    }

    // Statement 3: folder-heavy, or still short after the flat reads: walk the rest.
    if entries.len() < wanted && more {
        let Some(resume) = resume_point(&entries, &start, delimiter) else {
            return Ok(delimited_page(entries, max_keys, delimiter, start_after));
        };
        let limit = i64::try_from(wanted - entries.len()).unwrap_or(i64::MAX);
        entries.extend(scope.walk(&resume, limit, false).await?);
    }

    Ok(delimited_page(entries, max_keys, delimiter, start_after))
}
