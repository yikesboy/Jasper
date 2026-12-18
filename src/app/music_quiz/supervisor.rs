use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::MusicQuizHandle;
#[cfg(test)]
use crate::games::state::StartClaim;
use crate::games::state::{
    CancellationToken, GameState, GameStateError, PreparationClaim, PreparationReservation,
    SessionHandle, SessionId,
};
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
pub const CLEANUP_RETRY_BACKOFF: Duration = Duration::from_millis(500);
pub const CLEANUP_MAX_ATTEMPTS: usize = 3;
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub(super) struct CleanupPolicy {
    pub leave_timeout: Duration,
    pub notify_timeout: Duration,
    pub retry_backoff: Duration,
    pub max_attempts: usize,
}

impl Default for CleanupPolicy {
    fn default() -> Self {
        Self {
            leave_timeout: CLEANUP_LEAVE_TIMEOUT,
            notify_timeout: CLEANUP_NOTIFY_TIMEOUT,
            retry_backoff: CLEANUP_RETRY_BACKOFF,
            max_attempts: CLEANUP_MAX_ATTEMPTS,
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
    async fn cleanup_voice(&self) -> Result<(), MusicQuizCommandError>;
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
            // If the supervisor itself was aborted before voice cleanup completed,
            // reserve the guild for reconciliation instead of permitting conflicting voice calls.
            self.game_state
                .mark_cleanup_pending(self.guild_id, self.session_id);
        }
    }
}

struct ReconcileGuard {
    game_state: Arc<GameState>,
    guild_id: GuildId,
    stale_session_id: SessionId,
    armed: bool,
}

impl ReconcileGuard {
    fn new(game_state: Arc<GameState>, guild_id: GuildId, stale_session_id: SessionId) -> Self {
        Self {
            game_state,
            guild_id,
            stale_session_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReconcileGuard {
    fn drop(&mut self) {
        if self.armed {
            self.game_state
                .revert_reconciliation_to_pending(self.guild_id, self.stale_session_id);
        }
    }
}

struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        // Keep the JoinHandle stored in self.0 across `.await` so Drop still
        // aborts the worker if the supervisor task is cancelled mid-await.
        let result = match self.0.as_mut() {
            Some(handle) => handle.await,
            None => unreachable!("AbortOnDrop always holds a JoinHandle until join or Drop"),
        };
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
    policy: CleanupPolicy,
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
        // Hand it to a tracked bounded cleanup task, with cleanup-pending
        // reservation fallback if no Tokio runtime is available.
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
                    context.policy,
                )
                .await;
                reg_guard.disarm();
            });
        } else {
            context
                .game_state
                .mark_cleanup_pending(context.guild_id, context.session_id);
        }
    }
}

pub(super) async fn run_cancellable_preparation<F, T>(
    reservation: &PreparationReservation,
    prepare: F,
) -> Result<T, MusicQuizCommandError>
where
    F: Future<Output = Result<T, MusicQuizCommandError>>,
{
    tokio::select! {
        biased;
        () = reservation.cancel_token().cancelled() => Err(MusicQuizCommandError::QuizCancelled),
        result = prepare => result,
    }
}

pub(super) async fn reserve_for_preparation(
    game_state: &Arc<GameState>,
    guild_id: GuildId,
    channel_id: ChannelId,
    cleanup: &dyn SessionCleanup,
    policy: CleanupPolicy,
) -> Result<PreparationReservation, MusicQuizCommandError> {
    match game_state
        .claim_for_preparation(guild_id, channel_id)
        .map_err(map_game_state_error)?
    {
        PreparationClaim::Reserved(reservation) => Ok(reservation),
        PreparationClaim::NeedsReconciliation(stale_session_id) => {
            let mut reconcile_guard =
                ReconcileGuard::new(Arc::clone(game_state), guild_id, stale_session_id);
            if !reconcile_voice_cleanup(guild_id, stale_session_id, cleanup, policy.leave_timeout)
                .await
            {
                return Err(MusicQuizCommandError::VoiceCleanupPending);
            }
            let reservation = game_state
                .complete_reconciliation_and_reserve(guild_id, stale_session_id, channel_id)
                .map_err(map_game_state_error)?;
            reconcile_guard.disarm();
            Ok(reservation)
        }
    }
}

pub(super) struct SessionSupervisor {
    pub game_state: Arc<GameState>,
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub quiz: MusicQuizHandle,
    pub cleanup: Arc<dyn SessionCleanup>,
    pub policy: CleanupPolicy,
}

impl SessionSupervisor {
    pub(super) async fn start_with_reservation<JoinFut, WorkerFn, WorkerFut>(
        self,
        reservation: PreparationReservation,
        voice_channel_id: ChannelId,
        join_voice: JoinFut,
        make_worker: WorkerFn,
    ) -> Result<SessionId, MusicQuizCommandError>
    where
        JoinFut: Future<Output = Result<(), MusicQuizCommandError>>,
        WorkerFn: FnOnce(CancellationToken) -> WorkerFut,
        WorkerFut: Future<Output = WorkerExit> + Send + 'static,
    {
        let session = self
            .game_state
            .promote_reservation_to_starting(
                reservation,
                self.channel_id,
                voice_channel_id,
                self.quiz.clone(),
            )
            .map_err(map_game_state_error)?;

        self.finish_start(session, join_voice, make_worker).await
    }

    #[cfg(test)]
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
        let session = match self
            .game_state
            .claim_for_start(
                self.guild_id,
                self.channel_id,
                self.channel_id,
                self.quiz.clone(),
            )
            .map_err(map_game_state_error)?
        {
            StartClaim::Started(session) => session,
            StartClaim::NeedsReconciliation(stale_session_id) => {
                let mut reconcile_guard = ReconcileGuard::new(
                    Arc::clone(&self.game_state),
                    self.guild_id,
                    stale_session_id,
                );
                if !reconcile_voice_cleanup(
                    self.guild_id,
                    stale_session_id,
                    self.cleanup.as_ref(),
                    self.policy.leave_timeout,
                )
                .await
                {
                    return Err(MusicQuizCommandError::VoiceCleanupPending);
                }
                let session = self
                    .game_state
                    .complete_reconciliation_and_start(
                        self.guild_id,
                        stale_session_id,
                        self.channel_id,
                        self.channel_id,
                        self.quiz.clone(),
                    )
                    .map_err(map_game_state_error)?;
                reconcile_guard.disarm();
                session
            }
        };

        self.finish_start(session, join_voice, make_worker).await
    }

    async fn finish_start<JoinFut, WorkerFn, WorkerFut>(
        self,
        session: SessionHandle,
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
            channel_id: _,
            quiz,
            cleanup,
            policy,
        } = self;

        let mut join_guard = JoinCleanupGuard::new(JoinCleanupContext {
            game_state: Arc::clone(&game_state),
            guild_id,
            session_id: session.session_id,
            quiz: quiz.clone(),
            cleanup: Arc::clone(&cleanup),
            policy,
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
                policy,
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
            policy,
            worker_future,
        );

        Ok(session.session_id)
    }
}

fn map_game_state_error(error: GameStateError) -> MusicQuizCommandError {
    match error {
        GameStateError::GameAlreadyActiveInServer => {
            MusicQuizCommandError::GameAlreadyRunningInGuild
        }
        GameStateError::PreparationAlreadyInProgress => MusicQuizCommandError::QuizAlreadyPreparing,
        GameStateError::TooManyConcurrentPreparations => {
            MusicQuizCommandError::TooManyQuizzesPreparing
        }
        GameStateError::CleanupPending => MusicQuizCommandError::VoiceCleanupPending,
        GameStateError::ShuttingDown => MusicQuizCommandError::ServiceShuttingDown,
    }
}

fn spawn_supervised_session<F>(
    game_state: Arc<GameState>,
    guild_id: GuildId,
    session_id: SessionId,
    quiz: MusicQuizHandle,
    cleanup: Arc<dyn SessionCleanup>,
    policy: CleanupPolicy,
    worker_future: F,
) where
    F: Future<Output = WorkerExit> + Send + 'static,
{
    let supervisor_state = Arc::clone(&game_state);
    game_state.spawn_session_task(session_id, async move {
        let mut reg_guard =
            SessionRegistrationGuard::new(Arc::clone(&supervisor_state), guild_id, session_id);
        supervisor_state.mark_running(guild_id, session_id);

        let worker = AbortOnDrop::new(tokio::spawn(worker_future));
        let exit = worker.join().await;

        cleanup_session(
            &supervisor_state,
            guild_id,
            session_id,
            &quiz,
            cleanup.as_ref(),
            policy,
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
                notify_cancelled_bounded(
                    guild_id,
                    session_id,
                    cleanup.as_ref(),
                    policy.notify_timeout,
                )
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
                    policy.notify_timeout,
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
                    policy.notify_timeout,
                )
                .await;
            }
            Err(_) => {
                warn!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    "Music quiz worker task was aborted"
                );
                notify_cancelled_bounded(
                    guild_id,
                    session_id,
                    cleanup.as_ref(),
                    policy.notify_timeout,
                )
                .await;
            }
        }
    });
}

async fn reconcile_voice_cleanup(
    guild_id: GuildId,
    stale_session_id: SessionId,
    cleanup: &dyn SessionCleanup,
    leave_timeout: Duration,
) -> bool {
    match tokio::time::timeout(leave_timeout, cleanup.cleanup_voice()).await {
        Ok(Ok(())) => {
            info!(
                guild_id = guild_id.get(),
                stale_session_id = stale_session_id.get(),
                "Reconciled pending music quiz voice cleanup"
            );
            true
        }
        Ok(Err(error)) => {
            warn!(
                guild_id = guild_id.get(),
                stale_session_id = stale_session_id.get(),
                error = %error,
                "Pending music quiz voice cleanup reconciliation failed"
            );
            false
        }
        Err(_) => {
            warn!(
                guild_id = guild_id.get(),
                stale_session_id = stale_session_id.get(),
                "Pending music quiz voice cleanup reconciliation timed out"
            );
            false
        }
    }
}

async fn cleanup_session(
    game_state: &GameState,
    guild_id: GuildId,
    session_id: SessionId,
    quiz: &MusicQuizHandle,
    cleanup: &dyn SessionCleanup,
    policy: CleanupPolicy,
) -> bool {
    game_state.mark_cleaning_up(guild_id, session_id);
    // Freeze any unfinished round before awaiting external voice cleanup.
    let _ = quiz.close_round().await;

    let max_attempts = policy.max_attempts.max(1);
    for attempt in 1..=max_attempts {
        match tokio::time::timeout(policy.leave_timeout, cleanup.cleanup_voice()).await {
            Ok(Ok(())) => {
                game_state.end_session(guild_id, session_id);
                return true;
            }
            Ok(Err(error)) => {
                warn!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    attempt,
                    max_attempts,
                    error = %error,
                    "Failed to clean up voice call during music quiz cleanup"
                );
            }
            Err(_) => {
                warn!(
                    guild_id = guild_id.get(),
                    session_id = session_id.get(),
                    attempt,
                    max_attempts,
                    "Timed out cleaning up voice call during music quiz cleanup"
                );
            }
        }

        if attempt < max_attempts {
            let factor = 1_u32 << (attempt - 1).min(4);
            tokio::time::sleep(policy.retry_backoff.saturating_mul(factor)).await;
        }
    }

    error!(
        guild_id = guild_id.get(),
        session_id = session_id.get(),
        max_attempts,
        "Voice cleanup did not succeed after bounded retries; reserving guild until reconciled"
    );
    game_state.mark_cleanup_pending(guild_id, session_id);
    false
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
