use diesel_async::{AsyncConnection, RunQueryDsl};
use maxio::storage::ObjectSideRows;
use tempfile::TempDir;

use crate::common::*;

#[tokio::test]
async fn test_create_bucket_rejects_canonical_invalid_names() {
    let base_url = start_server().await;

    for bucket in ["a.-b", "a-.b", "192.168.0.1"] {
        let resp = s3_request("PUT", &format!("{}/{}", base_url, bucket), vec![]).await;
        assert_eq!(resp.status(), 400, "{bucket} should be rejected");
        let body = resp.text().await.unwrap();
        assert!(
            body.contains("<Code>InvalidBucketName</Code>"),
            "{bucket} should return InvalidBucketName, got {body}"
        );
    }
}

#[tokio::test]
async fn test_create_bucket_duplicate() {
    let base_url = start_server().await;

    let resp = s3_request("PUT", &format!("{}/test-bucket", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);

    let resp = s3_request("PUT", &format!("{}/test-bucket", base_url), vec![]).await;
    assert_eq!(resp.status(), 409);
}

#[tokio::test]
async fn test_head_bucket_not_found() {
    let base_url = start_server().await;

    let resp = s3_request("HEAD", &format!("{}/nonexistent", base_url), vec![]).await;
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_list_buckets() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/alpha", base_url), vec![]).await;
    s3_request("PUT", &format!("{}/beta", base_url), vec![]).await;

    let resp = s3_request("GET", &format!("{}/", base_url), vec![]).await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Name>alpha</Name>"));
    assert!(body.contains("<Name>beta</Name>"));
}

// Delete succeeds after an object was put and removed.
#[tokio::test]
async fn test_delete_bucket_after_object_lifecycle() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/bucket-one", base_url), vec![]).await;
    let r = s3_request(
        "PUT",
        &format!("{}/bucket-one/f.txt", base_url),
        b"x".to_vec(),
    )
    .await;
    assert_eq!(r.status(), 200);
    let r = s3_request("DELETE", &format!("{}/bucket-one/f.txt", base_url), vec![]).await;
    assert_eq!(r.status(), 204);

    let r = s3_request("DELETE", &format!("{}/bucket-one", base_url), vec![]).await;
    assert_eq!(
        r.status(),
        204,
        "bucket delete should succeed after object removed"
    );

    let r = s3_request("HEAD", &format!("{}/bucket-one", base_url), vec![]).await;
    assert_eq!(r.status(), 404);
}

// Ensure we did not weaken the real emptiness check.
#[tokio::test]
async fn test_delete_bucket_rejects_real_object() {
    let base_url = start_server().await;

    s3_request("PUT", &format!("{}/bucket-three", base_url), vec![]).await;
    s3_request(
        "PUT",
        &format!("{}/bucket-three/stay.txt", base_url),
        b"z".to_vec(),
    )
    .await;

    let r = s3_request("DELETE", &format!("{}/bucket-three", base_url), vec![]).await;
    assert_eq!(r.status(), 409);

    let r = s3_request("HEAD", &format!("{}/bucket-three", base_url), vec![]).await;
    assert_eq!(r.status(), 200);
}

// Regression: stale nested `.versions/` dir (from past versioning state)
// must not block bucket deletion. Exercised directly against the storage
// layer so the test does not depend on the S3 versioning API.
#[tokio::test]
async fn test_delete_bucket_sweeps_nested_versions() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;

    storage
        .create_bucket(&maxio::storage::BucketMeta::new_for_owner(
            "leftover".to_string(),
            maxio::iam::ROOT_CANONICAL_ID.to_string(),
            maxio::iam::ROOT_DISPLAY_NAME.to_string(),
        ))
        .await
        .unwrap();

    // Orphan on-disk artifacts must not block metadata-only bucket deletion.
    let bucket_root = tmp.path().join("buckets").join("leftover");
    let stale_versions = bucket_root.join("photos").join(".versions");
    tokio::fs::create_dir_all(&stale_versions).await.unwrap();
    tokio::fs::write(bucket_root.join("orphan.txt"), b"orphan bytes")
        .await
        .unwrap();

    let deleted = storage.delete_bucket("leftover").await.unwrap();
    assert!(
        deleted,
        "delete_bucket should succeed when metadata has no objects"
    );
    assert!(!storage.head_bucket("leftover").await.unwrap());
}

// A versioned bucket whose only content is a delete marker still holds history;
// DeleteBucket must refuse with 409 instead of destroying it.
#[tokio::test]
async fn test_delete_bucket_rejects_delete_marker_history() {
    let base_url = start_server().await;
    let bucket = "marker-history";

    s3_request("PUT", &format!("{}/{bucket}", base_url), vec![]).await;
    enable_versioning(&base_url, bucket).await;
    let r = s3_request(
        "PUT",
        &format!("{}/{bucket}/a", base_url),
        b"precious".to_vec(),
    )
    .await;
    assert_eq!(r.status(), 200);
    let r = s3_request("DELETE", &format!("{}/{bucket}/a", base_url), vec![]).await;
    assert_eq!(r.status(), 204);

    let r = s3_request("DELETE", &format!("{}/{bucket}", base_url), vec![]).await;
    assert_eq!(r.status(), 409);
    let r = s3_request("HEAD", &format!("{}/{bucket}", base_url), vec![]).await;
    assert_eq!(r.status(), 200);
}

// An empty versioned bucket is still deletable.
#[tokio::test]
async fn test_delete_bucket_allows_empty_versioned_bucket() {
    let base_url = start_server().await;
    let bucket = "empty-versioned";

    s3_request("PUT", &format!("{}/{bucket}", base_url), vec![]).await;
    enable_versioning(&base_url, bucket).await;

    let r = s3_request("DELETE", &format!("{}/{bucket}", base_url), vec![]).await;
    assert_eq!(r.status(), 204);
}

// Old versions with no current object (objects row gone, object_versions kept)
// must block deletion too. The state is reached by removing the objects row
// directly, since the S3 API always promotes an old version back to current.
#[tokio::test]
async fn test_delete_bucket_rejects_only_old_versions() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;
    let bucket = "old-only";

    storage
        .create_bucket(&maxio::storage::BucketMeta::new_for_owner(
            bucket.to_string(),
            maxio::iam::ROOT_CANONICAL_ID.to_string(),
            maxio::iam::ROOT_DISPLAY_NAME.to_string(),
        ))
        .await
        .unwrap();
    storage
        .set_versioning_state(bucket, maxio::storage::VersioningState::Enabled)
        .await
        .unwrap();
    for body in [&b"v1"[..], &b"v2"[..]] {
        storage
            .put_object(
                bucket,
                "a",
                "text/plain",
                Box::pin(body),
                None,
                None,
                Default::default(),
                ObjectSideRows::default(),
            )
            .await
            .unwrap();
    }

    let mut conn = diesel_async::AsyncPgConnection::establish(&database_url)
        .await
        .unwrap();
    diesel::sql_query("DELETE FROM objects")
        .execute(&mut conn)
        .await
        .unwrap();

    assert!(matches!(
        storage.delete_bucket(bucket).await,
        Err(maxio::storage::StorageError::BucketNotEmpty)
    ));
    assert!(storage.head_bucket(bucket).await.unwrap());
}

// A PUT acknowledged while DeleteBucket runs must never be lost. If the delete
// succeeds, no PUT may have been acknowledged: the acknowledged object would have
// blocked the delete, or the PUT would have failed on the missing bucket.
#[tokio::test]
async fn test_delete_bucket_never_drops_concurrent_put() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_str().unwrap().to_string();
    let database_url = start_postgres().await;
    let storage = create_storage(&data_dir, &database_url).await;

    for round in 0..200 {
        let bucket = format!("race-{round}");
        storage
            .create_bucket(&maxio::storage::BucketMeta::new_for_owner(
                bucket.clone(),
                maxio::iam::ROOT_CANONICAL_ID.to_string(),
                maxio::iam::ROOT_DISPLAY_NAME.to_string(),
            ))
            .await
            .unwrap();

        let putter = {
            let storage = storage.clone();
            let bucket = bucket.clone();
            tokio::spawn(async move {
                storage
                    .put_object(
                        &bucket,
                        "obj",
                        "text/plain",
                        Box::pin(&b"data"[..]),
                        None,
                        None,
                        Default::default(),
                        ObjectSideRows::default(),
                    )
                    .await
                    .is_ok()
            })
        };
        let deleter = {
            let storage = storage.clone();
            let bucket = bucket.clone();
            tokio::spawn(async move { storage.delete_bucket(&bucket).await })
        };

        let put_acknowledged = putter.await.unwrap();
        if matches!(deleter.await.unwrap(), Ok(true)) {
            assert!(
                !put_acknowledged,
                "round {round}: bucket was deleted after a PUT was acknowledged"
            );
        }
    }
}

#[tokio::test]
async fn test_create_bucket_with_invalid_acl_header_creates_nothing() {
    let base_url = start_server().await;
    let bucket = "bucket-bad-acl";

    let create = s3_request_with_headers(
        "PUT",
        &format!("{base_url}/{bucket}"),
        vec![],
        vec![("x-amz-acl", "not-a-canned-acl")],
    )
    .await;
    assert_eq!(create.status(), 400);

    let head = s3_request("HEAD", &format!("{base_url}/{bucket}"), vec![]).await;
    assert_eq!(head.status(), 404);
}

#[tokio::test]
async fn test_concurrent_create_bucket_same_name_has_one_winner() {
    let base_url = start_server().await;
    let url = format!("{base_url}/concurrent-bucket");

    let handles: Vec<_> = (0..16)
        .map(|_| {
            let url = url.clone();
            tokio::spawn(async move { s3_request("PUT", &url, vec![]).await.status().as_u16() })
        })
        .collect();
    let mut statuses = Vec::new();
    for handle in handles {
        statuses.push(handle.await.unwrap());
    }

    assert_eq!(
        statuses.iter().filter(|status| **status == 200).count(),
        1,
        "{statuses:?}"
    );
    assert!(
        statuses
            .iter()
            .all(|status| *status == 200 || *status == 409),
        "{statuses:?}"
    );
}
