use crate::common::*;

/// Creates a multipart upload for `mybucket/{key}` and returns its UploadId.
async fn create_upload(base_url: &str, key: &str) -> String {
    let create = s3_request(
        "POST",
        &format!("{}/mybucket/{}?uploads=", base_url, key),
        vec![],
    )
    .await;
    extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap()
}

/// Uploads one part and returns its quoted ETag; asserts the part was accepted.
async fn upload_part(
    base_url: &str,
    key: &str,
    upload_id: &str,
    part_number: u32,
    body: Vec<u8>,
) -> String {
    let resp = s3_request(
        "PUT",
        &format!(
            "{}/mybucket/{}?partNumber={}&uploadId={}",
            base_url, key, part_number, upload_id
        ),
        body,
    )
    .await;
    assert_eq!(resp.status(), 200);
    resp.headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Completes the upload with parts numbered 1..=etags.len() and returns the raw response.
async fn complete_upload(
    base_url: &str,
    key: &str,
    upload_id: &str,
    etags: &[String],
) -> reqwest::Response {
    let parts: String = etags
        .iter()
        .enumerate()
        .map(|(index, etag)| {
            format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                index + 1,
                etag
            )
        })
        .collect();
    s3_request(
        "POST",
        &format!("{}/mybucket/{}?uploadId={}", base_url, key, upload_id),
        format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>").into_bytes(),
    )
    .await
}

#[tokio::test]
async fn test_multipart_upload_part() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    let etag = upload_part(&base_url, "large.bin", &upload_id, 1, b"part-one".to_vec()).await;
    assert!(etag.starts_with('"') && etag.ends_with('"'));
}

#[tokio::test]
async fn test_multipart_complete() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    let p1 = vec![b'a'; 5 * 1024 * 1024];
    let p2 = b"tail".to_vec();
    let e1 = upload_part(&base_url, "large.bin", &upload_id, 1, p1.clone()).await;
    let e2 = upload_part(&base_url, "large.bin", &upload_id, 2, p2.clone()).await;

    let complete = complete_upload(&base_url, "large.bin", &upload_id, &[e1, e2]).await;
    assert_eq!(complete.status(), 200);
    let body = complete.text().await.unwrap();
    let etag = extract_xml_tag(&body, "ETag").unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert!(etag.contains("-2"));

    let get = s3_request("GET", &format!("{}/mybucket/large.bin", base_url), vec![]).await;
    assert_eq!(get.status(), 200);
    let body = get.bytes().await.unwrap();
    let mut expected = p1;
    expected.extend_from_slice(&p2);
    assert_eq!(body.as_ref(), expected.as_slice());
}

#[tokio::test]
async fn test_multipart_get_part_number() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "parts.bin").await;

    let p1 = vec![b'A'; 5 * 1024 * 1024];
    let p2 = vec![b'B'; 3 * 1024 * 1024];
    let e1 = upload_part(&base_url, "parts.bin", &upload_id, 1, p1).await;
    let e2 = upload_part(&base_url, "parts.bin", &upload_id, 2, p2).await;

    let complete = complete_upload(&base_url, "parts.bin", &upload_id, &[e1, e2]).await;
    assert_eq!(complete.status(), 200);

    // GET partNumber=1 should return only part 1 data
    let get_p1 = s3_request(
        "GET",
        &format!("{}/mybucket/parts.bin?partNumber=1", base_url),
        vec![],
    )
    .await;
    assert_eq!(get_p1.status(), 206);
    assert_eq!(
        get_p1.headers().get("content-length").unwrap(),
        &(5 * 1024 * 1024).to_string()
    );
    assert_eq!(get_p1.headers().get("x-amz-mp-parts-count").unwrap(), "2");
    let body1 = get_p1.bytes().await.unwrap();
    assert_eq!(body1.len(), 5 * 1024 * 1024);
    assert!(body1.iter().all(|&b| b == b'A'));

    // GET partNumber=2 should return only part 2 data
    let get_p2 = s3_request(
        "GET",
        &format!("{}/mybucket/parts.bin?partNumber=2", base_url),
        vec![],
    )
    .await;
    assert_eq!(get_p2.status(), 206);
    assert_eq!(
        get_p2.headers().get("content-length").unwrap(),
        &(3 * 1024 * 1024).to_string()
    );
    let body2 = get_p2.bytes().await.unwrap();
    assert_eq!(body2.len(), 3 * 1024 * 1024);
    assert!(body2.iter().all(|&b| b == b'B'));

    // HEAD partNumber=1 should return part-specific headers
    let head_p1 = s3_request(
        "HEAD",
        &format!("{}/mybucket/parts.bin?partNumber=1", base_url),
        vec![],
    )
    .await;
    assert_eq!(head_p1.status(), 206);
    assert_eq!(
        head_p1.headers().get("content-length").unwrap(),
        &(5 * 1024 * 1024).to_string()
    );
    assert_eq!(head_p1.headers().get("x-amz-mp-parts-count").unwrap(), "2");
}

#[tokio::test]
async fn test_multipart_complete_part_too_small() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    let e1 = upload_part(&base_url, "large.bin", &upload_id, 1, b"tiny".to_vec()).await;
    let e2 = upload_part(&base_url, "large.bin", &upload_id, 2, b"tail".to_vec()).await;

    let complete = complete_upload(&base_url, "large.bin", &upload_id, &[e1, e2]).await;
    assert_eq!(complete.status(), 400);
    let body = complete.text().await.unwrap();
    assert!(body.contains("<Code>EntityTooSmall</Code>"));
}

#[tokio::test]
async fn test_multipart_abort() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    let abort = s3_request(
        "DELETE",
        &format!("{}/mybucket/large.bin?uploadId={}", base_url, upload_id),
        vec![],
    )
    .await;
    assert_eq!(abort.status(), 204);
}

#[tokio::test]
async fn test_multipart_list_parts() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    upload_part(&base_url, "large.bin", &upload_id, 1, b"part-one".to_vec()).await;

    let list = s3_request(
        "GET",
        &format!("{}/mybucket/large.bin?uploadId={}", base_url, upload_id),
        vec![],
    )
    .await;
    assert_eq!(list.status(), 200);
    let body = list.text().await.unwrap();
    assert!(body.contains("<PartNumber>1</PartNumber>"));
}

#[tokio::test]
async fn test_multipart_list_uploads() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "large.bin").await;

    let list = s3_request("GET", &format!("{}/mybucket?uploads=", base_url), vec![]).await;
    assert_eq!(list.status(), 200);
    let body = list.text().await.unwrap();
    assert!(body.contains(&upload_id));
    assert!(body.contains("<Key>large.bin</Key>"));
}

#[tokio::test]
async fn test_multipart_no_such_upload() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;

    let resp = s3_request(
        "GET",
        &format!("{}/mybucket/missing.bin?uploadId=does-not-exist", base_url),
        vec![],
    )
    .await;
    assert_eq!(resp.status(), 404);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Code>NoSuchUpload</Code>"));
}

#[tokio::test]
async fn test_multipart_excluded_from_list_objects() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "in-progress.bin").await;
    upload_part(
        &base_url,
        "in-progress.bin",
        &upload_id,
        1,
        b"partial".to_vec(),
    )
    .await;

    let list = s3_request("GET", &format!("{}/mybucket?list-type=2", base_url), vec![]).await;
    assert_eq!(list.status(), 200);
    let body = list.text().await.unwrap();
    assert!(!body.contains("in-progress.bin"));
}

#[tokio::test]
async fn test_multipart_etag_format() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let create = s3_request(
        "POST",
        &format!("{}/mybucket/etag.bin?uploads=", base_url),
        vec![],
    )
    .await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();

    let p1 = vec![b'a'; 5 * 1024 * 1024];
    let p2 = b"tail".to_vec();
    let r1 = s3_request(
        "PUT",
        &format!(
            "{}/mybucket/etag.bin?partNumber=1&uploadId={}",
            base_url, upload_id
        ),
        p1,
    )
    .await;
    let e1 = r1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let r2 = s3_request(
        "PUT",
        &format!(
            "{}/mybucket/etag.bin?partNumber=2&uploadId={}",
            base_url, upload_id
        ),
        p2,
    )
    .await;
    let e2 = r2
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let complete_xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part><Part><PartNumber>2</PartNumber><ETag>{}</ETag></Part></CompleteMultipartUpload>",
        e1, e2
    );
    let complete = s3_request(
        "POST",
        &format!("{}/mybucket/etag.bin?uploadId={}", base_url, upload_id),
        complete_xml.into_bytes(),
    )
    .await;
    let body = complete.text().await.unwrap();
    let etag = extract_xml_tag(&body, "ETag").unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert!(etag.contains("-2"));
}

#[tokio::test]
async fn test_multipart_complete_accepts_interleaved_parts() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let create = s3_request(
        "POST",
        &format!("{}/mybucket/large.bin?uploads=", base_url),
        vec![],
    )
    .await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();

    let p1 = vec![b'a'; 5 * 1024 * 1024];
    let p2 = b"tail".to_vec();
    let r1 = s3_request(
        "PUT",
        &format!(
            "{}/mybucket/large.bin?partNumber=1&uploadId={}",
            base_url, upload_id
        ),
        p1.clone(),
    )
    .await;
    let e1 = r1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let r2 = s3_request(
        "PUT",
        &format!(
            "{}/mybucket/large.bin?partNumber=2&uploadId={}",
            base_url, upload_id
        ),
        p2.clone(),
    )
    .await;
    let e2 = r2
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let complete_xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part><Comment>split</Comment><Part><PartNumber>2</PartNumber><ETag>{}</ETag></Part></CompleteMultipartUpload>",
        e1, e2
    );
    let complete = s3_request(
        "POST",
        &format!("{}/mybucket/large.bin?uploadId={}", base_url, upload_id),
        complete_xml.into_bytes(),
    )
    .await;
    assert_eq!(complete.status(), 200);

    let get = s3_request("GET", &format!("{}/mybucket/large.bin", base_url), vec![]).await;
    let body = get.bytes().await.unwrap();
    let mut expected = p1;
    expected.extend_from_slice(&p2);
    assert_eq!(body.as_ref(), expected.as_slice());
}

/// Creates `bucket` and a multipart upload for `key` in it, returning the UploadId.
async fn create_multipart_upload(base_url: &str, bucket: &str, key: &str) -> String {
    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    let create = s3_request(
        "POST",
        &format!("{}/{bucket}/{key}?uploads=", base_url),
        vec![],
    )
    .await;
    extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap()
}

/// Uploads one part of `data` and returns its ETag.
async fn upload_single_part(part_url: &str, data: &[u8]) -> String {
    let put = s3_request("PUT", part_url, data.to_vec()).await;
    assert_eq!(put.status(), 200);
    put.headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Completes a single-part upload and asserts the object now reads back as `expected`.
async fn assert_completed_upload_reads_back(
    base_url: &str,
    bucket: &str,
    key: &str,
    upload_id: &str,
    part_etag: &str,
    expected: &[u8],
) {
    let complete = s3_request(
        "POST",
        &format!("{}/{bucket}/{key}?uploadId={upload_id}", base_url),
        format!(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{part_etag}</ETag></Part></CompleteMultipartUpload>"
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(complete.status(), 200);
    let get = s3_request("GET", &format!("{}/{bucket}/{key}", base_url), vec![]).await;
    assert_eq!(get.bytes().await.unwrap().as_ref(), expected);
}

#[tokio::test]
async fn test_upload_part_wrong_content_md5_keeps_existing_part() {
    let base_url = start_server().await;
    let upload_id = create_multipart_upload(&base_url, "parts", "large.bin").await;
    let part_url = format!(
        "{}/parts/large.bin?partNumber=1&uploadId={upload_id}",
        base_url
    );
    let part_etag = upload_single_part(&part_url, b"original part").await;

    let rejected = s3_request_with_headers(
        "PUT",
        &part_url,
        b"replacement part".to_vec(),
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("BadDigest"));

    assert_completed_upload_reads_back(
        &base_url,
        "parts",
        "large.bin",
        &upload_id,
        &part_etag,
        b"original part",
    )
    .await;
}

#[tokio::test]
async fn test_upload_part_wrong_trailer_checksum_keeps_existing_part() {
    let base_url = start_server().await;
    let upload_id = create_multipart_upload(&base_url, "parts", "large.bin").await;
    let part_url = format!(
        "{}/parts/large.bin?partNumber=1&uploadId={upload_id}",
        base_url
    );
    let part_etag = upload_single_part(&part_url, b"original part").await;

    let rejected = s3_put_chunked_trailer(
        &part_url,
        b"replacement part",
        "x-amz-checksum-crc32:AAAAAA==",
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("BadDigest"));

    assert_completed_upload_reads_back(
        &base_url,
        "parts",
        "large.bin",
        &upload_id,
        &part_etag,
        b"original part",
    )
    .await;
}

#[tokio::test]
async fn test_create_multipart_upload_invalid_bucket_name_is_invalid_argument() {
    let base_url = start_server().await;
    let create = s3_request(
        "POST",
        &format!("{}/a.-b/large.bin?uploads=", base_url),
        vec![],
    )
    .await;
    assert_eq!(create.status(), 400);
    let body = create.text().await.unwrap();
    assert!(body.contains("<Code>InvalidArgument</Code>"), "{body}");
}

#[tokio::test]
async fn test_upload_part_malformed_chunk_header_is_invalid_request() {
    let base_url = start_server().await;
    let upload_id = create_multipart_upload(&base_url, "parts", "large.bin").await;
    let part_url = format!(
        "{}/parts/large.bin?partNumber=1&uploadId={upload_id}",
        base_url
    );

    let rejected = s3_put_aws_chunked_raw(
        &part_url,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        5,
        b"zz;chunk-signature=abc\r\nhello\r\n".to_vec(),
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("InvalidRequest"));
}

#[tokio::test]
async fn test_upload_part_short_raw_body_is_incomplete_body() {
    let base_url = start_server().await;
    let upload_id = create_multipart_upload(&base_url, "parts", "large.bin").await;
    let part_url = format!(
        "{}/parts/large.bin?partNumber=1&uploadId={upload_id}",
        base_url
    );

    let (status, body) = s3_put_short_body(&part_url, &[b'x'; 100], 10).await;
    assert_eq!(status, 400);
    assert!(body.contains("IncompleteBody"), "{body}");
}

#[tokio::test]
async fn test_upload_part_truncated_chunked_body_keeps_existing_part() {
    let base_url = start_server().await;
    let upload_id = create_multipart_upload(&base_url, "parts", "large.bin").await;
    let part_url = format!(
        "{}/parts/large.bin?partNumber=1&uploadId={upload_id}",
        base_url
    );
    let part_etag = upload_single_part(&part_url, b"original part").await;

    let rejected = s3_put_aws_chunked_raw(
        &part_url,
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        None,
        1000,
        b"3e8;chunk-signature=abc\r\npartial data only".to_vec(),
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert!(rejected.text().await.unwrap().contains("IncompleteBody"));

    assert_completed_upload_reads_back(
        &base_url,
        "parts",
        "large.bin",
        &upload_id,
        &part_etag,
        b"original part",
    )
    .await;
}

/// Starts a multipart upload for `key` with `headers`, returning its UploadId and the create status.
async fn create_multipart_upload_with_headers(
    base_url: &str,
    bucket: &str,
    key: &str,
    headers: Vec<(&str, &str)>,
) -> (u16, String) {
    let create = s3_request_with_headers(
        "POST",
        &format!("{}/{bucket}/{key}?uploads=", base_url),
        vec![],
        headers,
    )
    .await;
    let status = create.status().as_u16();
    let body = create.text().await.unwrap();
    (
        status,
        extract_xml_tag(&body, "UploadId").unwrap_or_default(),
    )
}

#[tokio::test]
async fn test_multipart_complete_keeps_tags_from_create() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/mp-tags", base_url), vec![])
            .await
            .status(),
        200
    );
    let (status, upload_id) = create_multipart_upload_with_headers(
        &base_url,
        "mp-tags",
        "tagged.bin",
        vec![("x-amz-tagging", "env=prod&team=platform")],
    )
    .await;
    assert_eq!(status, 200);
    let part_etag = upload_single_part(
        &format!(
            "{}/mp-tags/tagged.bin?partNumber=1&uploadId={upload_id}",
            base_url
        ),
        b"tagged body",
    )
    .await;

    assert_completed_upload_reads_back(
        &base_url,
        "mp-tags",
        "tagged.bin",
        &upload_id,
        &part_etag,
        b"tagged body",
    )
    .await;

    let tagging = s3_request(
        "GET",
        &format!("{}/mp-tags/tagged.bin?tagging", base_url),
        vec![],
    )
    .await;
    assert_eq!(tagging.status(), 200);
    let body = tagging.text().await.unwrap();
    assert!(body.contains("<Key>env</Key>"));
    assert!(body.contains("<Value>prod</Value>"));
    assert!(body.contains("<Key>team</Key>"));
    assert!(body.contains("<Value>platform</Value>"));
}

#[tokio::test]
async fn test_multipart_complete_keeps_canned_acl_from_create() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/mp-acl", base_url), vec![])
            .await
            .status(),
        200
    );
    let (status, upload_id) = create_multipart_upload_with_headers(
        &base_url,
        "mp-acl",
        "public.bin",
        vec![("x-amz-acl", "public-read")],
    )
    .await;
    assert_eq!(status, 200);
    let part_etag = upload_single_part(
        &format!(
            "{}/mp-acl/public.bin?partNumber=1&uploadId={upload_id}",
            base_url
        ),
        b"public body",
    )
    .await;

    assert_completed_upload_reads_back(
        &base_url,
        "mp-acl",
        "public.bin",
        &upload_id,
        &part_etag,
        b"public body",
    )
    .await;

    let acl = s3_request(
        "GET",
        &format!("{}/mp-acl/public.bin?acl", base_url),
        vec![],
    )
    .await;
    assert_eq!(acl.status(), 200);
    let body = acl.text().await.unwrap();
    assert!(body.contains("AllUsers"));
    assert!(body.contains("READ"));
}

#[tokio::test]
async fn test_multipart_create_rejects_invalid_tagging_and_acl_headers() {
    let base_url = start_server().await;
    assert_eq!(
        s3_request("PUT", &format!("{}/mp-bad", base_url), vec![])
            .await
            .status(),
        200
    );
    let (bad_tagging_status, _) = create_multipart_upload_with_headers(
        &base_url,
        "mp-bad",
        "bad-tags.bin",
        vec![("x-amz-tagging", "not-a-pair")],
    )
    .await;
    assert_eq!(bad_tagging_status, 400);

    let (bad_acl_status, _) = create_multipart_upload_with_headers(
        &base_url,
        "mp-bad",
        "bad-acl.bin",
        vec![("x-amz-acl", "not-a-canned-acl")],
    )
    .await;
    assert_eq!(bad_acl_status, 400);
}

#[tokio::test]
async fn test_multipart_get_part_number_conditional_headers() {
    let base_url = start_server().await;
    s3_request("PUT", &format!("{}/mybucket", base_url), vec![]).await;
    let upload_id = create_upload(&base_url, "cond-parts.bin").await;

    let e1 = upload_part(
        &base_url,
        "cond-parts.bin",
        &upload_id,
        1,
        vec![b'a'; 5 * 1024 * 1024],
    )
    .await;
    let e2 = upload_part(&base_url, "cond-parts.bin", &upload_id, 2, b"tail".to_vec()).await;
    let complete = complete_upload(&base_url, "cond-parts.bin", &upload_id, &[e1, e2]).await;
    assert_eq!(complete.status(), 200);

    let url = format!("{}/mybucket/cond-parts.bin?partNumber=1", base_url);
    let ok = s3_request("GET", &url, vec![]).await;
    assert_eq!(ok.status(), 206);
    let etag = ok
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let not_modified =
        s3_request_with_headers("GET", &url, vec![], vec![("if-none-match", &etag)]).await;
    assert_eq!(not_modified.status(), 304);

    let precondition_failed = s3_request_with_headers(
        "GET",
        &url,
        vec![],
        vec![("if-match", "\"wrongetag000000000000000000000000\"")],
    )
    .await;
    assert_eq!(precondition_failed.status(), 412);

    let matched = s3_request_with_headers("GET", &url, vec![], vec![("if-match", &etag)]).await;
    assert_eq!(matched.status(), 206);
}
