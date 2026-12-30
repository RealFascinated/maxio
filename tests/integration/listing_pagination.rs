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

/// Expected `(files, common prefixes)` for a delimiter of `/` over `keys` (already sorted).
fn expected_delimited(keys: &[String], prefix: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut prefixes = BTreeSet::new();
    for key in keys.iter().filter(|key| key.starts_with(prefix)) {
        let rest = &key[prefix.len()..];
        match rest.find('/') {
            _ if rest.is_empty() => {}
            None => files.push(key.clone()),
            Some(position) => {
                prefixes.insert(key[..prefix.len() + position + 1].to_string());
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
    let (expected_files, expected_prefixes) = expected_delimited(&keys, "");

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
    let (expected_files, expected_prefixes) = expected_delimited(&keys, "");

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

        let (expected_files, expected_prefixes) = expected_delimited(&keys, prefix);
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
