use crate::storage::ObjectSideRows;
use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};

use crate::api::authz::check_object_access;
use crate::api::multipart;
use crate::error::S3Error;
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::{ChecksumAlgorithm, PutResult, StorageError};
use crate::xml::{
    response::to_xml,
    types::{CopyObjectResult, CopyPartResult},
};

use super::get::{head_requested_object, open_requested_range};
use super::object_error;
use super::tagging::parse_amz_tagging_header;

use crate::storage::checksum::{DeclaredDigests, extract_upload_checksum};

/// The source named by `x-amz-copy-source`, with the version to read when one was given.
struct CopySource {
    bucket: String,
    key: String,
    version_id: Option<String>,
}

/// Parse the `x-amz-copy-source` header. `?versionId=` is split off the raw value before
/// percent-decoding, so an encoded `%3F` stays part of the key.
fn parse_copy_source(headers: &HeaderMap) -> Result<CopySource, S3Error> {
    let copy_source = headers
        .get("x-amz-copy-source")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| S3Error::invalid_argument("missing x-amz-copy-source header"))?;

    let (path, version_id) = match copy_source.split_once("?versionId=") {
        Some((path, raw_version_id)) => {
            let decoded_version_id = percent_encoding::percent_decode_str(raw_version_id)
                .decode_utf8()
                .map_err(|_| S3Error::invalid_argument("invalid x-amz-copy-source encoding"))?;
            if decoded_version_id.is_empty() {
                return Err(S3Error::invalid_argument(
                    "x-amz-copy-source versionId must not be empty",
                ));
            }
            (path, Some(decoded_version_id.into_owned()))
        }
        None => (copy_source, None),
    };

    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .map_err(|_| S3Error::invalid_argument("invalid x-amz-copy-source encoding"))?;
    let trimmed = decoded.trim_start_matches('/');
    let (src_bucket, src_key) = trimmed
        .split_once('/')
        .ok_or_else(|| S3Error::invalid_argument("invalid x-amz-copy-source format"))?;
    Ok(CopySource {
        bucket: src_bucket.to_string(),
        key: src_key.to_string(),
        version_id,
    })
}

/// Parse `x-amz-copy-source-range: bytes=start-end` into (start, end) inclusive.
fn parse_copy_source_range(
    headers: &HeaderMap,
    src_size: u64,
) -> Result<Option<(u64, u64)>, S3Error> {
    let header = match headers
        .get("x-amz-copy-source-range")
        .and_then(|v| v.to_str().ok())
    {
        Some(h) => h,
        None => return Ok(None),
    };
    let spec = header
        .strip_prefix("bytes=")
        .ok_or_else(|| S3Error::invalid_argument("invalid x-amz-copy-source-range format"))?;
    let (start_str, end_str) = spec
        .split_once('-')
        .ok_or_else(|| S3Error::invalid_argument("invalid x-amz-copy-source-range format"))?;
    let start: u64 = start_str
        .parse()
        .map_err(|_| S3Error::invalid_argument("invalid range start"))?;
    let end: u64 = end_str
        .parse()
        .map_err(|_| S3Error::invalid_argument("invalid range end"))?;
    if start > end || end >= src_size {
        return Err(S3Error::invalid_range());
    }
    Ok(Some((start, end)))
}

pub(super) async fn upload_part_copy(
    State(state): State<AppState>,
    Path((bucket, _key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Response<Body>, S3Error> {
    let source = parse_copy_source(&headers)?;

    let upload_id = params
        .get("uploadId")
        .ok_or_else(|| S3Error::invalid_argument("missing uploadId"))?;
    let part_number = params
        .get("partNumber")
        .ok_or_else(|| S3Error::invalid_argument("missing partNumber"))?
        .parse::<u32>()
        .map_err(|_| S3Error::invalid_part("invalid part number"))?;

    multipart::ensure_bucket_exists(&state, &bucket).await?;

    let upload = multipart::require_upload(&state, &bucket, upload_id).await?;

    check_object_access(
        &state,
        &principal,
        &source.bucket,
        &source.key,
        "s3:GetObject",
    )
    .await?;
    check_object_access(&state, &principal, &bucket, &upload.key, "s3:PutObject").await?;

    // Get source metadata first to validate range before opening the file
    let src_meta = head_requested_object(
        &state,
        &source.bucket,
        &source.key,
        source.version_id.as_deref(),
    )
    .await?;

    let range = parse_copy_source_range(&headers, src_meta.size)?;

    let reader = match (&source.version_id, range) {
        (Some(version_id), range) => {
            let (offset, length) =
                range.map_or((0, src_meta.size), |(start, end)| (start, end - start + 1));
            open_requested_range(
                &state,
                &source.bucket,
                &source.key,
                Some(version_id),
                &src_meta,
                offset,
                length,
            )
            .await?
        }
        (None, None) => {
            state
                .storage
                .get_object(&source.bucket, &source.key)
                .await
                .map_err(|error| object_error(error, &source.key, None))?
                .0
        }
        (None, Some((start, end))) => {
            state
                .storage
                .get_object_range(&source.bucket, &source.key, start, end - start + 1)
                .await
                .map_err(|error| object_error(error, &source.key, None))?
                .0
        }
    };

    let checksum = extract_upload_checksum(&headers);
    let part = state
        .storage
        .upload_part(
            &bucket,
            upload_id,
            part_number,
            reader,
            checksum,
            DeclaredDigests::default(),
        )
        .await
        .map_err(multipart::map_storage_err)?;

    let xml = to_xml(&CopyPartResult {
        etag: part.etag,
        last_modified: src_meta.last_modified,
    })
    .map_err(S3Error::internal)?;

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/xml");
    if let Some(version_id) = &source.version_id {
        builder = builder.header("x-amz-copy-source-version-id", version_id.as_str());
    }
    Ok(builder.body(Body::from(xml)).unwrap())
}

pub(super) async fn copy_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Response<Body>, S3Error> {
    let source = parse_copy_source(&headers)?;
    let (src_bucket, src_key) = (source.bucket.as_str(), source.key.as_str());

    check_object_access(&state, &principal, src_bucket, src_key, "s3:GetObject").await?;
    check_object_access(&state, &principal, &bucket, &key, "s3:PutObject").await?;

    let side_rows = copy_side_rows(&state, &headers, &source).await?;

    // The stored file is copied when the directive and checksum header are ones we understand.
    // Anything else takes the normal path below, which keeps its error order.
    let requested_checksum = match headers.get("x-amz-checksum-algorithm") {
        None => Some(None),
        Some(value) => value
            .to_str()
            .ok()
            .and_then(ChecksumAlgorithm::from_header_str)
            .map(Some),
    };
    let fast_directive = match headers
        .get("x-amz-metadata-directive")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("COPY")
    {
        "COPY" => Some(None),
        "REPLACE" => Some(Some(replaced_content_type(&headers))),
        _ => None,
    };
    if let (Some(replacement), Some(requested)) = (fast_directive, requested_checksum) {
        let fast = state
            .storage
            .copy_stored_object(
                src_bucket,
                src_key,
                source.version_id.as_deref(),
                &bucket,
                &key,
                replacement.as_deref(),
                requested,
                side_rows.clone(),
            )
            .await
            .map_err(|error| copy_write_error(&bucket, error))?;
        if let Some(result) = fast {
            return copy_response(result, &source);
        }
    }

    let (reader, src_meta) = match source.version_id.as_deref() {
        Some(version_id) => {
            state
                .storage
                .get_object_version(src_bucket, src_key, version_id)
                .await
        }
        None => state.storage.get_object(src_bucket, src_key).await,
    }
    .map_err(|error| object_error(error, src_key, source.version_id.as_deref()))?;

    // Determine content-type based on metadata directive
    let directive = headers
        .get("x-amz-metadata-directive")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("COPY");

    let content_type = match directive {
        "COPY" => src_meta.content_type.clone(),
        "REPLACE" => replaced_content_type(&headers),
        _ => {
            return Err(S3Error::invalid_argument(
                "invalid x-amz-metadata-directive",
            ));
        }
    };

    // Propagate source checksum algorithm so it's recomputed during copy
    let checksum = src_meta.checksum_algorithm.map(|algo| (algo, None));

    // Write destination
    let result = state
        .storage
        .put_object(
            &bucket,
            &key,
            &content_type,
            reader,
            checksum,
            None,
            DeclaredDigests::default(),
            side_rows,
        )
        .await
        .map_err(|error| copy_write_error(&bucket, error))?;

    copy_response(result, &source)
}

/// The tags a copy stores with the destination, per `x-amz-tagging-directive`: `COPY` (the
/// default) keeps the source version's tags, `REPLACE` takes them from `x-amz-tagging`. The
/// source's ACL is never copied.
async fn copy_side_rows(
    state: &AppState,
    headers: &HeaderMap,
    source: &CopySource,
) -> Result<ObjectSideRows, S3Error> {
    let tags = match headers
        .get("x-amz-tagging-directive")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("COPY")
    {
        "COPY" => {
            let source_tags = match source.version_id.as_deref() {
                Some(version_id) => {
                    state
                        .storage
                        .get_object_version_tagging(&source.bucket, &source.key, version_id)
                        .await
                }
                None => {
                    state
                        .storage
                        .get_object_tagging(&source.bucket, &source.key)
                        .await
                }
            }
            .map_err(|error| object_error(error, &source.key, source.version_id.as_deref()))?;
            Some(source_tags)
        }
        "REPLACE" => parse_amz_tagging_header(headers)?,
        _ => {
            return Err(S3Error::invalid_argument("invalid x-amz-tagging-directive"));
        }
    };
    Ok(ObjectSideRows { tags, acl: None })
}

/// The content type a REPLACE copy stores: the request's `content-type`, else the S3 default.
fn replaced_content_type(headers: &HeaderMap) -> String {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// Maps a failed destination write to the S3 error a copy reports.
fn copy_write_error(bucket: &str, error: StorageError) -> S3Error {
    match error {
        StorageError::NotFound(_) => S3Error::no_such_bucket(bucket),
        StorageError::InvalidKey(msg) => S3Error::invalid_argument(&msg),
        _ => S3Error::internal(error),
    }
}

/// The CopyObjectResult response for a copy that wrote `result`.
fn copy_response(result: PutResult, source: &CopySource) -> Result<Response<Body>, S3Error> {
    let xml = to_xml(&CopyObjectResult {
        etag: result.etag,
        last_modified: result.last_modified,
    })
    .map_err(S3Error::internal)?;

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/xml");
    if let Some(vid) = &result.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(version_id) = &source.version_id {
        builder = builder.header("x-amz-copy-source-version-id", version_id.as_str());
    }
    Ok(builder.body(Body::from(xml)).unwrap())
}
