use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::HeaderMap;
use futures::TryStreamExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

use crate::storage::ByteStream;

/// Marks an I/O error as a body that ended before its declared length or framing was complete.
#[derive(Debug, thiserror::Error)]
#[error("request body ended early")]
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

/// Marks an I/O error as a body whose aws-chunked framing is malformed, which is a client mistake.
#[derive(Debug, thiserror::Error)]
#[error("request body has malformed aws-chunked framing")]
struct MalformedBodyError;

/// Builds the I/O error for malformed aws-chunked framing. Callers map it to `InvalidRequest`.
fn malformed_body_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, MalformedBodyError)
}

/// True when `error` reports malformed aws-chunked framing rather than a transport failure.
pub fn is_malformed_body(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<MalformedBodyError>())
}

/// Turns a connection closed before the declared Content-Length arrived into a truncated-body
/// error. The HTTP layer buries that as an `UnexpectedEof` I/O error in the cause chain.
fn request_body_read_error(error: axum::Error) -> std::io::Error {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        if current
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::UnexpectedEof)
        {
            return truncated_body_error();
        }
        cause = current.source();
    }
    std::io::Error::new(std::io::ErrorKind::Other, error)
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

    fn decode(self, body: Body) -> DecodedRequestBody {
        let stream = body.into_data_stream();
        let raw_reader = tokio_util::io::StreamReader::new(stream.map_err(request_body_read_error));

        match self {
            Self::Raw => DecodedRequestBody {
                reader: Box::pin(raw_reader),
                trailer_lines: None,
            },
            Self::AwsChunked { trailers } => {
                let trailer_lines = Arc::new(Mutex::new(Vec::new()));
                let capture = Arc::clone(&trailer_lines);
                let chunked = futures::stream::try_unfold(
                    AwsChunkState {
                        reader: tokio::io::BufReader::new(raw_reader),
                        has_trailers: trailers,
                        bytes_left_in_chunk: 0,
                    },
                    move |state| {
                        let capture = Arc::clone(&capture);
                        async move {
                            let (chunk, state, lines) = read_aws_chunk(state).await?;
                            if !lines.is_empty() {
                                capture.lock().unwrap().extend(lines);
                            }
                            Ok::<_, std::io::Error>(chunk.map(|c| (bytes::Bytes::from(c), state)))
                        }
                    },
                );
                DecodedRequestBody {
                    reader: Box::pin(tokio_util::io::StreamReader::new(chunked)),
                    trailer_lines: Some(trailer_lines),
                }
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

pub fn decode_request_body(headers: &HeaderMap, body: Body) -> DecodedRequestBody {
    RequestBodyEncoding::from_headers(headers).decode(body)
}

/// Largest slice of one chunk's data buffered at a time. Memory use then never depends on the
/// size the client declares in a chunk header.
const MAX_CHUNK_PIECE_BYTES: usize = 256 * 1024;
/// Longest chunk header or trailer line accepted, including its line ending.
const MAX_FRAMING_LINE_BYTES: usize = 16 * 1024;
/// Longest trailer block accepted across all of its lines.
const MAX_TRAILER_BLOCK_BYTES: usize = 64 * 1024;

/// Decoding state carried from one aws-chunked step to the next.
struct AwsChunkState<R> {
    reader: tokio::io::BufReader<R>,
    has_trailers: bool,
    /// Data bytes of the current chunk not yet emitted. Zero means the next step reads a chunk header.
    bytes_left_in_chunk: usize,
}

/// Reads one line including its `\n`, failing once it passes `limit` bytes so an unterminated
/// line cannot grow without bound. Returns an empty vector at end of input.
async fn read_framing_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(line);
        }
        let (consumed, reached_newline) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if line.len() + consumed > limit {
            return Err(malformed_body_error());
        }
        line.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if reached_newline {
            return Ok(line);
        }
    }
}

async fn read_trailer_lines<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
) -> std::io::Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut block_bytes = 0;
    loop {
        let line = read_framing_line(reader, MAX_FRAMING_LINE_BYTES).await?;
        if line.is_empty() {
            break;
        }
        block_bytes += line.len();
        if block_bytes > MAX_TRAILER_BLOCK_BYTES {
            return Err(malformed_body_error());
        }
        let text = std::str::from_utf8(&line)
            .map_err(|_| malformed_body_error())?
            .trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            break;
        }
        lines.push(text.to_string());
    }
    Ok(lines)
}

/// Emits the next piece of request data, reading a chunk header first when the previous chunk
/// is finished. Returns `None` once the final zero-length chunk has been consumed, together with
/// any trailer lines it carried.
async fn read_aws_chunk<R: tokio::io::AsyncRead + Unpin>(
    mut state: AwsChunkState<R>,
) -> std::io::Result<(Option<Vec<u8>>, AwsChunkState<R>, Vec<String>)> {
    if state.bytes_left_in_chunk == 0 {
        let line = read_framing_line(&mut state.reader, MAX_FRAMING_LINE_BYTES).await?;
        if line.is_empty() {
            return Err(truncated_body_error());
        }
        let line = std::str::from_utf8(&line)
            .map_err(|_| malformed_body_error())?
            .trim_end_matches(|c| c == '\r' || c == '\n');
        let size_str = line.split(';').next().unwrap_or("0");
        let chunk_size =
            usize::from_str_radix(size_str.trim(), 16).map_err(|_| malformed_body_error())?;
        if chunk_size == 0 {
            let trailer_lines = if state.has_trailers {
                read_trailer_lines(&mut state.reader).await?
            } else {
                let mut crlf = [0u8; 2];
                if state.reader.read_exact(&mut crlf).await.is_ok() && crlf != *b"\r\n" {
                    return Err(malformed_body_error());
                }
                Vec::new()
            };
            return Ok((None, state, trailer_lines));
        }
        state.bytes_left_in_chunk = chunk_size;
    }
    let piece_size = state.bytes_left_in_chunk.min(MAX_CHUNK_PIECE_BYTES);
    let mut piece = vec![0u8; piece_size];
    state
        .reader
        .read_exact(&mut piece)
        .await
        .map_err(truncated_on_eof)?;
    state.bytes_left_in_chunk -= piece_size;
    if state.bytes_left_in_chunk == 0 {
        let mut crlf = [0u8; 2];
        state
            .reader
            .read_exact(&mut crlf)
            .await
            .map_err(truncated_on_eof)?;
        if crlf != *b"\r\n" {
            return Err(malformed_body_error());
        }
    }
    Ok((Some(piece), state, Vec::new()))
}
