use crate::common::*;

/// Starts a fresh server holding `content` at `range-bucket/file.bin`. Returns the object URL
/// and the server handle; the caller must keep the handle alive or the server's data dir and
/// Postgres are dropped.
async fn start_with_object(content: Vec<u8>, headers: Vec<(&str, &str)>) -> (ServerHandle, String) {
    let server = start_server().await;
    s3_request("PUT", &format!("{}/range-bucket", server), vec![]).await;
    let object_url = format!("{}/range-bucket/file.bin", server);
    s3_request_with_headers("PUT", &object_url, content, headers).await;
    (server, object_url)
}

#[tokio::test]
async fn test_get_object_range_first_bytes() {
    let content: Vec<u8> = (0..1000).map(|i| (i % 256) as u8).collect();
    let (_server, object_url) = start_with_object(content.clone(), vec![]).await;

    let resp =
        s3_request_with_headers("GET", &object_url, vec![], vec![("range", "bytes=10-499")]).await;

    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers()["content-length"], "490");
    assert_eq!(resp.headers()["content-range"], "bytes 10-499/1000");
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
    assert!(resp.headers().contains_key("etag"));
    assert!(resp.headers().contains_key("last-modified"));
    assert!(resp.headers().contains_key("content-type"));
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), &content[10..500]);
}

#[tokio::test]
async fn test_get_object_range_suffix() {
    let content: Vec<u8> = (0u16..1000).map(|i| (i % 256) as u8).collect();
    let (_server, object_url) = start_with_object(content.clone(), vec![]).await;

    let resp =
        s3_request_with_headers("GET", &object_url, vec![], vec![("range", "bytes=-100")]).await;

    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers()["content-length"], "100");
    assert_eq!(resp.headers()["content-range"], "bytes 900-999/1000");
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), &content[900..1000]);
}

#[tokio::test]
async fn test_get_object_range_open_end() {
    let content: Vec<u8> = (0u16..1000).map(|i| (i % 256) as u8).collect();
    let (_server, object_url) = start_with_object(content.clone(), vec![]).await;

    let resp =
        s3_request_with_headers("GET", &object_url, vec![], vec![("range", "bytes=500-")]).await;

    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers()["content-length"], "500");
    assert_eq!(resp.headers()["content-range"], "bytes 500-999/1000");
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), &content[500..1000]);
}

#[tokio::test]
async fn test_get_object_range_clamp_beyond_end() {
    let content: Vec<u8> = (0..100).map(|i| (i % 256) as u8).collect();
    let (_server, object_url) = start_with_object(content.clone(), vec![]).await;

    let resp =
        s3_request_with_headers("GET", &object_url, vec![], vec![("range", "bytes=0-9999")]).await;

    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers()["content-length"], "100");
    assert_eq!(resp.headers()["content-range"], "bytes 0-99/100");
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), &content[..]);
}

#[tokio::test]
async fn test_get_object_range_invalid_416() {
    let content: Vec<u8> = (0..100).map(|i| (i % 256) as u8).collect();
    let (_server, object_url) = start_with_object(content, vec![]).await;

    let resp = s3_request_with_headers(
        "GET",
        &object_url,
        vec![],
        vec![("range", "bytes=5000-6000")],
    )
    .await;

    assert_eq!(resp.status(), 416);
}

#[tokio::test]
async fn test_get_object_no_range_has_accept_ranges() {
    let (_server, object_url) = start_with_object(b"hello".to_vec(), vec![]).await;

    let resp = s3_request_with_headers("GET", &object_url, vec![], vec![]).await;

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
}

#[tokio::test]
async fn test_head_object_accept_ranges() {
    let (_server, object_url) = start_with_object(b"hello".to_vec(), vec![]).await;

    let resp = s3_request_with_headers("HEAD", &object_url, vec![], vec![]).await;

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
}
