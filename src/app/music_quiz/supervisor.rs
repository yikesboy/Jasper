use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::MusicQuizHandle;
use crate::games::state::{CancellationToken, GameState, GameStateError, SessionId, SessionPhase};
use serenity::all::{ChannelId, GuildId};
use serenity::async_trait;
use std::any::Any;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

pub const CLEANUP_LEAVE_TIMEOUT: Duration = Duration::from_secs(5);
pub const CLEANUP_NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub(super) struct CleanupTimeouts {
    pub leave: Duration,
    pub notify: Duration,
}

impl Default for CleanupTimeouts {
    fn default() -> Self {
        Self {
            leave: CLEANUP_LEAVE_TIMEOUT,
            notify: CLEANUP_NOTIFY_TIMEOUT,
        }
    }
}

pub(super) enum WorkerExit {
    Completed,
    Cancelled,
    Failed(MusicQuizCommandError),
}

#[async_trait]
pub(super) trait SessionCleanup: Send + Sync + 'static {
    async fn leave_voice(&self) -> Result<(), MusicQuizCommandError>;
    async fn notify_failure(
        &self,
        error: &MusicQuizCommandError,
    ) -> Result<(), MusicQuizCommandError>;
    async fn notify_cancelled(&self) -> Result<(), MusicQuizCommandError>;
}

struct SessionRegistrationGuard {
    game_state: Arc<GameState>,
    guild_id: GuildId,
    session_id: SessionId,
    armed: bool,
}

impl SessionRegistrationGuard {
    fn new(game_state: Arc<GameState>, guild_id: GuildId, session_id: SessionId) -> Self {
        Self {
            game_state,
            guild_id,
            session_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SessionRegistrationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.game_state.end_session(self.guild_id, self.session_id);
        }
    }
}

struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(&mut self) -> Result<T, tokio::task::JoinError> {
        let handle = self
            .0
            .as_mut()
            .expect("worker handle awaited after completion");
        let result = handle.await;
        self.0 = None;
        result
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct JoinCleanupContext {
    game_state: Arc<GameState>,
    guild_id: GuildId,
    session_id: SessionId,
    quiz: MusicQuizHandle,
    cleanup: Arc<dyn SessionCleanup>,
    timeouts: CleanupTimeouts,
}

struct JoinCleanupGuard(Option<JoinCleanupContext>);

impl JoinCleanupGuard {
    fn new(context: JoinCleanupContext) -> Self {
        Self(Some(context))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for JoinCleanupGuard {
    fn drop(&mut self) {
        let Some(context) = self.0.take() else {
            return;
        };

        // Asynchronous voice cleanup cannot be awaited directly inside Drop.
        // Hand it to a tracked bounded cleanup task, with synchronous registry
        // fallback if no Tokio runtime is available.
        if tokio::runtime::Handle::try_current().is_ok() {
            let game_state = Arc::clone(&context.game_state);
            let session_id = context.session_id;
            game_state.spawn_session_task(session_id, async move {
                let mut reg_guard = SessionRegistrationGuard::new(
                    Arc::clone(&context.game_state),
                    context.guild_id,
                    context.session_id,
                );
                cleanup_session(
                    &context.game_state,
                    context.guild_id,
                    context.session_id,
                    &context.quiz,
                    context.cleanup.as_ref(),
                    context.timeouts,
                )
                .await;
                reg_guard.disarm();
            });
        } else {
            context
                .game_state
                .end_session(context.guild_id, context.session_id);
        }
    }
}

pub(super) struct SessionSupervisor {
    pub game_state: Arc<GameState>,
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub quiz: MusicQuizHandle,
    pub cleanup: Arc<dyn SessionCleanup>,
    pub timeouts: CleanupTimeouts,
}

impl SessionSupervisor {
    pub(super) async fn start<JoinFut, WorkerFn, WorkerFut>(
        self,
        join_voice: JoinFut,
        make_worker: WorkerFn,
    ) -> Result<SessionId, MusicQuizCommandError>
    where
        JoinFut: Future<Output = Result<(), MusicQuizCommandError>>,
        WorkerFn: FnOnce(CancellationToken) -> WorkerFut,
        WorkerFut: Future<Output = WorkerExit> + Send + 'static,
    {
        let Self {
            game_state,
            guild_id,
            channel_id,
            quiz,
            cleanup,
            timeouts,
        } = self;

        let session = game_state
            .start_quiz(guild_id, channel_id, quiz.clone())
            .map_err(|error| match error {
                GameStateError::GameAlreadyActiveInServer => {
                    MusicQuizCommandError::GameAlreadyRunningInGuild
                }
                GameStateError::ShuttingDown => MusicQuizCommandError::ServiceShuttingDown,
            })?;

        let mut join_guard = JoinCleanupGuard::new(JoinCleanupContext {
            game_state: Arc::clone(&game_state),
            guild_id,
            session_id: session.session_id,
            quiz: quiz.clone(),
            cleanup: Arc::clone(&cleanup),
            timeouts,
        });

        let join_result = tokio::select! {
            biased;
            () = session.cancel.cancelled() => Err(MusicQuizCommandError::QuizCancelled),
            result = join_voice => result,
        };

        if let Err(error) = join_result {
            cleanup_session(
                &game_state,
                guild_id,
                session.session_id,
                &quiz,
                cleanup.as_ref(),
                timeouts,
            )
            .await;
            join_guard.disarm();
            return Err(error);
        }

        join_guard.disarm();
        let worker_future = make_worker(session.cancel);
        spawn_supervised_session(
            game_state,
            guild_id,
            session.session_id,
            quiz,
            cleanup,
            timeouts,
            worker_future,
        );

        Ok(session.session_id)
    }
}

fn spawn_supervised_session<F>(
    game_state: Arc<GameState>,
    guild_id: GuildId,
    session_id: SessionId,
    quiz: MusicQuizHandle,
    cleanup: Arc<dyn SessionCleanup>,
    timeouts: CleanupTimeouts,
    worker_future: F,
) where
    F: Future<Output = WorkerExit> + Send + 'static,
{
    let supervisor_state = Arc::clone(&game_state);
    game_state.spawn_session_task(session_id, async move {
        let mut reg_guard =
            SessionRegistrationGuard::new(Arc::clone(&supervisor_state), guild_id, session_id);
        supervisor_state.set_session_phase(guild_id, session_id, SessionPhase::Running);

        let mut worker = AbortOnDrop::new(tokio::spawn(worker_future));
        let exit = worker.join().await;

        cleanup_session(
            &supervisor_state,
            guild_id,
            session_id,
            &quiz,
            cleanup.as_ref(),
            timeouts,
        )
        .await;
        reg_guard.disarm();

        match exit {
            Ok(WorkerExit::Completed) => {
                info!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    "Music quiz finished successfully"
                );
            }
            Ok(WorkerExit::Cancelled) => {
                info!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    "Music quiz stopped due to cancellation"
                );
                notify_cancelled_bounded(guild_id, session_id, cleanup.as_ref(), timeouts.notify)
                    .await;
            }
            Ok(WorkerExit::Failed(error)) => {
                error!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    error = %error,
                    "Music quiz runtime failed"
                );
                notify_failure_bounded(
                    guild_id,
                    session_id,
                    cleanup.as_ref(),
                    &error,
                    timeouts.notify,
                )
                .await;
            }
            Err(join_error) if join_error.is_panic() => {
                let panic_message = panic_payload_message(join_error.into_panic());
                error!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    panic = %panic_message,
                    "Music quiz runtime panicked"
                );
                notify_failure_bounded(
                    guild_id,
                    session_id,
                    cleanup.as_ref(),
                    &MusicQuizCommandError::RuntimePanicked,
                    timeouts.notify,
                )
                .await;
            }
            Err(_) => {
                warn!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    "Music quiz worker task was aborted"
                );
                notify_cancelled_bounded(guild_id, session_id, cleanup.as_ref(), timeouts.notify)
                    .await;
            }
        }
    });
}

async fn cleanup_session(
    game_state: &GameState,
    guild_id: GuildId,
    session_id: SessionId,
    quiz: &MusicQuizHandle,
    cleanup: &dyn SessionCleanup,
    timeouts: CleanupTimeouts,
) {
    game_state.set_session_phase(guild_id, session_id, SessionPhase::CleaningUp);
    // Freeze any unfinished round before awaiting external voice cleanup.
    let _ = quiz.close_round().await;

    match tokio::time::timeout(timeouts.leave, cleanup.leave_voice()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                error = %error,
                "Failed to leave voice channel during music quiz cleanup"
            );
        }
        Err(_) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                "Timed out leaving voice channel during music quiz cleanup"
            );
        }
    }

    game_state.end_session(guild_id, session_id);
}

async fn notify_failure_bounded(
    guild_id: GuildId,
    session_id: SessionId,
    cleanup: &dyn SessionCleanup,
    error: &MusicQuizCommandError,
    timeout_duration: Duration,
) {
    match tokio::time::timeout(timeout_duration, cleanup.notify_failure(error)).await {
        Ok(Ok(())) => {}
        Ok(Err(notification_error)) => {
            error!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                error = %notification_error,
                "Failed to send music quiz failure notification"
            );
        }
        Err(_) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                "Timed out sending music quiz failure notification"
            );
        }
    }
}

async fn notify_cancelled_bounded(
    guild_id: GuildId,
    session_id: SessionId,
    cleanup: &dyn SessionCleanup,
    timeout_duration: Duration,
) {
    match tokio::time::timeout(timeout_duration, cleanup.notify_cancelled()).await {
        Ok(Ok(())) => {}
        Ok(Err(notification_error)) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                error = %notification_error,
                "Failed to send music quiz cancellation notification"
            );
        }
        Err(_) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = session_id.get(),
                "Timed out sending music quiz cancellation notification"
            );
        }
    }
}

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
