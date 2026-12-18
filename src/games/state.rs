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
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::warn;

#[derive(Error, Debug)]
pub enum GameStateError {
    #[error("Game is already active in this server.")]
    GameAlreadyActiveInServer,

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

#[derive(Clone, Debug)]
pub struct CancellationToken {
    sender: watch::Sender<bool>,
    receiver: watch::Receiver<bool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        let (sender, receiver) = watch::channel(false);
        Self { sender, receiver }
    }

    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }

    pub async fn cancelled(&self) {
        let mut receiver = self.receiver.clone();
        if *receiver.borrow_and_update() {
            return;
        }
        // Only Err if all senders drop; treat channel closure as cancelled.
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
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
    pub phase: SessionPhase,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct SessionHandle {
    pub session_id: SessionId,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug)]
pub enum StartClaim {
    Started(SessionHandle),
    NeedsReconciliation(SessionId),
}

pub struct GameState {
    next_session_id: AtomicU64,
    shutting_down: AtomicBool,
    games: DashMap<GuildId, GuildMusicQuiz>,
    tasks: Arc<Mutex<HashMap<SessionId, JoinHandle<()>>>>,
}

enum GuildSessionState {
    Starting(MusicQuizHandle),
    Running(MusicQuizHandle),
    CleaningUp,
    CleanupPending,
    Reconciling,
}

impl GuildSessionState {
    fn phase(&self) -> SessionPhase {
        match self {
            Self::Starting(_) => SessionPhase::Starting,
            Self::Running(_) => SessionPhase::Running,
            Self::CleaningUp => SessionPhase::CleaningUp,
            Self::CleanupPending => SessionPhase::CleanupPending,
            Self::Reconciling => SessionPhase::Reconciling,
        }
    }

    fn active_quiz(&self) -> Option<MusicQuizHandle> {
        match self {
            Self::Starting(quiz) | Self::Running(quiz) => Some(quiz.clone()),
            Self::CleaningUp | Self::CleanupPending | Self::Reconciling => None,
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
        SessionPhase::CleaningUp | SessionPhase::CleanupPending | SessionPhase::Reconciling => {
            GameStateError::CleanupPending
        }
        SessionPhase::Starting | SessionPhase::Running => GameStateError::GameAlreadyActiveInServer,
    }
}

impl GameState {
    pub fn new() -> Self {
        Self {
            next_session_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            games: DashMap::new(),
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    fn with_shard_amount(shards: usize) -> Self {
        Self {
            next_session_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            games: DashMap::with_shard_amount(shards),
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn new_starting_entry(
        &self,
        channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> (GuildMusicQuiz, SessionHandle) {
        let session_id = SessionId(self.next_session_id.fetch_add(1, Ordering::Relaxed));
        let cancel = CancellationToken::new();
        let entry = GuildMusicQuiz {
            session_id,
            channel_id,
            state: GuildSessionState::Starting(quiz),
            cancel: cancel.clone(),
        };
        (entry, SessionHandle { session_id, cancel })
    }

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
                let (guild_entry, handle) = self.new_starting_entry(channel_id, quiz);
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

    pub fn claim_for_start(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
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
                let (guild_entry, handle) = self.new_starting_entry(channel_id, quiz);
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

    pub fn complete_reconciliation_and_start(
        &self,
        guild_id: GuildId,
        stale_session_id: SessionId,
        channel_id: ChannelId,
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
                let (guild_entry, handle) = self.new_starting_entry(channel_id, quiz);
                entry.insert(guild_entry);
                handle
            }
            Entry::Occupied(entry) => return Err(occupied_phase_error(entry.get().state.phase())),
            Entry::Vacant(entry) => {
                let (guild_entry, handle) = self.new_starting_entry(channel_id, quiz);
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
            && let Some(quiz) = entry.state.active_quiz()
        {
            entry.state = GuildSessionState::Running(quiz);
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
            phase: entry.state.phase(),
            cancelled: entry.cancel.is_cancelled(),
        })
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
