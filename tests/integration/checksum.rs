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
async fn test_put_object_checksum_roundtrip() {
    let base_url = start_server().await;
    let bucket = "checksum-bucket";
    let data = b"checksum test data";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );

    let algorithms = [
        (ChecksumAlgorithm::CRC32, "CRC32", "x-amz-checksum-crc32"),
        (ChecksumAlgorithm::SHA256, "SHA256", "x-amz-checksum-sha256"),
        (
            ChecksumAlgorithm::CRC64NVME,
            "CRC64NVME",
            "x-amz-checksum-crc64nvme",
        ),
    ];
    for (algorithm, algorithm_name, checksum_header) in algorithms {
        let checksum = checksum_b64(data, algorithm);
        let object_url = format!("{}/{bucket}/checksum-{algorithm_name}.txt", base_url);
        let put = s3_request_with_headers(
            "PUT",
            &object_url,
            data.to_vec(),
            vec![
                ("x-amz-checksum-algorithm", algorithm_name),
                (checksum_header, &checksum),
            ],
        )
        .await;
        assert_eq!(put.status(), 200, "{algorithm_name}");

        let head = s3_request("HEAD", &object_url, vec![]).await;
        assert_eq!(head.status(), 200);
        assert_eq!(
            head.headers()
                .get(checksum_header)
                .unwrap()
                .to_str()
                .unwrap(),
            checksum
        );
    }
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
        "BadDigest",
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
        "BadDigest",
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

/// Overwrites an existing object in bucket `guard` with a hand-framed aws-chunked body and
/// asserts the rejection left the original object in place.
async fn assert_chunked_overwrite_rejected(
    versioned: bool,
    payload_hash: &str,
    trailer_header: Option<&str>,
    decoded_length: usize,
    framed_body: Vec<u8>,
    expected_error_code: &str,
) {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let original = b"original bytes";
    let original_etag =
        seed_existing_object(&base_url, "guard", "report.txt", original, versioned).await;

    let rejected_put = s3_put_aws_chunked_raw(
        &format!("{}/guard/report.txt", base_url),
        payload_hash,
        trailer_header,
        decoded_length,
        framed_body,
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket: "guard",
            key: "report.txt",
            original,
            etag: &original_etag,
            versioned,
        },
        rejected_put,
        expected_error_code,
    )
    .await;
}

#[tokio::test]
async fn test_put_object_truncated_chunk_keeps_existing() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        1000,
        b"3e8;chunk-signature=abc\r\npartial data only".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_body_ending_before_final_chunk_keeps_existing() {
    assert_chunked_overwrite_rejected(
        true,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"5;chunk-signature=abc\r\nhello\r\n".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_missing_declared_trailer_keeps_existing() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        5,
        b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_empty_declared_trailer_value_keeps_existing() {
    assert_chunked_overwrite_rejected(
        true,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        5,
        b"5\r\nhello\r\n0\r\nx-amz-checksum-crc32:\r\n\r\n".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_malformed_chunk_size_is_invalid_request() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"zz;chunk-signature=abc\r\nhello\r\n0;chunk-signature=abc\r\n\r\n".to_vec(),
        "InvalidRequest",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_chunk_longer_than_its_size_is_invalid_request() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"5;chunk-signature=abc\r\nhello!!0;chunk-signature=abc\r\n\r\n".to_vec(),
        "InvalidRequest",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_oversized_chunk_header_is_invalid_request() {
    let mut framed = vec![b'a'; 20 * 1024];
    framed.extend_from_slice(b";chunk-signature=abc\r\n");
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        framed,
        "InvalidRequest",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_invalid_utf8_trailer_is_invalid_request() {
    assert_chunked_overwrite_rejected(
        true,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        5,
        b"5\r\nhello\r\n0\r\n\xff\xfe\r\n\r\n".to_vec(),
        "InvalidRequest",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_short_raw_body_is_incomplete_body() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/short", base_url), vec![])
            .await
            .status(),
        200
    );

    let (status, body) =
        s3_put_short_body(&format!("{}/short/file.txt", base_url), &[b'x'; 100], 10).await;
    assert_eq!(status, 400);
    assert!(body.contains("IncompleteBody"), "{body}");
}

#[tokio::test]
async fn test_put_object_aws_chunked_clean_end_variants_accepted() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/clean", base_url), vec![])
            .await
            .status(),
        200
    );
    let crc32_trailer = format!(
        "x-amz-checksum-crc32:{}",
        checksum_b64(b"hello", ChecksumAlgorithm::CRC32)
    );
    let cases: [(&str, &str, Option<&str>, Vec<u8>); 4] = [
        (
            "signed-final-crlf",
            "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
            None,
            b"5;chunk-signature=abc\r\nhello\r\n0;chunk-signature=abc\r\n\r\n".to_vec(),
        ),
        (
            "signed-no-final-crlf",
            "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
            None,
            b"5;chunk-signature=abc\r\nhello\r\n0;chunk-signature=abc\r\n".to_vec(),
        ),
        (
            "unsigned-trailer-without-declared-checksum",
            "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
            None,
            b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
        ),
        (
            "unsigned-trailer-no-final-crlf",
            "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
            Some("x-amz-checksum-crc32"),
            format!("5\r\nhello\r\n0\r\n{}\r\n", crc32_trailer).into_bytes(),
        ),
    ];
    for (key, payload_hash, trailer_header, framed_body) in cases {
        let put = s3_put_aws_chunked_raw(
            &format!("{}/clean/{key}", base_url),
            payload_hash,
            trailer_header,
            5,
            framed_body,
        )
        .await;
        assert_eq!(put.status(), 200, "{key}");
        let get = s3_request("GET", &format!("{}/clean/{key}", base_url), vec![]).await;
        assert_eq!(get.bytes().await.unwrap().as_ref(), b"hello", "{key}");
    }
}

#[tokio::test]
async fn test_folder_marker_wrong_content_md5_rejected() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/folders", base_url), vec![])
            .await
            .status(),
        200
    );
    let rejected = s3_request_with_headers(
        "PUT",
        &format!("{}/folders/dir/", base_url),
        vec![],
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("BadDigest"));
    let head = s3_request("HEAD", &format!("{}/folders/dir/", base_url), vec![]).await;
    assert_eq!(head.status(), 404);
}

#[tokio::test]
async fn test_folder_marker_wrong_trailer_checksum_rejected() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/folders", base_url), vec![])
            .await
            .status(),
        200
    );
    let rejected = s3_put_aws_chunked_raw(
        &format!("{}/folders/dir/", base_url),
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        0,
        b"0\r\nx-amz-checksum-crc32:AAAAAQ==\r\n\r\n".to_vec(),
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("BadDigest"));
    let head = s3_request("HEAD", &format!("{}/folders/dir/", base_url), vec![]).await;
    assert_eq!(head.status(), 404);
}

#[tokio::test]
async fn test_folder_marker_correct_digests_accepted() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/folders", base_url), vec![])
            .await
            .status(),
        200
    );
    let with_md5 = s3_request_with_headers(
        "PUT",
        &format!("{}/folders/md5/", base_url),
        vec![],
        vec![("content-md5", "1B2M2Y8AsgTpgAmY7PhCfg==")],
    )
    .await;
    assert_eq!(with_md5.status(), 200);
    let with_trailer = s3_put_aws_chunked_raw(
        &format!("{}/folders/trailer/", base_url),
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        0,
        format!(
            "0\r\nx-amz-checksum-crc32:{}\r\n\r\n",
            checksum_b64(&[], ChecksumAlgorithm::CRC32)
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(with_trailer.status(), 200);
}

#[tokio::test]
async fn test_put_object_wrong_content_md5_above_streaming_threshold_keeps_existing() {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let original = b"original bytes";
    let original_etag =
        seed_existing_object(&base_url, "large", "report.bin", original, false).await;

    let rejected_put = s3_request_with_headers(
        "PUT",
        &format!("{}/large/report.bin", base_url),
        vec![7u8; 300 * 1024],
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket: "large",
            key: "report.bin",
            original,
            etag: &original_etag,
            versioned: false,
        },
        rejected_put,
        "BadDigest",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_wrong_content_md5_with_writeback_cache_keeps_existing() {
    let (handle, cache_dir) = start_server_with_writeback_cache().await;
    let base_url = handle.to_string();
    let original = b"original bytes";
    let original_etag =
        seed_existing_object(&base_url, "cached", "report.txt", original, false).await;

    let rejected_put = s3_request_with_headers(
        "PUT",
        &format!("{}/cached/report.txt", base_url),
        b"replacement bytes".to_vec(),
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket: "cached",
            key: "report.txt",
            original,
            etag: &original_etag,
            versioned: false,
        },
        rejected_put,
        "BadDigest",
    )
    .await;
    assert_eq!(
        count_leftover_temp_files(std::path::Path::new(&cache_dir)),
        0,
        "rejected upload left a temp payload in the write-back cache"
    );
}

/// Frames `data` as one signed aws-chunked chunk followed by the final zero-length chunk.
fn single_signed_chunk_body(data: &[u8]) -> Vec<u8> {
    let mut body = format!("{:x};chunk-signature=abc\r\n", data.len()).into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n0;chunk-signature=abc\r\n\r\n");
    body
}

/// Overwrites an existing object with a body whose framing is invalid, and asserts the request
/// fails as `InvalidRequest` (malformed aws-chunked framing) while the existing object is kept.
async fn assert_invalid_chunk_overwrite_rejected(payload_hash: &str, framed_body: Vec<u8>) {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let original = b"original bytes";
    let original_etag =
        seed_existing_object(&base_url, "guard", "report.txt", original, false).await;

    let rejected_put = s3_put_aws_chunked_raw(
        &format!("{}/guard/report.txt", base_url),
        payload_hash,
        None,
        5,
        framed_body,
    )
    .await;
    assert_eq!(rejected_put.status(), 400);
    let body = rejected_put.text().await.unwrap();
    assert!(body.contains("InvalidRequest"), "{}", body);

    let get = s3_request("GET", &format!("{}/guard/report.txt", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    assert_eq!(get.headers().get("etag").unwrap(), original_etag.as_str());
    assert_eq!(get.bytes().await.unwrap().as_ref(), original);
}

#[tokio::test]
async fn test_put_object_chunk_size_u64_max_keeps_existing() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"ffffffffffffffff;chunk-signature=abc\r\nhello\r\n".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_chunk_size_one_tib_keeps_existing() {
    assert_chunked_overwrite_rejected(
        false,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"10000000000;chunk-signature=abc\r\nhello\r\n".to_vec(),
        "IncompleteBody",
    )
    .await;
}

#[tokio::test]
async fn test_put_object_large_single_chunk_roundtrips() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/large", base_url), vec![])
            .await
            .status(),
        200
    );
    let data: Vec<u8> = (0..32 * 1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    let put = s3_put_aws_chunked_raw(
        &format!("{}/large/big.bin", base_url),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        data.len(),
        single_signed_chunk_body(&data),
    )
    .await;
    assert_eq!(put.status(), 200);
    let get = s3_request("GET", &format!("{}/large/big.bin", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    assert!(get.bytes().await.unwrap().as_ref() == data.as_slice());
}

#[tokio::test]
async fn test_put_object_endless_chunk_header_line_keeps_existing() {
    let mut framed_body = b"5;".to_vec();
    framed_body.resize(framed_body.len() + 1024 * 1024, b'a');
    framed_body.extend_from_slice(b"\r\nhello\r\n0;chunk-signature=abc\r\n\r\n");
    assert_invalid_chunk_overwrite_rejected("STREAMING-AWS4-HMAC-SHA256-PAYLOAD", framed_body)
        .await;
}

#[tokio::test]
async fn test_put_object_oversized_trailer_block_keeps_existing() {
    let padding = "v".repeat(1000);
    let mut framed_body = b"5\r\nhello\r\n0\r\n".to_vec();
    for index in 0..100 {
        framed_body.extend_from_slice(format!("x-amz-meta-{index}:{padding}\r\n").as_bytes());
    }
    framed_body.extend_from_slice(b"\r\n");
    assert_invalid_chunk_overwrite_rejected("STREAMING-UNSIGNED-PAYLOAD-TRAILER", framed_body)
        .await;
}

#[tokio::test]
async fn test_put_object_signed_trailer_with_trailer_signature_accepted() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/signed-trailer", base_url), vec![])
            .await
            .status(),
        200
    );
    let crc32 = checksum_b64(b"hello", ChecksumAlgorithm::CRC32);
    let framed_body = format!(
        "5;chunk-signature=abc\r\nhello\r\n0;chunk-signature=abc\r\nx-amz-checksum-crc32:{crc32}\r\nx-amz-trailer-signature:abc\r\n\r\n"
    )
    .into_bytes();
    let put = s3_put_aws_chunked_raw(
        &format!("{}/signed-trailer/hello.txt", base_url),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        5,
        framed_body,
    )
    .await;
    assert_eq!(put.status(), 200);
    let get = s3_request(
        "GET",
        &format!("{}/signed-trailer/hello.txt", base_url),
        vec![],
    )
    .await;
    assert_eq!(get.bytes().await.unwrap().as_ref(), b"hello");
}

#[tokio::test]
async fn test_put_object_uppercase_trailer_name_accepted() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/upper-trailer", base_url), vec![])
            .await
            .status(),
        200
    );
    let crc32 = checksum_b64(b"hello", ChecksumAlgorithm::CRC32);
    let framed_body =
        format!("5\r\nhello\r\n0\r\nX-Amz-Checksum-Crc32:{crc32}\r\n\r\n").into_bytes();
    let put = s3_put_aws_chunked_raw(
        &format!("{}/upper-trailer/hello.txt", base_url),
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        Some("x-amz-checksum-crc32"),
        5,
        framed_body,
    )
    .await;
    assert_eq!(put.status(), 200);
    let get = s3_request(
        "GET",
        &format!("{}/upper-trailer/hello.txt", base_url),
        vec![],
    )
    .await;
    assert_eq!(get.bytes().await.unwrap().as_ref(), b"hello");
}
