use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use std::collections::HashMap;

use crate::api::authz::{check_object_access, check_objects_access, get_principal};
use crate::api::multipart;
use crate::error::S3Error;
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::StorageError;
use crate::xml::{
    response::xml_response,
    types::{DeleteChild, DeleteRequest},
};

use super::tagging::delete_object_tagging;

pub async fn delete_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Result<Response<Body>, S3Error> {
    if params.contains_key("tagging") {
        return delete_object_tagging(State(state), Path((bucket, key)), Extension(principal))
            .await;
    }

    if params.contains_key("uploadId") {
        return multipart::abort_multipart_upload(
            State(state),
            Path((bucket, key)),
            Query(params),
            Extension(principal),
        )
        .await;
    }

    check_object_access(&state, &principal, &bucket, &key, "s3:DeleteObject").await?;

    // Permanent version deletion
    if let Some(version_id) = params.get("versionId") {
        let deleted = state
            .storage
            .delete_object_version(&bucket, &key, version_id)
            .await
            .map_err(|e| match e {
                StorageError::NotFound(ref msg) if msg == &bucket => {
                    S3Error::no_such_bucket(&bucket)
                }
                StorageError::VersionNotFound(_) => S3Error::no_such_version(version_id),
                _ => S3Error::internal(e),
            })?;

        let mut builder = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("x-amz-version-id", version_id.as_str());
        if deleted.is_delete_marker {
            builder = builder.header("x-amz-delete-marker", "true");
        }
        return Ok(builder.body(Body::empty()).unwrap());
    }

    let result = state
        .storage
        .delete_object(&bucket, &key)
        .await
        .map_err(|e| match e {
            StorageError::NotFound(ref msg) if msg == &bucket => S3Error::no_such_bucket(&bucket),
            _ => S3Error::internal(e),
        })?;

    let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
    if let Some(vid) = &result.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if result.is_delete_marker {
        builder = builder.header("x-amz-delete-marker", "true");
    }
    Ok(builder.body(Body::empty()).unwrap())
}

const DELETE_BODY_MAX: usize = 1024 * 1024;

/// Parsed DeleteObjects body: the non-empty object entries in request order, and whether the
/// caller asked for `<Quiet>true</Quiet>` (report only failures).
pub struct DeleteObjectsBody {
    pub objects: Vec<crate::storage::BatchDeleteObject>,
    pub quiet: bool,
}

pub fn parse_delete_objects_xml(bytes: &[u8]) -> Result<DeleteObjectsBody, S3Error> {
    let body_str = String::from_utf8_lossy(bytes);
    let request: DeleteRequest =
        quick_xml::de::from_str(&body_str).map_err(|_| S3Error::malformed_xml())?;
    let mut quiet = false;
    let mut objects = Vec::new();
    for child in request.children {
        match child {
            DeleteChild::Object(entry) if !entry.key.is_empty() => {
                objects.push(crate::storage::BatchDeleteObject {
                    key: entry.key,
                    version_id: entry.version_id.filter(|version_id| !version_id.is_empty()),
                });
            }
            DeleteChild::Quiet(is_quiet) => quiet = is_quiet,
            DeleteChild::Object(_) | DeleteChild::Other => {}
        }
    }

    if objects.is_empty() {
        return Err(S3Error::malformed_xml());
    }

    Ok(DeleteObjectsBody { objects, quiet })
}

/// Handle POST /{bucket}?delete — multi-object delete (DeleteObjects API).
pub async fn delete_objects(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    req: axum::extract::Request,
) -> Result<Response<Body>, S3Error> {
    if !params.contains_key("delete") {
        return Err(S3Error::invalid_argument(
            "DELETE query string parameter is required",
        ));
    }

    let principal = get_principal(req.extensions());
    let body = req.into_body();
    multipart::ensure_bucket_exists(&state, &bucket).await?;

    let bytes = axum::body::to_bytes(body, DELETE_BODY_MAX)
        .await
        .map_err(|e| S3Error::internal(e))?;
    let DeleteObjectsBody { objects, quiet } = parse_delete_objects_xml(&bytes)?;

    let keys: Vec<&str> = objects.iter().map(|object| object.key.as_str()).collect();
    let is_allowed =
        check_objects_access(&state, &principal, &bucket, &keys, "s3:DeleteObject").await?;

    let allowed_objects: Vec<crate::storage::BatchDeleteObject> = objects
        .iter()
        .zip(&is_allowed)
        .filter(|(_, allowed)| **allowed)
        .map(|(object, _)| object.clone())
        .collect();
    let mut batch_results = state
        .storage
        .delete_objects_batch(&bucket, &allowed_objects)
        .await
        .map_err(|e| S3Error::internal(e))?
        .into_iter();

    let access_denied = S3Error::access_denied("Access Denied");
    let mut entries_xml = String::new();
    for (object, allowed) in objects.iter().zip(is_allowed) {
        if !allowed {
            let version_xml = object
                .version_id
                .as_ref()
                .map(|vid| format!("<VersionId>{}</VersionId>", quick_xml::escape::escape(vid)))
                .unwrap_or_default();
            entries_xml.push_str(&format!(
                "<Error><Key>{}</Key>{}<Code>{}</Code><Message>{}</Message></Error>",
                quick_xml::escape::escape(&object.key),
                version_xml,
                access_denied.code.as_str(),
                quick_xml::escape::escape(&access_denied.message)
            ));
            continue;
        }

        // The batch returns one result per allowed object, in the same order.
        let Some((_, delete_result)) = batch_results.next() else {
            return Err(S3Error::internal(
                "DeleteObjects batch returned fewer results than objects",
            ));
        };
        match delete_result {
            Ok(dr) => {
                if quiet {
                    continue;
                }
                entries_xml.push_str(&format!(
                    "<Deleted><Key>{}</Key>",
                    quick_xml::escape::escape(&object.key)
                ));
                if let Some(vid) = &dr.version_id {
                    entries_xml.push_str(&format!("<VersionId>{}</VersionId>", vid));
                }
                if dr.is_delete_marker {
                    entries_xml.push_str("<DeleteMarker>true</DeleteMarker>");
                    if let Some(vid) = &dr.version_id {
                        entries_xml.push_str(&format!(
                            "<DeleteMarkerVersionId>{}</DeleteMarkerVersionId>",
                            vid
                        ));
                    }
                }
                entries_xml.push_str("</Deleted>");
            }
            Err(e) => {
                entries_xml.push_str(&format!(
                    "<Error><Key>{}</Key><Code>InternalError</Code><Message>{}</Message></Error>",
                    quick_xml::escape::escape(&object.key),
                    quick_xml::escape::escape(&e.to_string())
                ));
            }
        }
    }

    let response_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{}</DeleteResult>",
        entries_xml
    );

    Ok(xml_response(response_xml))
}
