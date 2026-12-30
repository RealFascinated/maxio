use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;

use super::algorithm::ChecksumAlgorithm;
use super::streaming::DecodedRequestBody;

/// Digests a client declared for an upload body. The payload is verified against them before
/// it is published, so a mismatched upload never replaces the object it targets.
#[derive(Debug, Default, Clone)]
pub struct DeclaredDigests {
    /// Base64 `Content-MD5` header value.
    pub content_md5: Option<String>,
    /// Checksum the client promised in an aws-chunked trailer.
    pub trailer: Option<DeclaredTrailer>,
}

/// A trailer checksum named in `x-amz-trailer`. Its value only exists in the body, so it is read
/// from `lines` once the body has been fully consumed.
#[derive(Debug, Clone)]
pub struct DeclaredTrailer {
    pub algorithm: ChecksumAlgorithm,
    pub lines: Arc<Mutex<Vec<String>>>,
}

impl DeclaredDigests {
    /// Reads the digests a request declares. Call before the body is consumed: the trailer lines
    /// fill in as the body is read.
    pub fn from_request(headers: &HeaderMap, body: &DecodedRequestBody) -> Self {
        let trailer = match (
            infer_trailer_checksum_algorithm(headers),
            body.trailer_lines_handle(),
        ) {
            (Some(algorithm), Some(lines)) => Some(DeclaredTrailer { algorithm, lines }),
            _ => None,
        };
        Self {
            content_md5: headers
                .get("content-md5")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            trailer,
        }
    }
}

fn extract_checksum(headers: &HeaderMap) -> Option<(ChecksumAlgorithm, Option<String>)> {
    for algo in ChecksumAlgorithm::all() {
        if let Some(val) = headers
            .get(algo.header_name())
            .and_then(|v| v.to_str().ok())
        {
            return Some((*algo, Some(val.to_string())));
        }
    }

    headers
        .get("x-amz-checksum-algorithm")
        .and_then(|v| v.to_str().ok())
        .and_then(ChecksumAlgorithm::from_header_str)
        .map(|algo| (algo, None))
}

/// Checksum expectation from headers, or algorithm-only when sent in a streaming trailer.
pub fn extract_upload_checksum(headers: &HeaderMap) -> Option<(ChecksumAlgorithm, Option<String>)> {
    extract_checksum(headers)
        .or_else(|| infer_trailer_checksum_algorithm(headers).map(|algo| (algo, None)))
}

fn infer_trailer_checksum_algorithm(headers: &HeaderMap) -> Option<ChecksumAlgorithm> {
    headers
        .get("x-amz-trailer")
        .and_then(|v| v.to_str().ok())
        .and_then(|names| {
            names.split(',').map(str::trim).find_map(|entry| {
                let name = entry.split(':').next().unwrap_or(entry).trim();
                ChecksumAlgorithm::from_request_header(name)
            })
        })
}

/// The non-empty value trailer `lines` carry for `algorithm`, or `None` when the trailer is
/// missing, malformed, or has no value.
pub fn trailer_checksum_value(lines: &[String], algorithm: ChecksumAlgorithm) -> Option<String> {
    lines.iter().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if ChecksumAlgorithm::from_request_header(name.trim()) != Some(algorithm) {
            return None;
        }
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

pub fn add_checksum_header_from_meta(
    builder: http::response::Builder,
    meta: &crate::storage::ObjectMeta,
) -> http::response::Builder {
    if let (Some(algo), Some(val)) = (&meta.checksum_algorithm, &meta.checksum_value) {
        builder.header(algo.header_name(), val.as_str())
    } else {
        builder
    }
}
