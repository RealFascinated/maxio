use std::sync::Arc;

use crate::error::S3Error;
use crate::iam::Acl;
use crate::iam::acl::{acl_allows, action_to_acl_permission};
use crate::iam::policy::{AuthDecision, PolicyDocument, evaluate, parse_policy_json};
use crate::iam::principal::Principal;
use crate::server::AppState;
use crate::storage::StorageError;

pub fn bucket_arn(bucket: &str) -> String {
    format!("arn:aws:s3:::{bucket}")
}

pub fn object_arn(bucket: &str, key: &str) -> String {
    format!("arn:aws:s3:::{bucket}/{key}")
}

/// Authorize an authenticated principal for an S3 action.
pub async fn authorize(
    state: &AppState,
    principal: &Principal,
    action: &str,
    resource: &str,
    bucket_policy_json: Option<&str>,
    bucket_acl: Option<&Acl>,
    object_acl: Option<&Acl>,
) -> Result<(), S3Error> {
    if principal.is_root {
        return Ok(());
    }

    if principal.is_anonymous {
        return authorize_anonymous(action, resource, bucket_policy_json, bucket_acl, object_acl);
    }

    let identity_policies = identity_policies(state, principal)
        .await
        .map_err(S3Error::internal)?;

    let bucket_policy = bucket_policy_json.and_then(|j| parse_policy_json(j).ok());
    let acl = object_acl.or(bucket_acl);

    if allowed(
        principal,
        action,
        resource,
        &identity_policies,
        bucket_policy.as_ref(),
        acl,
    ) {
        return Ok(());
    }
    Err(S3Error::access_denied("Access Denied"))
}

pub fn authorize_anonymous(
    action: &str,
    resource: &str,
    bucket_policy_json: Option<&str>,
    bucket_acl: Option<&Acl>,
    object_acl: Option<&Acl>,
) -> Result<(), S3Error> {
    let principal = Principal::anonymous();
    let bucket_policy = bucket_policy_json.and_then(|j| parse_policy_json(j).ok());
    let acl = object_acl.or(bucket_acl);

    if allowed(
        &principal,
        action,
        resource,
        &[],
        bucket_policy.as_ref(),
        acl,
    ) {
        return Ok(());
    }
    Err(S3Error::access_denied("Access Denied"))
}

/// Check whether anonymous access is allowed for a read operation (auth middleware).
pub fn anonymous_allowed(
    action: &str,
    resource: &str,
    bucket_policy_json: Option<&str>,
    bucket_acl: Option<&Acl>,
) -> bool {
    authorize_anonymous(action, resource, bucket_policy_json, bucket_acl, None).is_ok()
}

pub async fn filter_buckets_by_access(
    state: &AppState,
    principal: &Principal,
    buckets: Vec<crate::storage::BucketMeta>,
) -> Result<Vec<crate::storage::BucketMeta>, StorageError> {
    if principal.is_root {
        return Ok(buckets);
    }

    // Load identity policies once for the whole list rather than once per authorize() call.
    let identity_policies = if principal.is_anonymous {
        Arc::default()
    } else {
        identity_policies(state, principal).await?
    };

    let mut out = Vec::new();
    for b in buckets {
        if !principal.is_anonymous
            && (principal.canonical_id == b.owner_id || principal.user_id == b.owner_id)
        {
            out.push(b);
            continue;
        }

        let bucket_policy = b.policy.as_deref().and_then(|j| parse_policy_json(j).ok());
        let arn = bucket_arn(&b.name);

        let visible = ["s3:ListBucket", "s3:GetBucketLocation"]
            .iter()
            .any(|action| {
                allowed(
                    principal,
                    action,
                    &arn,
                    &identity_policies,
                    bucket_policy.as_ref(),
                    b.acl.as_ref(),
                )
            });
        if visible {
            out.push(b);
        }
    }
    Ok(out)
}

pub async fn identity_policies(
    state: &AppState,
    principal: &Principal,
) -> Result<Arc<Vec<PolicyDocument>>, StorageError> {
    match state.user_store.get_user(&principal.username).await? {
        Some(user) => state.user_store.effective_policies(&user).await,
        None => Ok(Arc::default()),
    }
}

/// Evaluates the bucket and identity policies first: an explicit Allow or Deny is final.
/// Only when no statement matches does the ACL decide.
fn allowed(
    principal: &Principal,
    action: &str,
    resource: &str,
    identity_policies: &[PolicyDocument],
    bucket_policy: Option<&PolicyDocument>,
    acl: Option<&Acl>,
) -> bool {
    match evaluate(
        principal,
        action,
        resource,
        identity_policies,
        bucket_policy,
    ) {
        AuthDecision::Allow => true,
        AuthDecision::Deny => false,
        AuthDecision::NoMatch => acl_grants(acl, principal, action),
    }
}

/// Whether `acl` grants `principal` the ACL permission that `action` maps to.
pub fn acl_grants(acl: Option<&Acl>, principal: &Principal, action: &str) -> bool {
    acl.zip(action_to_acl_permission(action))
        .is_some_and(|(acl, permission)| acl_allows(acl, principal, permission))
}
