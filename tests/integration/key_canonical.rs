use crate::common::*;
use diesel::sql_types::Text;
use diesel_async::RunQueryDsl;
use maxio::iam::{ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::ObjectSideRows;
use maxio::storage::{BatchDeleteObject, BucketMeta, Storage, StorageError};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

async fn create_bucket(storage: &dyn Storage, name: &str, versioning: bool) {
    storage
        .create_bucket(&BucketMeta {
            name: name.to_string(),
            created_at: "2026-06-07T00:00:00.000Z".to_string(),
            versioning,
            cors_rules: None,
            owner_id: ROOT_CANONICAL_ID.to_string(),
            owner_display_name: ROOT_DISPLAY_NAME.to_string(),
            acl: Some(maxio::iam::Acl::private(
                ROOT_CANONICAL_ID,
                ROOT_DISPLAY_NAME,
            )),
            policy: None,
        })
        .await
        .unwrap();
}

async fn put(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
    payload: &[u8],
) -> Result<(), StorageError> {
    storage
        .put_object(
            bucket,
            key,
            "text/plain",
            Box::pin(std::io::Cursor::new(payload.to_vec())),
            None,
            None,
            Default::default(),
            ObjectSideRows::default(),
        )
        .await
        .map(|_| ())
}

async fn read_object(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
) -> Result<Vec<u8>, StorageError> {
    let (mut stream, _) = storage.get_object(bucket, key).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    Ok(bytes)
}

/// Moves the metadata rows of `from` to the non-canonical key `to`, the way rows written before
/// the canonical-key rule exist.
async fn rename_rows(database_url: &str, from: &str, to: &str) {
    let pool = maxio::db::create_pool(database_url, Default::default())
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    for table in ["objects", "object_versions"] {
        diesel::sql_query(format!("UPDATE {table} SET key = $1 WHERE key = $2"))
            .bind::<Text, _>(to)
            .bind::<Text, _>(from)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
}

/// Leaves `a/b` and a row for `a//b` that both point at the one file `a/b`.
async fn store_both_spellings(storage: &dyn Storage, database_url: &str, bucket: &str) {
    put(storage, bucket, "a/b", b"payload").await.unwrap();
    rename_rows(database_url, "a/b", "a//b").await;
    put(storage, bucket, "a/b", b"payload").await.unwrap();
}

#[tokio::test]
async fn test_non_canonical_keys_are_rejected_on_storage_create_paths() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    create_bucket(storage.as_ref(), "keys-bucket", false).await;

    for key in ["a//b", "a/./b", "./a/b", "a/b/.", "g//"] {
        assert!(
            matches!(
                put(storage.as_ref(), "keys-bucket", key, b"x").await,
                Err(StorageError::InvalidKey(_))
            ),
            "put of {key} should be rejected"
        );
        assert!(
            matches!(
                storage
                    .create_multipart_upload(
                        "keys-bucket",
                        key,
                        "text/plain",
                        None,
                        maxio::storage::ObjectSideRows::default()
                    )
                    .await,
                Err(StorageError::InvalidKey(_))
            ),
            "multipart create of {key} should be rejected"
        );
    }

    put(storage.as_ref(), "keys-bucket", "a/b", b"x")
        .await
        .unwrap();
    put(storage.as_ref(), "keys-bucket", "g/", b"")
        .await
        .unwrap();
}

#[tokio::test]
async fn test_s3_and_console_writes_reject_empty_segment_keys() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;
    let bucket = "keys-bucket";
    let cookie = format!("maxio_session={session}");

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}"), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{base_url}/{bucket}/src.txt"),
            b"src".to_vec()
        )
        .await
        .status(),
        200
    );

    for key in ["a//b", "g//"] {
        let url = format!("{base_url}/{bucket}/{key}");
        assert_eq!(
            s3_request("PUT", &url, b"x".to_vec()).await.status(),
            400,
            "PutObject {key}"
        );
        assert_eq!(
            s3_request("POST", &format!("{url}?uploads"), vec![])
                .await
                .status(),
            400,
            "CreateMultipartUpload {key}"
        );
        assert_eq!(
            s3_request_with_headers(
                "PUT",
                &url,
                vec![],
                vec![("x-amz-copy-source", "/keys-bucket/src.txt")],
            )
            .await
            .status(),
            400,
            "CopyObject target {key}"
        );
        let console_upload = client()
            .put(format!("{base_url}/api/buckets/{bucket}/objects/{key}"))
            .header("cookie", &cookie)
            .header("origin", &*base_url)
            .body("x".to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(console_upload.status(), 400, "console upload {key}");
    }

    let console_folder = client()
        .post(format!("{base_url}/api/buckets/{bucket}/folders"))
        .header("cookie", &cookie)
        .header("origin", &*base_url)
        .header("content-type", "application/json")
        .body(r#"{"name":"a//b"}"#.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(console_folder.status(), 400, "console folder a//b");

    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}/a/b"), b"x".to_vec())
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request("PUT", &format!("{base_url}/{bucket}/g/"), vec![])
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn test_stored_non_canonical_row_is_readable_and_deletes_keep_shared_file() {
    for versioned in [false, true] {
        let tmp = TempDir::new().unwrap();
        let database_url = start_postgres().await;
        let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
        create_bucket(storage.as_ref(), "legacy-bucket", versioned).await;
        store_both_spellings(storage.as_ref(), &database_url, "legacy-bucket").await;

        assert_eq!(
            read_object(storage.as_ref(), "legacy-bucket", "a//b")
                .await
                .unwrap(),
            b"payload"
        );
        let listed = storage
            .list_objects_page("legacy-bucket", "a/", None, 100, None)
            .await
            .unwrap();
        assert!(listed.objects.iter().any(|object| object.key == "a//b"));

        storage
            .delete_object("legacy-bucket", "a//b")
            .await
            .unwrap();
        assert_eq!(
            read_object(storage.as_ref(), "legacy-bucket", "a/b")
                .await
                .unwrap(),
            b"payload",
            "single delete of a//b (versioned: {versioned}) must keep a/b readable"
        );
    }
}

#[tokio::test]
async fn test_batch_delete_of_non_canonical_row_keeps_shared_file() {
    let tmp = TempDir::new().unwrap();
    let database_url = start_postgres().await;
    let storage = create_storage(tmp.path().to_str().unwrap(), &database_url).await;
    create_bucket(storage.as_ref(), "legacy-bucket", false).await;
    store_both_spellings(storage.as_ref(), &database_url, "legacy-bucket").await;

    let results = storage
        .delete_objects_batch(
            "legacy-bucket",
            &[BatchDeleteObject {
                key: "a//b".to_string(),
                version_id: None,
            }],
        )
        .await
        .unwrap();
    assert!(results.iter().all(|(_, outcome)| outcome.is_ok()));
    assert_eq!(
        read_object(storage.as_ref(), "legacy-bucket", "a/b")
            .await
            .unwrap(),
        b"payload"
    );
}
