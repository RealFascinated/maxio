use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};

use super::copy::{copy_object, upload_part_copy};
use super::tagging::{parse_amz_tagging_header, put_object_tagging};
use crate::api::authz::check_object_access;
use crate::api::{acl, multipart};
use crate::error::S3Error;
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::checksum::{
    DeclaredDigests, decode_request_body, extract_upload_checksum, is_malformed_body,
    is_truncated_body,
};
use crate::storage::{ObjectSideRows, StorageError};

/// Reads the tags and canned ACL a write asks for. A malformed header fails here, before anything
/// is stored, so the caller can persist the result with the object's row or the upload's row.
pub async fn side_rows_from_headers(
    state: &AppState,
    bucket: &str,
    headers: &HeaderMap,
    principal: &Principal,
) -> Result<ObjectSideRows, S3Error> {
    let has_acl_header = headers.contains_key("x-amz-acl")
        || headers
            .keys()
            .any(|k| k.as_str().starts_with("x-amz-grant-"));
    Ok(ObjectSideRows {
        tags: parse_amz_tagging_header(headers)?,
        acl: if has_acl_header {
            acl::put_object_acl_from_headers(
                state,
                bucket,
                headers,
                &principal.canonical_id,
                &principal.display_name,
            )
            .await?
        } else {
            None
        },
    })
}

pub async fn put_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<Response<Body>, S3Error> {
    let headers = req.headers().clone();
    let body = req.into_body();
    if params.contains_key("acl") {
        return acl::handle_object_put_acl(state, bucket, key, headers, body, principal).await;
    }
    if params.contains_key("uploadId") && headers.contains_key("x-amz-copy-source") {
        return upload_part_copy(
            State(state),
            Path((bucket, key)),
            Query(params),
            Extension(principal),
            headers,
        )
        .await;
    }

    if headers.contains_key("x-amz-copy-source") {
        return copy_object(
            State(state),
            Path((bucket, key)),
            Extension(principal),
            headers,
        )
        .await;
    }

    if params.contains_key("tagging") {
        return put_object_tagging(
            State(state),
            Path((bucket, key)),
            Extension(principal),
            body,
        )
        .await;
    }

    if params.contains_key("uploadId") {
        return multipart::upload_part(
            State(state),
            Path((bucket, key)),
            Query(params),
            Extension(principal),
            headers,
            body,
        )
        .await;
    }

    check_object_access(&state, &principal, &bucket, &key, "s3:PutObject").await?;

    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");

    let decoded = decode_request_body(&headers, body);

    let declared = DeclaredDigests::from_request(&headers, &decoded);

    let checksum = extract_upload_checksum(&headers);
    let side_rows = side_rows_from_headers(&state, &bucket, &headers, &principal).await?;

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok());

    let result = state
        .storage
        .put_object(
            &bucket,
            &key,
            content_type,
            decoded.reader,
            checksum,
            content_length,
            declared,
            side_rows,
        )
        .await
        .map_err(|e| match e {
            StorageError::NotFound(_) => S3Error::no_such_bucket(&bucket),
            StorageError::InvalidKey(msg) => S3Error::invalid_argument(&msg),
            StorageError::ChecksumMismatch(_) => S3Error::bad_checksum("x-amz-checksum"),
            StorageError::DigestMismatch(_) => S3Error::bad_digest(),
            StorageError::Io(error) if is_truncated_body(&error) => S3Error::incomplete_body(),
            StorageError::Io(error) if is_malformed_body(&error) => {
                S3Error::invalid_request("The aws-chunked request body is malformed.")
            }
            _ => S3Error::internal(e),
        })?;

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("ETag", &result.etag)
        .header("Content-Length", result.size.to_string());
    if let Some(vid) = &result.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let (Some(algo), Some(val)) = (&result.checksum_algorithm, &result.checksum_value) {
        builder = builder.header(algo.header_name(), val.as_str());
    }
    Ok(builder.body(Body::empty()).unwrap())
}
