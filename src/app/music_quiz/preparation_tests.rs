use super::{MusicQuizPreparationService, PreparationLimits};
use crate::commands::MusicQuizCommandError;
use crate::services::http::MetadataHttpTimeouts;
use crate::services::itunes::ItunesClient;
use crate::services::spotify::{SpotifyClient, SpotifyScanLimits};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;

const TOKEN: &str = r#"{"access_token":"access","expires_in":3600}"#;

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0_u8; 4096];
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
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
                return Some(String::from_utf8(bytes).unwrap());
            }
        }
    }
}

fn playlist_url() -> Url {
    Url::parse("https://open.spotify.com/playlist/test").unwrap()
}

fn spotify_tracks_json(count: usize) -> String {
    let items: Vec<_> = (0..count)
        .map(|i| {
            json!({
                "item": {
                    "name": format!("Track {i}"),
                    "artists": [{"name": format!("Artist {i}")}]
                }
            })
        })
        .collect();
    json!({"items": items, "next": null}).to_string()
}

async fn start_spotify_server(
    playlist_body: String,
) -> (SpotifyClient, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let client = SpotifyClient::with_config(
        "client",
        "secret",
        Some("refresh"),
        &base,
        &format!("{base}/token"),
        MetadataHttpTimeouts::default(),
        SpotifyScanLimits::default(),
    );

    let handle = tokio::spawn(async move {
        for body in [TOKEN.to_string(), playlist_body] {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            if read_http_request(&mut stream).await.is_none() {
                break;
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    (client, handle)
}

#[tokio::test]
async fn preparation_times_out_and_cancels_in_flight_http_work() {
    let (spotify, spotify_server) = start_spotify_server(spotify_tracks_json(5)).await;

    let itunes_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let itunes_base = format!("http://{}", itunes_listener.local_addr().unwrap());
    let (peer_closed_tx, peer_closed_rx) = oneshot::channel();

    let itunes_server = tokio::spawn(async move {
        let (mut stream, _) = itunes_listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        // Stall until the client cancels the request and closes its socket.
        let mut buf = [0_u8; 64];
        let closed = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await;
        let _ = peer_closed_tx.send(matches!(closed, Ok(Ok(0)) | Ok(Err(_))));
    });

    let itunes = ItunesClient::with_timeouts(
        Some(&itunes_base),
        MetadataHttpTimeouts {
            connect: Duration::from_secs(5),
            read: Duration::from_secs(5),
            request: Duration::from_secs(5),
        },
    );

    let error = MusicQuizPreparationService::fetch_quiz_tracks_with_limits(
        &spotify,
        &itunes,
        playlist_url(),
        2,
        PreparationLimits {
            total_timeout: Duration::from_millis(120),
            max_preview_lookups: 10,
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(error, MusicQuizCommandError::PreparationTimedOut));
    assert!(
        peer_closed_rx.await.unwrap(),
        "cancelling preparation should drop the in-flight HTTP request"
    );
    spotify_server.abort();
    itunes_server.await.unwrap();
}

#[tokio::test]
async fn preparation_caps_itunes_lookups_on_large_unpreviewable_playlist() {
    let (spotify, spotify_server) = start_spotify_server(spotify_tracks_json(15)).await;

    let itunes_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let itunes_base = format!("http://{}", itunes_listener.local_addr().unwrap());
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let count_ref = Arc::clone(&lookup_count);

    let itunes_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = itunes_listener.accept().await else {
                break;
            };
            if read_http_request(&mut stream).await.is_none() {
                continue;
            }
            count_ref.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"results":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let itunes = ItunesClient::new(Some(&itunes_base));

    let error = MusicQuizPreparationService::fetch_quiz_tracks_with_limits(
        &spotify,
        &itunes,
        playlist_url(),
        3,
        PreparationLimits {
            total_timeout: Duration::from_secs(5),
            max_preview_lookups: 4,
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(
        error,
        MusicQuizCommandError::PlaylistContainsNotEnoughPreviewableSongs {
            expected: 3,
            actual: 0
        }
    ));
    assert_eq!(lookup_count.load(Ordering::SeqCst), 4);

    spotify_server.abort();
    itunes_server.abort();
}

#[tokio::test]
async fn preparation_stops_scanning_once_enough_previewable_tracks_are_found() {
    let (spotify, spotify_server) = start_spotify_server(spotify_tracks_json(10)).await;

    let itunes_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let itunes_base = format!("http://{}", itunes_listener.local_addr().unwrap());
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let count_ref = Arc::clone(&lookup_count);

    let itunes_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = itunes_listener.accept().await else {
                break;
            };
            if read_http_request(&mut stream).await.is_none() {
                continue;
            }
            let n = count_ref.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "results": [{
                    "artistName": format!("Artist {n}"),
                    "trackName": format!("Track {n}"),
                    "previewUrl": format!("https://example.com/preview-{n}.m4a")
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let itunes = ItunesClient::new(Some(&itunes_base));

    let tracks = MusicQuizPreparationService::fetch_quiz_tracks_with_limits(
        &spotify,
        &itunes,
        playlist_url(),
        2,
        PreparationLimits {
            total_timeout: Duration::from_secs(5),
            max_preview_lookups: 8,
        },
    )
    .await
    .unwrap();

    assert_eq!(tracks.len(), 2);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 2);

    spotify_server.abort();
    itunes_server.abort();
}
