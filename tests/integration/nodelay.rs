use tokio::net::TcpStream;

#[tokio::test]
async fn test_bound_listener_sets_nodelay_on_accepted_connections() {
    let listener = maxio::server::bind_nodelay_listener("127.0.0.1:0")
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();

    let _client = TcpStream::connect(address).await.unwrap();
    let (accepted, _) = listener.accept().await.unwrap();

    assert!(accepted.nodelay().unwrap());
}
