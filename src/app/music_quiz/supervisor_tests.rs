use super::{CleanupPolicy, SessionCleanup, SessionSupervisor, WorkerExit};
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::{MusicQuizError, MusicQuizHandle, QuizTrack, quiz::MusicQuiz};
use crate::games::state::{GameState, SessionPhase};
use serenity::all::{ChannelId, GuildId, UserId};
use serenity::async_trait;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use url::Url;

#[derive(Default)]
struct FakeCleanup {
    leave_calls: AtomicUsize,
    fail_first_n_leaves: AtomicUsize,
    hang_leave: AtomicBool,
    leave_started: Notify,
    leave_gate: Mutex<Option<Arc<Notify>>>,
    failures: Mutex<Vec<String>>,
    hang_notify: AtomicBool,
    notify_started: Notify,
    cancel_notifications: AtomicUsize,
}

impl FakeCleanup {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn block_leave(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *self.leave_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    fn fail_first_n_leaves(&self, count: usize) {
        self.fail_first_n_leaves.store(count, Ordering::SeqCst);
    }

    fn leave_calls(&self) -> usize {
        self.leave_calls.load(Ordering::SeqCst)
    }

    fn cancel_notifications(&self) -> usize {
        self.cancel_notifications.load(Ordering::SeqCst)
    }

    fn failures(&self) -> Vec<String> {
        self.failures.lock().unwrap().clone()
    }
}

#[async_trait]
impl SessionCleanup for FakeCleanup {
    async fn cleanup_voice(&self) -> Result<(), MusicQuizCommandError> {
        let call_index = self.leave_calls.fetch_add(1, Ordering::SeqCst);
        self.leave_started.notify_waiters();

        if self.hang_leave.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }

        let gate = self.leave_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.notified().await;
        }

        if call_index < self.fail_first_n_leaves.load(Ordering::SeqCst) {
            return Err(MusicQuizCommandError::SongbirdCallDoesNotExist);
        }

        Ok(())
    }

    async fn notify_failure(
        &self,
        error: &MusicQuizCommandError,
    ) -> Result<(), MusicQuizCommandError> {
        self.notify_started.notify_waiters();
        if self.hang_notify.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.failures.lock().unwrap().push(error.to_string());
        Ok(())
    }

    async fn notify_cancelled(&self) -> Result<(), MusicQuizCommandError> {
        self.notify_started.notify_waiters();
        if self.hang_notify.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.cancel_notifications.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn quiz_with_open_round() -> MusicQuizHandle {
    let handle = MusicQuizHandle::new(MusicQuiz::new(1, vec![UserId::new(1)]));
    handle
        .start_round(QuizTrack::new(
            "Africa".into(),
            "Toto".into(),
            Url::parse("https://example.com/preview.mp3").unwrap(),
        ))
        .await;
    handle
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
async fn worker_completion_closes_round_leaves_voice_and_frees_guild() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(10);
    let channel_id = ChannelId::new(20);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    let (finish_tx, finish_rx) = oneshot::channel();

    let session_id = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, move |_cancel| async move {
        let _ = finish_rx.await;
        WorkerExit::Completed
    })
    .await
    .unwrap();

    tokio::task::yield_now().await;
    let status = game_state.session_status(guild_id).unwrap();
    assert_eq!(status.session_id, session_id);
    assert_eq!(status.channel_id, channel_id);
    assert_eq!(status.phase, SessionPhase::Running);
    assert!(!status.cancelled);

    finish_tx.send(()).unwrap();
    wait_until_idle(&game_state).await;

    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
    assert!(cleanup.failures().is_empty());
    assert_eq!(cleanup.cancel_notifications(), 0);
    assert!(matches!(
        quiz.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test]
async fn worker_failure_cleans_up_notifies_and_allows_replacement_quiz() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(11);
    let channel_id = ChannelId::new(21);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, move |_cancel| async move {
        WorkerExit::Failed(MusicQuizCommandError::PlaybackFailed)
    })
    .await
    .unwrap();

    wait_until_idle(&game_state).await;

    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
    assert_eq!(
        cleanup.failures(),
        vec![MusicQuizCommandError::PlaybackFailed.to_string()]
    );
    assert!(matches!(
        quiz.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));

    let replacement_quiz = quiz_with_open_round().await;
    let replacement_cleanup = FakeCleanup::new();
    let replacement_id = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: replacement_quiz,
        cleanup: replacement_cleanup,
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();
    wait_until_idle(&game_state).await;
    assert!(replacement_id.get() > 1);
}

#[tokio::test]
async fn worker_panic_is_supervised_cleans_up_and_notifies_failure() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(12);
    let channel_id = ChannelId::new(22);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, move |_cancel| async move {
        panic!("simulated runtime panic");
    })
    .await
    .unwrap();

    wait_until_idle(&game_state).await;

    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
    assert_eq!(
        cleanup.failures(),
        vec![MusicQuizCommandError::RuntimePanicked.to_string()]
    );
    assert!(matches!(
        quiz.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test]
async fn cancelling_running_session_stops_worker_closes_round_and_notifies() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(13);
    let channel_id = ChannelId::new(23);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    let (started_tx, started_rx) = oneshot::channel();
    let dropped_on_cancel = Arc::new(AtomicBool::new(false));
    let dropped_flag = Arc::clone(&dropped_on_cancel);

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let session_id = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, move |cancel| async move {
        let _flag = DropFlag(dropped_flag);
        let _ = started_tx.send(());
        cancel.cancelled().await;
        WorkerExit::Cancelled
    })
    .await
    .unwrap();

    started_rx.await.unwrap();
    assert_eq!(game_state.cancel_session(guild_id), Some(session_id));
    wait_until_idle(&game_state).await;

    assert!(dropped_on_cancel.load(Ordering::SeqCst));
    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
    assert_eq!(cleanup.cancel_notifications(), 1);
    assert!(matches!(
        quiz.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test]
async fn cancelling_session_during_voice_join_cleans_up_and_returns_cancelled() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(14);
    let channel_id = ChannelId::new(24);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    let (join_started_tx, join_started_rx) = oneshot::channel();

    let start_future = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(
        async move {
            let _ = join_started_tx.send(());
            std::future::pending::<Result<(), MusicQuizCommandError>>().await
        },
        |_cancel| async { WorkerExit::Completed },
    );

    let cancel_task = async {
        join_started_rx.await.unwrap();
        let status = game_state.session_status(guild_id).unwrap();
        assert_eq!(status.phase, SessionPhase::Starting);
        game_state.cancel_session(guild_id);
    };

    let (result, ()) = tokio::join!(start_future, cancel_task);
    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::QuizCancelled
    ));
    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
}

#[tokio::test]
async fn dropping_start_future_mid_join_runs_tracked_cleanup_task() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(15);
    let channel_id = ChannelId::new(25);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    let (join_started_tx, join_started_rx) = oneshot::channel();

    let start_task = tokio::spawn({
        let game_state = Arc::clone(&game_state);
        let quiz = quiz.clone();
        let cleanup = cleanup.clone();
        async move {
            let _ = SessionSupervisor {
                game_state,
                guild_id,
                channel_id,
                quiz,
                cleanup,
                policy: CleanupPolicy::default(),
            }
            .start(
                async move {
                    let _ = join_started_tx.send(());
                    std::future::pending::<Result<(), MusicQuizCommandError>>().await
                },
                |_cancel| async { WorkerExit::Completed },
            )
            .await;
        }
    });

    join_started_rx.await.unwrap();
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::Starting
    );

    start_task.abort();
    let _ = start_task.await;

    wait_until_idle(&game_state).await;

    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(cleanup.leave_calls(), 1);
    assert!(matches!(
        quiz.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test]
async fn dropping_start_future_mid_error_cleanup_still_completes_cleanup() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(16);
    let channel_id = ChannelId::new(26);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    let gate = cleanup.block_leave();
    let leave_started = cleanup.leave_started.notified();

    let start_task = tokio::spawn({
        let game_state = Arc::clone(&game_state);
        let quiz = quiz.clone();
        let cleanup = cleanup.clone();
        async move {
            let _ = SessionSupervisor {
                game_state,
                guild_id,
                channel_id,
                quiz,
                cleanup,
                policy: CleanupPolicy::default(),
            }
            .start(
                async { Err(MusicQuizCommandError::SongbirdNotInitialized) },
                |_cancel| async { WorkerExit::Completed },
            )
            .await;
        }
    });

    leave_started.await;
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleaningUp
    );

    start_task.abort();
    let _ = start_task.await;
    gate.notify_waiters();

    wait_until_idle(&game_state).await;

    assert!(game_state.session_status(guild_id).is_none());
    assert!(cleanup.leave_calls() >= 2);
}

#[tokio::test(start_paused = true)]
async fn hung_voice_cleanup_times_out_retries_and_reserves_guild_until_reconciled() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(17);
    let channel_id = ChannelId::new(27);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    cleanup.hang_leave.store(true, Ordering::SeqCst);

    let policy = CleanupPolicy {
        leave_timeout: Duration::from_secs(2),
        notify_timeout: Duration::from_secs(2),
        retry_backoff: Duration::from_millis(250),
        max_attempts: 3,
    };

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz.clone(),
        cleanup: cleanup.clone(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async {
        WorkerExit::Failed(MusicQuizCommandError::PlaybackDisconnected)
    })
    .await
    .unwrap();

    // Advance virtual time past all 3 bounded attempts + backoffs.
    tokio::time::sleep(Duration::from_secs(10)).await;
    wait_until_idle(&game_state).await;

    assert_eq!(cleanup.leave_calls(), 3);
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleanupPending
    );
    assert_eq!(
        cleanup.failures(),
        vec![MusicQuizCommandError::PlaybackDisconnected.to_string()]
    );

    // While voice cleanup is still hung, a new start reconciles, times out, and refuses conflicting ownership.
    let blocked_start = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup.clone(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await;
    assert!(matches!(
        blocked_start.unwrap_err(),
        MusicQuizCommandError::VoiceCleanupPending
    ));
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleanupPending
    );

    // Once voice cleanup recovers, the next start reconciles and launches cleanly.
    cleanup.hang_leave.store(false, Ordering::SeqCst);
    let recovered_id = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup.clone(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();
    wait_until_idle(&game_state).await;
    assert!(recovered_id.get() > 1);
    assert!(game_state.session_status(guild_id).is_none());
}

#[tokio::test(start_paused = true)]
async fn transient_voice_cleanup_failure_retries_while_blocking_starts_then_frees_guild() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(117);
    let channel_id = ChannelId::new(217);
    let cleanup = FakeCleanup::new();
    cleanup.fail_first_n_leaves(2);
    let first_attempt = cleanup.leave_started.notified();

    let policy = CleanupPolicy {
        leave_timeout: Duration::from_secs(2),
        notify_timeout: Duration::from_secs(2),
        retry_backoff: Duration::from_millis(500),
        max_attempts: 3,
    };

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup.clone(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();

    first_attempt.await;
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleaningUp
    );

    // A start attempt during retry backoff must be rejected without colliding.
    let overlapping = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: FakeCleanup::new(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await;
    assert!(matches!(
        overlapping.unwrap_err(),
        MusicQuizCommandError::VoiceCleanupPending
    ));

    tokio::time::sleep(Duration::from_secs(3)).await;
    wait_until_idle(&game_state).await;

    assert_eq!(cleanup.leave_calls(), 3);
    assert!(game_state.session_status(guild_id).is_none());
}

#[tokio::test]
async fn concurrent_start_during_reconciliation_is_rejected_and_cancelled_reconciliation_reverts() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(118);
    let channel_id = ChannelId::new(218);
    let cleanup = FakeCleanup::new();
    cleanup.fail_first_n_leaves(3);

    let policy = CleanupPolicy {
        leave_timeout: Duration::from_secs(2),
        notify_timeout: Duration::from_secs(2),
        retry_backoff: Duration::from_millis(1),
        max_attempts: 3,
    };

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup.clone(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();
    wait_until_idle(&game_state).await;
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleanupPending
    );

    // Block reconciliation mid-flight and verify a second start sees VoiceCleanupPending.
    let reconcile_cleanup = FakeCleanup::new();
    let gate = reconcile_cleanup.block_leave();
    let reconcile_started = reconcile_cleanup.leave_started.notified();

    let reconcile_task = tokio::spawn({
        let game_state = Arc::clone(&game_state);
        let quiz = quiz_with_open_round().await;
        let cleanup = reconcile_cleanup.clone();
        async move {
            let _ = SessionSupervisor {
                game_state,
                guild_id,
                channel_id,
                quiz,
                cleanup,
                policy,
            }
            .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
            .await;
        }
    });

    reconcile_started.await;
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::Reconciling
    );

    let concurrent = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: FakeCleanup::new(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await;
    assert!(matches!(
        concurrent.unwrap_err(),
        MusicQuizCommandError::VoiceCleanupPending
    ));

    // Abort/drop the reconciling start() -> guild must revert cleanly to CleanupPending.
    reconcile_task.abort();
    let _ = reconcile_task.await;
    gate.notify_waiters();
    assert_eq!(
        game_state.session_status(guild_id).unwrap().phase,
        SessionPhase::CleanupPending
    );

    // Now a fresh start can reconcile and succeed.
    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: FakeCleanup::new(),
        policy,
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();
    wait_until_idle(&game_state).await;
    assert!(game_state.session_status(guild_id).is_none());
}

#[tokio::test(start_paused = true)]
async fn hung_notification_is_bounded_and_guild_is_freed_before_notification_completes() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(18);
    let channel_id = ChannelId::new(28);
    let quiz = quiz_with_open_round().await;
    let cleanup = FakeCleanup::new();
    cleanup.hang_notify.store(true, Ordering::SeqCst);
    let notify_started = cleanup.notify_started.notified();

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz,
        cleanup: cleanup.clone(),
        policy: CleanupPolicy {
            leave_timeout: Duration::from_secs(5),
            notify_timeout: Duration::from_secs(5),
            retry_backoff: Duration::from_millis(500),
            max_attempts: 3,
        },
    }
    .start(async { Ok(()) }, |_cancel| async {
        WorkerExit::Failed(MusicQuizCommandError::PlaybackFailed)
    })
    .await
    .unwrap();

    notify_started.await;
    assert!(game_state.session_status(guild_id).is_none());

    tokio::time::sleep(Duration::from_secs(6)).await;
    wait_until_idle(&game_state).await;
    assert_eq!(game_state.active_task_count(), 0);
}

#[tokio::test]
async fn stale_session_cleanup_cannot_remove_a_replacement_session() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(19);
    let channel_id = ChannelId::new(29);
    let cleanup_one = FakeCleanup::new();
    let gate_one = cleanup_one.block_leave();
    let leave_one_started = cleanup_one.leave_started.notified();

    let session_one = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup_one.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await
    .unwrap();

    leave_one_started.await;

    game_state.end_game(guild_id);
    let (finish_two_tx, finish_two_rx) = oneshot::channel();
    let cleanup_two = FakeCleanup::new();
    let session_two = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id,
        quiz: quiz_with_open_round().await,
        cleanup: cleanup_two,
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |_cancel| async move {
        let _ = finish_two_rx.await;
        WorkerExit::Completed
    })
    .await
    .unwrap();
    assert_ne!(session_one, session_two);

    gate_one.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), async {
        while game_state.active_task_count() > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let status = game_state.session_status(guild_id).unwrap();
    assert_eq!(status.session_id, session_two);

    finish_two_tx.send(()).unwrap();
    wait_until_idle(&game_state).await;
    assert!(game_state.session_status(guild_id).is_none());
}

#[tokio::test]
async fn shutdown_cancels_all_sessions_drains_cleanup_and_rejects_new_starts() {
    let game_state = Arc::new(GameState::new());
    let cleanup_a = FakeCleanup::new();
    let cleanup_b = FakeCleanup::new();
    let (started_a_tx, started_a_rx) = oneshot::channel();
    let (started_b_tx, started_b_rx) = oneshot::channel();

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id: GuildId::new(100),
        channel_id: ChannelId::new(200),
        quiz: quiz_with_open_round().await,
        cleanup: cleanup_a.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |cancel| async move {
        let _ = started_a_tx.send(());
        cancel.cancelled().await;
        WorkerExit::Cancelled
    })
    .await
    .unwrap();

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id: GuildId::new(101),
        channel_id: ChannelId::new(201),
        quiz: quiz_with_open_round().await,
        cleanup: cleanup_b.clone(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |cancel| async move {
        let _ = started_b_tx.send(());
        cancel.cancelled().await;
        WorkerExit::Cancelled
    })
    .await
    .unwrap();

    started_a_rx.await.unwrap();
    started_b_rx.await.unwrap();

    game_state.shutdown(Duration::from_secs(5)).await;

    assert!(game_state.session_status(GuildId::new(100)).is_none());
    assert!(game_state.session_status(GuildId::new(101)).is_none());
    assert_eq!(game_state.active_task_count(), 0);
    assert_eq!(cleanup_a.leave_calls(), 1);
    assert_eq!(cleanup_b.leave_calls(), 1);

    let late_start = SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id: GuildId::new(102),
        channel_id: ChannelId::new(202),
        quiz: quiz_with_open_round().await,
        cleanup: FakeCleanup::new(),
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |_cancel| async { WorkerExit::Completed })
    .await;

    assert!(matches!(
        late_start.unwrap_err(),
        MusicQuizCommandError::ServiceShuttingDown
    ));
}

#[tokio::test(start_paused = true)]
async fn shutdown_aborts_unresponsive_worker_after_drain_timeout_and_clears_registry() {
    let game_state = Arc::new(GameState::new());
    let guild_id = GuildId::new(103);
    let cleanup = FakeCleanup::new();
    let (started_tx, started_rx) = oneshot::channel();
    let worker_dropped = Arc::new(AtomicBool::new(false));
    let worker_dropped_flag = Arc::clone(&worker_dropped);

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    SessionSupervisor {
        game_state: Arc::clone(&game_state),
        guild_id,
        channel_id: ChannelId::new(203),
        quiz: quiz_with_open_round().await,
        cleanup,
        policy: CleanupPolicy::default(),
    }
    .start(async { Ok(()) }, |_cancel| async move {
        let _flag = DropFlag(worker_dropped_flag);
        let _ = started_tx.send(());
        std::future::pending::<WorkerExit>().await
    })
    .await
    .unwrap();

    started_rx.await.unwrap();
    game_state.shutdown(Duration::from_secs(2)).await;

    tokio::task::yield_now().await;
    assert!(worker_dropped.load(Ordering::SeqCst));
    assert!(game_state.session_status(guild_id).is_none());
    assert_eq!(game_state.active_task_count(), 0);
}
