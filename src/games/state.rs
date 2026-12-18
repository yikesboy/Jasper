use crate::games::music_quiz::MusicQuizHandle;
use crate::{Error as AppError, games};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use serenity::all::{ChannelId, GuildId, Message};
use serenity::http::Http;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::warn;

pub const DEFAULT_MAX_CONCURRENT_PREPARATIONS: usize = 4;

#[derive(Error, Debug)]
pub enum GameStateError {
    #[error("Game is already active in this server.")]
    GameAlreadyActiveInServer,

    #[error("A game is already being prepared in this server.")]
    PreparationAlreadyInProgress,

    #[error("Too many games are being prepared across servers right now.")]
    TooManyConcurrentPreparations,

    #[error("Previous game is still cleaning up its voice connection.")]
    CleanupPending,

    #[error("Bot is shutting down; cannot start a new game.")]
    ShuttingDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

impl SessionId {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Cancelled,
    BotDisconnected,
    BotMoved,
    BotServerMuted,
    VoiceChannelEmpty,
    ChannelDeleted,
    GuildUnavailable,
}

#[derive(Clone, Copy, Debug)]
pub struct VoiceStateChange {
    pub user_id: serenity::all::UserId,
    pub old_channel_id: Option<ChannelId>,
    pub new_channel_id: Option<ChannelId>,
    pub server_muted: bool,
    pub suppressed: bool,
}

#[derive(Clone, Debug)]
pub struct CancellationToken {
    sender: watch::Sender<Option<StopReason>>,
    receiver: watch::Receiver<Option<StopReason>>,
}

impl CancellationToken {
    pub fn new() -> Self {
        let (sender, receiver) = watch::channel(None);
        Self { sender, receiver }
    }

    pub fn cancel(&self) {
        self.cancel_with(StopReason::Cancelled);
    }

    pub fn cancel_with(&self, reason: StopReason) {
        self.sender.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
    }

    pub fn is_cancelled(&self) -> bool {
        self.receiver.borrow().is_some()
    }

    pub async fn cancelled(&self) {
        let _ = self.wait_for_stop().await;
    }

    pub async fn wait_for_stop(&self) -> StopReason {
        let mut receiver = self.receiver.clone();
        if let Some(reason) = *receiver.borrow_and_update() {
            return reason;
        }
        // Only Err if all senders drop; treat channel closure as Cancelled.
        receiver
            .wait_for(|reason| reason.is_some())
            .await
            .ok()
            .and_then(|reason| *reason)
            .unwrap_or(StopReason::Cancelled)
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Preparing,
    Starting,
    Running,
    CleaningUp,
    CleanupPending,
    Reconciling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionStatus {
    pub session_id: SessionId,
    pub channel_id: ChannelId,
    pub voice_channel_id: Option<ChannelId>,
    pub phase: SessionPhase,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct SessionHandle {
    pub session_id: SessionId,
    pub cancel: CancellationToken,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub enum StartClaim {
    Started(SessionHandle),
    NeedsReconciliation(SessionId),
}

pub enum PreparationClaim {
    Reserved(PreparationReservation),
    NeedsReconciliation(SessionId),
}

/// Scope-bound reservation for a guild in `SessionPhase::Preparing`, paired
/// with a global preparation concurrency permit. Dropping it before promotion
/// automatically frees both the guild entry and the global permit.
pub struct PreparationReservation {
    game_state: Arc<GameState>,
    guild_id: GuildId,
    session_id: SessionId,
    cancel: CancellationToken,
    _permit: OwnedSemaphorePermit,
    armed: bool,
}

impl PreparationReservation {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreparationReservation {
    fn drop(&mut self) {
        if self.armed {
            self.game_state.end_session(self.guild_id, self.session_id);
        }
    }
}

pub struct GameState {
    next_session_id: AtomicU64,
    shutting_down: AtomicBool,
    games: DashMap<GuildId, GuildMusicQuiz>,
    tasks: Arc<Mutex<HashMap<SessionId, JoinHandle<()>>>>,
    preparation_permits: Arc<Semaphore>,
}

enum GuildSessionState {
    Preparing,
    Starting {
        quiz: MusicQuizHandle,
        voice_channel_id: ChannelId,
    },
    Running {
        quiz: MusicQuizHandle,
        voice_channel_id: ChannelId,
    },
    CleaningUp,
    CleanupPending,
    Reconciling,
}

impl GuildSessionState {
    fn phase(&self) -> SessionPhase {
        match self {
            Self::Preparing => SessionPhase::Preparing,
            Self::Starting { .. } => SessionPhase::Starting,
            Self::Running { .. } => SessionPhase::Running,
            Self::CleaningUp => SessionPhase::CleaningUp,
            Self::CleanupPending => SessionPhase::CleanupPending,
            Self::Reconciling => SessionPhase::Reconciling,
        }
    }

    fn active_quiz(&self) -> Option<MusicQuizHandle> {
        match self {
            Self::Starting { quiz, .. } | Self::Running { quiz, .. } => Some(quiz.clone()),
            Self::Preparing | Self::CleaningUp | Self::CleanupPending | Self::Reconciling => None,
        }
    }

    fn voice_channel_id(&self) -> Option<ChannelId> {
        match self {
            Self::Starting {
                voice_channel_id, ..
            }
            | Self::Running {
                voice_channel_id, ..
            } => Some(*voice_channel_id),
            Self::Preparing | Self::CleaningUp | Self::CleanupPending | Self::Reconciling => None,
        }
    }
}

struct GuildMusicQuiz {
    session_id: SessionId,
    channel_id: ChannelId,
    state: GuildSessionState,
    cancel: CancellationToken,
}

struct TaskUntrackGuard {
    tasks: Arc<Mutex<HashMap<SessionId, JoinHandle<()>>>>,
    session_id: SessionId,
}

impl Drop for TaskUntrackGuard {
    fn drop(&mut self) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.session_id);
    }
}

fn occupied_phase_error(phase: SessionPhase) -> GameStateError {
    match phase {
        SessionPhase::Preparing => GameStateError::PreparationAlreadyInProgress,
        SessionPhase::CleaningUp | SessionPhase::CleanupPending | SessionPhase::Reconciling => {
            GameStateError::CleanupPending
        }
        SessionPhase::Starting | SessionPhase::Running => GameStateError::GameAlreadyActiveInServer,
    }
}

impl GameState {
    pub fn new() -> Self {
        Self::with_max_concurrent_preparations(DEFAULT_MAX_CONCURRENT_PREPARATIONS)
    }

    pub fn with_max_concurrent_preparations(max_concurrent_preparations: usize) -> Self {
        Self {
            next_session_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            games: DashMap::new(),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            preparation_permits: Arc::new(Semaphore::new(max_concurrent_preparations.max(1))),
        }
    }

    #[cfg(test)]
    fn with_shard_amount(shards: usize) -> Self {
        Self {
            next_session_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            games: DashMap::with_shard_amount(shards),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            preparation_permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_PREPARATIONS)),
        }
    }

    fn new_entry(
        &self,
        channel_id: ChannelId,
        state: GuildSessionState,
    ) -> (GuildMusicQuiz, SessionHandle) {
        let session_id = SessionId(self.next_session_id.fetch_add(1, Ordering::Relaxed));
        let cancel = CancellationToken::new();
        let entry = GuildMusicQuiz {
            session_id,
            channel_id,
            state,
            cancel: cancel.clone(),
        };
        (entry, SessionHandle { session_id, cancel })
    }

    #[cfg(test)]
    fn new_starting_entry(
        &self,
        channel_id: ChannelId,
        voice_channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> (GuildMusicQuiz, SessionHandle) {
        self.new_entry(
            channel_id,
            GuildSessionState::Starting {
                quiz,
                voice_channel_id,
            },
        )
    }

    fn build_preparation_reservation(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
        permit: OwnedSemaphorePermit,
    ) -> (GuildMusicQuiz, PreparationReservation) {
        let (guild_entry, handle) = self.new_entry(channel_id, GuildSessionState::Preparing);
        let reservation = PreparationReservation {
            game_state: Arc::clone(self),
            guild_id,
            session_id: handle.session_id,
            cancel: handle.cancel,
            _permit: permit,
            armed: true,
        };
        (guild_entry, reservation)
    }

    pub fn claim_for_preparation(
        self: &Arc<Self>,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<PreparationClaim, GameStateError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(GameStateError::ShuttingDown);
        }

        let reservation = match self.games.entry(guild_id) {
            Entry::Occupied(mut entry) => match entry.get().state.phase() {
                SessionPhase::CleanupPending => {
                    entry.get_mut().state = GuildSessionState::Reconciling;
                    return Ok(PreparationClaim::NeedsReconciliation(
                        entry.get().session_id,
                    ));
                }
                phase => return Err(occupied_phase_error(phase)),
            },
            Entry::Vacant(entry) => {
                let permit = Arc::clone(&self.preparation_permits)
                    .try_acquire_owned()
                    .map_err(|_| GameStateError::TooManyConcurrentPreparations)?;
                let (guild_entry, reservation) =
                    self.build_preparation_reservation(guild_id, channel_id, permit);
                entry.insert(guild_entry);
                reservation
            }
        };

        if self.shutting_down.load(Ordering::Acquire) {
            drop(reservation);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(PreparationClaim::Reserved(reservation))
    }

    pub fn complete_reconciliation_and_reserve(
        self: &Arc<Self>,
        guild_id: GuildId,
        stale_session_id: SessionId,
        channel_id: ChannelId,
    ) -> Result<PreparationReservation, GameStateError> {
        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, stale_session_id);
            return Err(GameStateError::ShuttingDown);
        }

        let reservation = match self.games.entry(guild_id) {
            Entry::Occupied(mut entry)
                if entry.get().session_id == stale_session_id
                    && entry.get().state.phase() == SessionPhase::Reconciling =>
            {
                let Ok(permit) = Arc::clone(&self.preparation_permits).try_acquire_owned() else {
                    // Reconciliation succeeded: clear the stale guild entry before returning the limit error.
                    entry.remove();
                    return Err(GameStateError::TooManyConcurrentPreparations);
                };
                let (guild_entry, reservation) =
                    self.build_preparation_reservation(guild_id, channel_id, permit);
                entry.insert(guild_entry);
                reservation
            }
            Entry::Occupied(entry) => return Err(occupied_phase_error(entry.get().state.phase())),
            Entry::Vacant(entry) => {
                let permit = Arc::clone(&self.preparation_permits)
                    .try_acquire_owned()
                    .map_err(|_| GameStateError::TooManyConcurrentPreparations)?;
                let (guild_entry, reservation) =
                    self.build_preparation_reservation(guild_id, channel_id, permit);
                entry.insert(guild_entry);
                reservation
            }
        };

        if self.shutting_down.load(Ordering::Acquire) {
            drop(reservation);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(reservation)
    }

    pub fn promote_reservation_to_starting(
        &self,
        mut reservation: PreparationReservation,
        channel_id: ChannelId,
        voice_channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> Result<SessionHandle, GameStateError> {
        let guild_id = reservation.guild_id;
        let session_id = reservation.session_id;
        let cancel = reservation.cancel.clone();

        if self.shutting_down.load(Ordering::Acquire) {
            drop(reservation);
            return Err(GameStateError::ShuttingDown);
        }

        match self.games.entry(guild_id) {
            Entry::Occupied(mut entry)
                if entry.get().session_id == session_id
                    && entry.get().channel_id == channel_id
                    && entry.get().state.phase() == SessionPhase::Preparing =>
            {
                entry.get_mut().state = GuildSessionState::Starting {
                    quiz,
                    voice_channel_id,
                };
                // Ownership transfers to the session lifecycle; disarm reservation so
                // dropping it releases the global preparation permit without removing the guild.
                reservation.disarm();
                drop(reservation);
            }
            Entry::Occupied(entry) => {
                reservation.disarm();
                return Err(occupied_phase_error(entry.get().state.phase()));
            }
            Entry::Vacant(_) => {
                reservation.disarm();
                return Err(GameStateError::ShuttingDown);
            }
        }

        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, session_id);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(SessionHandle { session_id, cancel })
    }

    #[cfg(test)]
    pub fn available_preparation_permits(&self) -> usize {
        self.preparation_permits.available_permits()
    }

    #[cfg(test)]
    pub fn start_quiz(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> Result<SessionHandle, GameStateError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(GameStateError::ShuttingDown);
        }

        let handle = match self.games.entry(guild_id) {
            Entry::Occupied(entry) => return Err(occupied_phase_error(entry.get().state.phase())),
            Entry::Vacant(entry) => {
                let (guild_entry, handle) = self.new_starting_entry(channel_id, channel_id, quiz);
                entry.insert(guild_entry);
                handle
            }
        };

        // Re-check after insert so a concurrent shutdown cannot leave an uncancelled entry behind.
        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, handle.session_id);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(handle)
    }

    #[cfg(test)]
    pub fn claim_for_start(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        voice_channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> Result<StartClaim, GameStateError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(GameStateError::ShuttingDown);
        }

        let handle = match self.games.entry(guild_id) {
            Entry::Occupied(mut entry) => match entry.get().state.phase() {
                SessionPhase::CleanupPending => {
                    entry.get_mut().state = GuildSessionState::Reconciling;
                    return Ok(StartClaim::NeedsReconciliation(entry.get().session_id));
                }
                phase => return Err(occupied_phase_error(phase)),
            },
            Entry::Vacant(entry) => {
                let (guild_entry, handle) =
                    self.new_starting_entry(channel_id, voice_channel_id, quiz);
                entry.insert(guild_entry);
                handle
            }
        };

        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, handle.session_id);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(StartClaim::Started(handle))
    }

    #[cfg(test)]
    pub fn complete_reconciliation_and_start(
        &self,
        guild_id: GuildId,
        stale_session_id: SessionId,
        channel_id: ChannelId,
        voice_channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> Result<SessionHandle, GameStateError> {
        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, stale_session_id);
            return Err(GameStateError::ShuttingDown);
        }

        let handle = match self.games.entry(guild_id) {
            Entry::Occupied(mut entry)
                if entry.get().session_id == stale_session_id
                    && entry.get().state.phase() == SessionPhase::Reconciling =>
            {
                let (guild_entry, handle) =
                    self.new_starting_entry(channel_id, voice_channel_id, quiz);
                entry.insert(guild_entry);
                handle
            }
            Entry::Occupied(entry) => return Err(occupied_phase_error(entry.get().state.phase())),
            Entry::Vacant(entry) => {
                let (guild_entry, handle) =
                    self.new_starting_entry(channel_id, voice_channel_id, quiz);
                entry.insert(guild_entry);
                handle
            }
        };

        if self.shutting_down.load(Ordering::Acquire) {
            self.end_session(guild_id, handle.session_id);
            return Err(GameStateError::ShuttingDown);
        }

        Ok(handle)
    }

    pub fn revert_reconciliation_to_pending(
        &self,
        guild_id: GuildId,
        stale_session_id: SessionId,
    ) -> bool {
        if let Some(mut entry) = self.games.get_mut(&guild_id)
            && entry.session_id == stale_session_id
            && entry.state.phase() == SessionPhase::Reconciling
        {
            entry.state = GuildSessionState::CleanupPending;
            return true;
        }
        false
    }

    pub fn mark_running(&self, guild_id: GuildId, session_id: SessionId) -> bool {
        if let Some(mut entry) = self.games.get_mut(&guild_id)
            && entry.session_id == session_id
            && let GuildSessionState::Starting {
                quiz,
                voice_channel_id,
            } = &entry.state
        {
            entry.state = GuildSessionState::Running {
                quiz: quiz.clone(),
                voice_channel_id: *voice_channel_id,
            };
            return true;
        }
        false
    }

    pub fn mark_cleaning_up(&self, guild_id: GuildId, session_id: SessionId) -> bool {
        if let Some(mut entry) = self.games.get_mut(&guild_id)
            && entry.session_id == session_id
        {
            entry.state = GuildSessionState::CleaningUp;
            return true;
        }
        false
    }

    pub fn mark_cleanup_pending(&self, guild_id: GuildId, session_id: SessionId) -> bool {
        if let Some(mut entry) = self.games.get_mut(&guild_id)
            && entry.session_id == session_id
        {
            entry.state = GuildSessionState::CleanupPending;
            return true;
        }
        false
    }

    pub fn session_status(&self, guild_id: GuildId) -> Option<SessionStatus> {
        self.games.get(&guild_id).map(|entry| SessionStatus {
            session_id: entry.session_id,
            channel_id: entry.channel_id,
            voice_channel_id: entry.state.voice_channel_id(),
            phase: entry.state.phase(),
            cancelled: entry.cancel.is_cancelled(),
        })
    }

    pub fn handle_voice_state_update(
        &self,
        guild_id: GuildId,
        bot_user_id: serenity::all::UserId,
        change: VoiceStateChange,
        remaining_humans_in_quiz_channel: Option<usize>,
    ) -> Option<StopReason> {
        let entry = self.games.get(&guild_id)?;
        let quiz_voice_channel_id = entry.state.voice_channel_id()?;
        let phase = entry.state.phase();

        let reason = if change.user_id == bot_user_id {
            if change.new_channel_id == Some(quiz_voice_channel_id)
                && (change.server_muted || change.suppressed)
            {
                Some(StopReason::BotServerMuted)
            } else if phase == SessionPhase::Running {
                match change.new_channel_id {
                    None => Some(StopReason::BotDisconnected),
                    Some(channel_id) if channel_id != quiz_voice_channel_id => {
                        Some(StopReason::BotMoved)
                    }
                    Some(_) => None,
                }
            } else {
                None
            }
        } else if phase == SessionPhase::Running
            && change.old_channel_id == Some(quiz_voice_channel_id)
            && change.new_channel_id != Some(quiz_voice_channel_id)
            && remaining_humans_in_quiz_channel == Some(0)
        {
            Some(StopReason::VoiceChannelEmpty)
        } else {
            None
        }?;

        entry.cancel.cancel_with(reason);
        Some(reason)
    }

    pub fn handle_channel_delete(
        &self,
        guild_id: GuildId,
        deleted_channel_id: ChannelId,
    ) -> Option<SessionId> {
        let entry = self.games.get(&guild_id)?;
        let matches_channel = entry.channel_id == deleted_channel_id
            || entry.state.voice_channel_id() == Some(deleted_channel_id);
        if !matches_channel {
            return None;
        }
        entry.cancel.cancel_with(StopReason::ChannelDeleted);
        Some(entry.session_id)
    }

    pub fn handle_guild_delete(&self, guild_id: GuildId) -> Option<SessionId> {
        let entry = self.games.get(&guild_id)?;
        entry.cancel.cancel_with(StopReason::GuildUnavailable);
        Some(entry.session_id)
    }

    pub fn cancel_session(&self, guild_id: GuildId) -> Option<SessionId> {
        let entry = self.games.get(&guild_id)?;
        entry.cancel.cancel();
        Some(entry.session_id)
    }

    pub fn cancel_all(&self) -> Vec<SessionId> {
        self.games
            .iter()
            .map(|entry| {
                entry.cancel.cancel();
                entry.session_id
            })
            .collect()
    }

    pub async fn handle_message(&self, http: &Http, msg: &Message) -> Result<(), AppError> {
        let Some(guild_id) = msg.guild_id else {
            return Ok(());
        };

        // Own the handle before awaiting: a DashMap guard would otherwise keep
        // a blocking shard lock held during scoring and Discord HTTP requests.
        let quiz = self
            .games
            .get(&guild_id)
            .filter(|entry| entry.channel_id == msg.channel_id)
            .and_then(|entry| entry.state.active_quiz());
        if let Some(quiz) = quiz {
            games::music_quiz::message_handler::handle_message(http, msg, &quiz).await?;
        }

        Ok(())
    }

    pub fn end_session(&self, guild_id: GuildId, session_id: SessionId) -> bool {
        self.games
            .remove_if(&guild_id, |_, entry| entry.session_id == session_id)
            .is_some()
    }

    #[cfg(test)]
    pub fn end_game(&self, guild_id: GuildId) {
        if let Some((_, entry)) = self.games.remove(&guild_id) {
            entry.cancel.cancel();
        }
    }

    pub fn spawn_session_task<F>(&self, session_id: SessionId, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tasks_ref = Arc::clone(&self.tasks);
        let handle = tokio::spawn(async move {
            let _untrack = TaskUntrackGuard {
                tasks: tasks_ref,
                session_id,
            };
            task.await;
        });
        // Hold the lock across spawn + insert so even an instant completion
        // cannot untrack before the JoinHandle is stored.
        tasks.insert(session_id, handle);
    }

    #[cfg(test)]
    pub fn active_task_count(&self) -> usize {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub async fn shutdown(&self, drain_timeout: Duration) {
        self.shutting_down.store(true, Ordering::Release);
        self.cancel_all();

        let deadline = Instant::now() + drain_timeout;
        let mut timed_out = false;

        loop {
            let drained: Vec<(SessionId, JoinHandle<()>)> = {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                tasks.drain().collect()
            };

            if drained.is_empty() {
                break;
            }

            let mut iter = drained.into_iter();
            while let Some((session_id, mut handle)) = iter.next() {
                if timeout_at(deadline, &mut handle).await.is_err() {
                    timed_out = true;
                    warn!(
                        session_id = session_id.get(),
                        "Timed out draining music quiz session task; aborting remaining tasks"
                    );
                    abort_and_wait(session_id, handle).await;
                    for (other_id, other_handle) in iter {
                        warn!(
                            session_id = other_id.get(),
                            "Aborting music quiz session task after shutdown timeout"
                        );
                        abort_and_wait(other_id, other_handle).await;
                    }
                    break;
                }
            }

            if timed_out {
                let remaining: Vec<(SessionId, JoinHandle<()>)> = {
                    let mut tasks = self
                        .tasks
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    tasks.drain().collect()
                };
                for (session_id, handle) in remaining {
                    warn!(
                        session_id = session_id.get(),
                        "Aborting late music quiz cleanup task after shutdown timeout"
                    );
                    abort_and_wait(session_id, handle).await;
                }
                break;
            }
        }

        if timed_out {
            self.cancel_all();
            self.games.clear();
        }
    }
}

async fn abort_and_wait(session_id: SessionId, handle: JoinHandle<()>) {
    handle.abort();
    if timeout(Duration::from_millis(200), handle).await.is_err() {
        warn!(
            session_id = session_id.get(),
            "Aborted music quiz task did not unwind within shutdown grace period"
        );
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
