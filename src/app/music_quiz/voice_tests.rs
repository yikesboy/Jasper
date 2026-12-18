use super::{DisconnectObserver, cleanup_songbird_call, join_songbird};
use crate::app::music_quiz::supervisor::{
    CleanupPolicy, SessionCleanup, SessionSupervisor, WorkerExit,
};
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::{MusicQuizHandle, quiz::MusicQuiz};
use crate::games::state::{GameState, SessionPhase};
use serenity::all::{ChannelId, GuildId, UserId, VoiceState};
use serenity::async_trait;
use serenity::futures::StreamExt;
use serenity::futures::channel::mpsc::{UnboundedReceiver, unbounded};
use serenity::gateway::{ShardRunnerMessage, VoiceGatewayManager};
use songbird::driver::retry::Retry;
use songbird::{Config, Event, EventContext, EventHandler, Songbird};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

struct SongbirdCleanup {
    songbird: Arc<Songbird>,
    guild_id: GuildId,
}

#[async_trait]
impl SessionCleanup for SongbirdCleanup {
    async fn cleanup_voice(&self) -> Result<(), MusicQuizCommandError> {
        cleanup_songbird_call(&self.songbird, self.guild_id).await
    }

    async fn notify_failure(
        &self,
        _error: &MusicQuizCommandError,
    ) -> Result<(), MusicQuizCommandError> {
        Ok(())
    }

    async fn notify_cancelled(&self) -> Result<(), MusicQuizCommandError> {
        Ok(())
    }
}

async fn test_songbird() -> (Arc<Songbird>, UnboundedReceiver<ShardRunnerMessage>) {
    let retry = Retry {
        retry_limit: Some(std::num::NonZeroU8::MIN),
        ..Default::default()
    };
    let mut config = Config::default();
    config.gateway_timeout = Some(Duration::from_millis(150).into());
    config.driver_timeout = Some(Duration::from_millis(150).into());
    config.driver_retry = retry;

    let songbird = Songbird::serenity_from_config(config);
    songbird.initialise(1, UserId::new(999)).await;
    let (tx, rx) = unbounded();
    songbird.register_shard(0, tx).await;
    (songbird, rx)
}

fn bot_voice_state(guild_id: GuildId, channel_id: ChannelId) -> VoiceState {
    serde_json::from_value(serde_json::json!({
        "guild_id": guild_id.get().to_string(),
        "channel_id": channel_id.get().to_string(),
        "user_id": "999",
        "session_id": "test-session",
        "deaf": false,
        "mute": false,
        "self_deaf": false,
        "self_mute": false,
        "self_video": false,
        "suppress": false
    }))
    .unwrap()
}

fn quiz_handle() -> MusicQuizHandle {
    MusicQuizHandle::new(MusicQuiz::new(1, vec![UserId::new(1)]))
}

async fn wait_until_idle(game_state: &GameState) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while game_state.active_task_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("supervised task did not finish in time");
}

#[tokio::test]
async fn disconnect_observer_signals_disconnect_and_cancels_itself() {
    let (tx, rx) = watch::channel(false);
    let observer = DisconnectObserver(tx);

    let action = observer.act(&EventContext::Track(&[])).await;

    assert_eq!(action, Some(Event::Cancel));
    assert!(*rx.borrow());
}

#[tokio::test]
async fn cleanup_songbird_call_is_idempotent_when_no_call_exists() {
    let (songbird, _rx) = test_songbird().await;
    let guild_id = GuildId::new(500);

    assert_eq!(songbird.iter().count(), 0);
    cleanup_songbird_call(&songbird, guild_id).await.unwrap();
    assert_eq!(songbird.iter().count(), 0);
}

#[tokio::test]
async fn gateway_stage_success_followed_by_driver_rejection_removes_partial_songbird_call() {
    let (songbird, mut shard_rx) = test_songbird().await;
    let guild_id = GuildId::new(501);
    let voice_channel_id = ChannelId::new(601);

    // Local listener accepts and immediately closes, causing Songbird's voice WebSocket
    // driver stage to fail/reject after the gateway stage succeeds.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let reject_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });

    let game_state = Arc::new(GameState::new());
    let join_songbird_ref = Arc::clone(&songbird);
    let (disconnect_tx, _disconnect_rx) = watch::channel(false);
    let start_task = tokio::spawn({
        let game_state = Arc::clone(&game_state);
        let cleanup = Arc::new(SongbirdCleanup {
            songbird: Arc::clone(&songbird),
            guild_id,
        });
        async move {
            SessionSupervisor {
                game_state,
                guild_id,
                channel_id: ChannelId::new(701),
                quiz: quiz_handle(),
                cleanup,
                policy: CleanupPolicy {
                    leave_timeout: Duration::from_secs(2),
                    notify_timeout: Duration::from_secs(2),
                    retry_backoff: Duration::from_millis(20),
                    max_attempts: 2,
                },
            }
            .start(
                async move {
                    join_songbird(
                        &join_songbird_ref,
                        guild_id,
                        voice_channel_id,
                        disconnect_tx,
                    )
                    .await
                },
                |_cancel| async { WorkerExit::Completed },
            )
            .await
        }
    });

    // Wait for Songbird's outgoing gateway join request, then complete the gateway stage.
    let join_msg = tokio::time::timeout(Duration::from_secs(2), shard_rx.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(join_msg, ShardRunnerMessage::Message(_)));
    assert_eq!(
        songbird.iter().count(),
        1,
        "Songbird allocates a Call before driver join finishes"
    );

    songbird
        .state_update(guild_id, &bot_voice_state(guild_id, voice_channel_id))
        .await;
    songbird
        .server_update(guild_id, &Some(endpoint), "fake-voice-token")
        .await;

    let result = tokio::time::timeout(Duration::from_secs(5), start_task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::FailedToJoinVoiceChannel(_)
    ));

    // Supervisor cleanup must have sent a gateway leave and removed the Call from Songbird.
    let leave_msg = tokio::time::timeout(Duration::from_secs(2), shard_rx.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(leave_msg, ShardRunnerMessage::Message(_)));
    assert_eq!(songbird.iter().count(), 0);
    assert!(songbird.get(guild_id).is_none());
    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(game_state.active_task_count(), 0);
    let _ = reject_server.await;
}

#[tokio::test]
async fn failed_songbird_remove_retains_call_and_blocks_guild_until_reconciled() {
    let (songbird, shard_rx) = test_songbird().await;
    let guild_id = GuildId::new(502);
    let voice_channel_id = ChannelId::new(602);
    let game_state = Arc::new(GameState::new());

    // Allocate a Call inside Songbird, then drop the shard receiver so Songbird::remove fails.
    let _ = songbird.get_or_insert(guild_id);
    assert_eq!(songbird.iter().count(), 1);
    drop(shard_rx);

    let policy = CleanupPolicy {
        leave_timeout: Duration::from_secs(1),
        notify_timeout: Duration::from_secs(1),
        retry_backoff: Duration::from_millis(10),
        max_attempts: 2,
    };

    let cleanup = Arc::new(SongbirdCleanup {
        songbird: Arc::clone(&songbird),
        guild_id,
    });
    let join_songbird_ref = Arc::clone(&songbird);
    let (disconnect_tx, _disconnect_rx) = watch::channel(false);
    let failed_start = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id: ChannelId::new(702),
        quiz: quiz_handle(),
        cleanup: cleanup.clone(),
        policy,
    }
    .start(
        async move {
            join_songbird(
                &join_songbird_ref,
                guild_id,
                voice_channel_id,
                disconnect_tx,
            )
            .await
        },
        |_cancel| async { WorkerExit::Completed },
    )
    .await;

    assert!(matches!(
        failed_start.unwrap_err(),
        MusicQuizCommandError::FailedToJoinVoiceChannel(_)
    ));
    // Because Songbird::remove could not reach the shard, the Call is still retained
    // and the guild MUST remain in CleanupPending instead of permitting conflicting ownership.
    assert_eq!(songbird.iter().count(), 1);
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleanupPending
    );
    assert_eq!(game_state.active_task_count(), 0);

    // Re-register a healthy shard channel so reconciliation can remove the stale Call.
    let (new_tx, mut new_rx) = unbounded();
    songbird.register_shard(0, new_tx).await;

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id: ChannelId::new(702),
        quiz: quiz_handle(),
        cleanup,
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();

    wait_until_idle(&game_state).await;

    let leave_msg = tokio::time::timeout(Duration::from_secs(2), new_rx.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(leave_msg, ShardRunnerMessage::Message(_)));
    assert_eq!(songbird.iter().count(), 0);
    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(game_state.active_task_count(), 0);
}

#[tokio::test]
async fn repeated_successes_and_failed_joins_leave_zero_songbird_calls_and_tasks() {
    let (songbird, mut shard_rx) = test_songbird().await;
    let game_state = Arc::new(GameState::new());
    let policy = CleanupPolicy {
        leave_timeout: Duration::from_secs(2),
        notify_timeout: Duration::from_secs(2),
        retry_backoff: Duration::from_millis(10),
        max_attempts: 2,
    };

    // Drain outgoing shard messages so the unbounded channel never backs up.
    let drain = tokio::spawn(async move { while shard_rx.next().await.is_some() {} });

    for i in 0..4_u64 {
        let guild_id = GuildId::new(800 + i);
        let cleanup = Arc::new(SongbirdCleanup {
            songbird: Arc::clone(&songbird),
            guild_id,
        });

        // 1. Failed join (gateway timeout) creates a Call that cleanup removes.
        let join_songbird_ref = Arc::clone(&songbird);
        let (disconnect_tx, _disconnect_rx) = watch::channel(false);
        let err = SessionSupervisor {
            game_state: Arc::clone(&game_state),
            guild_id,
            channel_id: ChannelId::new(900 + i),
            quiz: quiz_handle(),
            cleanup: cleanup.clone(),
            policy,
        }
        .start(
            async move {
                join_songbird(
                    &join_songbird_ref,
                    guild_id,
                    ChannelId::new(1000 + i),
                    disconnect_tx,
                )
                .await
            },
            |_cancel| async { WorkerExit::Completed },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            MusicQuizCommandError::FailedToJoinVoiceChannel(_)
        ));
        assert_eq!(songbird.iter().count(), 0);
        assert!(game_state.session_status(guild_id).is_none());

        // 2. Normal session that allocates a Call and completes cleanly removes it too.
        let _ = songbird.get_or_insert(guild_id);
        SessionSupervisor {
            game_state: Arc::clone(&game_state),
            guild_id,
            channel_id: ChannelId::new(900 + i),
            quiz: quiz_handle(),
            cleanup,
            policy,
        }
        .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
        .await
        .unwrap();
        wait_until_idle(&game_state).await;

        assert_eq!(songbird.iter().count(), 0);
        assert!(game_state.session_status(guild_id).is_none());
        assert_eq!(game_state.active_task_count(), 0);
    }

    drain.abort();
}
