//! Fast CopyObject: copies the source's stored file with `std::io::copy` (`copy_file_range` on
//! Linux) and reuses the source row's ETag and checksum. The bytes are never decoded, hashed or
//! re-encoded.

use std::path::{Path, PathBuf};

use super::blob::{
    TempPathGuard, WrittenPayload, is_canonical_key, retry_after_creating_dir_blocking,
    temp_payload_path, validate_key, validate_new_key,
};
use super::compression::Compression;
use super::object_storage::ObjectStorage;
use super::{
    ChecksumAlgorithm, ObjectMeta, ObjectSideRows, PutResult, StorageError, validate_bucket_name,
};

/// Whether `key` names a file: not a folder key, and spelled the way `canonical_key` would
/// return, so no other key maps to the same file.
fn is_file_key(key: &str) -> bool {
    !key.ends_with('/') && is_canonical_key(key)
}

/// Whether the row's checksum, if it has one, is a full-object value that a copy can keep. A
/// composite (multipart) checksum, or an algorithm without a value, is left to the normal path.
fn checksum_is_full_object(meta: &ObjectMeta) -> bool {
    match (meta.checksum_algorithm, meta.checksum_value.as_deref()) {
        (None, _) => true,
        (Some(_), Some(value)) => !value.contains('-'),
        (Some(_), None) => false,
    }
}

/// Copies `source` into a new temp file at `temp_path`. Runs on the blocking pool. Returns the
/// temp file's guard, or `None` when the source changed during the copy or yielded fewer bytes
/// than its metadata. The guard is created before the copy, so every other exit removes the temp.
fn copy_stored_file(
    mut source: std::fs::File,
    source_metadata: std::fs::Metadata,
    temp_path: PathBuf,
) -> Result<Option<TempPathGuard>, StorageError> {
    let temp = TempPathGuard::new(temp_path.clone());
    let uploads_dir = temp_path.parent().unwrap_or(Path::new("."));
    let mut destination =
        retry_after_creating_dir_blocking(uploads_dir, None, || std::fs::File::create(&temp_path))?;
    let copied = std::io::copy(&mut source, &mut destination)?;
    drop(destination);

    let after = source.metadata()?;
    let stored_len = source_metadata.len();
    let unchanged = after.len() == stored_len && after.modified()? == source_metadata.modified()?;
    if !unchanged || copied != stored_len {
        return Ok(None);
    }
    Ok(Some(temp))
}

impl ObjectStorage {
    /// Copies a stored object by copying its payload file. Returns `Ok(None)` for every case the
    /// normal get-then-put path must answer, and then nothing has been written.
    ///
    /// The source row and file are read under the source key lock, which is released before the
    /// copy. The open file keeps the bytes that row describes, even if the key is rewritten
    /// afterwards. A rewrite in place during the copy is caught by the metadata check.
    pub(super) async fn copy_stored_object_inner(
        &self,
        source_bucket: &str,
        source_key: &str,
        source_version_id: Option<&str>,
        destination_bucket: &str,
        destination_key: &str,
        content_type: Option<&str>,
        requested_checksum: Option<ChecksumAlgorithm>,
        side_rows: ObjectSideRows,
    ) -> Result<Option<PutResult>, StorageError> {
        if validate_bucket_name(source_bucket).is_err()
            || validate_bucket_name(destination_bucket).is_err()
            || !is_file_key(source_key)
            || validate_key(source_key).is_err()
            || validate_new_key(destination_key).is_err()
            || !is_file_key(destination_key)
            // Version `null` is an archived null version, which only the normal path serves.
            || source_version_id == Some("null")
        {
            return Ok(None);
        }

        let (meta, stored_file, stored_metadata) = {
            let _source_guard = self.key_locks.lock(source_bucket, source_key).await;
            let row = match source_version_id {
                Some(version_id) => {
                    self.meta
                        .get_object_version_meta(source_bucket, source_key, version_id)
                        .await
                }
                None => {
                    self.meta
                        .get_object_for_read(source_bucket, source_key)
                        .await
                }
            };
            let meta = match row {
                Ok(meta) => meta,
                Err(StorageError::NotFound(_) | StorageError::VersionNotFound(_)) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            let copyable = !meta.is_delete_marker
                && !meta.etag.contains('-')
                && checksum_is_full_object(&meta)
                && requested_checksum
                    .is_none_or(|requested| meta.checksum_algorithm == Some(requested));
            if !copyable {
                return Ok(None);
            }
            let versioned = self.bucket_is_versioned(source_bucket).await?;
            let Some((stored_file, stored_metadata)) = self
                .blobs
                .open_stored_for_copy(
                    source_bucket,
                    source_key,
                    source_version_id,
                    versioned,
                    &meta,
                )
                .await?
            else {
                return Ok(None);
            };
            if !meta.accepts_stored_len(stored_metadata.len()) {
                return Ok(None);
            }
            (meta, stored_file, stored_metadata)
        };

        let stored_len = stored_metadata.len();
        // The stored file's length, not the row's, says whether it holds LZ4 blocks.
        let stored_compressed = meta.is_compressed_len(stored_len);
        let prep = self
            .meta
            .fetch_put_bucket_context(destination_bucket)
            .await?;
        if (prep.compression.for_key(destination_key) == Compression::Lz4) != stored_compressed {
            return Ok(None);
        }
        let compressed_size = stored_compressed.then_some(stored_len);
        let temp_path = temp_payload_path(self.blobs.write_buckets_dir()?, destination_bucket);
        let final_path = self
            .blobs
            .object_write_path(destination_bucket, destination_key)?;

        let source_file = stored_file.into_std().await;
        let copy_temp_path = temp_path.clone();
        let temp = tokio::task::spawn_blocking(move || {
            copy_stored_file(source_file, stored_metadata, copy_temp_path)
        })
        .await
        .map_err(|error| StorageError::Io(std::io::Error::other(error)))??;
        let Some(mut temp) = temp else {
            return Ok(None);
        };
        // The publish below removes the temp file itself if it fails.
        temp.disarm();

        let written = WrittenPayload {
            size: meta.size,
            etag: meta.etag.clone(),
            checksum_algorithm: meta.checksum_algorithm,
            checksum_value: meta.checksum_value.clone(),
            compressed_size,
            tmp_path: temp_path,
            final_path,
        };
        let object_meta = ObjectMeta {
            key: destination_key.to_string(),
            size: meta.size,
            etag: meta.etag,
            content_type: content_type.map_or_else(|| meta.content_type.clone(), str::to_string),
            // Assigned by `finalize_written_object` under the key lock.
            last_modified: String::new(),
            owner_id: prep.owner_id.clone(),
            owner_display_name: prep.owner_display_name.clone(),
            acl: None,
            version_id: None,
            is_delete_marker: false,
            checksum_algorithm: meta.checksum_algorithm,
            checksum_value: meta.checksum_value,
            tags: side_rows.tags,
            part_sizes: None,
            compressed_size,
        };
        self.finalize_written_object(
            destination_bucket,
            destination_key,
            object_meta,
            written,
            prep,
        )
        .await
        .map(Some)
    }
}
