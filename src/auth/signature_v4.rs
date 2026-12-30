use hmac::{Hmac, KeyInit, Mac};
use http::HeaderMap;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Characters that do NOT get percent-encoded in S3 SigV4 canonical URI.
/// Per AWS spec: A-Z, a-z, 0-9, '-', '_', '.', '~'
pub(crate) const S3_URI_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub struct ParsedAuth {
    pub access_key: String,
    pub date: String,
    pub region: String,
    pub signed_headers: Vec<String>,
    pub signature: String,
}

pub fn parse_authorization_header(header: &str) -> Result<ParsedAuth, &'static str> {
    let header = header
        .strip_prefix("AWS4-HMAC-SHA256 ")
        .ok_or("Invalid auth algorithm")?;

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;

    // Split on "," — some clients use ", " (with space), others use "," (no space)
    for part in header.split(',') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("Credential=") {
            credential = Some(val);
        } else if let Some(val) = part.strip_prefix("SignedHeaders=") {
            signed_headers = Some(val);
        } else if let Some(val) = part.strip_prefix("Signature=") {
            signature = Some(val);
        }
    }

    let credential = credential.ok_or("Missing Credential")?;
    let signed_headers = signed_headers.ok_or("Missing SignedHeaders")?;
    let signature = signature.ok_or("Missing Signature")?;

    parsed_auth(credential, signed_headers, signature)
}

/// Parse presigned URL query parameters into auth components.
/// Returns (ParsedAuth, timestamp, expires_seconds).
pub fn parse_presigned_query(query: &str) -> Result<(ParsedAuth, String, u64), &'static str> {
    let mut algorithm = None;
    let mut credential = None;
    let mut date = None;
    let mut expires = None;
    let mut signed_headers = None;
    let mut signature = None;

    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let val = parts.next().unwrap_or("");
        match key {
            "X-Amz-Algorithm" => algorithm = Some(val),
            "X-Amz-Credential" => credential = Some(val),
            "X-Amz-Date" => date = Some(val),
            "X-Amz-Expires" => expires = Some(val),
            "X-Amz-SignedHeaders" => signed_headers = Some(val),
            "X-Amz-Signature" => signature = Some(val),
            _ => {}
        }
    }

    let algorithm = algorithm.ok_or("Missing X-Amz-Algorithm")?;
    if algorithm != "AWS4-HMAC-SHA256" {
        return Err("Invalid X-Amz-Algorithm");
    }

    let credential = credential.ok_or("Missing X-Amz-Credential")?;
    let timestamp = date.ok_or("Missing X-Amz-Date")?.to_string();
    let expires_str = expires.ok_or("Missing X-Amz-Expires")?;
    let signed_headers = signed_headers.ok_or("Missing X-Amz-SignedHeaders")?;
    let signature = signature.ok_or("Missing X-Amz-Signature")?;

    let expires_secs: u64 = expires_str.parse().map_err(|_| "Invalid X-Amz-Expires")?;
    if expires_secs > 604800 {
        return Err("X-Amz-Expires exceeds maximum of 604800 seconds");
    }

    // Credential is URL-encoded: access_key%2Fdate%2Fregion%2Fs3%2Faws4_request
    let credential_decoded = percent_encoding::percent_decode_str(credential)
        .decode_utf8()
        .map_err(|_| "Invalid Credential encoding")?;
    let parsed = parsed_auth(&credential_decoded, signed_headers, signature)?;

    Ok((parsed, timestamp, expires_secs))
}

/// Splits the `access_key/date/region/service/aws4_request` credential scope and
/// builds the auth components; shared by the header and presigned parsers.
fn parsed_auth(
    credential: &str,
    signed_headers: &str,
    signature: &str,
) -> Result<ParsedAuth, &'static str> {
    let cred_parts: Vec<&str> = credential.splitn(5, '/').collect();
    if cred_parts.len() != 5 {
        return Err("Invalid Credential format");
    }

    Ok(ParsedAuth {
        access_key: cred_parts[0].to_string(),
        date: cred_parts[1].to_string(),
        region: cred_parts[2].to_string(),
        signed_headers: signed_headers.split(';').map(|s| s.to_string()).collect(),
        signature: signature.to_string(),
    })
}

fn build_canonical_request(
    method: &str,
    uri: &str,
    query_string: &str,
    headers: &HeaderMap,
    parsed: &ParsedAuth,
    payload_hash: &str,
) -> String {
    let canonical_uri = canonical_uri(uri);
    let canonical_qs = canonical_query_string(query_string);
    let canonical_headers = canonical_headers(headers, &parsed.signed_headers);
    let signed_headers = parsed.signed_headers.join(";");

    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, canonical_uri, canonical_qs, canonical_headers, signed_headers, payload_hash
    )
}

fn canonical_uri(uri: &str) -> String {
    if uri.is_empty() || uri == "/" {
        return "/".to_string();
    }
    // Decode first (path arrives percent-encoded from HTTP), then re-encode
    // to normalize per AWS SigV4 spec. Without decoding first, already-encoded
    // characters like %20 would be double-encoded to %2520.
    let segments: Vec<String> = uri
        .split('/')
        .map(|s| {
            let decoded = percent_encoding::percent_decode_str(s).decode_utf8_lossy();
            percent_encoding::utf8_percent_encode(&decoded, S3_URI_ENCODE).to_string()
        })
        .collect();
    segments.join("/")
}

fn canonical_query_string(qs: &str) -> String {
    if qs.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = qs
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let mut parts = pair.splitn(2, '=');
            // Decode first (values arrive already percent-encoded from HTTP),
            // then re-encode to normalize per AWS SigV4 spec.
            let key = percent_encoding::percent_decode_str(parts.next().unwrap_or(""))
                .decode_utf8_lossy()
                .into_owned();
            let val = percent_encoding::percent_decode_str(parts.next().unwrap_or(""))
                .decode_utf8_lossy()
                .into_owned();
            (key, val)
        })
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                percent_encoding::utf8_percent_encode(k, S3_URI_ENCODE),
                percent_encoding::utf8_percent_encode(v, S3_URI_ENCODE)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn canonical_headers(headers: &HeaderMap, signed_headers: &[String]) -> String {
    let mut result = String::new();
    for name in signed_headers {
        // Collect all values for this header (there can be multiple)
        let values: Vec<&str> = headers
            .get_all(name.as_str())
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let value = values.join(",");
        // Header name is used as supplied in SignedHeaders. AWS SigV4
        // mandates clients send these lowercase; the value lookup below is
        // case-insensitive regardless.
        result.push_str(name);
        result.push(':');
        result.push_str(value.trim());
        result.push('\n');
    }
    result
}

pub(crate) fn build_string_to_sign(
    canonical_request: &str,
    timestamp: &str,
    date: &str,
    region: &str,
) -> String {
    let scope = format!("{}/{}/s3/aws4_request", date, region);

    let hash = Sha256::digest(canonical_request.as_bytes());
    let canonical_hash = hex::encode(hash);

    format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        timestamp, scope, canonical_hash
    )
}

/// HMAC-SHA256 of `data` keyed by `key`.
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).unwrap();
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub fn derive_signing_key(secret_key: &str, date: &str, region: &str) -> Vec<u8> {
    let key = format!("AWS4{}", secret_key);

    let date_key = hmac_sha256(key.as_bytes(), date.as_bytes());
    let date_region_key = hmac_sha256(&date_key, region.as_bytes());
    let date_region_service_key = hmac_sha256(&date_region_key, b"s3");
    hmac_sha256(&date_region_service_key, b"aws4_request").to_vec()
}

/// Compares the request signature against the string to sign built from `canonical_request`.
fn signature_matches(
    canonical_request: &str,
    timestamp: &str,
    parsed: &ParsedAuth,
    signing_key: &[u8],
) -> bool {
    let string_to_sign =
        build_string_to_sign(canonical_request, timestamp, &parsed.date, &parsed.region);
    let computed = hex::encode(hmac_sha256(signing_key, string_to_sign.as_bytes()));
    constant_time_eq(computed.as_bytes(), parsed.signature.as_bytes())
}

/// Verify a standard SigV4 request using an already-derived signing key.
pub fn verify_with_signing_key(
    method: &str,
    uri: &str,
    query_string: &str,
    headers: &HeaderMap,
    parsed: &ParsedAuth,
    signing_key: &[u8],
) -> bool {
    let payload_hash = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("UNSIGNED-PAYLOAD");
    let canonical_request =
        build_canonical_request(method, uri, query_string, headers, parsed, payload_hash);
    let timestamp = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    signature_matches(&canonical_request, timestamp, parsed, signing_key)
}

/// Verify a presigned URL using an already-derived signing key.
pub fn verify_presigned_with_signing_key(
    method: &str,
    uri: &str,
    query_string: &str,
    headers: &HeaderMap,
    parsed: &ParsedAuth,
    timestamp: &str,
    signing_key: &[u8],
) -> bool {
    let filtered_qs: String = query_string
        .split('&')
        .filter(|pair| !pair.starts_with("X-Amz-Signature="))
        .collect::<Vec<_>>()
        .join("&");

    let canonical_request = build_canonical_request(
        method,
        uri,
        &filtered_qs,
        headers,
        parsed,
        "UNSIGNED-PAYLOAD",
    );
    signature_matches(&canonical_request, timestamp, parsed, signing_key)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
