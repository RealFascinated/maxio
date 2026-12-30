use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};

use crate::server::AppState;

use super::access::console_object_check;
use super::error::storage_error_response;
use super::session::ConsoleSession;

/// Rows fetched per storage page while collecting one key's versions.
const VERSIONS_PAGE_SIZE: usize = 1000;

#[derive(serde::Deserialize)]
pub struct ListVersionsParams {
    key: String,
}

pub async fn list_versions(
    State(state): State<AppState>,
    Extension(session): Extension<ConsoleSession>,
    Path(bucket): Path<String>,
    Query(params): Query<ListVersionsParams>,
) -> impl IntoResponse {
    if let Err(resp) = console_object_check(
        &state,
        &session,
        &bucket,
        &params.key,
        "s3:GetObjectVersion",
    )
    .await
    {
        return resp.into_response();
    }

    // Paged so every entry of the key is read, and `isLatest` comes from the row: a flag computed
    // from one page would be wrong for a key whose entries span pages.
    let mut versions: Vec<serde_json::Value> = Vec::new();
    let mut key_marker: Option<String> = None;
    let mut version_id_marker: Option<String> = None;
    loop {
        let page = match state
            .storage
            .list_object_versions_page(
                &bucket,
                &params.key,
                key_marker.as_deref(),
                version_id_marker.as_deref(),
                VERSIONS_PAGE_SIZE,
            )
            .await
        {
            Ok(page) => page,
            Err(e) => return storage_error_response(e),
        };

        // The key itself sorts before every longer key that starts with it, so its entries end at
        // the first other key.
        let reached_other_key = page
            .items
            .last()
            .is_some_and(|listed| listed.meta.key != params.key);
        versions.extend(
            page.items
                .into_iter()
                .filter(|listed| listed.meta.key == params.key)
                .map(|listed| {
                    let meta = listed.meta;
                    serde_json::json!({
                        "versionId": meta.version_id.as_deref().unwrap_or("null"),
                        "isLatest": listed.is_latest,
                        "lastModified": meta.last_modified,
                        "size": meta.size,
                        "etag": meta.etag,
                        "isDeleteMarker": meta.is_delete_marker,
                    })
                }),
        );

        if reached_other_key || !page.is_truncated {
            break;
        }
        key_marker = page.next_key_marker;
        version_id_marker = page.next_version_id_marker;
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({"versions": versions})),
    )
        .into_response()
}
