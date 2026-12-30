use crate::db::repos::BucketAuthSnapshot;
use crate::error::S3Error;
use crate::iam::Acl;
use crate::iam::authz::{acl_grants, authorize, identity_policies, object_arn};
use crate::iam::policy::{AuthDecision, evaluate, parse_policy_json};
use crate::iam::principal::Principal;
use crate::server::AppState;

pub fn get_principal(extensions: &http::Extensions) -> Principal {
    extensions
        .get::<Principal>()
        .cloned()
        .unwrap_or_else(Principal::anonymous)
}

/// Empty bucket auth for root, which `authorize` allows without consulting policy or ACL.
fn root_bucket_auth() -> BucketAuthSnapshot {
    BucketAuthSnapshot {
        policy: None,
        acl: None,
        owner_id: String::new(),
        owner_display_name: String::new(),
    }
}

pub async fn load_bucket_auth(
    state: &AppState,
    bucket: &str,
) -> Result<BucketAuthSnapshot, S3Error> {
    state
        .storage
        .fetch_bucket_auth_context(bucket)
        .await
        .map_err(|e| match e {
            crate::storage::StorageError::NotFound(_) => S3Error::no_such_bucket(bucket),
            crate::storage::StorageError::InvalidKey(_) => S3Error::no_such_bucket(bucket),
            e => S3Error::internal(e),
        })
}

pub async fn check_access(
    state: &AppState,
    principal: &Principal,
    action: &str,
    resource: &str,
    ctx: &BucketAuthSnapshot,
    object_acl: Option<&Acl>,
) -> Result<(), S3Error> {
    // Bucket owner has full control (MinIO-style)
    if is_bucket_owner(principal, &ctx.owner_id) {
        return Ok(());
    }
    authorize(
        state,
        principal,
        action,
        resource,
        ctx.policy.as_deref(),
        ctx.acl.as_ref(),
        object_acl,
    )
    .await
}

pub async fn check_bucket_access(
    state: &AppState,
    principal: &Principal,
    bucket: &str,
    action: &str,
) -> Result<BucketAuthSnapshot, S3Error> {
    if principal.is_root {
        return Ok(root_bucket_auth());
    }

    let ctx = load_bucket_auth(state, bucket).await?;
    let resource = crate::iam::authz::bucket_arn(bucket);
    check_access(state, principal, action, &resource, &ctx, None).await?;
    Ok(ctx)
}

/// Decides `action` on each key of one bucket with the rules `check_object_access` applies to a
/// single key. Bucket auth, the bucket policy and the caller's identity policies are loaded once
/// for the whole batch. Object ACLs are read only for keys that no policy decides and that the
/// bucket ACL does not allow, because the stored ACL is per object.
///
/// Returns one flag per key, in the order of `keys`.
pub async fn check_objects_access(
    state: &AppState,
    principal: &Principal,
    bucket: &str,
    keys: &[&str],
    action: &str,
) -> Result<Vec<bool>, S3Error> {
    if principal.is_root {
        return Ok(vec![true; keys.len()]);
    }

    let ctx = load_bucket_auth(state, bucket).await?;
    if is_bucket_owner(principal, &ctx.owner_id) {
        return Ok(vec![true; keys.len()]);
    }

    let identity_policies = if principal.is_anonymous {
        Default::default()
    } else {
        identity_policies(state, principal)
            .await
            .map_err(S3Error::internal)?
    };
    let bucket_policy = ctx
        .policy
        .as_deref()
        .and_then(|json| parse_policy_json(json).ok());

    let mut allowed = Vec::with_capacity(keys.len());
    for key in keys {
        let resource = object_arn(bucket, key);
        let decision = evaluate(
            principal,
            action,
            &resource,
            &identity_policies,
            bucket_policy.as_ref(),
        );
        let is_allowed = match decision {
            AuthDecision::Allow => true,
            AuthDecision::Deny => false,
            AuthDecision::NoMatch => {
                acl_grants(ctx.acl.as_ref(), principal, action)
                    || match state.storage.get_object_acl(bucket, key).await {
                        Ok(object_acl) => acl_grants(Some(&object_acl), principal, action),
                        Err(_) => false,
                    }
            }
        };
        allowed.push(is_allowed);
    }
    Ok(allowed)
}

fn is_bucket_owner(principal: &Principal, owner_id: &str) -> bool {
    !principal.is_anonymous && (principal.canonical_id == owner_id || principal.user_id == owner_id)
}

pub async fn check_object_access(
    state: &AppState,
    principal: &Principal,
    bucket: &str,
    key: &str,
    action: &str,
) -> Result<BucketAuthSnapshot, S3Error> {
    if principal.is_root {
        return Ok(root_bucket_auth());
    }

    let ctx = load_bucket_auth(state, bucket).await?;

    let arn = crate::iam::authz::object_arn(bucket, key);

    // Fast path: if the bucket policy/ACL already grants access, skip the per-object
    // ACL lookup. This avoids a DB query on every public-read bucket request.
    if check_access(state, principal, action, &arn, &ctx, None)
        .await
        .is_ok()
    {
        return Ok(ctx);
    }

    // Bucket-level check denied — the object ACL may still grant access (e.g. an
    // object with public-read inside a private bucket).
    let object_acl = state.storage.get_object_acl(bucket, key).await.ok();
    check_access(state, principal, action, &arn, &ctx, object_acl.as_ref()).await?;
    Ok(ctx)
}
