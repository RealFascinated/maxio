use base64::Engine;
use maxio::storage::ChecksumAlgorithm;
use maxio::storage::checksum::ChecksumHasher;

use crate::common::*;

fn checksum_b64(data: &[u8], algo: ChecksumAlgorithm) -> String {
    let mut hasher = ChecksumHasher::new(algo);
    hasher.update(data);
    hasher.finalize_base64()
}

#[tokio::test]
async fn test_put_object_crc32_checksum_roundtrip() {
    let base_url = start_server().await;
    let bucket = "checksum-bucket";
    let data = b"checksum test data";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let crc32 = checksum_b64(data, ChecksumAlgorithm::CRC32);
    let put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/checksum.txt", base_url),
        data.to_vec(),
        vec![
            ("x-amz-checksum-algorithm", "CRC32"),
            ("x-amz-checksum-crc32", &crc32),
        ],
    )
    .await;
    assert_eq!(put.status(), 200);

    let head = s3_request(
        "HEAD",
        &format!("{}/{bucket}/checksum.txt", base_url),
        vec![],
    )
    .await;
    assert_eq!(head.status(), 200);
    assert_eq!(
        head.headers()
            .get("x-amz-checksum-crc32")
            .unwrap()
            .to_str()
            .unwrap(),
        crc32
    );
}

#[tokio::test]
async fn test_put_object_wrong_crc32_checksum_rejected() {
    let base_url = start_server().await;
    let bucket = "checksum-bad-bucket";
    let data = b"checksum test data";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/bad.txt", base_url),
        data.to_vec(),
        vec![
            ("x-amz-checksum-algorithm", "CRC32"),
            ("x-amz-checksum-crc32", "AAAAAAAA"),
        ],
    )
    .await;
    assert_eq!(put.status(), 400);
    let body = put.text().await.unwrap();
    assert!(body.contains("BadDigest"), "{}", body);
}

#[tokio::test]
async fn test_put_object_sha256_checksum_accepted() {
    let base_url = start_server().await;
    let bucket = "checksum-sha-bucket";
    let data = b"checksum test data";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let sha256 = checksum_b64(data, ChecksumAlgorithm::SHA256);
    let put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/sha256.txt", base_url),
        data.to_vec(),
        vec![
            ("x-amz-checksum-algorithm", "SHA256"),
            ("x-amz-checksum-sha256", &sha256),
        ],
    )
    .await;
    assert_eq!(put.status(), 200);
}

#[tokio::test]
async fn test_put_object_crc64nvme_checksum_roundtrip() {
    let base_url = start_server().await;
    let bucket = "checksum-crc64-bucket";
    let data = b"checksum test data";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let crc64 = checksum_b64(data, ChecksumAlgorithm::CRC64NVME);
    let put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/crc64.txt", base_url),
        data.to_vec(),
        vec![
            ("x-amz-checksum-algorithm", "CRC64NVME"),
            ("x-amz-checksum-crc64nvme", &crc64),
        ],
    )
    .await;
    assert_eq!(put.status(), 200);

    let head = s3_request("HEAD", &format!("{}/{bucket}/crc64.txt", base_url), vec![]).await;
    assert_eq!(head.status(), 200);
    assert_eq!(
        head.headers()
            .get("x-amz-checksum-crc64nvme")
            .unwrap()
            .to_str()
            .unwrap(),
        crc64
    );
}

/// Base64 Content-MD5 that is well-formed but matches no payload.
const WRONG_CONTENT_MD5: &str = "AAAAAAAAAAAAAAAAAAAAAA==";

/// Counts `.maxio-tmp-*` files left anywhere under `directory`.
fn count_leftover_temp_files(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                count_leftover_temp_files(&path)
            } else {
                usize::from(
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".maxio-tmp-"),
                )
            }
        })
        .sum()
}

/// Creates `bucket` (versioned when asked), stores `original` at `key`, and returns its ETag.
async fn seed_existing_object(
    base_url: &str,
    bucket: &str,
    key: &str,
    original: &[u8],
    versioned: bool,
) -> String {
    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    if versioned {
        let enable = s3_request(
            "PUT",
            &format!("{}/{bucket}?versioning", base_url),
            br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#.to_vec(),
        )
        .await;
        assert_eq!(enable.status(), 200);
    }
    let put = s3_request(
        "PUT",
        &format!("{}/{bucket}/{key}", base_url),
        original.to_vec(),
    )
    .await;
    assert_eq!(put.status(), 200);
    put.headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// The object an overwrite test seeds before sending the rejected upload.
#[derive(Clone, Copy)]
struct ExistingObject<'a> {
    base_url: &'a str,
    data_dir: &'a str,
    bucket: &'a str,
    key: &'a str,
    original: &'a [u8],
    etag: &'a str,
    versioned: bool,
}

/// Asserts a rejected overwrite left the original object, its ETag, and (when versioned) its
/// version history untouched, and left no temp payload behind.
async fn assert_rejected_overwrite_keeps_existing_object(
    existing: ExistingObject<'_>,
    rejected_put: reqwest::Response,
) {
    let ExistingObject {
        base_url,
        data_dir,
        bucket,
        key,
        original,
        etag: original_etag,
        versioned,
    } = existing;
    assert_eq!(rejected_put.status(), 400);
    let body = rejected_put.text().await.unwrap();
    assert!(body.contains("BadDigest"), "{}", body);

    let get = s3_request("GET", &format!("{}/{bucket}/{key}", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    assert_eq!(get.headers().get("etag").unwrap(), original_etag);
    assert_eq!(get.bytes().await.unwrap().as_ref(), original);

    if versioned {
        let versions = s3_request("GET", &format!("{}/{bucket}?versions", base_url), vec![]).await;
        let listing = versions.text().await.unwrap();
        assert_eq!(listing.matches("<Version>").count(), 1, "{}", listing);
        assert!(!listing.contains("<DeleteMarker>"), "{}", listing);
    }

    assert_eq!(
        count_leftover_temp_files(std::path::Path::new(data_dir)),
        0,
        "rejected upload left a temp payload behind"
    );
}

#[tokio::test]
async fn test_put_object_wrong_content_md5_keeps_existing_unversioned() {
    assert_wrong_content_md5_keeps_existing(false).await;
}

#[tokio::test]
async fn test_put_object_wrong_content_md5_keeps_existing_versioned() {
    assert_wrong_content_md5_keeps_existing(true).await;
}

async fn assert_wrong_content_md5_keeps_existing(versioned: bool) {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "md5-guard";
    let key = "report.txt";
    let original = b"original bytes";
    let original_etag = seed_existing_object(&base_url, bucket, key, original, versioned).await;

    let rejected_put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/{key}", base_url),
        b"replacement bytes".to_vec(),
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket,
            key,
            original,
            etag: &original_etag,
            versioned,
        },
        rejected_put,
    )
    .await;
}

#[tokio::test]
async fn test_put_object_wrong_trailer_checksum_keeps_existing_unversioned() {
    assert_wrong_trailer_checksum_keeps_existing(false).await;
}

#[tokio::test]
async fn test_put_object_wrong_trailer_checksum_keeps_existing_versioned() {
    assert_wrong_trailer_checksum_keeps_existing(true).await;
}

async fn assert_wrong_trailer_checksum_keeps_existing(versioned: bool) {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "trailer-guard";
    let key = "report.txt";
    let original = b"original bytes";
    let original_etag = seed_existing_object(&base_url, bucket, key, original, versioned).await;

    let rejected_put = s3_put_chunked_trailer(
        &format!("{}/{bucket}/{key}", base_url),
        b"replacement bytes",
        "x-amz-checksum-crc32:AAAAAA==",
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket,
            key,
            original,
            etag: &original_etag,
            versioned,
        },
        rejected_put,
    )
    .await;
}

#[tokio::test]
async fn test_put_object_correct_content_md5_and_trailer_checksum_accepted() {
    let base_url = start_server().await;
    let bucket = "digest-ok";
    let data = b"replacement bytes";
    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let plain = s3_request(
        "PUT",
        &format!("{}/{bucket}/plain.txt", base_url),
        data.to_vec(),
    )
    .await;
    let etag_hex = plain
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_string();
    let md5_base64 =
        base64::engine::general_purpose::STANDARD.encode(hex::decode(etag_hex).unwrap());
    let with_md5 = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/a.txt", base_url),
        data.to_vec(),
        vec![("content-md5", md5_base64.as_str())],
    )
    .await;
    assert_eq!(with_md5.status(), 200);

    let crc32 = checksum_b64(data, ChecksumAlgorithm::CRC32);
    let with_trailer = s3_put_chunked_trailer(
        &format!("{}/{bucket}/b.txt", base_url),
        data,
        &format!("x-amz-checksum-crc32:{crc32}"),
    )
    .await;
    assert_eq!(with_trailer.status(), 200);

    for key in ["a.txt", "b.txt"] {
        let get = s3_request("GET", &format!("{}/{bucket}/{key}", base_url), vec![]).await;
        assert_eq!(get.bytes().await.unwrap().as_ref(), data);
    }
}
