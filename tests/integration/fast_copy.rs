//! CopyObject behaviour around the fast path that copies the stored file. These tests pin what
//! the normal get-then-put path already answers, so they pass before the fast path exists.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use maxio::storage::blob::BlobStorage;
use maxio::storage::cache::CacheLayer;
use maxio::storage::compression::Compression;
use maxio::storage::{BucketMeta, MetadataStore, ObjectStorage, PgMetadataStore, Storage};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

use crate::common::*;
use crate::faulty_metadata::{FaultPlan, FaultyMetadataStore, WriteFault};

/// Payload with repeats, so LZ4 stores it smaller than its plain size.
fn compressible(len: usize) -> Vec<u8> {
    (0..len).map(|index| ((index / 13) % 97) as u8).collect()
}

/// Quoted ETag S3 returns for a single-part object holding `bytes`.
fn md5_etag(bytes: &[u8]) -> String {
    let mut hasher = maxio::storage::hashing::EtagMd5::new();
    hasher.update(bytes);
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("\"{hex}\"")
}

/// ETag from a CopyObjectResult body, with XML-escaped quotes restored.
fn xml_etag(body: &str) -> String {
    extract_xml_tag(body, "ETag")
        .unwrap()
        .replace("&quot;", "\"")
}

async fn create_bucket(base_url: &str, bucket: &str) {
    let response = s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    assert_eq!(response.status(), 200);
}

/// New buckets default to LZ4, so buckets meant to hold raw bytes must turn it off.
async fn set_compression(base_url: &str, bucket: &str, enabled: bool) {
    let session = console_login(base_url).await;
    let response = client()
        .put(format!("{base_url}/api/buckets/{bucket}/compression"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({"enabled": enabled}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

async fn enable_versioning(base_url: &str, bucket: &str) {
    let body = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
    let response = s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        body.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(response.status(), 200);
}

async fn put_object(base_url: &str, bucket: &str, key: &str, body: Vec<u8>, content_type: &str) {
    let response = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}/{key}"),
        body,
        vec![("content-type", content_type)],
    )
    .await;
    assert_eq!(response.status(), 200);
}

async fn copy_object(
    base_url: &str,
    copy_source: &str,
    bucket: &str,
    key: &str,
    extra_headers: Vec<(&str, &str)>,
) -> reqwest::Response {
    let mut headers = vec![("x-amz-copy-source", copy_source)];
    headers.extend(extra_headers);
    s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}/{key}"),
        vec![],
        headers,
    )
    .await
}

/// Reads `path` (bucket and key, with an optional query) and asserts the request succeeds.
async fn get_bytes(base_url: &str, path: &str) -> Vec<u8> {
    let response = s3_request("GET", &format!("{base_url}/{path}"), vec![]).await;
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap().to_vec()
}

fn stored_len(data_dir: &str, bucket: &str, key: &str) -> u64 {
    std::fs::metadata(format!("{data_dir}/buckets/{bucket}/{key}"))
        .unwrap()
        .len()
}

/// Uploads one multipart object from `parts` (each part's bytes) and asserts it completes.
async fn multipart_put(base_url: &str, bucket: &str, key: &str, parts: &[Vec<u8>]) {
    let create = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploads"),
        vec![],
    )
    .await;
    assert_eq!(create.status(), 200);
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();

    let mut completed_parts = String::new();
    for (index, part) in parts.iter().enumerate() {
        let part_number = index + 1;
        let response = s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/{key}?partNumber={part_number}&uploadId={upload_id}"),
            part.clone(),
        )
        .await;
        assert_eq!(response.status(), 200);
        let etag = response.headers().get("etag").unwrap().to_str().unwrap();
        completed_parts.push_str(&format!(
            "<Part><PartNumber>{part_number}</PartNumber><ETag>{etag}</ETag></Part>"
        ));
    }

    let body = format!("<CompleteMultipartUpload>{completed_parts}</CompleteMultipartUpload>");
    let response = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/{key}?uploadId={upload_id}"),
        body.into_bytes(),
    )
    .await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn copy_keeps_plain_object_etag_checksum_and_content_type() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "plain").await;
    set_compression(base_url, "plain", false).await;

    let body = b"copy me".to_vec();
    let put = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/plain/src.txt"),
        body.clone(),
        vec![
            ("content-type", "text/plain"),
            ("x-amz-checksum-algorithm", "CRC32"),
        ],
    )
    .await;
    assert_eq!(put.status(), 200);

    let copy = copy_object(base_url, "/plain/src.txt", "plain", "dst.txt", vec![]).await;
    assert_eq!(copy.status(), 200);
    let copy_body = copy.text().await.unwrap();
    assert_eq!(xml_etag(&copy_body), md5_etag(&body));
    assert!(copy_body.contains("<LastModified>"));

    let source = s3_request("HEAD", &format!("{base_url}/plain/src.txt"), vec![]).await;
    let destination = s3_request("HEAD", &format!("{base_url}/plain/dst.txt"), vec![]).await;
    for name in ["etag", "content-type", "x-amz-checksum-crc32"] {
        assert_eq!(
            source.headers().get(name),
            destination.headers().get(name),
            "{name}"
        );
    }
    assert!(destination.headers().get("x-amz-checksum-crc32").is_some());
    assert!(destination.headers().get("last-modified").is_some());
    assert_eq!(get_bytes(base_url, "plain/dst.txt").await, body);
    assert_eq!(
        count_leftover_temp_files(&Path::new(handle.data_dir()).join("buckets")),
        0
    );
}

#[tokio::test]
async fn copy_keeps_compressed_object_etag_and_bytes() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "packed").await;
    set_compression(base_url, "packed", true).await;

    let body = compressible(1024 * 1024);
    put_object(
        base_url,
        "packed",
        "src.bin",
        body.clone(),
        "application/octet-stream",
    )
    .await;
    assert!(stored_len(handle.data_dir(), "packed", "src.bin") < body.len() as u64);

    let copy = copy_object(base_url, "/packed/src.bin", "packed", "dst.bin", vec![]).await;
    assert_eq!(copy.status(), 200);
    assert_eq!(xml_etag(&copy.text().await.unwrap()), md5_etag(&body));
    assert_eq!(get_bytes(base_url, "packed/dst.bin").await, body);
    assert!(stored_len(handle.data_dir(), "packed", "dst.bin") < body.len() as u64);
    assert_eq!(
        count_leftover_temp_files(&Path::new(handle.data_dir()).join("buckets")),
        0
    );
}

#[tokio::test]
async fn copy_between_compressed_and_plain_buckets_stores_destination_form() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "packed").await;
    set_compression(base_url, "packed", true).await;
    create_bucket(base_url, "plain").await;
    set_compression(base_url, "plain", false).await;

    let body = compressible(1024 * 1024);
    put_object(
        base_url,
        "packed",
        "src.bin",
        body.clone(),
        "application/octet-stream",
    )
    .await;

    // Compressed source into a plain bucket: the copy must be stored raw.
    let to_plain = copy_object(base_url, "/packed/src.bin", "plain", "raw.bin", vec![]).await;
    assert_eq!(to_plain.status(), 200);
    assert_eq!(get_bytes(base_url, "plain/raw.bin").await, body);
    assert_eq!(
        stored_len(handle.data_dir(), "plain", "raw.bin"),
        body.len() as u64
    );

    // Raw source into a compressed bucket: the copy must be stored compressed.
    put_object(
        base_url,
        "plain",
        "again.bin",
        body.clone(),
        "application/octet-stream",
    )
    .await;
    let to_packed = copy_object(base_url, "/plain/again.bin", "packed", "packed.bin", vec![]).await;
    assert_eq!(to_packed.status(), 200);
    assert_eq!(get_bytes(base_url, "packed/packed.bin").await, body);
    assert!(stored_len(handle.data_dir(), "packed", "packed.bin") < body.len() as u64);
}

#[tokio::test]
async fn copy_of_multipart_object_gets_plain_md5_etag() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "multi").await;
    set_compression(base_url, "multi", false).await;

    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        (
            "two.bin",
            vec![vec![b'a'; 5 * 1024 * 1024], vec![b'b'; 1000]],
        ),
        ("one.bin", vec![vec![b'c'; 3000]]),
    ];
    for (key, parts) in &cases {
        multipart_put(base_url, "multi", key, parts).await;
        let head = s3_request("HEAD", &format!("{base_url}/multi/{key}"), vec![]).await;
        let source_etag = head.headers().get("etag").unwrap().to_str().unwrap();
        assert!(
            source_etag.contains('-'),
            "{key} should be a multipart ETag"
        );

        let body = parts.concat();
        let destination = format!("copy-{key}");
        let copy = copy_object(
            base_url,
            &format!("/multi/{key}"),
            "multi",
            &destination,
            vec![],
        )
        .await;
        assert_eq!(copy.status(), 200);
        assert_eq!(xml_etag(&copy.text().await.unwrap()), md5_etag(&body));
        assert_eq!(
            get_bytes(base_url, &format!("multi/{destination}")).await,
            body
        );
    }
}

#[tokio::test]
async fn copy_onto_itself_with_replace_changes_content_type_only() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "plain").await;
    set_compression(base_url, "plain", false).await;

    let body = b"same bytes".to_vec();
    put_object(base_url, "plain", "self.txt", body.clone(), "text/plain").await;
    let copy = copy_object(
        base_url,
        "/plain/self.txt",
        "plain",
        "self.txt",
        vec![
            ("x-amz-metadata-directive", "REPLACE"),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(copy.status(), 200);

    let head = s3_request("HEAD", &format!("{base_url}/plain/self.txt"), vec![]).await;
    assert_eq!(
        head.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "application/json"
    );
    assert_eq!(get_bytes(base_url, "plain/self.txt").await, body);
}

#[tokio::test]
async fn overwriting_or_deleting_source_leaves_copy_intact() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "live").await;

    put_object(
        base_url,
        "live",
        "src.txt",
        b"old bytes".to_vec(),
        "text/plain",
    )
    .await;
    let copy = copy_object(base_url, "/live/src.txt", "live", "dst.txt", vec![]).await;
    assert_eq!(copy.status(), 200);

    put_object(
        base_url,
        "live",
        "src.txt",
        b"new bytes, longer".to_vec(),
        "text/plain",
    )
    .await;
    assert_eq!(get_bytes(base_url, "live/dst.txt").await, b"old bytes");

    let delete = s3_request("DELETE", &format!("{base_url}/live/src.txt"), vec![]).await;
    assert_eq!(delete.status(), 204);
    assert_eq!(get_bytes(base_url, "live/dst.txt").await, b"old bytes");
}

#[tokio::test]
async fn copy_right_after_source_overwrite_copies_new_bytes() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "overwritten").await;

    put_object(
        base_url,
        "overwritten",
        "src.txt",
        b"old bytes".to_vec(),
        "text/plain",
    )
    .await;
    put_object(
        base_url,
        "overwritten",
        "src.txt",
        b"new bytes, longer".to_vec(),
        "text/plain",
    )
    .await;

    let copy = copy_object(
        base_url,
        "/overwritten/src.txt",
        "overwritten",
        "dst.txt",
        vec![],
    )
    .await;
    assert_eq!(copy.status(), 200);
    assert_eq!(
        get_bytes(base_url, "overwritten/dst.txt").await,
        b"new bytes, longer"
    );
}

#[tokio::test]
async fn copy_of_current_object_in_versioned_bucket_copies_latest_version() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "cur-src").await;
    create_bucket(base_url, "cur-dst").await;
    enable_versioning(base_url, "cur-src").await;

    put_object(
        base_url,
        "cur-src",
        "doc.txt",
        b"first".to_vec(),
        "text/plain",
    )
    .await;
    put_object(
        base_url,
        "cur-src",
        "doc.txt",
        b"second".to_vec(),
        "text/plain",
    )
    .await;

    let copy = copy_object(base_url, "/cur-src/doc.txt", "cur-dst", "copy.txt", vec![]).await;
    assert_eq!(copy.status(), 200);
    assert_eq!(get_bytes(base_url, "cur-dst/copy.txt").await, b"second");
}

#[tokio::test]
async fn copy_of_archived_null_version_copies_null_bytes() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "null-src").await;
    create_bucket(base_url, "null-dst").await;

    // Written before versioning is enabled, so it becomes the null version once newer writes land.
    put_object(
        base_url,
        "null-src",
        "doc.txt",
        b"null bytes".to_vec(),
        "text/plain",
    )
    .await;
    enable_versioning(base_url, "null-src").await;
    put_object(
        base_url,
        "null-src",
        "doc.txt",
        b"newer bytes".to_vec(),
        "text/plain",
    )
    .await;

    let copy = copy_object(
        base_url,
        "/null-src/doc.txt?versionId=null",
        "null-dst",
        "copy.txt",
        vec![],
    )
    .await;
    assert_eq!(copy.status(), 200);
    assert_eq!(
        get_bytes(base_url, "null-dst/copy.txt").await,
        b"null bytes"
    );
}

#[tokio::test]
async fn copy_from_and_into_versioned_buckets_uses_version_ids() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "ver-src").await;
    create_bucket(base_url, "ver-dst").await;
    enable_versioning(base_url, "ver-src").await;
    enable_versioning(base_url, "ver-dst").await;

    let first = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/ver-src/doc.txt"),
        b"first".to_vec(),
        vec![("content-type", "text/plain")],
    )
    .await;
    let first_version = first
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let second = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/ver-src/doc.txt"),
        b"second".to_vec(),
        vec![("content-type", "text/plain")],
    )
    .await;
    let second_version = second
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let copy = copy_object(
        base_url,
        &format!("/ver-src/doc.txt?versionId={first_version}"),
        "ver-dst",
        "copy.txt",
        vec![],
    )
    .await;
    assert_eq!(copy.status(), 200);
    let copy_version = copy
        .headers()
        .get("x-amz-version-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        get_bytes(
            base_url,
            &format!("ver-dst/copy.txt?versionId={copy_version}")
        )
        .await,
        b"first"
    );
    assert_eq!(get_bytes(base_url, "ver-dst/copy.txt").await, b"first");

    // Each side loses a version; the other side's version is unchanged.
    let delete_source = s3_request(
        "DELETE",
        &format!("{base_url}/ver-src/doc.txt?versionId={first_version}"),
        vec![],
    )
    .await;
    assert_eq!(delete_source.status(), 204);
    assert_eq!(get_bytes(base_url, "ver-dst/copy.txt").await, b"first");

    let delete_copy = s3_request(
        "DELETE",
        &format!("{base_url}/ver-dst/copy.txt?versionId={copy_version}"),
        vec![],
    )
    .await;
    assert_eq!(delete_copy.status(), 204);
    assert_eq!(
        get_bytes(
            base_url,
            &format!("ver-src/doc.txt?versionId={second_version}")
        )
        .await,
        b"second"
    );
}

#[tokio::test]
async fn copy_from_writeback_source_reads_the_cached_bytes() {
    let (handle, _cache_dir) = start_server_with_writeback_cache().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "writeback").await;

    let body = b"written through the cache".to_vec();
    put_object(base_url, "writeback", "src.txt", body.clone(), "text/plain").await;
    let copy = copy_object(
        base_url,
        "/writeback/src.txt",
        "writeback",
        "dst.txt",
        vec![],
    )
    .await;
    assert_eq!(copy.status(), 200);
    assert_eq!(get_bytes(base_url, "writeback/dst.txt").await, body);
}

/// Rounds of copies run while the source is overwritten with another body of the same length.
/// Every copy's ETag must be the MD5 of the bytes it returned.
const RACE_ROUNDS: usize = 200;
/// Above the small-object threshold, so both write paths are exercised.
const RACE_BODY_LEN: usize = 300 * 1024;

async fn same_length_overwrite_race(base_url: &str) {
    create_bucket(base_url, "race").await;
    let first = vec![b'a'; RACE_BODY_LEN];
    let second = vec![b'b'; RACE_BODY_LEN];
    put_object(
        base_url,
        "race",
        "src.bin",
        first.clone(),
        "application/octet-stream",
    )
    .await;

    let writer_url = base_url.to_string();
    let writer = tokio::spawn(async move {
        for round in 0..RACE_ROUNDS {
            let body = if round % 2 == 0 {
                second.clone()
            } else {
                first.clone()
            };
            put_object(
                &writer_url,
                "race",
                "src.bin",
                body,
                "application/octet-stream",
            )
            .await;
        }
    });

    for round in 0..RACE_ROUNDS {
        let destination = format!("copy-{round}.bin");
        let copy = copy_object(base_url, "/race/src.bin", "race", &destination, vec![]).await;
        assert_eq!(copy.status(), 200);
        let etag = xml_etag(&copy.text().await.unwrap());
        let copied = get_bytes(base_url, &format!("race/{destination}")).await;
        assert_eq!(
            etag,
            md5_etag(&copied),
            "copy {round} ETag does not match its bytes"
        );
    }
    writer.await.unwrap();
}

#[tokio::test]
async fn same_length_overwrite_race_keeps_etag_matched_to_bytes() {
    let handle = start_server().await;
    same_length_overwrite_race(&handle).await;
}

#[tokio::test]
async fn same_length_overwrite_race_with_writeback_cache() {
    let (handle, _cache_dir) = start_server_with_writeback_cache().await;
    same_length_overwrite_race(&handle).await;
}

#[tokio::test]
async fn copy_error_cases_keep_the_normal_path_answers() {
    let handle = start_server().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "errs").await;

    let missing = copy_object(base_url, "/errs/missing.txt", "errs", "dst1.txt", vec![]).await;
    assert_eq!(missing.status(), 404);

    // The stored file no longer matches its row, so the read path reports it missing.
    put_object(
        base_url,
        "errs",
        "short.bin",
        vec![b'z'; 4096],
        "application/octet-stream",
    )
    .await;
    std::fs::write(
        format!("{}/buckets/errs/short.bin", handle.data_dir()),
        b"oops",
    )
    .unwrap();
    let truncated = copy_object(base_url, "/errs/short.bin", "errs", "dst2.bin", vec![]).await;
    assert_eq!(truncated.status(), 404);

    // A folder marker is an empty object, so copying it yields an empty object.
    let marker =
        s3_request_with_headers("PUT", &format!("{base_url}/errs/dir/"), vec![], vec![]).await;
    assert_eq!(marker.status(), 200);
    let folder = copy_object(base_url, "/errs/dir/", "errs", "dst3.txt", vec![]).await;
    assert_eq!(folder.status(), 200);
    assert_eq!(get_bytes(base_url, "errs/dst3.txt").await, Vec::<u8>::new());

    // No row has the spelling `a//b`, so it is not found.
    put_object(base_url, "errs", "a/b", b"nested".to_vec(), "text/plain").await;
    let noncanonical = copy_object(base_url, "/errs/a//b", "errs", "dst4.txt", vec![]).await;
    assert_eq!(noncanonical.status(), 404);
}

/// Storage stack over a fresh database with the row-write fault plan attached. `writeback`
/// picks the cache mode.
struct Fixture {
    storage: Arc<dyn Storage>,
    plan: Arc<FaultPlan>,
    _tmp: TempDir,
}

async fn fixture(writeback: bool) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data").to_str().unwrap().to_string();
    let cache_dir = tmp.path().join("cache").to_str().unwrap().to_string();
    std::fs::create_dir_all(&data_dir).unwrap();
    let database_url = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let writer_pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let plan = Arc::new(FaultPlan::default());
    let writer: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(writer_pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let real: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        maxio::config::MemoryCacheLimits::default(),
    ));
    let meta: Arc<dyn MetadataStore> = Arc::new(FaultyMetadataStore {
        inner: real,
        plan: Arc::clone(&plan),
        writer,
    });
    let cache = Arc::new(
        CacheLayer::new(
            &cache_dir,
            PathBuf::from(&data_dir).join("buckets"),
            1024 * 1024 * 1024,
            writeback,
            Duration::from_secs(30),
        )
        .await
        .unwrap(),
    );
    cache.clone().spawn_scan_task();
    let blobs = BlobStorage::new(&data_dir).await.unwrap().with_cache(cache);
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));
    Fixture {
        storage,
        plan,
        _tmp: tmp,
    }
}

async fn make_bucket(storage: &Arc<dyn Storage>, bucket: &str) {
    storage
        .create_bucket(&BucketMeta {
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
    // Buckets default to LZ4; these tests copy small raw payloads between them.
    storage
        .set_compression(bucket, Compression::None)
        .await
        .unwrap();
}

async fn put(storage: &Arc<dyn Storage>, bucket: &str, key: &str, bytes: &[u8]) {
    storage
        .put_object(
            bucket,
            key,
            "text/plain",
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            None,
            None,
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
}

async fn read(storage: &Arc<dyn Storage>, bucket: &str, key: &str) -> Vec<u8> {
    let (mut body, _meta) = storage.get_object(bucket, key).await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    bytes
}

/// Whether `copy_stored_object` takes the fast path for this copy (`Some`), rather than
/// declining it (`None`).
async fn fast_path_taken(
    storage: &Arc<dyn Storage>,
    source_bucket: &str,
    source_key: &str,
    destination_bucket: &str,
    destination_key: &str,
) -> bool {
    storage
        .copy_stored_object(
            source_bucket,
            source_key,
            None,
            destination_bucket,
            destination_key,
            None,
            None,
            Default::default(),
        )
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn fast_copy_path_is_taken_only_for_matching_stored_form() {
    let (handle, storage) = start_server_with_storage().await;
    let base_url: &str = &handle;
    create_bucket(base_url, "packed").await;
    set_compression(base_url, "packed", true).await;
    create_bucket(base_url, "plain").await;
    set_compression(base_url, "plain", false).await;

    let body = compressible(1024 * 1024);
    put_object(
        base_url,
        "packed",
        "lz4.bin",
        body.clone(),
        "application/octet-stream",
    )
    .await;
    put_object(
        base_url,
        "plain",
        "raw.bin",
        body.clone(),
        "application/octet-stream",
    )
    .await;
    multipart_put(
        base_url,
        "plain",
        "multi.bin",
        &[vec![b'a'; 5 * 1024 * 1024], vec![b'b'; 1000]],
    )
    .await;
    let marker =
        s3_request_with_headers("PUT", &format!("{base_url}/plain/dir/"), vec![], vec![]).await;
    assert_eq!(marker.status(), 200);
    assert!(stored_len(handle.data_dir(), "packed", "lz4.bin") < body.len() as u64);

    // Same stored form on both sides.
    assert!(fast_path_taken(&storage, "plain", "raw.bin", "plain", "raw-copy.bin").await);
    assert!(fast_path_taken(&storage, "packed", "lz4.bin", "packed", "lz4-copy.bin").await);
    // Compression mismatch in either direction.
    assert!(!fast_path_taken(&storage, "packed", "lz4.bin", "plain", "lz4-copy.bin").await);
    assert!(!fast_path_taken(&storage, "plain", "raw.bin", "packed", "raw-copy.bin").await);
    // Multipart source, folder source, folder destination, non-canonical source.
    assert!(!fast_path_taken(&storage, "plain", "multi.bin", "plain", "multi-copy.bin").await);
    assert!(!fast_path_taken(&storage, "plain", "dir/", "plain", "dir-copy.bin").await);
    assert!(!fast_path_taken(&storage, "plain", "raw.bin", "plain", "folder/").await);
    assert!(!fast_path_taken(&storage, "plain", "a//b", "plain", "ab-copy.bin").await);
}

#[tokio::test]
async fn fast_copy_path_reads_a_dirty_writeback_source() {
    let fixture = fixture(true).await;
    make_bucket(&fixture.storage, "src").await;
    make_bucket(&fixture.storage, "dst").await;
    // Only the write-back cache holds these bytes until the next flush.
    put(&fixture.storage, "src", "dirty.txt", b"cache only").await;

    assert!(fast_path_taken(&fixture.storage, "src", "dirty.txt", "dst", "copy.txt").await);
    assert_eq!(
        read(&fixture.storage, "dst", "copy.txt").await,
        b"cache only"
    );
}

#[tokio::test]
async fn copy_row_write_failure_keeps_previous_destination() {
    let fixture = fixture(false).await;
    make_bucket(&fixture.storage, "row").await;
    put(&fixture.storage, "row", "src.txt", b"new bytes").await;
    put(&fixture.storage, "row", "dst.txt", b"old bytes").await;

    fixture
        .plan
        .fail_next_object_write(WriteFault::FailBeforeWrite);
    let result = fixture
        .storage
        .copy_stored_object(
            "row",
            "src.txt",
            None,
            "row",
            "dst.txt",
            None,
            None,
            Default::default(),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(read(&fixture.storage, "row", "dst.txt").await, b"old bytes");
}
