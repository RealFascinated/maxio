//! Re-uploading an acknowledged part must never leave its file and its row disagreeing.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use maxio::config::MemoryCacheLimits;
use maxio::iam::{ROOT_CANONICAL_ID, ROOT_DISPLAY_NAME};
use maxio::storage::blob::BlobStorage;
use maxio::storage::{
    BucketMeta, ByteStream, ChecksumAlgorithm, MetadataStore, ObjectStorage, PgMetadataStore,
    Storage,
};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

const BUCKET: &str = "bucket-a";
const KEY: &str = "object.bin";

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

/// Body that delivers `prefix` and then fails, like a client connection dropped mid-upload.
fn dropped_body(prefix: Vec<u8>) -> ByteStream {
    Box::pin(io::Cursor::new(prefix).chain(FailingRead))
}

struct FailingRead;

impl AsyncRead for FailingRead {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "client dropped",
        )))
    }
}

/// Completes the upload with the etags the metadata currently holds and returns the stored object.
async fn complete_and_read(storage: &dyn Storage, upload_id: &str) -> Vec<u8> {
    let (parts, _) = storage
        .list_parts(BUCKET, upload_id, None, 1000)
        .await
        .unwrap();
    let requested: Vec<(u32, String)> = parts
        .iter()
        .map(|part| (part.part_number, part.etag.clone()))
        .collect();
    storage
        .complete_multipart_upload(BUCKET, KEY, upload_id, &requested)
        .await
        .unwrap();
    let (mut body, _) = storage.get_object(BUCKET, KEY).await.unwrap();
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    bytes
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

async fn new_upload(storage: &dyn Storage) -> String {
    storage
        .create_multipart_upload(BUCKET, KEY, "application/octet-stream", None)
        .await
        .unwrap()
        .upload_id
}

#[tokio::test]
async fn dropped_part_reupload_keeps_previous_part() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let upload_id = new_upload(storage.as_ref()).await;
    let original = vec![0x41; 64 * 1024];
    storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(original.clone())),
            None,
            Default::default(),
        )
        .await
        .unwrap();

    let retry = storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            dropped_body(vec![0x42; 16 * 1024]),
            None,
            Default::default(),
        )
        .await;

    assert!(retry.is_err(), "a dropped retry must fail");
    assert!(leftover_temp_files(data_dir.path()).is_empty());
    assert_eq!(
        complete_and_read(storage.as_ref(), &upload_id).await,
        original
    );
}

#[tokio::test]
async fn checksum_mismatch_reupload_keeps_previous_part() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let upload_id = new_upload(storage.as_ref()).await;
    let original = vec![0x43; 64 * 1024];
    storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(original.clone())),
            None,
            Default::default(),
        )
        .await
        .unwrap();

    let retry = storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(vec![0x44; 64 * 1024])),
            Some((ChecksumAlgorithm::CRC32, Some("AAAAAA==".to_string()))),
            Default::default(),
        )
        .await;

    assert!(retry.is_err(), "a checksum mismatch must fail the retry");
    assert!(leftover_temp_files(data_dir.path()).is_empty());
    assert_eq!(
        complete_and_read(storage.as_ref(), &upload_id).await,
        original
    );
}

#[tokio::test]
async fn overlapping_uploads_of_one_part_leave_file_and_row_agreeing() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let upload_id = new_upload(storage.as_ref()).await;
    // The first slow chunk is larger than the writer's buffer, so it reaches the file before the pause.
    let slow_payload = vec![0x51; 512 * 1024];
    let fast_payload = vec![0x52; 512 * 1024];
    let (mut slow_writer, slow_reader) = tokio::io::duplex(512 * 1024);

    let slow_upload = storage.upload_part(
        BUCKET,
        &upload_id,
        1,
        Box::pin(slow_reader),
        None,
        Default::default(),
    );
    let fast_upload = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        storage
            .upload_part(
                BUCKET,
                &upload_id,
                1,
                Box::pin(io::Cursor::new(fast_payload.clone())),
                None,
                Default::default(),
            )
            .await
    };
    let slow_body = async {
        slow_writer
            .write_all(&slow_payload[..300 * 1024])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        slow_writer
            .write_all(&slow_payload[300 * 1024..])
            .await
            .unwrap();
        slow_writer.shutdown().await.unwrap();
    };
    let (slow_result, fast_result, ()) = tokio::join!(slow_upload, fast_upload, slow_body);
    let slow_part = slow_result.unwrap();
    let fast_part = fast_result.unwrap();

    let (parts, _) = storage
        .list_parts(BUCKET, &upload_id, None, 1000)
        .await
        .unwrap();
    let expected = if parts[0].etag == slow_part.etag {
        slow_payload
    } else {
        assert_eq!(
            parts[0].etag, fast_part.etag,
            "row must hold one of the two uploads"
        );
        fast_payload
    };
    assert_eq!(
        complete_and_read(storage.as_ref(), &upload_id).await,
        expected
    );
    assert!(leftover_temp_files(data_dir.path()).is_empty());
}

/// Part size whose row write the trigger below rejects.
const FAILING_PART_SIZE: usize = 7777;

/// Makes every `multipart_parts` row write wait 300 ms, and rejects parts of `FAILING_PART_SIZE`.
async fn slow_part_row_writes(postgres: &testcontainers::ContainerAsync<Postgres>) {
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let mut connection = AsyncPgConnection::establish(&database_url).await.unwrap();
    diesel::sql_query(format!(
        "CREATE FUNCTION slow_part_row() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_sleep(0.3);
           IF NEW.size = {FAILING_PART_SIZE} THEN
             RAISE EXCEPTION 'injected row failure';
           END IF;
           RETURN NEW;
         END $$"
    ))
    .execute(&mut connection)
    .await
    .unwrap();
    diesel::sql_query(
        "CREATE TRIGGER slow_part_row BEFORE INSERT OR UPDATE ON multipart_parts
         FOR EACH ROW EXECUTE FUNCTION slow_part_row()",
    )
    .execute(&mut connection)
    .await
    .unwrap();
}

#[tokio::test]
async fn different_parts_of_one_upload_write_rows_concurrently() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    slow_part_row_writes(&postgres).await;
    let upload_id = new_upload(storage.as_ref()).await;

    let started = std::time::Instant::now();
    let upload = |part_number: u32| {
        storage.upload_part(
            BUCKET,
            &upload_id,
            part_number,
            Box::pin(io::Cursor::new(vec![part_number as u8; 64 * 1024])),
            None,
            Default::default(),
        )
    };
    let (first, second, third, fourth) = tokio::join!(upload(1), upload(2), upload(3), upload(4));
    let elapsed = started.elapsed();

    for result in [first, second, third, fourth] {
        result.unwrap();
    }
    // Serialized, the four 300 ms row writes would take over 1.2 s.
    assert!(
        elapsed < Duration::from_millis(900),
        "parts of one upload were serialized: {elapsed:?}"
    );
}

#[tokio::test]
async fn upload_part_recreates_missing_upload_directory() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, _postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let upload_id = new_upload(storage.as_ref()).await;
    std::fs::remove_dir_all(
        data_dir
            .path()
            .join("buckets")
            .join(BUCKET)
            .join(".uploads")
            .join(&upload_id),
    )
    .unwrap();
    let payload = vec![0x45; 64 * 1024];

    storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(payload.clone())),
            None,
            Default::default(),
        )
        .await
        .unwrap();

    assert_eq!(
        complete_and_read(storage.as_ref(), &upload_id).await,
        payload
    );
}

#[tokio::test]
async fn failed_row_write_on_reupload_restores_previous_part() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let (storage, postgres) = test_storage(data_dir.path().to_str().unwrap()).await;
    let upload_id = new_upload(storage.as_ref()).await;
    let original = vec![0x46; 64 * 1024];
    storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(original.clone())),
            None,
            Default::default(),
        )
        .await
        .unwrap();
    slow_part_row_writes(&postgres).await;

    let retry = storage
        .upload_part(
            BUCKET,
            &upload_id,
            1,
            Box::pin(io::Cursor::new(vec![0x47; FAILING_PART_SIZE])),
            None,
            Default::default(),
        )
        .await;

    assert!(retry.is_err(), "a failed row write must fail the upload");
    assert!(leftover_temp_files(data_dir.path()).is_empty());
    assert_eq!(
        complete_and_read(storage.as_ref(), &upload_id).await,
        original
    );
}
