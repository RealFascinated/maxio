use axum::{
    body::Body,
    extract::Request,
    middleware::Next,
    response::{IntoResponse, Response},
};
use http::{HeaderMap, HeaderValue, Method, StatusCode};

use crate::{server::AppState, storage::CorsRule};

/// CORS rules applied when "cross-origin read" is enabled in the console.
pub fn console_permissive_cors_rules() -> Vec<CorsRule> {
    vec![CorsRule {
        allowed_origins: vec!["*".to_string()],
        allowed_methods: vec!["GET".to_string(), "HEAD".to_string()],
        allowed_headers: vec!["*".to_string()],
        expose_headers: vec![],
        max_age_seconds: Some(3600),
    }]
}

pub fn cors_has_console_permissive(rules: &[CorsRule]) -> bool {
    rules == console_permissive_cors_rules().as_slice()
}

/// Extract bucket name from the request path.
/// Returns None for /api/*, /ui/*, and root /.
pub fn extract_bucket_from_path(path: &str) -> Option<&str> {
    let path = path.strip_prefix('/')?;
    if path.is_empty() {
        return None;
    }
    let bucket = path.split('/').next()?;
    if bucket.is_empty() || bucket == "api" || bucket == "ui" {
        return None;
    }
    Some(bucket)
}

/// Returns true if origin matches the pattern (exact or wildcard "*").
pub fn origin_matches(pattern: &str, origin: &str) -> bool {
    pattern == "*" || pattern == origin
}

/// Returns true if header is in the allowed list (supports wildcard "*").
fn header_allowed(allowed: &[String], header: &str) -> bool {
    allowed
        .iter()
        .any(|h| h == "*" || h.eq_ignore_ascii_case(header))
}

/// Find the first CORS rule that matches the given origin and method.
pub fn find_matching_rule<'a>(
    rules: &'a [CorsRule],
    origin: &str,
    method: &str,
) -> Option<&'a CorsRule> {
    rules.iter().find(|rule| {
        let origin_ok = rule
            .allowed_origins
            .iter()
            .any(|p| origin_matches(p, origin));
        let method_ok = rule.allowed_methods.iter().any(|m| m == method);
        origin_ok && method_ok
    })
}

/// Sets `name` to `value`, skipping it when the value is not a valid header value.
fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(name, header_value);
    }
}

/// Append CORS headers to a response header map based on a matched rule.
fn apply_cors_headers(headers: &mut HeaderMap, rule: &CorsRule, origin: &str) {
    insert_header(headers, "access-control-allow-origin", origin);
    headers.insert("vary", HeaderValue::from_static("Origin"));

    if !rule.allowed_methods.is_empty() {
        insert_header(
            headers,
            "access-control-allow-methods",
            &rule.allowed_methods.join(", "),
        );
    }
    if !rule.allowed_headers.is_empty() {
        insert_header(
            headers,
            "access-control-allow-headers",
            &rule.allowed_headers.join(", "),
        );
    }
    if !rule.expose_headers.is_empty() {
        insert_header(
            headers,
            "access-control-expose-headers",
            &rule.expose_headers.join(", "),
        );
    }
    if let Some(max_age) = rule.max_age_seconds {
        insert_header(headers, "access-control-max-age", &max_age.to_string());
    }
}

pub async fn cors_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    // If no Origin header, not a CORS request — pass through.
    let origin = match request
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
    {
        Some(o) => o.to_string(),
        None => return next.run(request).await,
    };

    let path = request.uri().path().to_string();
    let bucket = match extract_bucket_from_path(&path) {
        Some(b) => b.to_string(),
        None => return next.run(request).await,
    };

    // Load CORS rules for this bucket.
    let rules = match state.storage.get_bucket_cors(&bucket).await {
        Ok(rules) if !rules.is_empty() => rules,
        _ => {
            // No CORS config or storage error — deny preflight, pass through for normal requests.
            if request.method() == Method::OPTIONS {
                return StatusCode::FORBIDDEN.into_response();
            }
            return next.run(request).await;
        }
    };

    if request.method() == Method::OPTIONS {
        // Preflight request: check Access-Control-Request-Method + Origin.
        let request_method = request
            .headers()
            .get("access-control-request-method")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if let Some(rule) = find_matching_rule(&rules, &origin, &request_method) {
            // Validate Access-Control-Request-Headers if present.
            let request_headers_ok = request
                .headers()
                .get("access-control-request-headers")
                .and_then(|v| v.to_str().ok())
                .map(|hdrs| {
                    hdrs.split(',')
                        .map(|h| h.trim())
                        .all(|h| header_allowed(&rule.allowed_headers, h))
                })
                .unwrap_or(true);

            if request_headers_ok {
                let mut response = Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .unwrap();
                apply_cors_headers(response.headers_mut(), rule, &origin);
                return response;
            }
        }

        return StatusCode::FORBIDDEN.into_response();
    }

    // Normal request: find matching rule for actual method.
    let rule_match = find_matching_rule(&rules, &origin, request.method().as_str());

    let mut response = next.run(request).await;

    if let Some(rule) = rule_match {
        apply_cors_headers(response.headers_mut(), rule, &origin);
    }

    response
}
