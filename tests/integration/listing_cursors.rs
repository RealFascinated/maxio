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
            files.push(key.clone());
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
#[allow(clippy::too_many_arguments)]
async fn list_all_pages(
    storage: &Arc<dyn Storage>,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    sort: ConsoleListSort,
    order: SortOrder,
    max_keys: usize,
    search: Option<&str>,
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
                search,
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
                    list_all_pages(storage, bucket, "", delimiter, sort, order, max_keys, None)
                        .await;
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
                list_all_pages(&storage, bucket, "", "/", sort, order, max_keys, None).await;
            assert!(prefixes.is_empty(), "unexpected prefixes {prefixes:?}");
            files.sort();
            assert_eq!(
                files, expected_files,
                "{sort:?} {order:?}, max-keys={max_keys}: every file exactly once"
            );
        }
    }
}

/// Splitmix64 generator, so the random keys are the same on every run.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_value(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_value() % bound as u64) as usize
    }
}

/// Characters that hit the edges of key ordering: LIKE wildcards, delimiter characters, a control
/// character, the surrogate gap and a supplementary-plane character.
const RANDOM_KEY_CHARACTERS: [char; 16] = [
    'a', 'b', 'c', '/', ':', '-', ' ', '%', '_', '\\', '\'', '\n', '\u{1}', '\u{D7FF}', '\u{E000}',
    '😀',
];

/// `count` distinct keys drawn from a fixed seed; about a quarter end in `/`.
fn random_keys(seed: u64, count: usize) -> Vec<String> {
    let mut random = SplitMix64(seed);
    let mut keys = std::collections::BTreeSet::new();
    while keys.len() < count {
        let length = 1 + random.below(6);
        let mut key: String = (0..length)
            .map(|_| RANDOM_KEY_CHARACTERS[random.below(RANDOM_KEY_CHARACTERS.len())])
            .collect();
        if random.below(4) == 0 {
            key.push('/');
        }
        keys.insert(key);
    }
    // Object bytes live on disk: empty path segments would collide with their neighbours, and a file
    // cannot share its path with a folder under it, so such keys are left out.
    let canonical: Vec<String> = keys
        .into_iter()
        .filter(|key| {
            key.strip_suffix('/')
                .unwrap_or(key)
                .split('/')
                .all(|segment| !segment.is_empty())
        })
        .collect();
    canonical
        .iter()
        .filter(|key| {
            !canonical
                .iter()
                .any(|other| other.starts_with(&format!("{key}/")))
        })
        .cloned()
        .collect()
}

/// Every page of a random key set matches the S3 model for each prefix, delimiter, sort and page size.
#[tokio::test]
async fn delimited_pages_match_s3_model_for_random_keys() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "random-keys-bucket";
    let keys = random_keys(0x5EED, 120);
    store_keys(&storage, bucket, &keys).await;

    for (prefix, delimiter) in [("", "/"), ("", "::"), ("", "a"), ("a", "/"), ("", "/a")] {
        let (expected_files, expected_prefixes) = expected_entries(&keys, prefix, delimiter);
        for (sort, order) in [
            (ConsoleListSort::Name, SortOrder::Asc),
            (ConsoleListSort::Size, SortOrder::Asc),
        ] {
            for max_keys in [1, 2, 3, 1000] {
                let case = format!(
                    "prefix {prefix:?}, delimiter {delimiter:?}, {sort:?} {order:?}, max-keys={max_keys}"
                );
                let (mut files, mut prefixes) = list_all_pages(
                    &storage, bucket, prefix, delimiter, sort, order, max_keys, None,
                )
                .await;
                files.sort();
                prefixes.sort();
                assert_eq!(files, expected_files, "files, {case}");
                assert_eq!(prefixes, expected_prefixes, "prefixes, {case}");
            }
        }
    }
}

/// A folder found in the first flat batch is listed once, and the next page resumes after its upper
/// bound instead of listing its keys again.
#[tokio::test]
async fn folder_after_first_batch_is_listed_once() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "folder-after-batch-bucket";
    let keys: Vec<String> = [
        "a", "b", "c/1", "c/2", "c/3", "c/4", "c/5", "c/6", "c/7", "c/8", "c/9", "d", "e/1", "f",
        "g",
    ]
    .iter()
    .map(|key| key.to_string())
    .collect();
    store_keys(&storage, bucket, &keys).await;

    let first = storage
        .list_objects_delimited_page(
            bucket,
            "",
            "/",
            None,
            5,
            None,
            ConsoleListSort::Name,
            SortOrder::Asc,
        )
        .await
        .unwrap();
    let first_files: Vec<&str> = first.files.iter().map(|meta| meta.key.as_str()).collect();
    assert_eq!(first_files, ["a", "b", "d"]);
    assert_eq!(first.prefixes, ["c/", "e/"]);
    assert_eq!(first.next_continuation.as_deref(), Some("e/\u{10FFFF}"));

    let second = storage
        .list_objects_delimited_page(
            bucket,
            "",
            "/",
            first.next_continuation.as_deref(),
            5,
            None,
            ConsoleListSort::Name,
            SortOrder::Asc,
        )
        .await
        .unwrap();
    let second_files: Vec<&str> = second.files.iter().map(|meta| meta.key.as_str()).collect();
    assert_eq!(second_files, ["f", "g"]);
    assert!(second.prefixes.is_empty());
    assert_eq!(second.next_continuation, None);
}

/// A folder whose keys end the first batch resumes at its upper bound, which lies across the surrogate
/// gap from the next key, so no key is skipped or listed twice.
#[tokio::test]
async fn folder_ending_first_batch_resumes_at_upper_bound() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "upper-bound-bucket";
    let keys: Vec<String> = ["a", "b\u{D7FF}::1", "b\u{D7FF}::2", "b\u{E000}", "c"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    store_keys(&storage, bucket, &keys).await;

    let (expected_files, expected_prefixes) = expected_entries(&keys, "", "::");
    for max_keys in [1, 2, 3] {
        let (mut files, prefixes) = list_all_pages(
            &storage,
            bucket,
            "",
            "::",
            ConsoleListSort::Name,
            SortOrder::Asc,
            max_keys,
            None,
        )
        .await;
        files.sort();
        assert_eq!(files, expected_files, "files, max-keys={max_keys}");
        assert_eq!(prefixes, expected_prefixes, "prefixes, max-keys={max_keys}");
    }
}

/// Search matches the folders that hold a matching key, with `%` and `_` taken literally.
#[tokio::test]
async fn delimited_search_matches_only_matching_folders() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "search-folders-bucket";
    let keys: Vec<String> = ["Ab/1", "aB/2", "x/3", "%/9", "a_b/1", "axb/2", "ab"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    store_keys(&storage, bucket, &keys).await;

    for search in ["ab", "%", "_"] {
        let matching: Vec<String> = keys
            .iter()
            .filter(|key| {
                key.to_ascii_lowercase()
                    .contains(&search.to_ascii_lowercase())
            })
            .cloned()
            .collect();
        let (expected_files, expected_prefixes) = expected_entries(&matching, "", "/");
        for max_keys in [1, 2, 1000] {
            let (mut files, prefixes) = list_all_pages(
                &storage,
                bucket,
                "",
                "/",
                ConsoleListSort::Name,
                SortOrder::Asc,
                max_keys,
                Some(search),
            )
            .await;
            files.sort();
            assert_eq!(
                files, expected_files,
                "files, search {search:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "prefixes, search {search:?}, max-keys={max_keys}"
            );
        }
    }
}

/// With `max-keys=0` the continuation token is the marker, and only when a key follows it.
#[tokio::test]
async fn delimited_zero_max_keys_continues_only_when_keys_follow() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "zero-max-keys-bucket";
    let keys: Vec<String> = ["a/1", "b"].iter().map(|key| key.to_string()).collect();
    store_keys(&storage, bucket, &keys).await;

    let page = |start_after: Option<&'static str>| {
        let storage = storage.clone();
        async move {
            storage
                .list_objects_delimited_page(
                    bucket,
                    "",
                    "/",
                    start_after,
                    0,
                    None,
                    ConsoleListSort::Name,
                    SortOrder::Asc,
                )
                .await
                .unwrap()
        }
    };
    let from_start = page(None).await;
    assert_eq!(from_start.next_continuation, None);
    let after_folder = page(Some("a")).await;
    assert_eq!(after_folder.next_continuation.as_deref(), Some("a"));
    let after_last = page(Some("b")).await;
    assert_eq!(after_last.next_continuation, None);
}

/// Folder-first console listings (sorted by name descending, size or modified) list every folder
/// exactly once, in the order the sort asks for.
#[tokio::test]
async fn sorted_console_listing_lists_every_folder_once() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "sorted-folders-bucket";
    let mut keys: Vec<String> = (0..150)
        .map(|number| format!("dir{number:03}/file"))
        .collect();
    keys.push("root.txt".to_string());
    store_keys(&storage, bucket, &keys).await;

    let (_, ascending_prefixes) = expected_entries(&keys, "", "/");
    for (sort, order) in [
        (ConsoleListSort::Name, SortOrder::Desc),
        (ConsoleListSort::Size, SortOrder::Asc),
        (ConsoleListSort::Modified, SortOrder::Desc),
    ] {
        let expected_prefixes: Vec<String> = match (sort, order) {
            (ConsoleListSort::Name, SortOrder::Desc) => {
                ascending_prefixes.iter().rev().cloned().collect()
            }
            _ => ascending_prefixes.clone(),
        };
        for max_keys in [1, 7, 200] {
            let (files, prefixes) =
                list_all_pages(&storage, bucket, "", "/", sort, order, max_keys, None).await;
            assert_eq!(
                prefixes, expected_prefixes,
                "{sort:?} {order:?}, max-keys={max_keys}"
            );
            assert_eq!(
                files,
                ["root.txt"],
                "{sort:?} {order:?}, max-keys={max_keys}"
            );
        }
    }
}

/// Large mixed bucket with several folders of 120 keys: the first flat batch, the second flat read and
/// the walk all run, and every page matches the S3 model at both page sizes.
#[tokio::test]
async fn large_random_bucket_matches_s3_model_at_large_pages() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "large-random-bucket";
    let mut keys = random_keys(0xB16, 900);
    for folder in 1..=5 {
        for number in 0..120 {
            keys.push(format!("F{folder}/k{number:03}"));
        }
    }
    keys.sort();
    store_keys(&storage, bucket, &keys).await;

    for delimiter in ["/", "::"] {
        let (expected_files, expected_prefixes) = expected_entries(&keys, "", delimiter);
        for max_keys in [250, 1000] {
            let (mut files, mut prefixes) = list_all_pages(
                &storage,
                bucket,
                "",
                delimiter,
                ConsoleListSort::Name,
                SortOrder::Asc,
                max_keys,
                None,
            )
            .await;
            files.sort();
            prefixes.sort();
            assert_eq!(
                files, expected_files,
                "files, delimiter {delimiter:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "prefixes, delimiter {delimiter:?}, max-keys={max_keys}"
            );
        }
    }
}

/// A folder that straddles row 201 of the first flat batch, followed by many files and then many folders.
#[tokio::test]
async fn folder_straddling_first_batch_is_followed_by_files_and_folders() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "straddling-batch-bucket";
    let mut keys: Vec<String> = (0..199).map(|number| format!("a{number:03}")).collect();
    keys.extend((0..50).map(|number| format!("b/k{number:03}")));
    keys.extend((0..300).map(|number| format!("c{number:03}")));
    keys.extend((0..100).map(|number| format!("d{number:02}/x")));
    store_keys(&storage, bucket, &keys).await;

    let (expected_files, expected_prefixes) = expected_entries(&keys, "", "/");
    for max_keys in [250, 1000] {
        let (mut files, prefixes) = list_all_pages(
            &storage,
            bucket,
            "",
            "/",
            ConsoleListSort::Name,
            SortOrder::Asc,
            max_keys,
            None,
        )
        .await;
        files.sort();
        assert_eq!(files, expected_files, "files, max-keys={max_keys}");
        assert_eq!(prefixes, expected_prefixes, "prefixes, max-keys={max_keys}");
    }
}

/// Search on a bucket with many folders: the paged name listing and the sorted console listing both
/// return the folders that hold a matching key, each once.
#[tokio::test]
async fn search_on_folder_heavy_bucket_matches_model() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "search-heavy-bucket";
    let mut keys = vec!["root-match".to_string(), "other.txt".to_string()];
    for number in 0..200 {
        keys.push(format!("dir{number:03}/a"));
        if number % 3 == 0 {
            keys.push(format!("dir{number:03}/match-{number}"));
        }
    }
    store_keys(&storage, bucket, &keys).await;

    let search = "match";
    let matching: Vec<String> = keys
        .iter()
        .filter(|key| key.contains(search))
        .cloned()
        .collect();
    let (expected_files, expected_prefixes) = expected_entries(&matching, "", "/");
    for (sort, order) in [
        (ConsoleListSort::Name, SortOrder::Asc),
        (ConsoleListSort::Size, SortOrder::Desc),
    ] {
        for max_keys in [1, 7, 1000] {
            let (mut files, prefixes) = list_all_pages(
                &storage,
                bucket,
                "",
                "/",
                sort,
                order,
                max_keys,
                Some(search),
            )
            .await;
            let mut sorted_prefixes = prefixes;
            sorted_prefixes.sort();
            files.sort();
            assert_eq!(
                files, expected_files,
                "files, {sort:?} {order:?}, max-keys={max_keys}"
            );
            assert_eq!(
                sorted_prefixes, expected_prefixes,
                "prefixes, {sort:?} {order:?}, max-keys={max_keys}"
            );
        }
    }
}

/// `max-keys` of `usize::MAX` lists everything in one page with no continuation token.
#[tokio::test]
async fn huge_max_keys_lists_everything_in_one_page() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "huge-max-keys-bucket";
    let keys: Vec<String> = ["a/1", "a/2", "b", "c/3", "d"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    store_keys(&storage, bucket, &keys).await;

    let (expected_files, expected_prefixes) = expected_entries(&keys, "", "/");
    for (sort, order) in [
        (ConsoleListSort::Name, SortOrder::Asc),
        (ConsoleListSort::Size, SortOrder::Asc),
    ] {
        let page = storage
            .list_objects_delimited_page(bucket, "", "/", None, usize::MAX, None, sort, order)
            .await
            .unwrap();
        assert_eq!(page.next_continuation, None, "{sort:?} {order:?}");
        let mut files: Vec<String> = page.files.into_iter().map(|meta| meta.key).collect();
        files.sort();
        let mut prefixes = page.prefixes;
        prefixes.sort();
        assert_eq!(files, expected_files, "files, {sort:?} {order:?}");
        assert_eq!(prefixes, expected_prefixes, "prefixes, {sort:?} {order:?}");
    }
}

/// A token naming a folder resumes past the folder's keys that sort after U+10FFFF. The listing used to
/// return `F/` on every page.
#[tokio::test]
async fn folder_token_does_not_relist_folder_tail() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(data_dir, &database_url).await;

    let bucket = "folder-tail-bucket";
    let keys: Vec<String> = ["F/a", "F/\u{10FFFF}x", "g"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    store_keys(&storage, bucket, &keys).await;

    let (expected_files, expected_prefixes) = expected_entries(&keys, "", "/");
    let (files, prefixes) = list_all_pages(
        &storage,
        bucket,
        "",
        "/",
        ConsoleListSort::Name,
        SortOrder::Asc,
        1,
        None,
    )
    .await;
    assert_eq!(files, expected_files);
    assert_eq!(prefixes, expected_prefixes);
}
