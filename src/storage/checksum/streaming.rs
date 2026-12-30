use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::HeaderMap;
use futures::TryStreamExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

use crate::error::S3Error;
use crate::storage::ByteStream;

/// Marks an I/O error as a body that ended before its aws-chunked framing was complete.
#[derive(Debug, thiserror::Error)]
#[error("request body ended before the aws-chunked framing was complete")]
struct TruncatedBodyError;

/// Builds the I/O error for a body that ended early. Callers map it to `IncompleteBody`.
pub fn truncated_body_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, TruncatedBodyError)
}

/// True when `error` reports a body that ended early rather than a transport failure.
pub fn is_truncated_body(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<TruncatedBodyError>())
}

/// Turns an unexpected EOF inside a chunk into a truncated-body error.
fn truncated_on_eof(error: std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        truncated_body_error()
    } else {
        error
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestBodyEncoding {
    Raw,
    AwsChunked { trailers: bool },
}

impl RequestBodyEncoding {
    fn from_headers(headers: &HeaderMap) -> Self {
        match headers
            .get("x-amz-content-sha256")
            .and_then(|v| v.to_str().ok())
        {
            Some("STREAMING-AWS4-HMAC-SHA256-PAYLOAD") => Self::AwsChunked { trailers: false },
            Some("STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER")
            | Some("STREAMING-UNSIGNED-PAYLOAD-TRAILER") => Self::AwsChunked { trailers: true },
            _ => Self::Raw,
        }
    }

    async fn decode(self, body: Body) -> Result<DecodedRequestBody, S3Error> {
        let stream = body.into_data_stream();
        let raw_reader = tokio_util::io::StreamReader::new(
            stream.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e)),
        );

        match self {
            Self::Raw => Ok(DecodedRequestBody {
                reader: Box::pin(raw_reader),
                trailer_lines: None,
            }),
            Self::AwsChunked { trailers } => {
                let trailer_lines = Arc::new(Mutex::new(Vec::new()));
                let decoder =
                    AwsChunkDecoder::new(raw_reader, trailers, Arc::clone(&trailer_lines));
                let chunked = futures::stream::try_unfold(decoder, AwsChunkDecoder::next_piece);
                Ok(DecodedRequestBody {
                    reader: Box::pin(tokio_util::io::StreamReader::new(chunked)),
                    trailer_lines: Some(trailer_lines),
                })
            }
        }
    }
}

/// Request body after wire-format decoding.
pub struct DecodedRequestBody {
    pub reader: ByteStream,
    /// Populated after the reader is fully consumed (AWS chunked trailer uploads).
    trailer_lines: Option<Arc<Mutex<Vec<String>>>>,
}

impl DecodedRequestBody {
    pub(crate) fn trailer_lines_handle(&self) -> Option<Arc<Mutex<Vec<String>>>> {
        self.trailer_lines.clone()
    }
}

pub async fn decode_request_body(
    headers: &HeaderMap,
    body: Body,
) -> Result<DecodedRequestBody, S3Error> {
    RequestBodyEncoding::from_headers(headers)
        .decode(body)
        .await
}

/// Size of the fixed buffer each chunk is streamed through, so a declared chunk size never
/// drives an allocation.
const DECODE_BUFFER_BYTES: usize = 64 * 1024;

/// Upper bound on a single chunk header or trailer line; real lines are a few hundred bytes.
const MAX_CHUNK_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Streams `aws-chunked` payload pieces out of the raw body without buffering whole chunks.
struct AwsChunkDecoder<R> {
    reader: tokio::io::BufReader<R>,
    has_trailers: bool,
    trailer_lines: Arc<Mutex<Vec<String>>>,
    remaining_in_chunk: usize,
    /// Set after a data chunk's last byte has been yielded; its trailing CRLF is consumed on the next poll.
    crlf_pending: bool,
    buffer: Vec<u8>,
}

impl<R: tokio::io::AsyncRead + Unpin> AwsChunkDecoder<R> {
    fn new(raw_reader: R, has_trailers: bool, trailer_lines: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            reader: tokio::io::BufReader::new(raw_reader),
            has_trailers,
            trailer_lines,
            remaining_in_chunk: 0,
            crlf_pending: false,
            buffer: vec![0u8; DECODE_BUFFER_BYTES],
        }
    }

    /// Yields the next piece of decoded payload, or `None` once the terminating chunk has been read.
    async fn next_piece(mut self) -> std::io::Result<Option<(bytes::Bytes, Self)>> {
        if self.remaining_in_chunk == 0 {
            if self.crlf_pending {
                let mut crlf = [0u8; 2];
                self.reader
                    .read_exact(&mut crlf)
                    .await
                    .map_err(truncated_on_eof)?;
                self.crlf_pending = false;
            }
            let chunk_size = self.read_chunk_size().await?;
            if chunk_size == 0 {
                self.finish_stream().await?;
                return Ok(None);
            }
            self.remaining_in_chunk = chunk_size;
            self.crlf_pending = true;
        }

        let window = self.remaining_in_chunk.min(self.buffer.len());
        let read = self.reader.read(&mut self.buffer[..window]).await?;
        if read == 0 {
            return Err(truncated_body_error());
        }
        self.remaining_in_chunk -= read;
        let piece = bytes::Bytes::copy_from_slice(&self.buffer[..read]);
        Ok(Some((piece, self)))
    }

    /// Reads a chunk header line. A body that ends before its header is truncated, not complete.
    async fn read_chunk_size(&mut self) -> std::io::Result<usize> {
        let line = read_bounded_line(&mut self.reader).await?;
        if line.is_empty() {
            return Err(truncated_body_error());
        }
        let line = line.trim_end_matches(|c| c == '\r' || c == '\n');
        let size_str = line.split(';').next().unwrap_or("0");
        usize::from_str_radix(size_str.trim(), 16)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size"))
    }

    /// Consumes whatever follows the terminating zero-size chunk, capturing trailer lines if present.
    async fn finish_stream(&mut self) -> std::io::Result<()> {
        if self.has_trailers {
            let lines = read_trailer_lines(&mut self.reader).await?;
            if !lines.is_empty() {
                self.trailer_lines.lock().unwrap().extend(lines);
            }
        } else {
            let mut crlf = [0u8; 2];
            if self.reader.read_exact(&mut crlf).await.is_ok() && crlf != *b"\r\n" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid chunk terminator",
                ));
            }
        }
        Ok(())
    }
}

async fn read_trailer_lines<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
) -> std::io::Result<Vec<String>> {
    let mut lines = Vec::new();
    loop {
        let line = read_bounded_line(reader).await?;
        if line.is_empty() {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        lines.push(line.to_string());
    }
    Ok(lines)
}

/// Reads one line including its newline, failing once it exceeds `MAX_CHUNK_HEADER_LINE_BYTES`.
/// Returns an empty string at end of input.
async fn read_bounded_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
) -> std::io::Result<String> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break;
        }
        let newline_index = available.iter().position(|&byte| byte == b'\n');
        let consumed = newline_index.map_or(available.len(), |index| index + 1);
        line.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if line.len() > MAX_CHUNK_HEADER_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "chunk header line too long",
            ));
        }
        if newline_index.is_some() {
            break;
        }
    }
    String::from_utf8(line).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk line is not UTF-8")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn aws_chunked_headers(content_sha256: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(content_sha256),
        );
        headers
    }

    async fn decode_payload(wire: Vec<u8>) -> std::io::Result<Vec<u8>> {
        let headers = aws_chunked_headers("STREAMING-AWS4-HMAC-SHA256-PAYLOAD");
        let mut decoded = decode_request_body(&headers, Body::from(wire))
            .await
            .unwrap();
        let mut payload = Vec::new();
        decoded.reader.read_to_end(&mut payload).await?;
        Ok(payload)
    }

    #[tokio::test]
    async fn decodes_consecutive_chunks() {
        let wire = b"5;chunk-signature=aa\r\nhello\r\n6;chunk-signature=bb\r\n world\r\n0;chunk-signature=cc\r\n\r\n".to_vec();
        assert_eq!(decode_payload(wire).await.unwrap(), b"hello world");
    }

    #[tokio::test]
    async fn decodes_chunk_larger_than_any_fixed_buffer() {
        let payload: Vec<u8> = (0..9 * 1024 * 1024).map(|index| index as u8).collect();
        let mut wire = format!("{:x};chunk-signature=aa\r\n", payload.len()).into_bytes();
        wire.extend_from_slice(&payload);
        wire.extend_from_slice(b"\r\n0;chunk-signature=bb\r\n\r\n");
        assert_eq!(decode_payload(wire).await.unwrap(), payload);
    }

    #[tokio::test]
    async fn huge_declared_chunk_with_short_body_errors_without_allocating() {
        let error = decode_payload(b"FFFFFFFFF;chunk-signature=aa\r\nabc".to_vec())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn truncated_chunk_data_is_reported_as_truncated_body() {
        let error = decode_payload(b"5;chunk-signature=aa\r\nabc".to_vec())
            .await
            .unwrap_err();
        assert!(is_truncated_body(&error));
    }

    #[tokio::test]
    async fn oversized_chunk_header_line_errors() {
        let mut wire = b"5;".to_vec();
        wire.extend(std::iter::repeat_n(b'a', 16 * 1024));
        wire.extend_from_slice(b"\r\nhello\r\n0\r\n\r\n");
        let error = decode_payload(wire).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn trailers_are_captured_after_terminating_chunk() {
        let wire = b"3;chunk-signature=aa\r\nabc\r\n0;chunk-signature=bb\r\nx-amz-checksum-crc32:AAAA\r\nx-amz-trailer-signature:cc\r\n\r\n".to_vec();
        let headers = aws_chunked_headers("STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER");
        let mut decoded = decode_request_body(&headers, Body::from(wire))
            .await
            .unwrap();
        let trailer_lines = decoded.trailer_lines_handle().unwrap();
        let mut payload = Vec::new();
        decoded.reader.read_to_end(&mut payload).await.unwrap();
        assert_eq!(payload, b"abc");
        assert_eq!(
            *trailer_lines.lock().unwrap(),
            vec![
                "x-amz-checksum-crc32:AAAA".to_string(),
                "x-amz-trailer-signature:cc".to_string(),
            ]
        );
    }
}
