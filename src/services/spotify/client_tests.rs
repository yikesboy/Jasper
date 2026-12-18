use super::{SpotifyClient, SpotifyScanLimits};
use crate::services::http::MetadataHttpTimeouts;
use crate::services::spotify::SpotifyClientError;
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};
use url::Url;

const TOKEN: &str = r#"{"access_token":"access","expires_in":3600}"#;

struct MockSpotify {
    client: SpotifyClient,
    requests: JoinHandle<Vec<String>>,
}

impl MockSpotify {
    async fn start(refresh_token: Option<&str>, responses: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = SpotifyClient::with_endpoints(
            "client",
            "secret",
            refresh_token,
            &base,
            &format!("{base}/token"),
        );
        let requests = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0_u8; 4096];
                    let n = timeout(Duration::from_secs(5), stream.read(&mut buffer))
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(n > 0, "request ended before body was complete");
                    bytes.extend_from_slice(&buffer[..n]);
                    assert!(bytes.len() < 65536, "unexpectedly large test request");
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map(|value| value.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(bytes).unwrap());
                let body = body.replace("__BASE__", &base);
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        Self { client, requests }
    }

    async fn requests(self) -> Vec<String> {
        timeout(Duration::from_secs(10), self.requests)
            .await
            .unwrap()
            .unwrap()
    }
}

fn playlist() -> Url {
    Url::parse("https://open.spotify.com/playlist/test").unwrap()
}

fn form(request: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(request.split_once("\r\n\r\n").unwrap().1.as_bytes())
        .into_owned()
        .collect()
}

#[tokio::test]
async fn user_auth_fetches_current_items_and_paginates_with_bearer_token() {
    let mock = MockSpotify::start(
        Some("refresh & secret"),
        vec![
            (200, TOKEN.into()),
            (
                200,
                json!({"items": [
            {"item": {"name": "Africa", "artists": [{"name": "Toto"}]}},
            {"item": null}
        ], "next": "__BASE__/playlists/test/items?offset=2"})
                .to_string(),
            ),
            (
                200,
                json!({"items": [
            {"item": {"name": "Numb", "artists": [{"name": "Linkin Park"}]},
             "track": {"name": "Deprecated duplicate", "artists": []}}
        ], "next": null})
                .to_string(),
            ),
        ],
    )
    .await;

    let tracks = mock.client.get_playlist_tracks(playlist()).await.unwrap();
    assert_eq!(
        tracks
            .into_iter()
            .map(|track| track.into_search_query())
            .collect::<Vec<_>>(),
        ["Africa - Toto", "Numb - Linkin Park"]
    );
    let requests = mock.requests().await;
    assert!(requests[0].starts_with("POST /token "));
    assert!(requests[0].contains("Basic Y2xpZW50OnNlY3JldA=="));
    assert_eq!(
        form(&requests[0]),
        [
            ("grant_type".into(), "refresh_token".into()),
            ("refresh_token".into(), "refresh & secret".into())
        ]
    );
    assert!(requests[1].starts_with("GET /playlists/test/items "));
    assert!(requests[2].starts_with("GET /playlists/test/items?offset=2 "));
    for request in &requests[1..] {
        assert!(request.contains("Bearer access"));
        assert!(!request.contains("refresh & secret"));
        assert!(!request.contains("fields="));
    }
}

#[tokio::test]
async fn client_credentials_preserve_extended_quota_playlist_behavior() {
    let mock = MockSpotify::start(
        None,
        vec![
            (200, TOKEN.into()),
            (
                200,
                json!({"tracks": {"items": [
            {"track": {"name": "Africa", "artists": [{"name": "Toto"}]}}
        ], "next": "__BASE__/playlists/test/tracks?offset=1"}})
                .to_string(),
            ),
            (
                200,
                json!({"items": [{"track": null}], "next": null}).to_string(),
            ),
        ],
    )
    .await;

    assert_eq!(
        mock.client
            .get_playlist_tracks(playlist())
            .await
            .unwrap()
            .len(),
        1
    );
    let requests = mock.requests().await;
    assert_eq!(
        form(&requests[0]),
        [("grant_type".into(), "client_credentials".into())]
    );
    assert!(requests[1].starts_with("GET /playlists/test "));
    assert!(requests[2].starts_with("GET /playlists/test/tracks?offset=1 "));
}

#[tokio::test]
async fn metadata_only_is_an_access_error_not_an_empty_playlist() {
    let mock = MockSpotify::start(
        None,
        vec![
            (200, TOKEN.into()),
            (200, r#"{"name":"Restricted playlist"}"#.into()),
        ],
    )
    .await;
    let error = mock
        .client
        .get_playlist_tracks(playlist())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        SpotifyClientError::PlaylistContentsUnavailable
    ));
    assert!(error.to_string().contains("SPOTIFY_REFRESH_TOKEN"));
    assert_eq!(mock.requests().await.len(), 2);
}

#[tokio::test]
async fn forbidden_playlist_has_actionable_error_without_auth_fallback() {
    let mock = MockSpotify::start(
        Some("refresh"),
        vec![
            (200, TOKEN.into()),
            (403, r#"{"error":{"message":"Forbidden"}}"#.into()),
        ],
    )
    .await;
    let error = mock
        .client
        .get_playlist_tracks(playlist())
        .await
        .unwrap_err();
    assert!(matches!(error, SpotifyClientError::PlaylistAccessDenied));
    assert!(error.to_string().contains("own or collaborate"));
    assert_eq!(mock.requests().await.len(), 2);
}

#[tokio::test]
async fn revoked_refresh_token_requires_reauthorization_without_fallback() {
    let mock = MockSpotify::start(
        Some("private-refresh"),
        vec![(
            400,
            r#"{"error":"invalid_grant","error_description":"private-refresh"}"#.into(),
        )],
    )
    .await;
    let error = mock
        .client
        .get_playlist_tracks(playlist())
        .await
        .unwrap_err();
    assert!(matches!(error, SpotifyClientError::ReauthorizationRequired));
    assert!(!error.to_string().contains("private-refresh"));
    assert_eq!(mock.requests().await.len(), 1);
}

#[tokio::test]
async fn refresh_token_rotation_is_shared_and_missing_replacement_keeps_last_token() {
    let mock = MockSpotify::start(
        Some("original"),
        vec![
            (
                200,
                json!({"access_token": "first", "expires_in": 3600, "refresh_token": "rotated"})
                    .to_string(),
            ),
            (200, TOKEN.into()),
            (200, TOKEN.into()),
        ],
    )
    .await;
    let clone = mock.client.clone();
    assert_eq!(mock.client.get_bearer_token().await.unwrap(), "first");
    for _ in 0..2 {
        clone.auth.lock().await.bearer_token = None;
        assert_eq!(clone.get_bearer_token().await.unwrap(), "access");
    }
    let requests = mock.requests().await;
    assert_eq!(form(&requests[0])[1].1, "original");
    assert_eq!(form(&requests[1])[1].1, "rotated");
    assert_eq!(form(&requests[2])[1].1, "rotated");
}

#[tokio::test]
async fn concurrent_clones_share_one_token_refresh() {
    let mock = MockSpotify::start(Some("refresh"), vec![(200, TOKEN.into())]).await;
    let clone = mock.client.clone();
    let (first, second) = tokio::join!(mock.client.get_bearer_token(), clone.get_bearer_token());
    assert_eq!(first.unwrap(), "access");
    assert_eq!(second.unwrap(), "access");
    assert_eq!(mock.requests().await.len(), 1);
}

#[tokio::test]
async fn zero_token_lifetime_is_rejected_instead_of_caching_invalid_credentials() {
    let mock = MockSpotify::start(
        Some("refresh"),
        vec![(
            200,
            json!({"access_token": "access", "expires_in": 0}).to_string(),
        )],
    )
    .await;
    assert!(matches!(
        mock.client.get_bearer_token().await,
        Err(SpotifyClientError::InvalidTokenLifetime)
    ));
    assert_eq!(mock.requests().await.len(), 1);
}

async fn read_one_request(stream: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0_u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                break;
            }
        }
    }
}

#[tokio::test]
async fn token_request_stalled_headers_times_out_and_releases_auth_lock() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        // First request: accept and never send response headers.
        let (mut stalled_stream, _) = listener.accept().await.unwrap();
        read_one_request(&mut stalled_stream).await;

        // Second request: respond with a valid token to prove the auth mutex was released.
        let (mut healthy_stream, _) = listener.accept().await.unwrap();
        read_one_request(&mut healthy_stream).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOKEN}",
            TOKEN.len()
        );
        healthy_stream.write_all(response.as_bytes()).await.unwrap();

        let _ = done_rx.await;
    });

    let client = SpotifyClient::with_config(
        "client",
        "secret",
        Some("refresh"),
        &base,
        &format!("{base}/token"),
        MetadataHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
            request: Duration::from_millis(250),
        },
        SpotifyScanLimits::default(),
    );

    let error = client.get_bearer_token().await.unwrap_err();
    match error {
        SpotifyClientError::AuthenticationRequestFailed(source) => assert!(source.is_timeout()),
        other => panic!("expected AuthenticationRequestFailed timeout, got {other:?}"),
    }

    assert_eq!(client.get_bearer_token().await.unwrap(), "access");
    let _ = done_tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn playlist_response_stalled_mid_body_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        // 1. Token response succeeds.
        let (mut token_stream, _) = listener.accept().await.unwrap();
        read_one_request(&mut token_stream).await;
        let token_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOKEN}",
            TOKEN.len()
        );
        token_stream
            .write_all(token_response.as_bytes())
            .await
            .unwrap();

        // 2. Playlist response sends headers + partial JSON body, then stalls.
        let (mut playlist_stream, _) = listener.accept().await.unwrap();
        read_one_request(&mut playlist_stream).await;
        playlist_stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{\"items\":[",
            )
            .await
            .unwrap();
        let _ = done_rx.await;
    });

    let client = SpotifyClient::with_config(
        "client",
        "secret",
        Some("refresh"),
        &base,
        &format!("{base}/token"),
        MetadataHttpTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_millis(120),
            request: Duration::from_secs(5),
        },
        SpotifyScanLimits::default(),
    );

    let error = client.get_playlist_tracks(playlist()).await.unwrap_err();
    match error {
        SpotifyClientError::InvalidPlaylistResponse(source) => assert!(source.is_timeout()),
        other => panic!("expected InvalidPlaylistResponse timeout, got {other:?}"),
    }

    let _ = done_tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn playlist_pagination_stops_at_max_pages_and_max_tracks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let request_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_ref = std::sync::Arc::clone(&request_count);
    let server_base = base.clone();

    let server = tokio::spawn(async move {
        // 1. Token response
        let (mut token_stream, _) = listener.accept().await.unwrap();
        read_one_request(&mut token_stream).await;
        let token_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOKEN}",
            TOKEN.len()
        );
        token_stream
            .write_all(token_response.as_bytes())
            .await
            .unwrap();

        // 2. Serve infinite pages of 2 tracks each.
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            read_one_request(&mut stream).await;
            let page_idx = count_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = json!({
                "items": [
                    {"item": {"name": format!("Song {page_idx}a"), "artists": [{"name": "Artist"}]}},
                    {"item": {"name": format!("Song {page_idx}b"), "artists": [{"name": "Artist"}]}}
                ],
                "next": format!("{server_base}/playlists/test/items?page={}", page_idx + 1)
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    // Cap by max_pages = 2 (should fetch 2 pages = 4 tracks, never page 3).
    let client = SpotifyClient::with_config(
        "client",
        "secret",
        Some("refresh"),
        &base,
        &format!("{base}/token"),
        MetadataHttpTimeouts::default(),
        SpotifyScanLimits {
            max_pages: 2,
            max_tracks: 100,
        },
    );
    let tracks = client.get_playlist_tracks(playlist()).await.unwrap();
    assert_eq!(tracks.len(), 4);
    assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 2);

    // Cap by max_tracks = 3 (should fetch 2 pages and truncate to 3 tracks).
    let client_track_capped = SpotifyClient::with_config(
        "client",
        "secret",
        Some("refresh"),
        &base,
        &format!("{base}/token"),
        MetadataHttpTimeouts::default(),
        SpotifyScanLimits {
            max_pages: 10,
            max_tracks: 3,
        },
    );
    // Reuse token by seeding bearer_token directly so we don't need another /token call.
    client_track_capped.auth.lock().await.bearer_token = Some((
        "access".to_string(),
        std::time::Instant::now() + Duration::from_secs(3600),
    ));
    let tracks = client_track_capped
        .get_playlist_tracks(playlist())
        .await
        .unwrap();
    assert_eq!(tracks.len(), 3);
    assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 4);

    server.abort();
}
