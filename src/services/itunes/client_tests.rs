use super::ItunesClient;
use crate::services::http::MetadataHttpTimeouts;
use crate::services::itunes::ItunesClientError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

async fn read_request_headers(stream: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0_u8; 1024];
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
}

#[tokio::test]
async fn search_stalled_headers_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request_headers(&mut stream).await;
        let _ = done_rx.await;
    });

    let client = ItunesClient::with_timeouts(
        Some(&base_url),
        MetadataHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
            request: Duration::from_millis(250),
        },
    );

    let error = client
        .search_preview_track("Africa - Toto")
        .await
        .unwrap_err();
    match error {
        ItunesClientError::RequestFailed(source) => assert!(source.is_timeout()),
        other => panic!("expected RequestFailed timeout, got {other:?}"),
    }

    let _ = done_tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn search_stalled_mid_body_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request_headers(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{\"results\":[",
            )
            .await
            .unwrap();
        let _ = done_rx.await;
    });

    let client = ItunesClient::with_timeouts(
        Some(&base_url),
        MetadataHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
            request: Duration::from_secs(5),
        },
    );

    let error = client
        .search_preview_track("Africa - Toto")
        .await
        .unwrap_err();
    match error {
        ItunesClientError::InvalidResponseBody(source) => assert!(source.is_timeout()),
        other => panic!("expected InvalidResponseBody timeout, got {other:?}"),
    }

    let _ = done_tx.send(());
    server.await.unwrap();
}
