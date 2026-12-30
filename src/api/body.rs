use axum::body::Body;
use tokio_util::io::ReaderStream;

use crate::storage::ByteStream;

/// Largest read buffer a streamed body uses; longer bodies are read in chunks of this size.
const MAX_STREAM_BUFFER_BYTES: u64 = 256 * 1024;

/// Wraps an object reader as a streaming response body.
///
/// The read buffer is sized to `length` (capped at 256 KiB, floored at 1 byte) so small
/// objects don't allocate a full chunk buffer per request. `length` must be the number of
/// bytes `reader` yields, since it is also the size of the response's `Content-Length`.
pub(crate) fn stream_body(reader: ByteStream, length: u64) -> Body {
    let capacity = length.clamp(1, MAX_STREAM_BUFFER_BYTES) as usize;
    Body::from_stream(ReaderStream::with_capacity(reader, capacity))
}
