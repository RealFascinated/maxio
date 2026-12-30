use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    response::Response,
};

use super::multipart;
use crate::api::authz::check_bucket_access;
use crate::db::repos::{ConsoleListSort, FOLDER_END, SortOrder};
use crate::error::S3Error;
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::ObjectMeta;
use crate::xml::{
    response::{to_xml, xml_response},
    types::*,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListApiVersion {
    V1,
    V2,
}

struct ListObjectsRequest {
    prefix: String,
    /// `None` = no delimiter; `Some("")` = flat listing (mc); `Some("/")` etc.
    delimiter: Option<String>,
    max_keys: usize,
    start_after: Option<String>,
    marker: Option<String>,
    /// The token as sent, echoed back in the response.
    continuation_token: Option<String>,
    /// The key the continuation token resumes after.
    continuation_start: Option<String>,
}

impl ListObjectsRequest {
    fn from_params(
        params: &HashMap<String, String>,
        version: ListApiVersion,
    ) -> Result<Self, S3Error> {
        let continuation_token = if version == ListApiVersion::V2 {
            params.get("continuation-token").cloned()
        } else {
            None
        };
        let continuation_start = continuation_token
            .as_deref()
            .map(decode_continuation_token)
            .transpose()?;
        Ok(Self {
            prefix: text_param(params, "prefix")?.unwrap_or_default(),
            delimiter: params.get("delimiter").cloned(),
            max_keys: parse_max_keys(params)?,
            start_after: text_param(params, "start-after")?,
            marker: text_param(params, "marker")?,
            continuation_token,
            continuation_start,
        })
    }

    fn effective_start(&self) -> Option<String> {
        self.continuation_start
            .clone()
            .or_else(|| {
                self.marker
                    .as_deref()
                    .map(|marker| self.marker_start(marker))
            })
            .or_else(|| self.start_after.clone())
    }

    /// Where a V1 marker resumes. A marker naming a folder (the NextMarker S3 hands out) resumes after
    /// every key under it, the same position a V2 token carries.
    fn marker_start(&self, marker: &str) -> String {
        if self.is_folder_key(marker) {
            format!("{marker}{FOLDER_END}")
        } else {
            marker.to_string()
        }
    }

    /// The NextMarker a V1 client sees: a folder cursor is shown as the plain folder name.
    fn v1_next_marker(&self, cursor: String) -> String {
        if let Some(folder) = cursor
            .strip_suffix(FOLDER_END)
            .filter(|folder| self.is_folder_key(folder))
        {
            return folder.to_string();
        }
        cursor
    }

    /// True when `key` names a folder under the request prefix: a proper extension of the prefix that
    /// ends with the grouping delimiter. Only meaningful for delimited listings.
    fn is_folder_key(&self, key: &str) -> bool {
        self.grouping_delimiter().is_some_and(|delimiter| {
            key.len() > self.prefix.len()
                && key.starts_with(&self.prefix)
                && key.ends_with(delimiter)
        })
    }

    /// The delimiter that groups keys into common prefixes; `None` for a flat listing.
    fn grouping_delimiter(&self) -> Option<&str> {
        self.delimiter
            .as_deref()
            .filter(|delimiter| !delimiter.is_empty())
    }
}

struct ListObjectsPage {
    contents: Vec<ObjectEntry>,
    common_prefixes: Vec<CommonPrefix>,
    is_truncated: bool,
    next_continuation: Option<String>,
}

pub async fn handle_bucket_get(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Result<Response<Body>, S3Error> {
    tracing::debug!("GET /{} params={:?}", bucket, params);

    if params.contains_key("policy") {
        return super::bucket::get_bucket_policy(state, bucket, principal).await;
    }
    if params.contains_key("policy-status") {
        return super::bucket::get_bucket_policy_status(state, bucket, principal).await;
    }
    if params.contains_key("acl") {
        return super::acl::handle_bucket_get_acl(state, bucket, principal).await;
    }

    if params.contains_key("uploads") {
        return multipart::list_multipart_uploads(
            State(state),
            Path(bucket),
            Query(params),
            Extension(principal),
        )
        .await;
    }

    if params.contains_key("versioning") {
        check_bucket_access(&state, &principal, &bucket, "s3:GetBucketVersioning").await?;
        return super::bucket::get_bucket_versioning(state, bucket).await;
    }

    if params.contains_key("cors") {
        check_bucket_access(&state, &principal, &bucket, "s3:GetBucketCors").await?;
        return super::bucket::get_bucket_cors(state, bucket).await;
    }

    if params.contains_key("lifecycle") {
        check_bucket_access(&state, &principal, &bucket, "s3:GetLifecycleConfiguration").await?;
        return super::bucket::get_bucket_lifecycle(state, bucket).await;
    }

    if params.contains_key("versions") {
        check_bucket_access(&state, &principal, &bucket, "s3:ListBucketVersions").await?;
        return list_object_versions(state, bucket, params).await;
    }

    if params.contains_key("location") {
        check_bucket_access(&state, &principal, &bucket, "s3:GetBucketLocation").await?;
        super::bucket::require_bucket(&state, &bucket).await?;
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <LocationConstraint></LocationConstraint>";
        return Ok(xml_response(xml));
    }

    if params.get("list-type").map(|v| v.as_str()) == Some("2") {
        list_objects(state, bucket, params, principal, ListApiVersion::V2).await
    } else {
        list_objects(state, bucket, params, principal, ListApiVersion::V1).await
    }
}

/// Reads a text parameter that is compared against stored keys. Postgres cannot hold a NUL byte, so
/// one is rejected here rather than failing inside the query.
fn text_param(params: &HashMap<String, String>, name: &str) -> Result<Option<String>, S3Error> {
    match params.get(name) {
        Some(value) if value.contains('\0') => Err(S3Error::invalid_argument(&format!(
            "{name} must not contain NUL characters"
        ))),
        value => Ok(value.cloned()),
    }
}

/// Decodes a V2 continuation token (base64 of the key it resumes after). A token that is not
/// base64, not UTF-8, or holds a NUL byte is rejected rather than ignored.
fn decode_continuation_token(token: &str) -> Result<String, S3Error> {
    use base64::Engine;
    let invalid = || S3Error::invalid_argument("Invalid continuation token");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(token)
        .map_err(|_| invalid())?;
    let key = String::from_utf8(bytes).map_err(|_| invalid())?;
    if key.contains('\0') {
        return Err(invalid());
    }
    Ok(key)
}

fn parse_max_keys(params: &HashMap<String, String>) -> Result<usize, S3Error> {
    match params.get("max-keys") {
        None => Ok(1000),
        Some(raw) => {
            let n: i64 = raw
                .parse()
                .map_err(|_| S3Error::invalid_argument("Invalid value for max-keys"))?;
            if n < 0 {
                return Err(S3Error::invalid_argument("Invalid value for max-keys"));
            }
            Ok((n as usize).min(1000))
        }
    }
}

async fn list_objects(
    state: AppState,
    bucket: String,
    params: HashMap<String, String>,
    principal: Principal,
    version: ListApiVersion,
) -> Result<Response<Body>, S3Error> {
    check_bucket_access(&state, &principal, &bucket, "s3:ListBucket").await?;
    let req = ListObjectsRequest::from_params(&params, version)?;
    let page = list_objects_core(&state, &bucket, &req).await?;
    let xml = match version {
        ListApiVersion::V1 => {
            to_xml(&list_page_to_xml_v1(&bucket, &req, page)).map_err(S3Error::internal)?
        }
        ListApiVersion::V2 => {
            to_xml(&list_page_to_xml_v2(&bucket, &req, page)).map_err(S3Error::internal)?
        }
    };
    Ok(xml_response(xml))
}

async fn list_objects_core(
    state: &AppState,
    bucket: &str,
    req: &ListObjectsRequest,
) -> Result<ListObjectsPage, S3Error> {
    let start = req.effective_start();
    if let Some(delimiter) = req.grouping_delimiter() {
        let page = state
            .storage
            .list_objects_delimited_page(
                bucket,
                &req.prefix,
                delimiter,
                start.as_deref(),
                req.max_keys,
                None,
                ConsoleListSort::Name,
                SortOrder::Asc,
            )
            .await
            .map_err(S3Error::internal)?;
        Ok(ListObjectsPage {
            contents: page.files.iter().map(object_entry).collect(),
            common_prefixes: page
                .prefixes
                .into_iter()
                .map(|prefix| CommonPrefix { prefix })
                .collect(),
            is_truncated: page.next_continuation.is_some(),
            next_continuation: page.next_continuation,
        })
    } else {
        let page = state
            .storage
            .list_objects_page(bucket, &req.prefix, start.as_deref(), req.max_keys, None)
            .await
            .map_err(S3Error::internal)?;
        Ok(ListObjectsPage {
            contents: page.objects.iter().map(object_entry).collect(),
            common_prefixes: vec![],
            is_truncated: page.is_truncated,
            next_continuation: page.next_continuation,
        })
    }
}

fn object_entry(obj: &ObjectMeta) -> ObjectEntry {
    ObjectEntry {
        key: obj.key.clone(),
        last_modified: obj.last_modified.clone(),
        etag: obj.etag.clone(),
        size: obj.size,
        storage_class: "STANDARD".to_string(),
    }
}

fn list_page_to_xml_v2(
    bucket: &str,
    req: &ListObjectsRequest,
    page: ListObjectsPage,
) -> ListBucketResult {
    let ListObjectsPage {
        contents,
        common_prefixes,
        is_truncated,
        next_continuation,
    } = page;

    let next_token = next_continuation.map(|key| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(key)
    });

    let delimiter = req.grouping_delimiter().map(str::to_string);

    ListBucketResult {
        name: bucket.to_string(),
        prefix: req.prefix.clone(),
        key_count: contents.len() as i32 + common_prefixes.len() as i32,
        max_keys: req.max_keys as i32,
        is_truncated,
        contents,
        common_prefixes,
        continuation_token: req.continuation_token.clone(),
        next_continuation_token: next_token,
        delimiter,
        start_after: req.start_after.clone(),
    }
}

fn list_page_to_xml_v1(
    bucket: &str,
    req: &ListObjectsRequest,
    page: ListObjectsPage,
) -> ListBucketResultV1 {
    let ListObjectsPage {
        contents,
        common_prefixes,
        is_truncated,
        next_continuation,
    } = page;

    let delimiter = req.grouping_delimiter().map(str::to_string);

    ListBucketResultV1 {
        name: bucket.to_string(),
        prefix: req.prefix.clone(),
        marker: req.marker.clone().unwrap_or_default(),
        next_marker: next_continuation.map(|cursor| req.v1_next_marker(cursor)),
        max_keys: req.max_keys as i32,
        is_truncated,
        contents,
        common_prefixes,
        delimiter,
    }
}

async fn list_object_versions(
    state: AppState,
    bucket: String,
    params: HashMap<String, String>,
) -> Result<Response<Body>, S3Error> {
    let prefix = text_param(&params, "prefix")?.unwrap_or_default();
    let max_keys = parse_max_keys(&params)?;
    let key_marker = text_param(&params, "key-marker")?;
    let version_id_marker = text_param(&params, "version-id-marker")?;

    let page = state
        .storage
        .list_object_versions_page(
            &bucket,
            &prefix,
            key_marker.as_deref(),
            version_id_marker.as_deref(),
            max_keys,
        )
        .await
        .map_err(|e| S3Error::internal(e))?;

    let mut versions = Vec::new();
    let mut delete_markers = Vec::new();

    for listed in &page.items {
        let v = &listed.meta;
        let vid = v.version_id.as_deref().unwrap_or("null");
        let is_latest = listed.is_latest;
        if v.is_delete_marker {
            delete_markers.push(DeleteMarkerEntry {
                key: v.key.clone(),
                version_id: vid.to_string(),
                is_latest,
                last_modified: v.last_modified.clone(),
            });
        } else {
            versions.push(VersionEntry {
                key: v.key.clone(),
                version_id: vid.to_string(),
                is_latest,
                last_modified: v.last_modified.clone(),
                etag: v.etag.clone(),
                size: v.size,
                storage_class: "STANDARD".to_string(),
            });
        }
    }

    let result = ListVersionsResult {
        name: bucket,
        prefix,
        key_marker: key_marker.unwrap_or_default(),
        version_id_marker: version_id_marker.unwrap_or_default(),
        max_keys: max_keys as i32,
        is_truncated: page.is_truncated,
        next_key_marker: page.next_key_marker,
        next_version_id_marker: page.next_version_id_marker,
        versions,
        delete_markers,
    };

    let xml = to_xml(&result).map_err(|e| S3Error::internal(e))?;
    Ok(xml_response(xml))
}
