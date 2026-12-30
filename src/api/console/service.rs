use crate::storage::ObjectSideRows;
use axum::http::HeaderMap;

use crate::auth::signature_v4;
use crate::config::Config;
use crate::storage::checksum::DeclaredDigests;
use crate::storage::{ObjectMeta, Storage, StorageError};

use super::types::{ObjectDeleteOp, ObjectGetOp, ObjectGetResult};

pub const CONSOLE_DELETE_BATCH: usize = 1000;

pub struct PresignContext<'a> {
    pub headers: &'a HeaderMap,
    pub config: &'a Config,
    pub access_key: String,
    pub secret_key: String,
}

pub async fn ensure_bucket(storage: &dyn Storage, bucket: &str) -> Result<(), StorageError> {
    match storage.head_bucket(bucket).await? {
        true => Ok(()),
        false => Err(StorageError::NotFound(bucket.to_string())),
    }
}

pub async fn get_object_metadata(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
) -> Result<ObjectMeta, StorageError> {
    let mut meta = storage.head_object(bucket, key).await?;
    if let Ok(tags) = storage.get_object_tagging(bucket, key).await {
        if !tags.is_empty() {
            meta.tags = Some(tags);
        }
    }
    Ok(meta)
}

pub async fn get_object(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
    op: ObjectGetOp,
    presign: Option<PresignContext<'_>>,
) -> Result<ObjectGetResult, StorageError> {
    match op {
        ObjectGetOp::Metadata => {
            let meta = get_object_metadata(storage, bucket, key).await?;
            Ok(ObjectGetResult::Metadata(meta))
        }
        ObjectGetOp::Download => {
            let (reader, meta) = storage.get_object(bucket, key).await?;
            Ok(ObjectGetResult::Attachment { reader, meta })
        }
        ObjectGetOp::DownloadVersion { version_id } => {
            let (reader, meta) = storage.get_object_version(bucket, key, &version_id).await?;
            Ok(ObjectGetResult::Attachment { reader, meta })
        }
        ObjectGetOp::Presign { expires_secs } => {
            storage.head_object(bucket, key).await?;
            let ctx = presign
                .ok_or_else(|| StorageError::InvalidKey("presign credentials required".into()))?;
            let url = build_presigned_url(
                ctx.headers,
                ctx.config,
                &ctx.access_key,
                &ctx.secret_key,
                bucket,
                key,
                expires_secs,
            );
            Ok(ObjectGetResult::Presign { url, expires_secs })
        }
    }
}

pub async fn delete_object(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
    op: ObjectDeleteOp,
) -> Result<(), StorageError> {
    match op {
        ObjectDeleteOp::Current => {
            storage.delete_object(bucket, key).await?;
        }
        ObjectDeleteOp::Version { version_id } => {
            storage
                .delete_object_version(bucket, key, &version_id)
                .await?;
        }
    }
    Ok(())
}

pub fn parent_folder_prefix_for_deleted_object(key: &str) -> Option<String> {
    if key.ends_with('/') {
        return None;
    }
    key.rfind('/').map(|idx| key[..=idx].to_string())
}

pub async fn preserve_empty_parent_folder_after_object_delete(
    storage: &dyn Storage,
    bucket: &str,
    key: &str,
) -> Result<(), StorageError> {
    let Some(parent_prefix) = parent_folder_prefix_for_deleted_object(key) else {
        return Ok(());
    };

    // Keys under a prefix sort contiguously, so the first key of a one-row page
    // answers "anything under this prefix, including its marker?" exactly.
    let remaining = storage
        .list_objects_page(bucket, &parent_prefix, None, 1, None)
        .await?;
    if !remaining.objects.is_empty() {
        return Ok(());
    }

    storage
        .put_object(
            bucket,
            &parent_prefix,
            "application/x-directory",
            Box::pin(tokio::io::empty()),
            None,
            None,
            DeclaredDigests::default(),
            ObjectSideRows::default(),
        )
        .await?;
    Ok(())
}

pub async fn folder_delete_stats(
    storage: &dyn Storage,
    bucket: &str,
    prefixes: &[String],
) -> Result<(usize, u64), StorageError> {
    let mut count = 0usize;
    let mut size_bytes = 0u64;
    for prefix in prefixes {
        let (prefix_count, prefix_bytes) =
            storage.count_objects_under_prefix(bucket, prefix).await?;
        count += prefix_count as usize;
        size_bytes += prefix_bytes as u64;
    }
    Ok((count, size_bytes))
}

pub fn normalize_folder_prefix(name: &str) -> Option<String> {
    let trimmed = name.trim().trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("{trimmed}/"))
    }
}

pub fn normalize_presign_host(host: &str, scheme: &str) -> String {
    let host = host.split(',').next().unwrap_or(host).trim();
    if scheme == "https" {
        host.trim_end_matches(":443").to_string()
    } else if scheme == "http" {
        host.trim_end_matches(":80").to_string()
    } else {
        host.to_string()
    }
}

fn presign_endpoint(headers: &HeaderMap, config: &Config) -> (String, String) {
    if let Some(base) = config.public_url.as_deref().filter(|s| !s.is_empty()) {
        if let Ok(uri) = base.parse::<http::Uri>() {
            let scheme = uri.scheme_str().unwrap_or("https").to_string();
            if let Some(authority) = uri.authority() {
                return (
                    scheme.clone(),
                    normalize_presign_host(authority.as_str(), &scheme),
                );
            }
        }
    }

    let scheme = presign_scheme(headers).to_string();
    let raw_host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .or_else(|| headers.get("host").and_then(|v| v.to_str().ok()))
        .unwrap_or("localhost:9000");

    let host =
        if config.allow_insecure_dev && matches!(raw_host, "localhost:5173" | "127.0.0.1:5173") {
            format!("127.0.0.1:{}", config.port)
        } else {
            raw_host.to_string()
        };

    (scheme.clone(), normalize_presign_host(&host, &scheme))
}

fn presign_scheme(headers: &HeaderMap) -> &'static str {
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
    {
        "https"
    } else {
        "http"
    }
}

fn build_presigned_url(
    headers: &HeaderMap,
    config: &Config,
    access_key: &str,
    secret_key: &str,
    bucket: &str,
    key: &str,
    expires_secs: u64,
) -> String {
    let (scheme, host) = presign_endpoint(headers, config);

    let now = chrono::Utc::now();
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let region = "us-east-1";

    let credential = format!("{}/{}/{}/s3/aws4_request", access_key, date_stamp, region);

    let encode = |s: &str| -> String {
        percent_encoding::utf8_percent_encode(s, signature_v4::S3_URI_ENCODE).to_string()
    };

    let encoded_key: String = key
        .split('/')
        .map(|s| encode(s))
        .collect::<Vec<_>>()
        .join("/");
    let path = format!("/{}/{}", encode(bucket), encoded_key);

    let qs_params = [
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
        ("X-Amz-Credential", credential.clone()),
        ("X-Amz-Date", amz_date.clone()),
        ("X-Amz-Expires", expires_secs.to_string()),
        ("X-Amz-SignedHeaders", "host".to_string()),
    ];

    let canonical_qs: String = qs_params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let canonical_headers = format!("host:{}\n", host);
    let canonical_request = format!(
        "GET\n{}\n{}\n{}\nhost\nUNSIGNED-PAYLOAD",
        path, canonical_qs, canonical_headers
    );

    let string_to_sign =
        signature_v4::build_string_to_sign(&canonical_request, &amz_date, &date_stamp, region);

    let signing_key = signature_v4::derive_signing_key(secret_key, &date_stamp, region);
    let signature = hex::encode(signature_v4::hmac_sha256(
        &signing_key,
        string_to_sign.as_bytes(),
    ));

    format!(
        "{}://{}{}?{}&X-Amz-Signature={}",
        scheme, host, path, canonical_qs, signature
    )
}
