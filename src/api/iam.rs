use std::collections::HashMap;

use axum::{body::Body, extract::State, http::StatusCode, response::Response};

use crate::error::S3Error;
use crate::iam::format::xml;
use crate::iam::policy::parse_writable_policy;
use crate::iam::principal::Principal;
use crate::iam::types::{IamUser, KeyStatus};
use crate::server::AppState;

pub async fn iam_handler(
    State(state): State<AppState>,
    req: axum::extract::Request,
) -> Result<Response<Body>, S3Error> {
    let principal = crate::api::authz::get_principal(req.extensions());
    require_iam_admin(&state, &principal).await?;

    let body = axum::body::to_bytes(req.into_body(), 256 * 1024)
        .await
        .map_err(S3Error::internal)?;
    let form: HashMap<String, String> = serde_urlencoded::from_bytes(&body)
        .map_err(|_| S3Error::invalid_argument("Invalid form body"))?;
    let action = required(&form, "Action")?;

    let xml = match action.as_str() {
        "CreateUser" => create_user(&state, &form).await?,
        "DeleteUser" => delete_user(&state, &form).await?,
        "GetUser" => get_user(&state, &form).await?,
        "ListUsers" => list_users(&state).await?,
        "CreateAccessKey" => create_access_key(&state, &form).await?,
        "DeleteAccessKey" => delete_access_key(&state, &form).await?,
        "UpdateAccessKey" => update_access_key(&state, &form).await?,
        "ListAccessKeys" => list_access_keys(&state, &form).await?,
        "PutUserPolicy" => put_user_policy(&state, &form).await?,
        "GetUserPolicy" => get_user_policy(&state, &form).await?,
        "DeleteUserPolicy" => delete_user_policy(&state, &form).await?,
        "ListUserPolicies" => list_user_policies(&state, &form).await?,
        "CreatePolicy" => create_policy(&state, &form).await?,
        "DeletePolicy" => delete_policy(&state, &form).await?,
        "GetPolicy" => get_policy(&state, &form).await?,
        "ListPolicies" => list_policies(&state).await?,
        "AttachUserPolicy" => attach_user_policy(&state, &form).await?,
        "DetachUserPolicy" => detach_user_policy(&state, &form).await?,
        "ListAttachedUserPolicies" => list_attached_user_policies(&state, &form).await?,
        other => {
            return Err(S3Error::invalid_argument(&format!(
                "Unknown Action: {other}"
            )));
        }
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/xml")
        .body(Body::from(xml))
        .unwrap())
}

async fn require_iam_admin(state: &AppState, principal: &Principal) -> Result<(), S3Error> {
    if principal.is_root {
        return Ok(());
    }
    if let Some(user) = state
        .user_store
        .get_user(&principal.username)
        .await
        .map_err(S3Error::internal)?
    {
        let policies = state
            .user_store
            .effective_policies(&user)
            .await
            .map_err(S3Error::internal)?;
        for doc in policies.iter() {
            for stmt in &doc.statements {
                if stmt.effect == crate::iam::policy::Effect::Allow
                    && stmt.actions.iter().any(|a| a == "iam:*" || a == "*")
                {
                    return Ok(());
                }
            }
        }
    }
    Err(S3Error::access_denied("Access Denied"))
}

/// Reads a required form field, failing with `Missing {name}` when it is absent.
fn required<'a>(form: &'a HashMap<String, String>, name: &str) -> Result<&'a String, S3Error> {
    form.get(name)
        .ok_or_else(|| S3Error::invalid_argument(&format!("Missing {name}")))
}

/// Loads an IAM user, mapping a missing user to `NoSuchEntity`.
async fn require_user(state: &AppState, username: &str) -> Result<IamUser, S3Error> {
    state
        .user_store
        .get_user(username)
        .await
        .map_err(S3Error::internal)?
        .ok_or_else(|| S3Error::invalid_argument("NoSuchEntity"))
}

async fn create_user(state: &AppState, form: &HashMap<String, String>) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let user = state
        .user_store
        .create_user(username)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::create_user_response(&user))
}

async fn delete_user(state: &AppState, form: &HashMap<String, String>) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    state
        .user_store
        .delete_user(username)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("DeleteUserResponse"))
}

async fn get_user(state: &AppState, form: &HashMap<String, String>) -> Result<String, S3Error> {
    let user = require_user(state, required(form, "UserName")?).await?;
    Ok(xml::get_user_response(&user))
}

async fn list_users(state: &AppState) -> Result<String, S3Error> {
    let users = state
        .user_store
        .list_users()
        .await
        .map_err(S3Error::internal)?;
    Ok(xml::list_users_response(&users))
}

async fn create_access_key(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let key = state
        .user_store
        .create_access_key(username)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::create_access_key_response(
        &key.access_key_id,
        &key.secret_access_key,
    ))
}

async fn delete_access_key(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let access_key_id = required(form, "AccessKeyId")?;
    state
        .user_store
        .delete_access_key(username, access_key_id)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("DeleteAccessKeyResponse"))
}

async fn update_access_key(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let access_key_id = required(form, "AccessKeyId")?;
    let status = match form.get("Status") {
        Some(value) if value.eq_ignore_ascii_case("Inactive") => KeyStatus::Inactive,
        _ => KeyStatus::Active,
    };
    state
        .user_store
        .update_access_key_status(username, access_key_id, status)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("UpdateAccessKeyResponse"))
}

async fn list_access_keys(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let user = require_user(state, required(form, "UserName")?).await?;
    Ok(xml::list_access_keys_response(&user))
}

async fn put_user_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let policy_name = required(form, "PolicyName")?;
    let document = required(form, "PolicyDocument")?;
    let doc = parse_writable_policy(document).map_err(|e| S3Error::invalid_argument(&e))?;
    state
        .user_store
        .put_user_policy(username, policy_name, doc)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("PutUserPolicyResponse"))
}

async fn get_user_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let policy_name = required(form, "PolicyName")?;
    let user = require_user(state, username).await?;
    let policy = user
        .inline_policies
        .iter()
        .find(|p| p.policy_name == *policy_name)
        .ok_or_else(|| S3Error::invalid_argument("NoSuchEntity"))?;
    let doc = serde_json::to_string(&policy.document).map_err(S3Error::internal)?;
    Ok(xml::get_user_policy_response(&doc))
}

async fn delete_user_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let policy_name = required(form, "PolicyName")?;
    state
        .user_store
        .delete_user_policy(username, policy_name)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("DeleteUserPolicyResponse"))
}

async fn list_user_policies(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let user = require_user(state, required(form, "UserName")?).await?;
    Ok(xml::list_user_policies_response(&user))
}

async fn create_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let name = required(form, "PolicyName")?;
    let document = required(form, "PolicyDocument")?;
    let doc = parse_writable_policy(document).map_err(|e| S3Error::invalid_argument(&e))?;
    let policy = state
        .user_store
        .create_managed_policy(name, doc)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::create_policy_response(&policy))
}

async fn delete_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let name = required(form, "PolicyName")?;
    state
        .user_store
        .delete_managed_policy(name)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("DeletePolicyResponse"))
}

async fn get_policy(state: &AppState, form: &HashMap<String, String>) -> Result<String, S3Error> {
    let name = required(form, "PolicyName")?;
    let policy = state
        .user_store
        .get_managed_policy(name)
        .await
        .map_err(S3Error::internal)?
        .ok_or_else(|| S3Error::invalid_argument("NoSuchEntity"))?;
    let doc = serde_json::to_string(&policy.document).map_err(S3Error::internal)?;
    Ok(xml::get_policy_response(&policy, &doc))
}

async fn list_policies(state: &AppState) -> Result<String, S3Error> {
    let policies = state
        .user_store
        .list_managed_policies()
        .await
        .map_err(S3Error::internal)?;
    Ok(xml::list_policies_response(&policies))
}

async fn attach_user_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let arn = required(form, "PolicyArn")?;
    state
        .user_store
        .attach_user_policy(username, arn)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("AttachUserPolicyResponse"))
}

async fn detach_user_policy(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let username = required(form, "UserName")?;
    let arn = required(form, "PolicyArn")?;
    state
        .user_store
        .detach_user_policy(username, arn)
        .await
        .map_err(|e| S3Error::invalid_argument(&e))?;
    Ok(xml::empty_response("DetachUserPolicyResponse"))
}

async fn list_attached_user_policies(
    state: &AppState,
    form: &HashMap<String, String>,
) -> Result<String, S3Error> {
    let user = require_user(state, required(form, "UserName")?).await?;
    Ok(xml::list_attached_user_policies_response(&user))
}
