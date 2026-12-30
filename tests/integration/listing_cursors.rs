use maxio::storage::ObjectSideRows;
use std::sync::Arc;

use crate::common::*;
use diesel::sql_query;
use diesel_async::RunQueryDsl;
use maxio::db::repos::{ConsoleListSort, SortOrder};
use maxio::storage::Storage;
use tempfile::TempDir;

/// Every sort field and order the console offers, with ascending and descending variants.
const SORT_CASES: [(ConsoleListSort, SortOrder); 8] = [
    (ConsoleListSort::Name, SortOrder::Asc),
    (ConsoleListSort::Name, SortOrder::Desc),
    (ConsoleListSort::Size, SortOrder::Asc),
    (ConsoleListSort::Size, SortOrder::Desc),
    (ConsoleListSort::Modified, SortOrder::Asc),
    (ConsoleListSort::Modified, SortOrder::Desc),
    (ConsoleListSort::Type, SortOrder::Asc),
    (ConsoleListSort::Type, SortOrder::Desc),
];

/// Stores `keys` in a fresh `bucket`. Keys ending in `/` are folder markers, everything else a file.
async fn store_keys(storage: &Arc<dyn Storage>, bucket: &str, keys: &[String]) {
    storage
        .create_bucket(&maxio::storage::BucketMeta {
            name: bucket.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning: false,
            cors_rules: None,
            owner_id: maxio::iam::ROOT_CANONICAL_ID.to_string(),
            owner_display_name: maxio::iam::ROOT_DISPLAY_NAME.to_string(),
            acl: Some(maxio::iam::Acl::private(
                maxio::iam::ROOT_CANONICAL_ID,
                maxio::iam::ROOT_DISPLAY_NAME,
            )),
            policy: None,
        })
        .await
        .unwrap();
    for key in keys {
        if key.ends_with('/') {
            storage
                .put_object(
                    bucket,
                    key,
                    "application/x-directory",
                    Box::pin(tokio::io::empty()),
                    None,
                    None,
                    Default::default(),
                    ObjectSideRows::default(),
                )
                .await
                .unwrap();
        } else {
            storage
                .put_object(
                    bucket,
                    key,
                    "text/plain",
                    Box::pin(std::io::Cursor::new(b"x")),
                    None,
                    None,
                    Default::default(),
                    ObjectSideRows::default(),
                )
                .await
                .unwrap();
        }
    }
}

/// Expected `(files, common prefixes)` under `prefix`. A key rolls up to the common prefix ending at
/// its first `delimiter`; a folder marker with no delimiter below `prefix` is one entry of its own,
/// and every other key is a file.
fn expected_entries(keys: &[String], prefix: &str, delimiter: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut prefixes = Vec::new();
    for key in keys.iter().filter(|key| key.starts_with(prefix)) {
        let rest = &key[prefix.len()..];
        if rest.is_empty() {
            continue;
        }
        match rest.find(delimiter) {
            Some(position) => {
                prefixes.push(key[..prefix.len() + position + delimiter.len()].to_string())
            }
            None if key.ends_with('/') => prefixes.push(key.clone()),
            None => files.push(key.clone()),
        }
    }
    files.sort();
    prefixes.sort();
    prefixes.dedup();
    (files, prefixes)
}

/// Pages through the console listing from the first page to the last, returning every file key and
/// common prefix the pages report, in the order they arrive.
async fn list_all_pages(
    storage: &Arc<dyn Storage>,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    sort: ConsoleListSort,
    order: SortOrder,
    max_keys: usize,
) -> (Vec<String>, Vec<String>) {
    const MAX_PAGES: usize = 10_000;
    let mut files = Vec::new();
    let mut prefixes = Vec::new();
    let mut start_after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = storage
            .list_objects_delimited_page(
                bucket,
                prefix,
                delimiter,
                start_after.as_deref(),
                max_keys,
                None,
                sort,
                order,
            )
            .await
            .unwrap();
        files.extend(page.files.into_iter().map(|meta| meta.key));
        prefixes.extend(page.prefixes);
        match page.next_continuation {
            Some(token) => start_after = Some(token),
            None => return (files, prefixes),
        }
    }
    panic!("listing did not finish within {MAX_PAGES} pages");
}

/// Checks every sort, order and page size lists each entry once, for each delimiter.
async fn assert_listing_matches_expected(
    storage: &Arc<dyn Storage>,
    bucket: &str,
    keys: &[String],
) {
    for delimiter in ["::", "-"] {
        let (expected_files, expected_prefixes) = expected_entries(keys, "", delimiter);
        for (sort, order) in SORT_CASES {
            for max_keys in [1, 200, 1000] {
                let (mut files, mut prefixes) =
                    list_all_pages(storage, bucket, "", delimiter, sort, order, max_keys).await;
                files.sort();
                prefixes.sort();
                assert_eq!(
                    files, expected_files,
                    "files, delimiter {delimiter:?}, {sort:?} {order:?}, max-keys={max_keys}"
                );
                assert_eq!(
                    prefixes, expected_prefixes,
                    "prefixes, delimiter {delimiter:?}, {sort:?} {order:?}, max-keys={max_keys}"
                );
            }
        }
    }
}

/// `foo/` is a folder marker with no folder under it; its keys must still be listed under `::` and
/// `-`. The `small` bucket has the marker in the middle of one scan batch.
#[tokio::test]
async fn test_delimited_listing_keeps_keys_after_bare_folder_marker_in_one_batch() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let keys: Vec<String> = ["foo/", "foo/bar", "foo/baz", "foo/x-1", "foo/x::1", "zz"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    store_keys(&storage, "small-markers-bucket", &keys).await;
    assert_listing_matches_expected(&storage, "small-markers-bucket", &keys).await;
}

/// The marker is the last key of the first 200-key scan batch, so the batch seek must not skip the
/// keys that follow it.
#[tokio::test]
async fn test_delimited_listing_keeps_keys_after_bare_folder_marker_at_batch_end() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let mut keys: Vec<String> = (0..199).map(|number| format!("bulk{number:03}")).collect();
    keys.extend(
        ["foo/", "foo/bar", "foo/x-1", "foo/x::1", "zz"]
            .iter()
            .map(|key| key.to_string()),
    );
    store_keys(&storage, "batch-markers-bucket", &keys).await;
    assert_listing_matches_expected(&storage, "batch-markers-bucket", &keys).await;
}

#[tokio::test]
async fn test_console_listing_pages_each_sort_once_with_equal_timestamps() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "equal-timestamps-bucket";
    let keys: Vec<String> = (0..90)
        .map(|number| format!("file-{number:03}.txt"))
        .collect();
    store_keys(&storage, bucket, &keys).await;

    // Four distinct microsecond values that all fall in the same millisecond, so many rows share
    // each timestamp and every cursor has to keep full precision to resume at the right row.
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    sql_query(
        "UPDATE objects SET last_modified = TIMESTAMPTZ '2025-03-01 12:00:00.123456+00' \
         + (abs(hashtext(key)) % 4) * INTERVAL '1 microsecond'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    let (expected_files, _) = expected_entries(&keys, "", "/");
    for (sort, order) in SORT_CASES {
        for max_keys in [1, 7, 200] {
            let (mut files, prefixes) =
                list_all_pages(&storage, bucket, "", "/", sort, order, max_keys).await;
            assert!(prefixes.is_empty(), "unexpected prefixes {prefixes:?}");
            files.sort();
            assert_eq!(
                files, expected_files,
                "{sort:?} {order:?}, max-keys={max_keys}: every file exactly once"
            );
        }
    }
}
