use crate::common::*;

use std::collections::BTreeSet;

/// Page sizes around the internal scan batch (200) and the S3 default cap (1000).
const PAGE_SIZES: [usize; 7] = [1, 7, 100, 199, 200, 201, 999];

/// Keys mixing case, unicode, punctuation, a folder with more children than one scan batch,
/// and the largest code point. Returned in byte order, which is S3's listing order.
fn fixture_keys() -> Vec<String> {
    let mut keys: Vec<String> = [
        "Alpha.txt",
        "alpha/beta.txt",
        "Zeta",
        "zeta/",
        "é-unicode/ünï.txt",
        "日本/語.txt",
        "日本語",
        "a b+c.txt",
        "~tilde",
        "100%_done",
        "back\\slash",
        "a%b",
        "a_b",
        "ab",
        "a",
        "folder/",
        "folder/sub/deep.txt",
        "folder/sub/",
        "z\u{10000}",
        "\u{10ffff}tail",
    ]
    .iter()
    .map(|key| key.to_string())
    .collect();
    for number in 0..450 {
        keys.push(format!("big/item-{number:04}.dat"));
    }
    for number in 0..120 {
        keys.push(format!("flat-{number:03}"));
    }
    keys.sort();
    keys
}

/// Percent-encodes each path segment so `/` stays a separator.
fn encode_key_path(key: &str) -> String {
    key.split('/')
        .map(url_encode_query_value)
        .collect::<Vec<_>>()
        .join("/")
}

async fn put_keys(base_url: &str, bucket: &str, keys: &[String]) {
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    for key in keys {
        put_key(base_url, bucket, key).await;
    }
}

async fn put_key(base_url: &str, bucket: &str, key: &str) {
    let url = format!("{base_url}/{bucket}/{}", encode_key_path(key));
    assert_eq!(
        s3_request("PUT", &url, key.as_bytes().to_vec())
            .await
            .status(),
        200,
        "PUT {key}"
    );
}

/// Expected `(files, common prefixes)` for `delimiter` under `prefix` over `keys` (already sorted).
fn expected_delimited(
    keys: &[String],
    prefix: &str,
    delimiter: &str,
) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut prefixes = BTreeSet::new();
    for key in keys.iter().filter(|key| key.starts_with(prefix)) {
        let rest = &key[prefix.len()..];
        match rest.find(delimiter) {
            None => files.push(key.clone()),
            Some(position) => {
                prefixes.insert(key[..prefix.len() + position + delimiter.len()].to_string());
            }
        }
    }
    (files, prefixes.into_iter().collect())
}

/// Keys (from `<Contents>`) and common prefixes (from `<CommonPrefixes>`) of one listing page.
fn parse_listing(body: &str) -> (Vec<String>, Vec<String>) {
    let keys = body
        .split("<Contents>")
        .skip(1)
        .map(|block| extract_xml_tag(block, "Key").expect("Key in Contents"))
        .collect();
    let prefixes = body
        .split("<CommonPrefixes>")
        .skip(1)
        .map(|block| extract_xml_tag(block, "Prefix").expect("Prefix in CommonPrefixes"))
        .collect();
    (keys, prefixes)
}

/// Lists every page with ListObjectsV2, following `NextContinuationToken`.
async fn list_all_v2(
    base_url: &str,
    bucket: &str,
    query: &str,
    max_keys: usize,
) -> (Vec<String>, Vec<String>) {
    let mut keys = Vec::new();
    let mut prefixes = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut url = format!("{base_url}/{bucket}?list-type=2&max-keys={max_keys}{query}");
        if let Some(token) = &token {
            url.push_str(&format!(
                "&continuation-token={}",
                url_encode_query_value(token)
            ));
        }
        let body = s3_request("GET", &url, vec![]).await.text().await.unwrap();
        let (page_keys, page_prefixes) = parse_listing(&body);
        keys.extend(page_keys);
        prefixes.extend(page_prefixes);
        if !body.contains("<IsTruncated>true</IsTruncated>") {
            return (keys, prefixes);
        }
        token = Some(extract_xml_tag(&body, "NextContinuationToken").expect("token"));
    }
}

/// Lists every page with ListObjectsV1, following `NextMarker`.
async fn list_all_v1(
    base_url: &str,
    bucket: &str,
    query: &str,
    max_keys: usize,
) -> (Vec<String>, Vec<String>) {
    let mut keys = Vec::new();
    let mut prefixes = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let mut url = format!("{base_url}/{bucket}?max-keys={max_keys}{query}");
        if let Some(marker) = &marker {
            url.push_str(&format!("&marker={}", url_encode_query_value(marker)));
        }
        let body = s3_request("GET", &url, vec![]).await.text().await.unwrap();
        let (page_keys, page_prefixes) = parse_listing(&body);
        keys.extend(page_keys);
        prefixes.extend(page_prefixes);
        if !body.contains("<IsTruncated>true</IsTruncated>") {
            return (keys, prefixes);
        }
        marker = Some(extract_xml_tag(&body, "NextMarker").expect("NextMarker"));
    }
}

#[tokio::test]
async fn test_list_v2_pages_return_every_key_in_byte_order() {
    let base_url = start_server().await;
    let bucket = "listing-v2-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;
    let (expected_files, expected_prefixes) = expected_delimited(&keys, "", "/");

    for max_keys in PAGE_SIZES {
        let (flat_keys, flat_prefixes) = list_all_v2(&base_url, bucket, "", max_keys).await;
        assert_eq!(flat_keys, keys, "flat listing, max-keys={max_keys}");
        assert!(flat_prefixes.is_empty());

        let (files, prefixes) = list_all_v2(&base_url, bucket, "&delimiter=%2F", max_keys).await;
        assert_eq!(
            files, expected_files,
            "delimited files, max-keys={max_keys}"
        );
        assert_eq!(
            prefixes, expected_prefixes,
            "delimited prefixes, max-keys={max_keys}"
        );
    }
}

#[tokio::test]
async fn test_list_v1_pages_return_every_key_in_byte_order() {
    let base_url = start_server().await;
    let bucket = "listing-v1-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;
    let (expected_files, expected_prefixes) = expected_delimited(&keys, "", "/");

    for max_keys in PAGE_SIZES {
        let (flat_keys, _) = list_all_v1(&base_url, bucket, "", max_keys).await;
        assert_eq!(flat_keys, keys, "flat listing, max-keys={max_keys}");

        let (files, prefixes) = list_all_v1(&base_url, bucket, "&delimiter=%2F", max_keys).await;
        assert_eq!(
            files, expected_files,
            "delimited files, max-keys={max_keys}"
        );
        assert_eq!(
            prefixes, expected_prefixes,
            "delimited prefixes, max-keys={max_keys}"
        );
    }
}

#[tokio::test]
async fn test_list_prefix_filters_match_literal_prefix() {
    let base_url = start_server().await;
    let bucket = "listing-prefix-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;

    for prefix in [
        "",
        "a",
        "a%",
        "a_",
        "back\\",
        "日本",
        "é-unicode/",
        "big/item-04",
        "folder/",
        "z",
        "\u{10ffff}",
        "Z",
        "nothing-here/",
    ] {
        let encoded_prefix = url_encode_query_value(prefix);
        let expected: Vec<String> = keys
            .iter()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect();
        let query = format!("&prefix={encoded_prefix}");
        let (flat_keys, _) = list_all_v2(&base_url, bucket, &query, 7).await;
        assert_eq!(flat_keys, expected, "prefix {prefix:?}");

        let (expected_files, expected_prefixes) = expected_delimited(&keys, prefix, "/");
        let delimited_query = format!("{query}&delimiter=%2F");
        let (files, prefixes) = list_all_v2(&base_url, bucket, &delimited_query, 7).await;
        assert_eq!(files, expected_files, "delimited files, prefix {prefix:?}");
        assert_eq!(
            prefixes, expected_prefixes,
            "delimited prefixes, prefix {prefix:?}"
        );
    }
}

/// Lists every `<Version>` as `(key, version id)` across pages of ListObjectVersions.
async fn list_all_versions(base_url: &str, bucket: &str, max_keys: usize) -> Vec<(String, String)> {
    let mut versions = Vec::new();
    let mut key_marker: Option<String> = None;
    let mut version_marker: Option<String> = None;
    loop {
        let mut url = format!("{base_url}/{bucket}?versions&max-keys={max_keys}");
        if let Some(key_marker) = &key_marker {
            url.push_str(&format!(
                "&key-marker={}&version-id-marker={}",
                url_encode_query_value(key_marker),
                url_encode_query_value(version_marker.as_deref().unwrap_or("")),
            ));
        }
        let body = s3_request("GET", &url, vec![]).await.text().await.unwrap();
        for block in body.split("<Version>").skip(1) {
            versions.push((
                extract_xml_tag(block, "Key").expect("Key"),
                extract_xml_tag(block, "VersionId").expect("VersionId"),
            ));
        }
        if !body.contains("<IsTruncated>true</IsTruncated>") {
            return versions;
        }
        key_marker = Some(extract_xml_tag(&body, "NextKeyMarker").expect("NextKeyMarker"));
        // An empty marker (unversioned row) is serialized self-closing, which extract_xml_tag does not match.
        version_marker = Some(extract_xml_tag(&body, "NextVersionIdMarker").unwrap_or_default());
    }
}

#[tokio::test]
async fn test_list_object_versions_pages_keep_unversioned_keys() {
    let base_url = start_server().await;
    let bucket = "listing-versions-bucket";
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    for key in ["nu-1", "nu-2", "nu-3"] {
        put_key(&base_url, bucket, key).await;
    }
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}?versioning"),
            br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#.to_vec(),
        )
        .await
        .status(),
        200
    );
    for key in ["ver-1", "ver-1", "ver-2", "nu-2"] {
        put_key(&base_url, bucket, key).await;
    }

    let all_versions = list_all_versions(&base_url, bucket, 1000).await;
    let all_keys: BTreeSet<&str> = all_versions.iter().map(|(key, _)| key.as_str()).collect();
    assert!(all_keys.contains("nu-1") && all_keys.contains("nu-3"));
    for max_keys in [1, 2, 3] {
        assert_eq!(
            list_all_versions(&base_url, bucket, max_keys).await,
            all_versions,
            "max-keys={max_keys}"
        );
    }
}

#[tokio::test]
async fn test_console_search_ignores_case_of_accented_letters() {
    let base_url = start_server().await;
    let keys = ["Été.txt".to_string(), "autre.txt".to_string()];
    put_keys(&base_url, "search-bucket", &keys).await;
    let session = console_login(&base_url).await;

    for sort in ["name", "size"] {
        let response = client()
            .get(format!(
                "{base_url}/api/buckets/search-bucket/objects?sort={sort}&q={}",
                url_encode_query_value("éTÉ")
            ))
            .header("cookie", format!("maxio_session={session}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        let found: Vec<&str> = body["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["key"].as_str().unwrap())
            .collect();
        assert_eq!(found, ["Été.txt"], "sort={sort}");
    }
}

/// Lists every page of the console object listing, following `nextContinuationToken`.
async fn console_list_all(
    base_url: &str,
    session: &str,
    bucket: &str,
    query: &str,
) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut prefixes = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut url = format!("{base_url}/api/buckets/{bucket}/objects?{query}");
        if let Some(token) = &token {
            url.push_str(&format!("&start_after={}", url_encode_query_value(token)));
        }
        let body: serde_json::Value = client()
            .get(url)
            .header("cookie", format!("maxio_session={session}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        files.extend(
            body["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| file["key"].as_str().unwrap().to_string()),
        );
        prefixes.extend(
            body["prefixes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|prefix| prefix.as_str().unwrap().to_string()),
        );
        match body["nextContinuationToken"].as_str() {
            Some(next) => token = Some(next.to_string()),
            None => return (files, prefixes),
        }
    }
}

#[tokio::test]
async fn test_list_v2_start_after_inside_folder_lists_remaining_keys() {
    let base_url = start_server().await;
    let bucket = "listing-start-after-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;

    for start_after in [
        "big/item-0200.dat",
        "big/",
        "big/item-0449.dat",
        "folder/sub/",
        "a",
    ] {
        let remaining: Vec<String> = keys
            .iter()
            .filter(|key| key.as_str() > start_after)
            .cloned()
            .collect();
        let (expected_files, expected_prefixes) = expected_delimited(&remaining, "", "/");
        let query = format!(
            "&delimiter=%2F&start-after={}",
            url_encode_query_value(start_after)
        );
        for max_keys in PAGE_SIZES {
            let (files, prefixes) = list_all_v2(&base_url, bucket, &query, max_keys).await;
            assert_eq!(
                files, expected_files,
                "files after {start_after:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "prefixes after {start_after:?}, max-keys={max_keys}"
            );
        }
    }
}

#[tokio::test]
async fn test_list_delimited_includes_exact_prefix_key_and_folder_marker() {
    let base_url = start_server().await;
    let bucket = "exact-prefix-bucket";
    let keys: Vec<String> = ["dir/", "dir/q", "dir/q-sub/child", "dir/qa", "q", "qa"]
        .iter()
        .map(|key| key.to_string())
        .collect();
    put_keys(&base_url, bucket, &keys).await;

    for prefix in ["q", "dir/", "dir/q"] {
        let (expected_files, expected_prefixes) = expected_delimited(&keys, prefix, "/");
        let query = format!("&prefix={}&delimiter=%2F", url_encode_query_value(prefix));
        for max_keys in [1, 2, 1000] {
            let (files, prefixes) = list_all_v2(&base_url, bucket, &query, max_keys).await;
            assert_eq!(
                files, expected_files,
                "v2 files, prefix {prefix:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "v2 prefixes, prefix {prefix:?}, max-keys={max_keys}"
            );
            let (files, prefixes) = list_all_v1(&base_url, bucket, &query, max_keys).await;
            assert_eq!(
                files, expected_files,
                "v1 files, prefix {prefix:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "v1 prefixes, prefix {prefix:?}, max-keys={max_keys}"
            );
        }
    }

    let first_page = s3_request(
        "GET",
        &format!("{base_url}/{bucket}?list-type=2&max-keys=1&delimiter=%2F&prefix=q"),
        vec![],
    )
    .await
    .text()
    .await
    .unwrap();
    assert_eq!(parse_listing(&first_page).0, vec!["q".to_string()]);
}

#[tokio::test]
async fn test_listing_rejects_nul_and_undecodable_tokens_with_invalid_argument() {
    let base_url = start_server().await;
    let bucket = "listing-invalid-input-bucket";
    put_keys(&base_url, bucket, &["a".to_string()]).await;

    let nul_token = url_encode_query_value(&base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"a\0",
    ));
    let invalid_base64 = url_encode_query_value("!!!");
    let invalid_utf8 = url_encode_query_value("/w==");
    let urls = [
        format!("{base_url}/{bucket}?list-type=2&prefix=a%00"),
        format!("{base_url}/{bucket}?list-type=2&delimiter=%2F&prefix=a%00"),
        format!("{base_url}/{bucket}?list-type=2&start-after=a%00"),
        format!("{base_url}/{bucket}?list-type=2&continuation-token={nul_token}"),
        format!("{base_url}/{bucket}?list-type=2&continuation-token={invalid_base64}"),
        format!("{base_url}/{bucket}?list-type=2&continuation-token={invalid_utf8}"),
        format!("{base_url}/{bucket}?max-keys=1&prefix=a%00"),
        format!("{base_url}/{bucket}?max-keys=1&marker=a%00"),
        format!("{base_url}/{bucket}?versions&prefix=a%00"),
        format!("{base_url}/{bucket}?versions&key-marker=a%00"),
    ];
    for url in urls {
        let resp = s3_request("GET", &url, vec![]).await;
        let status = resp.status();
        let body = resp.text().await.unwrap();
        assert_eq!(status, 400, "{url}");
        assert!(
            body.contains("<Code>InvalidArgument</Code>"),
            "{url}: {body}"
        );
    }
}

#[tokio::test]
async fn test_console_listing_rejects_nul_with_bad_request() {
    let base_url = start_server().await;
    let bucket = "console-nul-bucket";
    put_keys(&base_url, bucket, &["a".to_string()]).await;
    let session = console_login(&base_url).await;

    for query in ["prefix=a%00", "start_after=a%00", "q=a%00"] {
        let resp = client()
            .get(format!("{base_url}/api/buckets/{bucket}/objects?{query}"))
            .header("cookie", format!("maxio_session={session}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{query}");
    }
}

#[tokio::test]
async fn test_list_v2_multi_character_delimiter_lists_every_entry_once() {
    let base_url = start_server().await;
    let bucket = "listing-delimiter-bucket";
    let mut keys: Vec<String> = [
        "a::b::c",
        "a::b::d",
        "a::x",
        "a::",
        "a:b",
        "a:::z",
        "ab::c",
        "x::y::z::w",
        "x::y",
        "::",
    ]
    .iter()
    .map(|key| key.to_string())
    .collect();
    for number in 0..260 {
        keys.push(format!("a::b::bulk-{number:03}"));
    }
    keys.sort();
    put_keys(&base_url, bucket, &keys).await;

    for prefix in ["", "a::", "a:"] {
        let (expected_files, expected_prefixes) = expected_delimited(&keys, prefix, "::");
        let query = format!(
            "&prefix={}&delimiter=%3A%3A",
            url_encode_query_value(prefix)
        );
        for max_keys in PAGE_SIZES {
            let (files, prefixes) = list_all_v2(&base_url, bucket, &query, max_keys).await;
            assert_eq!(
                files, expected_files,
                "files, prefix {prefix:?}, max-keys={max_keys}"
            );
            assert_eq!(
                prefixes, expected_prefixes,
                "prefixes, prefix {prefix:?}, max-keys={max_keys}"
            );
        }
    }
}

#[tokio::test]
async fn test_console_search_lists_folders_with_matching_keys() {
    let base_url = start_server().await;
    let bucket = "listing-search-folders-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;
    let session = console_login(&base_url).await;

    for search in ["sub", "item-04", "alpha"] {
        let matching: Vec<String> = keys
            .iter()
            .filter(|key| key.to_lowercase().contains(search))
            .cloned()
            .collect();
        let (expected_files, expected_prefixes) = expected_delimited(&matching, "", "/");
        for max_keys in [1, 7, 200] {
            let query = format!("delimiter=%2F&sort=name&max_keys={max_keys}&q={search}");
            let (files, prefixes) = console_list_all(&base_url, &session, bucket, &query).await;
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

#[tokio::test]
async fn test_console_listing_lists_every_entry_for_each_sort() {
    let base_url = start_server().await;
    let bucket = "listing-console-sorts-bucket";
    let keys = fixture_keys();
    put_keys(&base_url, bucket, &keys).await;
    let session = console_login(&base_url).await;

    for prefix in ["", "folder/", "big/"] {
        let (mut expected_files, expected_prefixes) = expected_delimited(&keys, prefix, "/");
        // The console never lists the open folder's own marker as an entry inside itself.
        expected_files.retain(|key| key != prefix);
        expected_files.sort();
        for sort_and_order in [
            "sort=name",
            "sort=name&order=desc",
            "sort=size",
            "sort=modified&order=desc",
            "sort=type",
        ] {
            for max_keys in [1, 7, 200] {
                let query = format!(
                    "delimiter=%2F&prefix={}&{sort_and_order}&max_keys={max_keys}",
                    url_encode_query_value(prefix)
                );
                let (mut files, mut prefixes) =
                    console_list_all(&base_url, &session, bucket, &query).await;
                files.sort();
                prefixes.sort();
                assert_eq!(
                    files, expected_files,
                    "files, prefix {prefix:?}, {sort_and_order}, max-keys={max_keys}"
                );
                assert_eq!(
                    prefixes, expected_prefixes,
                    "prefixes, prefix {prefix:?}, {sort_and_order}, max-keys={max_keys}"
                );
            }
        }
    }
}

/// A page that ends on a folder must not bring that folder back on a later page when keys land in it
/// between the requests. `a/2` is uploaded after the first page of each protocol, so every page
/// after the first must skip `a/`.
#[tokio::test]
async fn folder_not_repeated_after_upload_between_pages() {
    let base_url = start_server().await;
    let initial_keys = ["a/1", "b/1", "c.txt"].map(String::from);
    let delimited = "delimiter=%2F&max-keys=1";

    let v2_bucket = "folder-repeat-v2";
    put_keys(&base_url, v2_bucket, &initial_keys).await;
    let mut v2_prefixes = Vec::new();
    let mut token: Option<String> = None;
    let mut uploaded = false;
    loop {
        let mut url = format!("{base_url}/{v2_bucket}?list-type=2&{delimited}");
        if let Some(token) = &token {
            url.push_str(&format!(
                "&continuation-token={}",
                url_encode_query_value(token)
            ));
        }
        let body = s3_request("GET", &url, vec![]).await.text().await.unwrap();
        v2_prefixes.extend(parse_listing(&body).1);
        if !uploaded {
            put_key(&base_url, v2_bucket, "a/2").await;
            uploaded = true;
        }
        if !body.contains("<IsTruncated>true</IsTruncated>") {
            break;
        }
        token = Some(extract_xml_tag(&body, "NextContinuationToken").expect("token"));
    }
    assert_eq!(v2_prefixes, ["a/", "b/"], "ListObjectsV2");

    let v1_bucket = "folder-repeat-v1";
    put_keys(&base_url, v1_bucket, &initial_keys).await;
    let mut v1_prefixes = Vec::new();
    let mut v1_markers = Vec::new();
    let mut marker: Option<String> = None;
    uploaded = false;
    loop {
        let mut url = format!("{base_url}/{v1_bucket}?{delimited}");
        if let Some(marker) = &marker {
            url.push_str(&format!("&marker={}", url_encode_query_value(marker)));
        }
        let body = s3_request("GET", &url, vec![]).await.text().await.unwrap();
        v1_prefixes.extend(parse_listing(&body).1);
        if !uploaded {
            put_key(&base_url, v1_bucket, "a/2").await;
            uploaded = true;
        }
        if !body.contains("<IsTruncated>true</IsTruncated>") {
            break;
        }
        let next_marker = extract_xml_tag(&body, "NextMarker").expect("NextMarker");
        v1_markers.push(next_marker.clone());
        marker = Some(next_marker);
    }
    assert_eq!(v1_prefixes, ["a/", "b/"], "ListObjectsV1");
    assert_eq!(
        v1_markers,
        ["a/", "b/"],
        "ListObjectsV1 NextMarker is the plain folder name"
    );

    let console_bucket = "folder-repeat-console";
    put_keys(&base_url, console_bucket, &initial_keys).await;
    let session = console_login(&base_url).await;
    let mut console_prefixes = Vec::new();
    let mut start_after: Option<String> = None;
    uploaded = false;
    loop {
        let mut url =
            format!("{base_url}/api/buckets/{console_bucket}/objects?delimiter=%2F&max_keys=1");
        if let Some(start_after) = &start_after {
            url.push_str(&format!(
                "&start_after={}",
                url_encode_query_value(start_after)
            ));
        }
        let body: serde_json::Value = client()
            .get(url)
            .header("cookie", format!("maxio_session={session}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        console_prefixes.extend(
            body["prefixes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|prefix| prefix.as_str().unwrap().to_string()),
        );
        if !uploaded {
            put_key(&base_url, console_bucket, "a/2").await;
            uploaded = true;
        }
        match body["nextContinuationToken"].as_str() {
            Some(next) => start_after = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(console_prefixes, ["a/", "b/"], "console listing");
}
