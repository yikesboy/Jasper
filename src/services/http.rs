use reqwest::Client;
use std::time::Duration;

pub const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const METADATA_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub const STREAMING_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const STREAMING_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub struct MetadataHttpTimeouts {
    pub connect: Duration,
    pub read: Duration,
    pub request: Duration,
}

impl Default for MetadataHttpTimeouts {
    fn default() -> Self {
        Self {
            connect: METADATA_CONNECT_TIMEOUT,
            read: METADATA_READ_TIMEOUT,
            request: METADATA_REQUEST_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StreamingHttpTimeouts {
    pub connect: Duration,
    pub read: Duration,
}

impl Default for StreamingHttpTimeouts {
    fn default() -> Self {
        Self {
            connect: STREAMING_CONNECT_TIMEOUT,
            read: STREAMING_READ_TIMEOUT,
        }
    }
}

pub fn build_metadata_client(timeouts: MetadataHttpTimeouts) -> Client {
    Client::builder()
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.read)
        .timeout(timeouts.request)
        .build()
        .expect("default rustls metadata HTTP client configuration is valid")
}

/// Builds an HTTP client suited for audio preview streaming: enforces connect
/// and read-stall timeouts without a short total-request deadline that could
/// terminate healthy streaming.
pub fn build_streaming_client(timeouts: StreamingHttpTimeouts) -> Client {
    Client::builder()
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.read)
        .build()
        .expect("default rustls streaming HTTP client configuration is valid")
}

#[cfg(test)]
mod tests {
    use super::{StreamingHttpTimeouts, build_streaming_client};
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
    async fn streaming_client_times_out_on_stalled_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_headers(&mut stream).await;
            let _ = done_rx.await;
        });

        let client = build_streaming_client(StreamingHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
        });

        let error = client
            .get(format!("http://{addr}/preview.m4a"))
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout());

        let _ = done_tx.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_client_times_out_on_mid_body_stall() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_headers(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npartial-audio",
                )
                .await
                .unwrap();
            let _ = done_rx.await;
        });

        let client = build_streaming_client(StreamingHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
        });

        let response = client
            .get(format!("http://{addr}/preview.m4a"))
            .send()
            .await
            .unwrap();
        let error = response.bytes().await.unwrap_err();
        assert!(error.is_timeout());

        let _ = done_tx.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_client_allows_healthy_streaming_longer_than_read_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Stream 6 chunks spaced 45ms apart (~270ms total) with a 150ms read-stall timeout.
        let chunk = b"0123456789";
        let total_len = chunk.len() * 6;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_headers(&mut stream).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(45)).await;
                stream.write_all(chunk).await.unwrap();
            }
        });

        let client = build_streaming_client(StreamingHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(150),
        });

        let body = client
            .get(format!("http://{addr}/preview.m4a"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body.len(), total_len);
        server.await.unwrap();
    }
}
