use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};

use crate::api::authz::check_object_access;
use crate::api::body::stream_body;
use crate::api::{acl, multipart};
use crate::error::S3Error;
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::{ByteStream, ObjectMeta};

use super::conditions::{
    ConditionalResult, check_conditions, has_conditional_headers, not_modified_response,
    parse_range, to_http_date,
};
use super::object_error;
use super::tagging::get_object_tagging;
use crate::storage::checksum::add_checksum_header_from_meta;

/// Resolves a 1-based multipart `partNumber` to its (offset, length, total parts) within the object.
fn part_range(meta: &ObjectMeta, part_number: u32) -> Result<(u64, u64, usize), S3Error> {
    let part_sizes = meta
        .part_sizes
        .as_ref()
        .ok_or_else(|| S3Error::invalid_argument("object is not a multipart upload"))?;
    let idx = (part_number as usize)
        .checked_sub(1)
        .ok_or_else(|| S3Error::invalid_argument("partNumber must be >= 1"))?;
    if idx >= part_sizes.len() {
        return Err(S3Error::invalid_argument("partNumber exceeds total parts"));
    }
    let offset: u64 = part_sizes[..idx].iter().sum();
    let length = part_sizes[idx];
    Ok((offset, length, part_sizes.len()))
}

/// Headers shared by full-object GET and HEAD responses; the caller attaches the body.
fn object_headers(meta: &ObjectMeta) -> axum::http::response::Builder {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", &meta.content_type)
        .header("Content-Length", meta.size.to_string())
        .header("Accept-Ranges", "bytes")
        .header("ETag", &meta.etag)
        .header("Last-Modified", to_http_date(&meta.last_modified));
    if let Some(vid) = &meta.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    add_checksum_header_from_meta(builder, meta)
}

/// Fetches metadata for the requested version, or the current object when no `versionId` is given.
pub(super) async fn head_requested_object(
    state: &AppState,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
) -> Result<ObjectMeta, S3Error> {
    match version_id {
        Some(version_id) => state
            .storage
            .head_object_version(bucket, key, version_id)
            .await
            .map_err(|error| object_error(error, key, Some(version_id))),
        None => state
            .storage
            .head_object(bucket, key)
            .await
            .map_err(|error| object_error(error, key, None)),
    }
}

/// Opens `length` bytes at `offset` of the requested version, or of the current object when no `versionId` is given.
pub(super) async fn open_requested_range(
    state: &AppState,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
    meta: &ObjectMeta,
    offset: u64,
    length: u64,
) -> Result<ByteStream, S3Error> {
    match version_id {
        Some(version_id) => state
            .storage
            .open_version_range(bucket, key, meta, offset, length)
            .await
            .map_err(|error| object_error(error, key, Some(version_id))),
        None => state
            .storage
            .open_range(bucket, key, meta, offset, length)
            .await
            .map_err(|error| object_error(error, key, None)),
    }
}

pub async fn get_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
) -> Result<Response<Body>, S3Error> {
    if params.contains_key("acl") {
        return acl::handle_object_get_acl(state, bucket, key, principal).await;
    }
    if params.contains_key("tagging") {
        return get_object_tagging(State(state), Path((bucket, key)), Extension(principal)).await;
    }

    if params.contains_key("uploadId") {
        return multipart::list_parts(
            State(state),
            Path((bucket, key)),
            Query(params),
            Extension(principal),
        )
        .await;
    }

    check_object_access(&state, &principal, &bucket, &key, "s3:GetObject").await?;

    let version_id = params.get("versionId").map(String::as_str);

    if let Some(part_num_str) = params.get("partNumber") {
        let part_num: u32 = part_num_str
            .parse()
            .map_err(|_| S3Error::invalid_argument("invalid partNumber"))?;
        let meta = head_requested_object(&state, &bucket, &key, version_id).await?;
        if let Some(result) = check_conditions(&headers, &meta) {
            return match result {
                ConditionalResult::NotModified => Ok(not_modified_response(&meta)),
                ConditionalResult::PreconditionFailed => Err(S3Error::precondition_failed()),
            };
        }
        let (offset, length, total_parts) = part_range(&meta, part_num)?;

        let reader =
            open_requested_range(&state, &bucket, &key, version_id, &meta, offset, length).await?;

        let body = stream_body(reader, length);
        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header("Content-Type", &meta.content_type)
            .header("Content-Length", length.to_string())
            .header(
                "Content-Range",
                format!("bytes {}-{}/{}", offset, offset + length - 1, meta.size),
            )
            .header("ETag", &meta.etag)
            .header("Last-Modified", to_http_date(&meta.last_modified))
            .header("x-amz-mp-parts-count", total_parts.to_string());
        if let Some(vid) = &meta.version_id {
            builder = builder.header("x-amz-version-id", vid.as_str());
        }
        return Ok(builder.body(body).unwrap());
    }

    let range_header = headers.get("range").and_then(|v| v.to_str().ok());

    if let Some(range_str) = range_header {
        let meta = head_requested_object(&state, &bucket, &key, version_id).await?;

        // Evaluate conditional headers before streaming any bytes
        if let Some(result) = check_conditions(&headers, &meta) {
            return match result {
                ConditionalResult::NotModified => Ok(not_modified_response(&meta)),
                ConditionalResult::PreconditionFailed => Err(S3Error::precondition_failed()),
            };
        }

        match parse_range(range_str, meta.size) {
            Ok(Some((start, end))) => {
                let length = end - start + 1;
                let reader =
                    open_requested_range(&state, &bucket, &key, version_id, &meta, start, length)
                        .await?;

                let body = stream_body(reader, length);

                let mut builder = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header("Content-Type", &meta.content_type)
                    .header("Content-Length", length.to_string())
                    .header(
                        "Content-Range",
                        format!("bytes {}-{}/{}", start, end, meta.size),
                    )
                    .header("Accept-Ranges", "bytes")
                    .header("ETag", &meta.etag)
                    .header("Last-Modified", to_http_date(&meta.last_modified));
                if let Some(vid) = &meta.version_id {
                    builder = builder.header("x-amz-version-id", vid.as_str());
                }
                return Ok(builder.body(body).unwrap());
            }
            Ok(None) => {
                // Unparseable or multi-range — fall through to full 200
            }
            Err(()) => {
                return Err(S3Error::invalid_range());
            }
        }
    }

    // Decide 304/412 from metadata alone, so they never open (or cache-fill from) the payload.
    if has_conditional_headers(&headers) {
        let meta = head_requested_object(&state, &bucket, &key, version_id).await?;
        if let Some(result) = check_conditions(&headers, &meta) {
            return match result {
                ConditionalResult::NotModified => Ok(not_modified_response(&meta)),
                ConditionalResult::PreconditionFailed => Err(S3Error::precondition_failed()),
            };
        }
    }

    let (reader, meta) = if let Some(version_id) = params.get("versionId") {
        state
            .storage
            .get_object_version(&bucket, &key, version_id)
            .await
            .map_err(|error| object_error(error, &key, Some(version_id)))?
    } else {
        state
            .storage
            .get_object(&bucket, &key)
            .await
            .map_err(|error| object_error(error, &key, None))?
    };

    // Evaluate conditional headers before opening the stream
    if let Some(result) = check_conditions(&headers, &meta) {
        return match result {
            ConditionalResult::NotModified => Ok(not_modified_response(&meta)),
            ConditionalResult::PreconditionFailed => Err(S3Error::precondition_failed()),
        };
    }

    let body = stream_body(reader, meta.size);

    Ok(object_headers(&meta).body(body).unwrap())
}

pub async fn head_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
) -> Result<Response<Body>, S3Error> {
    if params.contains_key("acl") {
        return acl::handle_object_get_acl(state, bucket, key, principal).await;
    }
    if params.contains_key("tagging") {
        return get_object_tagging(State(state), Path((bucket, key)), Extension(principal)).await;
    }

    check_object_access(&state, &principal, &bucket, &key, "s3:GetObject").await?;
    let meta = if let Some(version_id) = params.get("versionId") {
        state
            .storage
            .head_object_version(&bucket, &key, version_id)
            .await
            .map_err(|error| object_error(error, &key, Some(version_id)))?
    } else {
        state
            .storage
            .head_object(&bucket, &key)
            .await
            .map_err(|error| object_error(error, &key, None))?
    };

    if let Some(result) = check_conditions(&headers, &meta) {
        return match result {
            ConditionalResult::NotModified => Ok(not_modified_response(&meta)),
            ConditionalResult::PreconditionFailed => Err(S3Error::precondition_failed()),
        };
    }

    if let Some(part_num_str) = params.get("partNumber") {
        let part_num: u32 = part_num_str
            .parse()
            .map_err(|_| S3Error::invalid_argument("invalid partNumber"))?;
        let (offset, length, total_parts) = part_range(&meta, part_num)?;

        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header("Content-Type", &meta.content_type)
            .header("Content-Length", length.to_string())
            .header(
                "Content-Range",
                format!("bytes {}-{}/{}", offset, offset + length - 1, meta.size),
            )
            .header("ETag", &meta.etag)
            .header("Last-Modified", to_http_date(&meta.last_modified))
            .header("x-amz-mp-parts-count", total_parts.to_string());
        if let Some(vid) = &meta.version_id {
            builder = builder.header("x-amz-version-id", vid.as_str());
        }
        return Ok(builder.body(Body::empty()).unwrap());
    }

    Ok(object_headers(&meta).body(Body::empty()).unwrap())
}
