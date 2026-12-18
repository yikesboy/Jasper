use super::{GameState, GameStateError, message, quiz};
use crate::games::music_quiz::MusicQuizHandle;
use serenity::{
    all::{ChannelId, GuildId, Message, UserId},
    http::{Http, HttpBuilder},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

struct Feedback {
    http: Http,
    requests: Arc<AtomicUsize>,
    server: JoinHandle<()>,
}

impl Feedback {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0_u8; 4096];
                    let n = stream.read(&mut buffer).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                    assert!(bytes.len() < 65536);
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
                // Feedback failures are already nonfatal. A valid Discord error
                // exercises HTTP routing without requiring a message fixture.
                let body = r#"{"code":50013,"message":"Test feedback denied"}"#;
                let response = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let http = HttpBuilder::new("test-token")
            .client(
                reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap(),
            )
            .proxy(proxy)
            .ratelimiter_disabled(true)
            .build();
        Self {
            http,
            requests,
            server,
        }
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for Feedback {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn assert_ignored(
    state: &GameState,
    feedback: &Feedback,
    msg: &Message,
    quiz: &MusicQuizHandle,
) {
    let scores = quiz.leaderboard().await;
    let round = quiz.round_completion().await;
    let requests = feedback.count();
    state.handle_message(&feedback.http, msg).await.unwrap();
    assert_eq!(quiz.leaderboard().await, scores);
    assert_eq!(quiz.round_completion().await, round);
    assert_eq!(
        feedback.count(),
        requests,
        "ignored chat must not produce Discord requests"
    );
}

#[tokio::test]
async fn unrelated_channels_cannot_score_or_trigger_incorrect_guess_reactions() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
        .unwrap();

    for channel in [3, 4, 5] {
        for content in ["Toto Africa", "Africa", "Toto", "wrong"] {
            let mut msg = message(GuildId::new(1), content);
            msg.channel_id = ChannelId::new(channel);
            assert_ignored(&state, &feedback, &msg, &quiz).await;
        }
    }
}

#[tokio::test]
async fn other_guild_is_ignored_even_when_message_channel_matches() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
        .unwrap();
    assert_ignored(
        &state,
        &feedback,
        &message(GuildId::new(9), "Toto Africa"),
        &quiz,
    )
    .await;
}

#[tokio::test]
async fn direct_messages_are_ignored() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
        .unwrap();
    let mut msg = message(GuildId::new(1), "Toto Africa");
    msg.guild_id = None;
    assert_ignored(&state, &feedback, &msg, &quiz).await;
}

#[tokio::test]
async fn inactive_guild_does_not_generate_feedback() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    assert_ignored(
        &state,
        &feedback,
        &message(GuildId::new(1), "Toto Africa"),
        &quiz,
    )
    .await;
}

#[tokio::test]
async fn registered_channel_still_scores_and_sends_feedback() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
        .unwrap();
    for content in ["wrong", "Africa", "Toto"] {
        state
            .handle_message(&feedback.http, &message(GuildId::new(1), content))
            .await
            .unwrap();
    }
    assert_eq!(feedback.count(), 3);
    assert_eq!(quiz.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test]
async fn quiz_in_a_thread_accepts_only_that_exact_thread() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(10), quiz.clone())
        .unwrap();
    // Parent channel and sibling thread are distinct IDs, neither is eligible.
    for channel in [2, 11] {
        let mut msg = message(GuildId::new(1), "Toto Africa");
        msg.channel_id = ChannelId::new(channel);
        assert_ignored(&state, &feedback, &msg, &quiz).await;
    }
    let mut msg = message(GuildId::new(1), "Toto Africa");
    msg.channel_id = ChannelId::new(10);
    state.handle_message(&feedback.http, &msg).await.unwrap();
    assert_eq!(feedback.count(), 1);
    assert_eq!(quiz.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test]
async fn replacing_a_game_replaces_its_channel_binding() {
    let state = GameState::new();
    let original = quiz("Africa").await;
    let replacement = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), original.clone())
        .unwrap();
    state.end_game(GuildId::new(1));
    state
        .start_quiz(GuildId::new(1), ChannelId::new(8), replacement.clone())
        .unwrap();
    assert_ignored(
        &state,
        &feedback,
        &message(GuildId::new(1), "Toto Africa"),
        &replacement,
    )
    .await;
    let mut msg = message(GuildId::new(1), "Toto Africa");
    msg.channel_id = ChannelId::new(8);
    state.handle_message(&feedback.http, &msg).await.unwrap();
    assert_eq!(feedback.count(), 1);
    assert_eq!(replacement.leaderboard().await, vec![(UserId::new(1), 3)]);
    assert_eq!(original.leaderboard().await, vec![(UserId::new(1), 0)]);
}

#[tokio::test]
async fn guilds_keep_independent_channel_bindings() {
    let state = GameState::new();
    let first = quiz("Africa").await;
    let second = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), first.clone())
        .unwrap();
    state
        .start_quiz(GuildId::new(9), ChannelId::new(8), second.clone())
        .unwrap();
    for (guild, wrong_channel, quiz) in [(1, 8, &first), (9, 2, &second)] {
        let mut msg = message(GuildId::new(guild), "Toto Africa");
        msg.channel_id = ChannelId::new(wrong_channel);
        assert_ignored(&state, &feedback, &msg, quiz).await;
    }
    for (guild, channel) in [(1, 2), (9, 8)] {
        let mut msg = message(GuildId::new(guild), "Toto Africa");
        msg.channel_id = ChannelId::new(channel);
        state.handle_message(&feedback.http, &msg).await.unwrap();
    }
    assert_eq!(feedback.count(), 2);
    assert_eq!(first.leaderboard().await, vec![(UserId::new(1), 3)]);
    assert_eq!(second.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test]
async fn rejected_duplicate_cannot_change_the_registered_channel() {
    let state = GameState::new();
    let original = quiz("Africa").await;
    let duplicate = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), original.clone())
        .unwrap();
    assert!(matches!(
        state.start_quiz(GuildId::new(1), ChannelId::new(8), duplicate.clone()),
        Err(GameStateError::GameAlreadyActiveInServer)
    ));
    let mut msg = message(GuildId::new(1), "Toto Africa");
    msg.channel_id = ChannelId::new(8);
    assert_ignored(&state, &feedback, &msg, &original).await;
    state
        .handle_message(&feedback.http, &message(GuildId::new(1), "Toto Africa"))
        .await
        .unwrap();
    assert_eq!(original.leaderboard().await, vec![(UserId::new(1), 3)]);
    assert_eq!(duplicate.leaderboard().await, vec![(UserId::new(1), 0)]);
}

#[path = "participant_scope_tests.rs"]
mod participant_tests;
