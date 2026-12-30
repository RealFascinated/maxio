use crate::common::*;

const VERSIONING_ENABLED: &[u8] = br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#;

/// One `<Version>` or `<DeleteMarker>` entry of a ListObjectVersions body.
struct Entry {
    key: String,
    version_id: String,
    is_latest: bool,
}

/// Every version and delete marker in a ListObjectVersions body, in no particular order.
fn entries(body: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for tag in ["Version", "DeleteMarker"] {
        let close = format!("</{tag}>");
        for block in body.split(format!("<{tag}>").as_str()).skip(1) {
            let block = &block[..block.find(close.as_str()).unwrap()];
            entries.push(Entry {
                key: extract_xml_tag(block, "Key").unwrap(),
                version_id: extract_xml_tag(block, "VersionId").unwrap(),
                is_latest: extract_xml_tag(block, "IsLatest").unwrap() == "true",
            });
        }
    }
    entries
}

/// Writes `body` to `key` and returns the version id from the response.
async fn put_object(base_url: &str, bucket: &str, key: &str, body: &[u8]) -> String {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), body.to_vec()).await;
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Creates a bucket holding `old.txt` as a pre-versioning object, then enables versioning.
async fn bucket_with_pre_versioning_object(base_url: &str, bucket: &str) {
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let put = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/old.txt"),
        b"before versioning".to_vec(),
    )
    .await;
    assert_eq!(put.status(), 200);
    let enable = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        VERSIONING_ENABLED.to_vec(),
    )
    .await;
    assert_eq!(enable.status(), 200);
}

#[tokio::test]
async fn is_latest_is_correct_across_pages() {
    let base_url = start_server().await;
    let bucket = "version-listing-pages";
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    let enable = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        VERSIONING_ENABLED.to_vec(),
    )
    .await;
    assert_eq!(enable.status(), 200);

    put_object(&base_url, bucket, "obj", b"v1").await;
    put_object(&base_url, bucket, "obj", b"v2").await;
    let delete = s3_request("DELETE", &format!("{base_url}/{bucket}/obj"), vec![]).await;
    assert_eq!(delete.status(), 204);
    let marker_id = delete
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // One entry per page, so each of the three entries of `obj` lands on its own page.
    let mut collected = Vec::new();
    let mut query = String::new();
    loop {
        let body = s3_request(
            "GET",
            &format!("{base_url}/{bucket}?versions&max-keys=1{query}"),
            vec![],
        )
        .await
        .text()
        .await
        .unwrap();
        collected.extend(entries(&body));
        if extract_xml_tag(&body, "IsTruncated").as_deref() != Some("true") {
            break;
        }
        let key_marker = extract_xml_tag(&body, "NextKeyMarker").unwrap();
        let version_marker = extract_xml_tag(&body, "NextVersionIdMarker").unwrap();
        query = format!(
            "&key-marker={}&version-id-marker={}",
            url_encode_query_value(&key_marker),
            url_encode_query_value(&version_marker)
        );
    }

    assert_eq!(collected.len(), 3);
    let latest: Vec<&Entry> = collected.iter().filter(|entry| entry.is_latest).collect();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].key, "obj");
    assert_eq!(latest[0].version_id, marker_id);
}

#[tokio::test]
async fn console_lists_null_version_id_and_latest_flag() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;
    let bucket = "console-null-listing";
    bucket_with_pre_versioning_object(&base_url, bucket).await;

    let listing = client()
        .get(format!(
            "{base_url}/api/buckets/{bucket}/versions?key=old.txt"
        ))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), 200);
    let body: serde_json::Value = listing.json().await.unwrap();
    let versions = body["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 1, "{body}");
    assert_eq!(versions[0]["versionId"], "null");
    assert_eq!(versions[0]["isLatest"], true);
    assert_eq!(versions[0]["isDeleteMarker"], false);
}

#[tokio::test]
async fn console_downloads_and_deletes_null_version() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;
    let bucket = "console-null-actions";
    bucket_with_pre_versioning_object(&base_url, bucket).await;

    let download = client()
        .get(format!(
            "{base_url}/api/buckets/{bucket}/objects/old.txt?download=1&versionId=null"
        ))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), 200);
    assert_eq!(&download.bytes().await.unwrap()[..], b"before versioning");

    let delete = client()
        .delete(format!(
            "{base_url}/api/buckets/{bucket}/objects/old.txt?versionId=null"
        ))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", &*base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 200);

    let current = s3_request("GET", &format!("{base_url}/{bucket}/old.txt"), vec![]).await;
    assert_eq!(current.status(), 404);
    let listing = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![])
        .await
        .text()
        .await
        .unwrap();
    assert!(entries(&listing).is_empty(), "{listing}");
}

/// Walks every page of a ListObjectVersions listing at `max_keys`, following the next markers.
async fn walk_version_pages(base_url: &str, bucket: &str, max_keys: usize) -> Vec<Entry> {
    let mut collected = Vec::new();
    let mut query = String::new();
    loop {
        let body = s3_request(
            "GET",
            &format!("{base_url}/{bucket}?versions&max-keys={max_keys}{query}"),
            vec![],
        )
        .await
        .text()
        .await
        .unwrap();
        collected.extend(entries(&body));
        if extract_xml_tag(&body, "IsTruncated").as_deref() != Some("true") {
            return collected;
        }
        let key_marker = extract_xml_tag(&body, "NextKeyMarker").unwrap();
        let version_marker = extract_xml_tag(&body, "NextVersionIdMarker").unwrap();
        query = format!(
            "&key-marker={}&version-id-marker={}",
            url_encode_query_value(&key_marker),
            url_encode_query_value(&version_marker)
        );
    }
}

#[tokio::test]
async fn paged_walk_matches_single_page_with_pre_versioning_objects() {
    let base_url = start_server().await;
    let bucket = "version-listing-null-walk";
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    // Current null objects before, between and after the keys that get several versions.
    for key in ["a.txt", "c.txt", "e.txt", "z.txt"] {
        let put = s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}"),
            key.as_bytes().to_vec(),
        )
        .await;
        assert_eq!(put.status(), 200);
    }
    let enable = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        VERSIONING_ENABLED.to_vec(),
    )
    .await;
    assert_eq!(enable.status(), 200);
    for key in ["b.txt", "d.txt", "f.txt"] {
        put_object(&base_url, bucket, key, b"v1").await;
        put_object(&base_url, bucket, key, b"v2").await;
    }
    let delete = s3_request("DELETE", &format!("{base_url}/{bucket}/d.txt"), vec![]).await;
    assert_eq!(delete.status(), 204);

    let single_page = s3_request(
        "GET",
        &format!("{base_url}/{bucket}?versions&max-keys=1000"),
        vec![],
    )
    .await
    .text()
    .await
    .unwrap();
    // A response lists its delete markers after its versions, so the order of the entries depends on
    // where the pages end. Sorting keeps repeated and missing entries visible.
    let sorted = |listed: Vec<Entry>| {
        let mut listed: Vec<(String, String, bool)> = listed
            .into_iter()
            .map(|entry| (entry.key, entry.version_id, entry.is_latest))
            .collect();
        listed.sort();
        listed
    };
    let expected = sorted(entries(&single_page));
    assert_eq!(expected.len(), 11);

    for max_keys in [1, 2, 3, 5] {
        let walked = sorted(walk_version_pages(&base_url, bucket, max_keys).await);
        assert_eq!(walked, expected, "max-keys={max_keys}");
    }
}
