//! Overwriting an object must never leave its file and its row disagreeing.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use maxio::config::MemoryCacheLimits;
use maxio::iam::{ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::blob::BlobStorage;
use maxio::storage::{
    BucketMeta, ByteStream, MetadataStore, ObjectStorage, PgMetadataStore, PutResult, Storage,
    VersioningState,
};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::io::AsyncReadExt;

const BUCKET: &str = "bucket-a";
const KEY: &str = "object.bin";

/// Object size whose row write the trigger below rejects.
const FAILING_SIZE: usize = 7777;

/// Returns the storage and the Postgres container, which must outlive the storage.
async fn test_storage(
    data_dir: &str,
) -> (Arc<dyn Storage>, testcontainers::ContainerAsync<Postgres>) {
    let postgres = Postgres::default()
        .with_tag("18-alpine")
        .start()
        .await
        .unwrap();
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
        .await
        .unwrap();
    let meta: Arc<dyn MetadataStore> = Arc::new(PgMetadataStore::new(
        Arc::new(pool),
        MemoryCacheLimits::default(),
    ));
    let blobs = BlobStorage::new(data_dir).await.unwrap();
    let storage: Arc<dyn Storage> = Arc::new(ObjectStorage::new(blobs, meta));
    storage
        .create_bucket(&BucketMeta::new_for_owner(
            BUCKET.to_string(),
            ROOT_CANONICAL_ID.to_string(),
            ROOT_DISPLAY_NAME.to_string(),
        ))
        .await
        .unwrap();
    (storage, postgres)
}

/// Makes every `objects` row write wait `delay_seconds`, then rejects rows of `FAILING_SIZE`.
async fn reject_object_rows_of_size(
    postgres: &testcontainers::ContainerAsync<Postgres>,
    delay_seconds: f64,
) {
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let mut connection = AsyncPgConnection::establish(&database_url).await.unwrap();
    diesel::sql_query(format!(
        "CREATE FUNCTION reject_object_row() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_sleep({delay_seconds});
           IF NEW.size = {FAILING_SIZE} THEN
             RAISE EXCEPTION 'injected row failure';
           END IF;
           RETURN NEW;
         END $$"
    ))
    .execute(&mut connection)
    .await
    .unwrap();
    diesel::sql_query(
        "CREATE TRIGGER reject_object_row BEFORE INSERT OR UPDATE ON objects
         FOR EACH ROW EXECUTE FUNCTION reject_object_row()",
    )
    .execute(&mut connection)
    .await
    .unwrap();
}

async fn put(
    storage: &dyn Storage,
    payload: Vec<u8>,
) -> Result<PutResult, maxio::storage::StorageError> {
    let body: ByteStream = Box::pin(io::Cursor::new(payload));
    storage
        .put_object(
            BUCKET,
            KEY,
            "application/octet-stream",
            body,
            None,
            None,
            Default::default(),
        )
        .await
}

/// Returns the current object's etag and bytes as a client would see them.
async fn read_current(storage: &dyn Storage) -> (String, Vec<u8>) {
    let meta = storage.head_object(BUCKET, KEY).await.unwrap();
    let (mut body, _) = storage.get_object(BUCKET, KEY).await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    (meta.etag, bytes)
}

/// Names of temp files still sitting in the bucket's `.uploads` after a write.
fn leftover_temp_files(data_dir: &std::path::Path) -> Vec<String> {
    let uploads_dir = data_dir.join("buckets").join(BUCKET).join(".uploads");
    std::fs::read_dir(uploads_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".maxio-tmp-"))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn failed_row_write_on_overwrite_keeps_previous_object() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let original = vec![0x61; 4 * 1024];
    let original_etag = put(storage.as_ref(), original.clone()).await.unwrap().etag;
    reject_object_rows_of_size(&postgres, 0.0).await;

    let overwrite = put(storage.as_ref(), vec![0x62; FAILING_SIZE]).await;

    assert!(overwrite.is_err(), "a failed row write must fail the put");
    assert!(leftover_temp_files(data_dir.path()).is_empty());
    assert_eq!(
        read_current(storage.as_ref()).await,
        (original_etag, original)
    );
}

#[tokio::test]
async fn failed_row_write_on_new_key_leaves_no_file() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    reject_object_rows_of_size(&postgres, 0.0).await;

    let created = put(storage.as_ref(), vec![0x63; FAILING_SIZE]).await;

    assert!(created.is_err(), "a failed row write must fail the put");
    assert!(
        !data_dir
            .path()
            .join("buckets")
            .join(BUCKET)
            .join(KEY)
            .exists(),
        "a failed put must not leave its file behind"
    );
    assert!(leftover_temp_files(data_dir.path()).is_empty());
}

#[tokio::test]
async fn dropped_overwrite_still_restores_previous_object() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let original = vec![0x64; 4 * 1024];
    let original_etag = put(storage.as_ref(), original.clone()).await.unwrap().etag;
    // The row write is slow and then fails; the client gives up while it waits.
    reject_object_rows_of_size(&postgres, 0.3).await;

    let dropped = tokio::time::timeout(
        Duration::from_millis(100),
        put(storage.as_ref(), vec![0x65; FAILING_SIZE]),
    )
    .await;
    assert!(
        dropped.is_err(),
        "the client must drop the request mid-write"
    );
    tokio::time::sleep(Duration::from_millis(800)).await;

    assert_eq!(
        read_current(storage.as_ref()).await,
        (original_etag, original)
    );
    assert!(leftover_temp_files(data_dir.path()).is_empty());
}

#[tokio::test]
async fn successful_overwrite_leaves_no_backup_files() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    put(storage.as_ref(), vec![0x66; 1024 * 1024])
        .await
        .unwrap();
    let replacement = vec![0x67; 4 * 1024];
    let replaced = put(storage.as_ref(), replacement.clone()).await.unwrap();

    assert_eq!(
        read_current(storage.as_ref()).await,
        (replaced.etag, replacement)
    );
    assert!(leftover_temp_files(data_dir.path()).is_empty());
}

#[tokio::test]
async fn versioned_overwrite_keeps_every_version() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    storage
        .set_versioning_state(BUCKET, VersioningState::Enabled)
        .await
        .unwrap();
    let first_payload = vec![0x68; 4 * 1024];
    let first = put(storage.as_ref(), first_payload.clone()).await.unwrap();
    let second_payload = vec![0x69; 4 * 1024];
    let second = put(storage.as_ref(), second_payload.clone()).await.unwrap();

    assert_eq!(
        read_current(storage.as_ref()).await,
        (second.etag, second_payload)
    );
    let (mut first_body, _) = storage
        .get_object_version(BUCKET, KEY, first.version_id.as_deref().unwrap())
        .await
        .unwrap();
    let mut first_bytes = Vec::new();
    first_body.read_to_end(&mut first_bytes).await.unwrap();
    assert_eq!(first_bytes, first_payload);
    assert!(leftover_temp_files(data_dir.path()).is_empty());
}
