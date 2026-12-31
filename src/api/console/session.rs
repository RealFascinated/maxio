use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use axum::http::HeaderMap;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::auth::signature_v4;
use crate::iam::types::KeyStatus;
use crate::server::AppState;
use crate::storage::StorageError;

type HmacSha256 = Hmac<Sha256>;

pub(crate) const COOKIE_NAME: &str = "maxio_session";
pub(crate) const TOKEN_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60; // 7 days

const RATE_LIMIT_MAX: u32 = 10;
const RATE_LIMIT_WINDOW_SECS: u64 = 300; // 5 minutes

struct Bucket {
    count: u32,
    window_start: Instant,
}

pub struct LoginRateLimiter {
    buckets: std::sync::Mutex<HashMap<String, Bucket>>,
}

pub struct RevokedSessions {
    tokens: Mutex<HashSet<String>>,
}

impl RevokedSessions {
    pub fn new() -> Self {
        Self {
            tokens: Mutex::new(HashSet::new()),
        }
    }

    pub fn revoke(&self, token: &str) {
        self.tokens.lock().unwrap().insert(token.to_string());
    }

    pub fn is_revoked(&self, token: &str) -> bool {
        self.tokens.lock().unwrap().contains(token)
    }
}

impl LoginRateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Removes the attempt that `check_and_increment` counted for `ip`, for a login that failed
    /// on a server error rather than on its credentials.
    pub fn refund_attempt(&self, ip: &str) {
        if let Some(bucket) = self.buckets.lock().unwrap().get_mut(ip) {
            bucket.count = bucket.count.saturating_sub(1);
        }
    }

    /// Returns `Some(retry_after_secs)` if the IP is rate-limited, `None` if allowed.
    /// Increments the counter on every call (success and failure both count).
    /// Callers that fail for a reason other than the password undo the increment with
    /// `refund_attempt`.
    pub fn check_and_increment(&self, ip: &str) -> Option<u64> {
        let mut map = self.buckets.lock().unwrap();
        let now = Instant::now();

        // Prune expired entries to prevent unbounded memory growth
        map.retain(|_, b| {
            now.duration_since(b.window_start).as_secs() < RATE_LIMIT_WINDOW_SECS * 2
        });

        let bucket = map.entry(ip.to_string()).or_insert(Bucket {
            count: 0,
            window_start: now,
        });

        if now.duration_since(bucket.window_start).as_secs() >= RATE_LIMIT_WINDOW_SECS {
            bucket.count = 0;
            bucket.window_start = now;
        }

        bucket.count += 1;

        if bucket.count > RATE_LIMIT_MAX {
            let remaining = RATE_LIMIT_WINDOW_SECS
                .saturating_sub(now.duration_since(bucket.window_start).as_secs());
            Some(remaining.max(1))
        } else {
            None
        }
    }
}

fn token_signature(access_key_id: &str, issued_hex: &str, secret_key: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret_key.as_bytes()).expect("HMAC can take key of any size");
    mac.update(format!("{}:{}", access_key_id, issued_hex).as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub(crate) fn generate_token(access_key_id: &str, secret_key: &str, issued_at: i64) -> String {
    let issued_hex = format!("{:x}", issued_at);
    let sig = token_signature(access_key_id, &issued_hex, secret_key);
    format!("{}.{}.{}", issued_hex, access_key_id, sig)
}

fn verify_token(token: &str, secret_key: &str) -> Option<String> {
    let mut parts = token.split('.');
    let issued_hex = parts.next()?;
    let access_key_id = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let issued_at = i64::from_str_radix(issued_hex, 16).ok()?;

    let now = chrono::Utc::now().timestamp();
    if now - issued_at > TOKEN_MAX_AGE_SECS || issued_at > now + 60 {
        return None;
    }

    let expected = token_signature(access_key_id, issued_hex, secret_key);

    if signature_v4::constant_time_eq(signature.as_bytes(), expected.as_bytes()) {
        Some(access_key_id.to_string())
    } else {
        None
    }
}

/// Resolves a session cookie value to its live session: the token must verify, not be revoked,
/// and still map to an active access key. `Err` means the key could not be looked up, which must
/// not be reported as signed out.
pub(crate) async fn resolve_session(
    token: &str,
    state: &AppState,
) -> Result<Option<ConsoleSession>, StorageError> {
    if state.revoked_sessions.is_revoked(token) {
        return Ok(None);
    }
    let Some(access_key_id) = verify_token(token, &state.config.secret_key) else {
        return Ok(None);
    };
    session_from_access_key(state, &access_key_id).await
}

pub(crate) async fn session_from_access_key(
    state: &AppState,
    access_key_id: &str,
) -> Result<Option<ConsoleSession>, StorageError> {
    if signature_v4::constant_time_eq(access_key_id.as_bytes(), state.config.access_key.as_bytes())
    {
        return Ok(Some(ConsoleSession::root(state.config.access_key.clone())));
    }

    let Some((user, key)) = state.user_store.lookup_by_access_key(access_key_id).await? else {
        return Ok(None);
    };
    if key.status != KeyStatus::Active {
        return Ok(None);
    }

    Ok(Some(ConsoleSession {
        username: user.username,
        is_root: false,
        user_id: user.user_id,
        access_key_id: access_key_id.to_string(),
    }))
}

pub(crate) async fn session_signing_credentials(
    state: &AppState,
    session: &ConsoleSession,
) -> Result<Option<(String, String)>, StorageError> {
    if session.is_root {
        return Ok(Some((
            state.config.access_key.clone(),
            state.config.secret_key.clone(),
        )));
    }

    let Some((_, key)) = state
        .user_store
        .lookup_by_access_key(&session.access_key_id)
        .await?
    else {
        return Ok(None);
    };
    if key.status != KeyStatus::Active {
        return Ok(None);
    }

    Ok(Some((key.access_key_id, key.secret_access_key)))
}

#[derive(Clone, Debug)]
pub(crate) struct ConsoleSession {
    pub username: String,
    pub is_root: bool,
    pub user_id: String,
    pub access_key_id: String,
}

impl ConsoleSession {
    pub(crate) fn root(access_key_id: String) -> Self {
        Self {
            username: crate::iam::ROOT_USERNAME.to_string(),
            is_root: true,
            user_id: crate::iam::ROOT_CANONICAL_ID.to_string(),
            access_key_id,
        }
    }

    pub fn principal(&self) -> crate::iam::Principal {
        crate::iam::Principal {
            username: self.username.clone(),
            user_id: self.user_id.clone(),
            display_name: self.username.clone(),
            canonical_id: self.user_id.clone(),
            is_root: self.is_root,
            is_anonymous: false,
        }
    }
}

pub(crate) fn extract_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|cookies| {
            cookies
                .split(';')
                .map(|c| c.trim())
                .find(|c| c.starts_with(&format!("{}=", COOKIE_NAME)))
                .map(|c| c[COOKIE_NAME.len() + 1..].to_string())
        })
}

pub(crate) fn make_cookie(value: &str, max_age: i64, secure: bool) -> String {
    let secure_flag = if secure { "; Secure" } else { "" };

    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
        COOKIE_NAME, value, max_age, secure_flag
    )
}

pub(crate) fn cookies_require_https(state: &AppState) -> bool {
    state.config.secure_cookies && !state.config.allow_insecure_dev
}
