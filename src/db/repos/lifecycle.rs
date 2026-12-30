use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, RunQueryDsl};
use serde_json::Value as JsonValue;
use uuid::Uuid;

use crate::db::DbContext;
use crate::db::schema::{bucket_lifecycle_rules, buckets, object_versions, objects};
use crate::storage::{LifecycleAction, LifecycleRule, StorageError, validate_bucket_name};

use super::listing::prefix_upper_bound;
use super::{db_err, get_conn, resolve_bucket_id};

#[derive(Debug, Clone)]
pub struct BucketLifecycleEntry {
    pub bucket_name: String,
    pub bucket_id: Uuid,
    /// True when the bucket keeps noncurrent versions (versioning enabled or suspended).
    pub versioned: bool,
    pub rules: Vec<LifecycleRule>,
}

#[derive(Debug, Clone)]
pub struct ExpiredVersionRef {
    pub key: String,
    pub version_id: String,
}

/// Which expiry action a due-check probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleTarget {
    CurrentObjects,
    NoncurrentVersions,
}

/// One (bucket, rule prefix, cutoff, action) combination whose due rows are checked in bulk.
#[derive(Debug, Clone)]
pub struct LifecycleProbe {
    pub bucket_id: Uuid,
    pub prefix: String,
    pub cutoff: DateTime<Utc>,
    pub target: LifecycleTarget,
}

/// One rule joined with its bucket: (bucket id, bucket name, versioning, versioning suspended,
/// rule id, enabled, prefix, actions).
type BucketRuleRow = (Uuid, String, bool, bool, String, bool, String, JsonValue);

#[derive(QueryableByName)]
struct DueProbeRow {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    probe_index: i32,
}

pub async fn put_bucket_lifecycle(
    ctx: &DbContext,
    bucket: &str,
    rules: &[LifecycleRule],
) -> Result<(), StorageError> {
    validate_bucket_name(bucket)?;
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket).await?;
    replace_lifecycle_rules(&mut conn, bucket_id, rules).await
}

pub async fn get_bucket_lifecycle(
    ctx: &DbContext,
    bucket: &str,
) -> Result<Vec<LifecycleRule>, StorageError> {
    validate_bucket_name(bucket)?;
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket).await?;
    load_lifecycle_rules(&mut conn, bucket_id).await
}

pub async fn delete_bucket_lifecycle(ctx: &DbContext, bucket: &str) -> Result<(), StorageError> {
    validate_bucket_name(bucket)?;
    let mut conn = get_conn(ctx.pool()).await?;
    let bucket_id = resolve_bucket_id(ctx.bucket_cache(), &mut conn, bucket).await?;
    diesel::delete(
        bucket_lifecycle_rules::table.filter(bucket_lifecycle_rules::bucket_id.eq(bucket_id)),
    )
    .execute(&mut conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Loads every bucket's rules and versioning state in one query, keeping only buckets with
/// at least one enabled rule. Entries come back ordered by bucket id, rules in sort order.
pub async fn list_buckets_with_lifecycle(
    ctx: &DbContext,
) -> Result<Vec<BucketLifecycleEntry>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;

    let rows: Vec<BucketRuleRow> = bucket_lifecycle_rules::table
        .inner_join(buckets::table)
        .select((
            buckets::id,
            buckets::name,
            buckets::versioning,
            buckets::versioning_suspended,
            bucket_lifecycle_rules::rule_id,
            bucket_lifecycle_rules::enabled,
            bucket_lifecycle_rules::prefix,
            bucket_lifecycle_rules::actions,
        ))
        .order((buckets::id.asc(), bucket_lifecycle_rules::sort_order.asc()))
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    let mut out: Vec<BucketLifecycleEntry> = Vec::new();
    for (bucket_id, bucket_name, versioning, versioning_suspended, id, enabled, prefix, actions) in
        rows
    {
        if out.last().is_none_or(|entry| entry.bucket_id != bucket_id) {
            out.push(BucketLifecycleEntry {
                bucket_name,
                bucket_id,
                versioned: versioning || versioning_suspended,
                rules: Vec::new(),
            });
        }
        let rule = rule_from_row(id, enabled, prefix, actions)?;
        if let Some(entry) = out.last_mut() {
            entry.rules.push(rule);
        }
    }
    out.retain(|entry| entry.rules.iter().any(|rule| rule.enabled));
    Ok(out)
}

/// Returns the indexes of the probes that have at least one row to expire. The whole check is
/// one statement, so a sweep over idle buckets costs one round-trip instead of one per rule.
pub async fn list_due_lifecycle_probes(
    ctx: &DbContext,
    probes: &[LifecycleProbe],
) -> Result<Vec<usize>, StorageError> {
    if probes.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = get_conn(ctx.pool()).await?;

    let indexes: Vec<i32> = (0..probes.len()).map(|index| index as i32).collect();
    let bucket_ids: Vec<Uuid> = probes.iter().map(|probe| probe.bucket_id).collect();
    let lower_bounds: Vec<String> = probes.iter().map(|probe| probe.prefix.clone()).collect();
    let upper_bounds: Vec<Option<String>> = probes
        .iter()
        .map(|probe| prefix_upper_bound(&probe.prefix))
        .collect();
    let cutoffs: Vec<DateTime<Utc>> = probes.iter().map(|probe| probe.cutoff).collect();
    let noncurrent: Vec<bool> = probes
        .iter()
        .map(|probe| probe.target == LifecycleTarget::NoncurrentVersions)
        .collect();

    let query = diesel::sql_query(DUE_PROBES_SQL)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Integer>, _>(indexes)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Uuid>, _>(bucket_ids)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(lower_bounds)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Nullable<diesel::sql_types::Text>>, _>(
            upper_bounds,
        )
        .bind::<diesel::sql_types::Array<diesel::sql_types::Timestamptz>, _>(cutoffs)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Bool>, _>(noncurrent);
    // One plan serves every probe, and when a single bucket holds most rows the planner estimates
    // that a full table scan is cheapest. Idle buckets would then each read the whole table.
    let rows: Vec<DueProbeRow> = conn
        .transaction::<_, diesel::result::Error, _>(async |conn| {
            diesel::sql_query("SET LOCAL enable_seqscan = off")
                .execute(conn)
                .await?;
            query.load(conn).await
        })
        .await
        .map_err(db_err)?;

    Ok(rows
        .into_iter()
        .map(|row| row.probe_index as usize)
        .collect())
}

/// Probe rows are unnested from parallel arrays. Each probe's key range is
/// `key >= lower_bound AND key < upper_bound` so the `(bucket_id, key)` index bounds the scan.
/// A NULL `upper_bound` (no finite upper bound) gets its own EXISTS branch: an `OR` with the upper
/// bound would stop the planner from using it. `CASE` also keeps the two targets apart so each
/// probe only touches the table it expires from.
const DUE_PROBES_SQL: &str = "
SELECT probe.probe_index
FROM unnest($1::int4[], $2::uuid[], $3::text[], $4::text[], $5::timestamptz[], $6::bool[])
    AS probe(probe_index, bucket_id, lower_bound, upper_bound, cutoff, noncurrent)
WHERE CASE
    WHEN probe.noncurrent AND probe.upper_bound IS NULL THEN EXISTS (
        SELECT 1 FROM object_versions v
        WHERE v.bucket_id = probe.bucket_id
          AND v.is_current = FALSE
          AND v.is_delete_marker = FALSE
          AND v.is_folder_marker = FALSE
          AND v.noncurrent_since IS NOT NULL
          AND v.noncurrent_since < probe.cutoff
          AND v.key >= probe.lower_bound COLLATE \"C\"
    )
    WHEN probe.noncurrent THEN EXISTS (
        SELECT 1 FROM object_versions v
        WHERE v.bucket_id = probe.bucket_id
          AND v.is_current = FALSE
          AND v.is_delete_marker = FALSE
          AND v.is_folder_marker = FALSE
          AND v.noncurrent_since IS NOT NULL
          AND v.noncurrent_since < probe.cutoff
          AND v.key >= probe.lower_bound COLLATE \"C\"
          AND v.key < probe.upper_bound COLLATE \"C\"
    )
    WHEN probe.upper_bound IS NULL THEN EXISTS (
        SELECT 1 FROM objects o
        WHERE o.bucket_id = probe.bucket_id
          AND o.last_modified < probe.cutoff
          AND o.is_delete_marker = FALSE
          AND o.is_folder_marker = FALSE
          AND o.key >= probe.lower_bound COLLATE \"C\"
    )
    ELSE EXISTS (
        SELECT 1 FROM objects o
        WHERE o.bucket_id = probe.bucket_id
          AND o.last_modified < probe.cutoff
          AND o.is_delete_marker = FALSE
          AND o.is_folder_marker = FALSE
          AND o.key >= probe.lower_bound COLLATE \"C\"
          AND o.key < probe.upper_bound COLLATE \"C\"
    )
END";

/// Keyset-paginated: pass the last key of the previous page as `start_after` so a page whose
/// keys could not be expired still lets the sweep move on.
pub async fn list_expired_current_objects(
    ctx: &DbContext,
    bucket_id: Uuid,
    prefix: &str,
    cutoff: DateTime<Utc>,
    start_after: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let mut query = objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::last_modified.lt(cutoff))
        .filter(objects::is_delete_marker.eq(false))
        .filter(objects::is_folder_marker.eq(false))
        .into_boxed();

    if !prefix.is_empty() {
        query = query.filter(objects::key.ge(prefix.to_string()));
        if let Some(upper) = prefix_upper_bound(prefix) {
            query = query.filter(objects::key.lt(upper));
        }
    }
    if let Some(start_after) = start_after {
        query = query.filter(objects::key.gt(start_after));
    }

    query
        .select(objects::key)
        .order(objects::key.asc())
        .limit(limit)
        .load::<String>(&mut conn)
        .await
        .map_err(db_err)
}

/// Keyset-paginated over `(key, version_id)`: pass the last listed version as `start_after`, so a
/// page whose versions could not be expired still lets the sweep move on.
pub async fn list_expired_noncurrent_versions(
    ctx: &DbContext,
    bucket_id: Uuid,
    prefix: &str,
    cutoff: DateTime<Utc>,
    start_after: Option<&ExpiredVersionRef>,
    limit: i64,
) -> Result<Vec<ExpiredVersionRef>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let mut query = object_versions::table
        .filter(object_versions::bucket_id.eq(bucket_id))
        .filter(object_versions::is_current.eq(false))
        .filter(object_versions::is_delete_marker.eq(false))
        .filter(object_versions::is_folder_marker.eq(false))
        .filter(object_versions::noncurrent_since.is_not_null())
        .filter(object_versions::noncurrent_since.lt(cutoff))
        .into_boxed();

    if !prefix.is_empty() {
        query = query.filter(object_versions::key.ge(prefix.to_string()));
        if let Some(upper) = prefix_upper_bound(prefix) {
            query = query.filter(object_versions::key.lt(upper));
        }
    }
    // A row comparison, not an OR of two predicates: it lets the (bucket_id, key, version_id)
    // index bound the scan to rows after the cursor.
    if let Some(start_after) = start_after {
        query = query.filter(
            diesel::dsl::sql::<diesel::sql_types::Bool>(
                "(object_versions.key, object_versions.version_id) > (",
            )
            .bind::<diesel::sql_types::Text, _>(start_after.key.clone())
            .sql(", ")
            .bind::<diesel::sql_types::Text, _>(start_after.version_id.clone())
            .sql(")"),
        );
    }

    let rows: Vec<(String, String)> = query
        .select((object_versions::key, object_versions::version_id))
        .order((
            object_versions::key.asc(),
            object_versions::version_id.asc(),
        ))
        .limit(limit)
        .load(&mut conn)
        .await
        .map_err(db_err)?;

    Ok(rows
        .into_iter()
        .map(|(key, version_id)| ExpiredVersionRef { key, version_id })
        .collect())
}

/// Re-checks, under the caller's key locks, which listed current keys are still past the cutoff.
/// A key overwritten or deleted since listing no longer matches and is left for the next sweep.
pub async fn filter_still_due_current_objects(
    ctx: &DbContext,
    bucket_id: Uuid,
    cutoff: DateTime<Utc>,
    keys: Vec<String>,
) -> Result<Vec<String>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    objects::table
        .filter(objects::bucket_id.eq(bucket_id))
        .filter(objects::key.eq_any(keys))
        .filter(objects::last_modified.lt(cutoff))
        .filter(objects::is_delete_marker.eq(false))
        .filter(objects::is_folder_marker.eq(false))
        .select(objects::key)
        .load::<String>(&mut conn)
        .await
        .map_err(db_err)
}

#[derive(QueryableByName)]
struct StillDueVersionRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    key: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    version_id: String,
}

/// Re-checks, under the caller's key locks, which listed noncurrent versions are still noncurrent
/// and past the cutoff, and not the current version of their key again (a newer delete can promote
/// one). One statement for the whole batch.
pub async fn filter_still_due_noncurrent_versions(
    ctx: &DbContext,
    bucket_id: Uuid,
    cutoff: DateTime<Utc>,
    versions: Vec<ExpiredVersionRef>,
) -> Result<Vec<ExpiredVersionRef>, StorageError> {
    let mut conn = get_conn(ctx.pool()).await?;
    let keys: Vec<String> = versions.iter().map(|version| version.key.clone()).collect();
    let version_ids: Vec<String> = versions
        .into_iter()
        .map(|version| version.version_id)
        .collect();
    let rows: Vec<StillDueVersionRow> = diesel::sql_query(STILL_DUE_NONCURRENT_SQL)
        .bind::<diesel::sql_types::Uuid, _>(bucket_id)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(keys)
        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(version_ids)
        .bind::<diesel::sql_types::Timestamptz, _>(cutoff)
        .load(&mut conn)
        .await
        .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|row| ExpiredVersionRef {
            key: row.key,
            version_id: row.version_id,
        })
        .collect())
}

const STILL_DUE_NONCURRENT_SQL: &str = "
SELECT v.key, v.version_id
FROM object_versions v
JOIN unnest($2::text[], $3::text[]) AS candidate(key, version_id)
    ON v.key = candidate.key AND v.version_id = candidate.version_id
WHERE v.bucket_id = $1
  AND v.is_current = FALSE
  AND v.is_delete_marker = FALSE
  AND v.is_folder_marker = FALSE
  AND v.noncurrent_since < $4
  AND NOT EXISTS (
      SELECT 1 FROM objects o
      WHERE o.bucket_id = v.bucket_id AND o.key = v.key AND o.version_id = v.version_id
  )";

async fn load_lifecycle_rules(
    conn: &mut diesel_async::AsyncPgConnection,
    bucket_id: Uuid,
) -> Result<Vec<LifecycleRule>, StorageError> {
    let rows: Vec<(String, bool, String, JsonValue, i32)> = bucket_lifecycle_rules::table
        .filter(bucket_lifecycle_rules::bucket_id.eq(bucket_id))
        .order(bucket_lifecycle_rules::sort_order.asc())
        .select((
            bucket_lifecycle_rules::rule_id,
            bucket_lifecycle_rules::enabled,
            bucket_lifecycle_rules::prefix,
            bucket_lifecycle_rules::actions,
            bucket_lifecycle_rules::sort_order,
        ))
        .load(conn)
        .await
        .map_err(db_err)?;

    rows.into_iter()
        .map(|(id, enabled, prefix, actions_json, _)| {
            rule_from_row(id, enabled, prefix, actions_json)
        })
        .collect()
}

fn rule_from_row(
    id: String,
    enabled: bool,
    prefix: String,
    actions_json: JsonValue,
) -> Result<LifecycleRule, StorageError> {
    let actions: Vec<LifecycleAction> =
        serde_json::from_value(actions_json).map_err(|e| db_err(e.to_string()))?;
    let prefix = if prefix.is_empty() {
        None
    } else {
        Some(prefix)
    };
    Ok(LifecycleRule {
        id,
        enabled,
        prefix,
        actions,
    })
}

async fn replace_lifecycle_rules(
    conn: &mut diesel_async::AsyncPgConnection,
    bucket_id: Uuid,
    rules: &[LifecycleRule],
) -> Result<(), StorageError> {
    diesel::delete(
        bucket_lifecycle_rules::table.filter(bucket_lifecycle_rules::bucket_id.eq(bucket_id)),
    )
    .execute(conn)
    .await
    .map_err(db_err)?;

    if rules.is_empty() {
        return Ok(());
    }

    let rows: Vec<_> = rules
        .iter()
        .enumerate()
        .map(|(idx, rule)| {
            let actions_json =
                serde_json::to_value(&rule.actions).map_err(|e| db_err(e.to_string()))?;
            Ok((
                bucket_lifecycle_rules::id.eq(Uuid::new_v4()),
                bucket_lifecycle_rules::bucket_id.eq(bucket_id),
                bucket_lifecycle_rules::rule_id.eq(&rule.id),
                bucket_lifecycle_rules::enabled.eq(rule.enabled),
                bucket_lifecycle_rules::prefix.eq(rule.prefix.as_deref().unwrap_or("")),
                bucket_lifecycle_rules::actions.eq(actions_json),
                bucket_lifecycle_rules::sort_order.eq(idx as i32),
            ))
        })
        .collect::<Result<Vec<_>, StorageError>>()?;

    diesel::insert_into(bucket_lifecycle_rules::table)
        .values(rows)
        .execute(conn)
        .await
        .map_err(db_err)?;
    Ok(())
}
