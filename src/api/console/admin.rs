use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::server::AppState;

use super::admin_views;
use super::error::error_response;

/// A store failure as the admin API's 400 response, with the store's message as the error.
fn bad_request(error: String) -> Response {
    error_response(StatusCode::BAD_REQUEST, error)
}

/// Success is `{"ok": true}`; a store failure is the 400 response from `bad_request`.
fn ok_or_bad_request(result: Result<(), String>) -> Response {
    match result {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(error) => bad_request(error),
    }
}

pub async fn list_users_api(State(state): State<AppState>) -> impl IntoResponse {
    match state.user_store.list_users().await {
        Ok(users) => {
            let users: Vec<_> = users.iter().map(admin_views::user_json).collect();
            (StatusCode::OK, Json(serde_json::json!({ "users": users }))).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn create_user_key_api(
    State(state): State<AppState>,
    Path(username): Path<String>,
) -> impl IntoResponse {
    match state.user_store.create_access_key(&username).await {
        Ok(key) => (
            StatusCode::OK,
            Json(admin_views::create_access_key_json(&key)),
        )
            .into_response(),
        Err(e) => bad_request(e),
    }
}

pub async fn delete_user_key_api(
    State(state): State<AppState>,
    Path((username, access_key_id)): Path<(String, String)>,
) -> impl IntoResponse {
    ok_or_bad_request(
        state
            .user_store
            .delete_access_key(&username, &access_key_id)
            .await,
    )
}

#[derive(serde::Deserialize)]
pub struct PutUserPolicyRequest {
    document: String,
}

pub async fn put_user_policy_api(
    State(state): State<AppState>,
    Path((username, policy_name)): Path<(String, String)>,
    Json(body): Json<PutUserPolicyRequest>,
) -> impl IntoResponse {
    let doc = match crate::iam::policy::parse_writable_policy(&body.document) {
        Ok(d) => d,
        Err(e) => {
            return bad_request(e);
        }
    };
    ok_or_bad_request(
        state
            .user_store
            .put_user_policy(&username, &policy_name, doc)
            .await,
    )
}

pub async fn get_user_policy_api(
    State(state): State<AppState>,
    Path((username, policy_name)): Path<(String, String)>,
) -> impl IntoResponse {
    let user = match state.user_store.get_user(&username).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "User not found");
        }
        Err(e) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    };
    let policy = user
        .inline_policies
        .iter()
        .find(|p| p.policy_name == policy_name);
    match policy {
        Some(p) => (
            StatusCode::OK,
            Json(admin_views::inline_policy_json(
                &p.policy_name,
                &serde_json::to_value(&p.document).unwrap_or_default(),
            )),
        )
            .into_response(),
        None => error_response(StatusCode::NOT_FOUND, "Policy not found"),
    }
}

pub async fn delete_user_policy_api(
    State(state): State<AppState>,
    Path((username, policy_name)): Path<(String, String)>,
) -> impl IntoResponse {
    ok_or_bad_request(
        state
            .user_store
            .delete_user_policy(&username, &policy_name)
            .await,
    )
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachPolicyRequest {
    policy_arn: String,
}

pub async fn attach_user_policy_api(
    State(state): State<AppState>,
    Path(username): Path<String>,
    Json(body): Json<AttachPolicyRequest>,
) -> impl IntoResponse {
    ok_or_bad_request(
        state
            .user_store
            .attach_user_policy(&username, &body.policy_arn)
            .await,
    )
}

pub async fn detach_user_policy_api(
    State(state): State<AppState>,
    Path(username): Path<String>,
    Json(body): Json<AttachPolicyRequest>,
) -> impl IntoResponse {
    ok_or_bad_request(
        state
            .user_store
            .detach_user_policy(&username, &body.policy_arn)
            .await,
    )
}

pub async fn list_policies_api(State(state): State<AppState>) -> impl IntoResponse {
    match state.user_store.list_managed_policies().await {
        Ok(policies) => {
            let policies: Vec<_> = policies
                .iter()
                .map(admin_views::policy_summary_json)
                .collect();
            (
                StatusCode::OK,
                Json(serde_json::json!({ "policies": policies })),
            )
                .into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
pub struct CreatePolicyApiRequest {
    name: String,
    document: String,
}

pub async fn create_policy_api(
    State(state): State<AppState>,
    Json(body): Json<CreatePolicyApiRequest>,
) -> impl IntoResponse {
    let doc = match crate::iam::policy::parse_writable_policy(&body.document) {
        Ok(d) => d,
        Err(e) => {
            return bad_request(e);
        }
    };
    match state
        .user_store
        .create_managed_policy(&body.name, doc)
        .await
    {
        Ok(policy) => (
            StatusCode::OK,
            Json(admin_views::create_policy_json(&policy)),
        )
            .into_response(),
        Err(e) => bad_request(e),
    }
}

pub async fn get_policy_api(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    match state.user_store.get_managed_policy(&name).await {
        Ok(Some(p)) => (StatusCode::OK, Json(admin_views::policy_detail_json(&p))).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "Policy not found"),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn delete_policy_api(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    ok_or_bad_request(state.user_store.delete_managed_policy(&name).await)
}

#[derive(serde::Deserialize)]
pub struct CreateUserApiRequest {
    username: String,
}

pub async fn create_user_api(
    State(state): State<AppState>,
    Json(body): Json<CreateUserApiRequest>,
) -> impl IntoResponse {
    match state.user_store.create_user(&body.username).await {
        Ok(user) => {
            let key = state
                .user_store
                .create_access_key(&user.username)
                .await
                .ok();
            (
                StatusCode::OK,
                Json(admin_views::create_user_json(&user, key.as_ref())),
            )
                .into_response()
        }
        Err(e) => bad_request(e),
    }
}

pub async fn delete_user_api(
    State(state): State<AppState>,
    Path(username): Path<String>,
) -> impl IntoResponse {
    ok_or_bad_request(state.user_store.delete_user(&username).await)
}
