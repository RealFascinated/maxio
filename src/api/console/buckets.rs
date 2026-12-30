use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
};

use crate::db::repos::BucketAuthSnapshot;
use crate::server::AppState;

use super::access::{
    console_bucket_check, console_check, console_listed_bucket_can,
    console_listed_bucket_can_manage_settings,
};
use super::error::error_response;
use super::session::ConsoleSession;

pub async fn list_buckets(
    State(state): State<AppState>,
    Extension(session): Extension<ConsoleSession>,
) -> impl IntoResponse {
    match state.storage.list_buckets().await {
        Ok(buckets) => {
            let buckets = match crate::iam::authz::filter_buckets_by_access(
                &state,
                &session.principal(),
                buckets,
            )
            .await
            {
                Ok(buckets) => buckets,
                Err(e) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, e);
                }
            };
            let mut list = Vec::with_capacity(buckets.len());
            for b in buckets {
                let public_read = crate::iam::policy::policy_has_public_read(b.policy.as_deref());
                let auth = BucketAuthSnapshot {
                    policy: b.policy,
                    acl: b.acl,
                    owner_id: b.owner_id,
                    owner_display_name: b.owner_display_name,
                };
                let can_delete =
                    console_listed_bucket_can(&state, &session, &b.name, &auth, "s3:DeleteBucket")
                        .await;
                let can_manage_settings =
                    console_listed_bucket_can_manage_settings(&state, &session, &b.name, &auth)
                        .await;
                let stat = state.stats.get(&b.name);
                list.push(serde_json::json!({
                    "name": b.name,
                    "createdAt": b.created_at,
                    "versioning": b.versioning,
                    "publicRead": public_read,
                    "objectCount": stat.as_ref().map(|s| s.object_count),
                    "sizeBytes": stat.as_ref().map(|s| s.size_bytes),
                    "storedBytes": stat.as_ref().map(|s| s.stored_bytes),
                    "canDelete": can_delete,
                    "canManageSettings": can_manage_settings,
                }));
            }
            (StatusCode::OK, Json(serde_json::json!({ "buckets": list }))).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
pub struct CreateBucketRequest {
    name: String,
}

pub async fn create_bucket(
    State(state): State<AppState>,
    Extension(session): Extension<ConsoleSession>,
    Json(body): Json<CreateBucketRequest>,
) -> impl IntoResponse {
    if let Err(deny) = console_check(
        &state,
        &session,
        "s3:CreateBucket",
        &crate::iam::authz::bucket_arn(&body.name),
    )
    .await
    {
        return deny.into_response();
    }

    if crate::storage::validate_bucket_name(&body.name).is_err() {
        return error_response(StatusCode::BAD_REQUEST, "Invalid bucket name");
    }
    let meta = crate::storage::BucketMeta::new_for_owner(
        body.name.clone(),
        session.user_id.clone(),
        session.username.clone(),
    );

    match state.storage.create_bucket(&meta).await {
        Ok(true) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Ok(false) => error_response(StatusCode::CONFLICT, "Bucket already exists"),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn delete_bucket_api(
    State(state): State<AppState>,
    Extension(session): Extension<ConsoleSession>,
    Path(bucket): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = console_bucket_check(&state, &session, &bucket, "s3:DeleteBucket").await {
        return resp.into_response();
    }

    match state.storage.delete_bucket(&bucket).await {
        Ok(true) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Ok(false) => error_response(StatusCode::NOT_FOUND, "Bucket not found"),
        Err(crate::storage::StorageError::BucketNotEmpty) => error_response(
            StatusCode::CONFLICT,
            "Bucket is not empty: delete its objects and old versions first",
        ),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
