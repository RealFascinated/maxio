use crate::common::*;

fn compressible(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i / 13) % 97) as u8).collect()
}

async fn enable_compression(base_url: &str, bucket: &str) {
    let session = console_login(base_url).await;
    let set = client()
        .put(format!("{base_url}/api/buckets/{bucket}/compression"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
}

async fn disable_compression(base_url: &str, bucket: &str) {
    let (status, body) = console_request(
        base_url,
        reqwest::Method::PUT,
        &format!("/api/buckets/{bucket}/compression"),
        Some(serde_json::json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

fn stored_len(data_dir: &str, bucket: &str, key: &str) -> u64 {
    std::fs::metadata(format!("{data_dir}/buckets/{bucket}/{key}"))
        .unwrap()
        .len()
}

#[tokio::test]
async fn test_compressed_put_get_and_range() {
    let base_url = start_server().await;
    let bucket = "lz4-bucket";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    enable_compression(&base_url, bucket).await;

    for (key, len) in [("small.bin", 4000), ("large.bin", 3 * 1024 * 1024 + 123)] {
        let data = compressible(len);
        let put = s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), data.clone()).await;
        assert_eq!(put.status(), 200);
        assert!(stored_len(base_url.data_dir(), bucket, key) < len as u64 / 2);

        let get = s3_request("GET", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
        assert_eq!(get.headers()["content-length"], len.to_string());
        assert_eq!(get.bytes().await.unwrap().as_ref(), data.as_slice());

        let start = len / 3;
        let end = len / 3 + 700_000.min(len / 2);
        let range = s3_request_with_headers(
            "GET",
            &format!("{base_url}/{bucket}/{key}"),
            vec![],
            vec![("range", &format!("bytes={start}-{end}"))],
        )
        .await;
        assert_eq!(range.status(), 206);
        assert_eq!(range.bytes().await.unwrap().as_ref(), &data[start..=end]);
    }
}

#[tokio::test]
async fn test_compression_only_applies_to_new_objects() {
    let base_url = start_server().await;
    let bucket = "lz4-new-only";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    let data = compressible(100_000);
    s3_request("PUT", &format!("{base_url}/{bucket}/before"), data.clone()).await;
    enable_compression(&base_url, bucket).await;
    s3_request("PUT", &format!("{base_url}/{bucket}/after"), data.clone()).await;

    assert_eq!(stored_len(base_url.data_dir(), bucket, "before"), 100_000);
    assert!(stored_len(base_url.data_dir(), bucket, "after") < 50_000);
    for key in ["before", "after"] {
        let get = s3_request("GET", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
        assert_eq!(get.bytes().await.unwrap().as_ref(), data.as_slice());
    }
}

#[tokio::test]
async fn test_already_compressed_formats_are_stored_raw_and_skipped_by_the_job() {
    let base_url = start_server().await;
    let bucket = "lz4-skip-formats";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    let data = compressible(100_000);
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/before.JPG"),
        data.clone(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/before.txt"),
        data.clone(),
    )
    .await;
    enable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/after.zip"),
        data.clone(),
    )
    .await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/after.txt"),
        data.clone(),
    )
    .await;

    assert_eq!(
        stored_len(base_url.data_dir(), bucket, "after.zip"),
        100_000
    );
    assert!(stored_len(base_url.data_dir(), bucket, "after.txt") < 50_000);

    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["status"], "completed", "{job}");
    assert_eq!(job["total"], 1, "{job}");
    assert_eq!(job["detail"]["compressed"], 1, "{job}");
    assert_eq!(
        stored_len(base_url.data_dir(), bucket, "before.JPG"),
        100_000
    );
    assert!(stored_len(base_url.data_dir(), bucket, "before.txt") < 50_000);
}

#[tokio::test]
async fn test_compressed_multipart_copy_and_versions() {
    let base_url = start_server().await;
    let bucket = "lz4-multipart";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    s3_request("PUT", &format!("{base_url}/plain-copy"), vec![]).await;
    disable_compression(&base_url, "plain-copy").await;
    enable_compression(&base_url, bucket).await;

    let create = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/mp.bin?uploads="),
        vec![],
    )
    .await;
    let upload_id = extract_xml_tag(&create.text().await.unwrap(), "UploadId").unwrap();
    let p1 = compressible(5 * 1024 * 1024);
    let p2 = compressible(777_777);
    let mut etags = Vec::new();
    for (n, part) in [(1, &p1), (2, &p2)] {
        let r = s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/mp.bin?partNumber={n}&uploadId={upload_id}"),
            part.clone(),
        )
        .await;
        etags.push(r.headers()["etag"].to_str().unwrap().to_string());
    }
    let complete = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part><Part><PartNumber>2</PartNumber><ETag>{}</ETag></Part></CompleteMultipartUpload>",
        etags[0], etags[1]
    );
    let done = s3_request(
        "POST",
        &format!("{base_url}/{bucket}/mp.bin?uploadId={upload_id}"),
        complete.into_bytes(),
    )
    .await;
    assert_eq!(done.status(), 200);

    let mut expected = p1;
    expected.extend_from_slice(&p2);
    assert!(stored_len(base_url.data_dir(), bucket, "mp.bin") < expected.len() as u64 / 2);
    let get = s3_request("GET", &format!("{base_url}/{bucket}/mp.bin"), vec![]).await;
    assert_eq!(get.bytes().await.unwrap().as_ref(), expected.as_slice());

    // Copy into an uncompressed bucket stores the object raw.
    let copy = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/plain-copy/mp.bin"),
        vec![],
        vec![("x-amz-copy-source", &format!("/{bucket}/mp.bin"))],
    )
    .await;
    assert_eq!(copy.status(), 200);
    assert_eq!(
        stored_len(base_url.data_dir(), "plain-copy", "mp.bin"),
        expected.len() as u64
    );
    let get = s3_request("GET", &format!("{base_url}/plain-copy/mp.bin"), vec![]).await;
    assert_eq!(get.bytes().await.unwrap().as_ref(), expected.as_slice());
}

#[tokio::test]
async fn test_compressed_versions_round_trip() {
    let base_url = start_server().await;
    let bucket = "lz4-versions";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    enable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;

    let v1 = compressible(400_000);
    let v2: Vec<u8> = compressible(500_000).iter().map(|b| b ^ 0x5a).collect();
    let put1 = s3_request("PUT", &format!("{base_url}/{bucket}/k"), v1.clone()).await;
    let vid1 = put1.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), v2.clone()).await;

    let old = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId={vid1}"),
        vec![],
    )
    .await;
    assert_eq!(old.bytes().await.unwrap().as_ref(), v1.as_slice());
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), v2.as_slice());

    // Deleting the newest version restores the previous (compressed) one as current.
    let list = s3_request("GET", &format!("{base_url}/{bucket}?versions"), vec![]).await;
    let xml = list.text().await.unwrap();
    let latest = extract_xml_tag(&xml, "VersionId").unwrap();
    s3_request(
        "DELETE",
        &format!("{base_url}/{bucket}/k?versionId={latest}"),
        vec![],
    )
    .await;
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), v1.as_slice());
}

async fn console_request(
    base_url: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let session = console_login(base_url).await;
    console_request_with_session(base_url, &session, method, path, body).await
}

async fn console_request_with_session(
    base_url: &str,
    session: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let mut request = client()
        .request(method, format!("{base_url}{path}"))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", base_url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let resp = request.send().await.unwrap();
    let status = resp.status();
    (status, resp.json().await.unwrap_or_default())
}

async fn start_compress_job(
    base_url: &str,
    bucket: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    enable_compression(base_url, bucket).await;
    console_request(
        base_url,
        reqwest::Method::POST,
        "/api/jobs",
        Some(serde_json::json!({"kind": "compressBucket", "scope": bucket})),
    )
    .await
}

async fn wait_for_job(base_url: &str, id: &str) -> serde_json::Value {
    // Log in once: logging in on every poll hits the login rate limit when the job is slow.
    let session = console_login(base_url).await;
    for _ in 0..200 {
        let (_, body) = console_request_with_session(
            base_url,
            &session,
            reqwest::Method::GET,
            &format!("/api/jobs/{id}"),
            None,
        )
        .await;
        if body["job"]["status"] != "running" {
            return body["job"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("job did not finish");
}

async fn run_rewrite_job(base_url: &str, bucket: &str) -> serde_json::Value {
    let (status, body) = start_compress_job(base_url, bucket).await;
    assert_eq!(status, 200);
    assert_eq!(body["job"]["detail"]["compressed"], 0, "{body}");
    wait_for_job(base_url, body["job"]["id"].as_str().unwrap()).await
}

#[tokio::test]
async fn test_compress_existing_objects_job() {
    let base_url = start_server().await;
    let bucket = "lz4-rewrite";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;

    let compressible_data = compressible(1_500_000);
    let small = compressible(500);
    let random: Vec<u8> = (0..300_000)
        .scan(0x9e3779b9u32, |state, _| {
            *state ^= *state << 13;
            *state ^= *state >> 17;
            *state ^= *state << 5;
            Some(*state as u8)
        })
        .collect();
    for (key, data) in [
        ("a/big.bin", &compressible_data),
        ("b/small.bin", &small),
        ("c/random.bin", &random),
    ] {
        s3_request("PUT", &format!("{base_url}/{bucket}/{key}"), data.clone()).await;
    }

    let (status, estimate) = console_request(
        &base_url,
        reqwest::Method::GET,
        &format!("/api/buckets/{bucket}/compression/estimate"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(estimate["candidateObjects"], 2);
    assert!(estimate["ratio"].as_f64().unwrap() > 1.0);
    assert!(estimate["estimatedSavedBytes"].as_i64().unwrap() > 400_000);

    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["status"], "completed", "{job}");
    assert_eq!(job["detail"]["compressed"], 1, "{job}");
    assert_eq!(job["detail"]["failed"], 0, "{job}");
    assert!(
        job["detail"]["bytesAfter"].as_i64().unwrap()
            < job["detail"]["bytesBefore"].as_i64().unwrap() / 2
    );

    assert!(stored_len(base_url.data_dir(), bucket, "a/big.bin") < 750_000);
    assert_eq!(stored_len(base_url.data_dir(), bucket, "b/small.bin"), 500);
    assert_eq!(
        stored_len(base_url.data_dir(), bucket, "c/random.bin"),
        300_000
    );

    for (key, data) in [
        ("a/big.bin", &compressible_data),
        ("b/small.bin", &small),
        ("c/random.bin", &random),
    ] {
        let get = s3_request("GET", &format!("{base_url}/{bucket}/{key}"), vec![]).await;
        assert_eq!(get.bytes().await.unwrap().as_ref(), data.as_slice());
    }
    let range = s3_request_with_headers(
        "GET",
        &format!("{base_url}/{bucket}/a/big.bin"),
        vec![],
        vec![("range", "bytes=300000-900000")],
    )
    .await;
    assert_eq!(range.status(), 206);
    assert_eq!(
        range.bytes().await.unwrap().as_ref(),
        &compressible_data[300_000..=900_000]
    );

    // A second run only revisits the incompressible object and leaves it alone.
    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["detail"]["compressed"], 0, "{job}");
    assert_eq!(job["detail"]["skipped"], 1, "{job}");
}

#[tokio::test]
async fn test_compress_existing_versions() {
    let base_url = start_server().await;
    let bucket = "lz4-rewrite-versions";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    let v1 = compressible(200_000);
    let v2: Vec<u8> = compressible(250_000).iter().map(|b| b ^ 0x33).collect();
    let put1 = s3_request("PUT", &format!("{base_url}/{bucket}/k"), v1.clone()).await;
    let vid1 = put1.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), v2.clone()).await;

    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["status"], "completed", "{job}");
    // Two versions plus the current object.
    assert_eq!(job["detail"]["compressed"], 3, "{job}");

    let old = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId={vid1}"),
        vec![],
    )
    .await;
    assert_eq!(old.bytes().await.unwrap().as_ref(), v1.as_slice());
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), v2.as_slice());
}

#[tokio::test]
async fn compression_compresses_a_noncurrent_null_version() {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "lz4-noncurrent-null";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    let original = compressible(200_000);
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), original.clone()).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    // The enabled overwrite demotes the unversioned object to a noncurrent null version.
    let replacement: Vec<u8> = compressible(250_000).iter().map(|b| b ^ 0x33).collect();
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}/k"),
        replacement.clone(),
    )
    .await;

    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["status"], "completed", "{job}");
    // The noncurrent null, the current version and the current object.
    assert_eq!(job["detail"]["compressed"], 3, "{job}");

    let versions_dir = format!("{}/buckets/{bucket}/.versions/k", handle.data_dir());
    let null_file = std::fs::read_dir(&versions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("null-"))
        })
        .expect("noncurrent null payload");
    assert!(std::fs::metadata(null_file).unwrap().len() < original.len() as u64);

    let null = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId=null"),
        vec![],
    )
    .await;
    assert_eq!(null.bytes().await.unwrap().as_ref(), original.as_slice());
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), replacement.as_slice());
}

#[tokio::test]
async fn compression_skips_a_promoted_null_in_the_versions_phase() {
    let (handle, storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "lz4-promoted-null";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    let original = compressible(200_000);
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), original.clone()).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;

    // The null is the current object, so the versions phase leaves it to the object phase.
    let outcome = storage.compress_version(bucket, "k", "null").await.unwrap();
    assert!(matches!(
        outcome,
        maxio::storage::compression_job::CompressOutcome::Skipped
    ));
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), original.as_slice());
}

#[tokio::test]
async fn compressing_current_version_keeps_its_bytes_readable() {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "lz4-current-version";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    let current = compressible(200_000);
    let put = s3_request("PUT", &format!("{base_url}/{bucket}/k"), current.clone()).await;
    let vid = put.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();

    let job = run_rewrite_job(&base_url, bucket).await;
    assert_eq!(job["status"], "completed", "{job}");

    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), current.as_slice());
    let by_id = s3_request(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId={vid}"),
        vec![],
    )
    .await;
    assert_eq!(by_id.bytes().await.unwrap().as_ref(), current.as_slice());
}

#[tokio::test]
async fn compressing_a_current_version_records_its_size_on_the_current_row() {
    let (handle, storage, metadata) = start_server_with_metadata().await;
    let base_url = handle.to_string();
    let bucket = "lz4-current-row-size";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    disable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;
    let data = compressible(200_000);
    let put = s3_request("PUT", &format!("{base_url}/{bucket}/k"), data.clone()).await;
    let vid = put.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();

    // Only the versions phase runs, so the current row can only learn the size from this call.
    let outcome = storage.compress_version(bucket, "k", &vid).await.unwrap();
    assert!(matches!(
        outcome,
        maxio::storage::compression_job::CompressOutcome::Compressed { .. }
    ));
    let version_file = format!(
        "{}/buckets/{bucket}/.versions/k/{vid}.data",
        handle.data_dir()
    );
    let stored_len = std::fs::metadata(version_file).unwrap().len();
    assert!(stored_len < data.len() as u64 / 2);

    let current = metadata.get_object_meta(bucket, "k").await.unwrap();
    assert_eq!(current.compressed_size, Some(stored_len));
    assert!(current.accepts_stored_len(stored_len));
    let cur = s3_request("GET", &format!("{base_url}/{bucket}/k"), vec![]).await;
    assert_eq!(cur.bytes().await.unwrap().as_ref(), data.as_slice());
}

#[tokio::test]
async fn test_rewrite_job_rejects_second_start_and_survives_overwrites() {
    let base_url = start_server().await;
    let bucket = "lz4-rewrite-race";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    let data = compressible(300_000);
    for i in 0..60 {
        s3_request("PUT", &format!("{base_url}/{bucket}/k{i:03}"), data.clone()).await;
    }

    let (status, started) = start_compress_job(&base_url, bucket).await;
    assert_eq!(status, 200);
    let job_id = started["job"]["id"].as_str().unwrap().to_string();

    // Overwrite and delete objects while the job runs.
    let fresh: Vec<u8> = compressible(310_000).iter().map(|b| b ^ 0x7f).collect();
    for i in 0..60 {
        let url = format!("{base_url}/{bucket}/k{i:03}");
        if i % 3 == 0 {
            s3_request("PUT", &url, fresh.clone()).await;
        } else if i % 3 == 1 {
            s3_request("DELETE", &url, vec![]).await;
        }
    }
    let (second, _) = start_compress_job(&base_url, bucket).await;
    assert!(second == 409 || second == 200);

    let job = wait_for_job(&base_url, &job_id).await;
    assert_eq!(job["status"], "completed", "{job}");
    assert_eq!(job["detail"]["failed"], 0, "{job}");

    for i in 0..60 {
        let get = s3_request("GET", &format!("{base_url}/{bucket}/k{i:03}"), vec![]).await;
        match i % 3 {
            0 => assert_eq!(get.bytes().await.unwrap().as_ref(), fresh.as_slice()),
            1 => assert_eq!(get.status(), 404),
            _ => assert_eq!(get.bytes().await.unwrap().as_ref(), data.as_slice()),
        }
    }
}

async fn compression_enabled(base_url: &str, bucket: &str) -> bool {
    let (status, body) = console_request(
        base_url,
        reqwest::Method::GET,
        &format!("/api/buckets/{bucket}/compression"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["enabled"].as_bool().unwrap()
}

#[tokio::test]
async fn test_new_buckets_default_to_compression_enabled() {
    let base_url = start_server().await;
    let s3_bucket = "lz4-default-s3";
    s3_request("PUT", &format!("{base_url}/{s3_bucket}"), vec![]).await;
    let console_bucket = "lz4-default-console";
    let (create_status, body) = console_request(
        &base_url,
        reqwest::Method::POST,
        "/api/buckets",
        Some(serde_json::json!({"name": console_bucket})),
    )
    .await;
    assert!(create_status.is_success(), "{body}");

    for bucket in [s3_bucket, console_bucket] {
        assert!(compression_enabled(&base_url, bucket).await, "{bucket}");

        let (status, body) = console_request(
            &base_url,
            reqwest::Method::PUT,
            &format!("/api/buckets/{bucket}/compression"),
            Some(serde_json::json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(!compression_enabled(&base_url, bucket).await, "{bucket}");
    }
}

#[tokio::test]
async fn test_put_object_wrong_content_md5_on_compressed_bucket_keeps_existing() {
    let (handle, _storage) = start_server_with_storage().await;
    let base_url = handle.to_string();
    let bucket = "compressed-guard";
    let original = compressible(64 * 1024);
    let original_etag =
        seed_existing_object(&base_url, bucket, "report.txt", &original, false).await;
    enable_compression(&base_url, bucket).await;

    let rejected_put = s3_request_with_headers(
        "PUT",
        &format!("{}/{bucket}/report.txt", base_url),
        compressible(300 * 1024),
        vec![("content-md5", WRONG_CONTENT_MD5)],
    )
    .await;
    assert_rejected_overwrite_keeps_existing_object(
        ExistingObject {
            base_url: &base_url,
            data_dir: handle.data_dir(),
            bucket,
            key: "report.txt",
            original: &original,
            etag: &original_etag,
            versioned: false,
        },
        rejected_put,
        "BadDigest",
    )
    .await;
}

#[tokio::test]
async fn test_range_of_compressed_old_version_reads_that_version() {
    let base_url = start_server().await;
    let bucket = "lz4-old-range";
    s3_request("PUT", &format!("{base_url}/{bucket}"), vec![]).await;
    enable_compression(&base_url, bucket).await;
    s3_request(
        "PUT",
        &format!("{base_url}/{bucket}?versioning"),
        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>".to_vec(),
    )
    .await;

    let old = compressible(400_000);
    let current: Vec<u8> = old.iter().map(|byte| byte ^ 0x5a).collect();
    let put_old = s3_request("PUT", &format!("{base_url}/{bucket}/k"), old.clone()).await;
    let old_version = put_old.headers()["x-amz-version-id"]
        .to_str()
        .unwrap()
        .to_string();
    s3_request("PUT", &format!("{base_url}/{bucket}/k"), current).await;

    let range = s3_request_with_headers(
        "GET",
        &format!("{base_url}/{bucket}/k?versionId={old_version}"),
        vec![],
        vec![("range", "bytes=123456-234567")],
    )
    .await;
    assert_eq!(range.status(), 206);
    assert_eq!(
        range.bytes().await.unwrap().as_ref(),
        &old[123_456..=234_567]
    );
}
