use super::notifier::MusicQuizNotifier;
use super::playback::{PlaybackState, wait_until_ended, wait_until_ready};
use super::supervisor::{
    CleanupPolicy, SessionCleanup, SessionSupervisor, WorkerExit, reserve_for_preparation,
};
use super::voice::MusicQuizVoice;
use crate::Context;
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::{
    MusicQuizHandle, QuizTrack, handle::RoundCompletion, quiz::MusicQuiz,
};
use crate::games::state::{CancellationToken, GameState, PreparationReservation, StopReason};
use serenity::all::{ChannelId, Guild, GuildId, UserId};
use serenity::async_trait;
use serenity::client::Context as SerenityContext;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info};

pub(crate) struct PreparedMusicQuiz {
    quiz: MusicQuiz,
    voice_channel_id: ChannelId,
    tracks: Vec<QuizTrack>,
}

impl PreparedMusicQuiz {
    pub(crate) fn new(
        quiz: MusicQuiz,
        voice_channel_id: ChannelId,
        tracks: Vec<QuizTrack>,
    ) -> Self {
        Self {
            quiz,
            voice_channel_id,
            tracks,
        }
    }
}

pub struct MusicQuizRuntime {
    notifier: MusicQuizNotifier,
    voice: MusicQuizVoice,
    game_state: Arc<GameState>,
    guild_id: GuildId,
    response_channel_id: ChannelId,
}

impl MusicQuizRuntime {
    pub fn new(
        serenity_ctx: SerenityContext,
        response_channel_id: ChannelId,
        guild_id: GuildId,
        game_state: Arc<GameState>,
    ) -> Self {
        Self {
            notifier: MusicQuizNotifier::new(serenity_ctx.clone(), response_channel_id),
            voice: MusicQuizVoice::new(serenity_ctx, guild_id),
            guild_id,
            response_channel_id,
            game_state,
        }
    }

    pub async fn reserve_preparation(
        &self,
    ) -> Result<PreparationReservation, MusicQuizCommandError> {
        let cleanup = RuntimeCleanup {
            voice: self.voice.clone(),
            notifier: self.notifier.clone(),
        };
        reserve_for_preparation(
            &self.game_state,
            self.guild_id,
            self.response_channel_id,
            &cleanup,
            CleanupPolicy::default(),
        )
        .await
    }

    pub async fn start(
        self,
        reservation: PreparationReservation,
        prepared: PreparedMusicQuiz,
    ) -> Result<(), MusicQuizCommandError> {
        let round_count = prepared.tracks.len();
        let guild_id = self.guild_id;
        let channel_id = self.response_channel_id;
        let voice_channel_id = prepared.voice_channel_id;
        let quiz = MusicQuizHandle::new(prepared.quiz);
        let cleanup = Arc::new(RuntimeCleanup {
            voice: self.voice.clone(),
            notifier: self.notifier.clone(),
        });
        let voice = self.voice.clone();
        let game_state = Arc::clone(&self.game_state);
        let tracks = prepared.tracks;

        let session_id = SessionSupervisor {
            game_state,
            guild_id,
            channel_id,
            quiz: quiz.clone(),
            cleanup,
            policy: CleanupPolicy::default(),
        }
        .start_with_reservation(
            reservation,
            voice_channel_id,
            async move { voice.join(voice_channel_id).await },
            move |cancel| async move { self.run_cancellable(quiz, tracks, cancel).await },
        )
        .await?;

        info!(
            guild_id = guild_id.get(),
            session_id = session_id.get(),
            voice_channel_id = voice_channel_id.get(),
            rounds = round_count,
            "Music quiz runtime started"
        );
        Ok(())
    }

    async fn run_cancellable(
        self,
        quiz: MusicQuizHandle,
        tracks: Vec<QuizTrack>,
        cancel: CancellationToken,
    ) -> WorkerExit {
        tokio::select! {
            biased;
            reason = cancel.wait_for_stop() => stop_reason_to_worker_exit(reason),
            result = self.run(quiz, tracks) => match result {
                Ok(()) => WorkerExit::Completed,
                Err(error) => WorkerExit::Failed(error),
            },
        }
    }

    async fn run(
        &self,
        quiz: MusicQuizHandle,
        tracks: Vec<QuizTrack>,
    ) -> Result<(), MusicQuizCommandError> {
        for track in tracks {
            let mut playback = self.voice.play_preview(track.preview_url()).await?;
            let ready_at =
                wait_until_ready(&mut playback.state, &mut playback.disconnected).await?;
            // Until readiness there is no new round; the previous round stays closed.
            quiz.start_round(track).await;
            quiz.set_round_deadline(ready_at + Duration::from_secs(25))
                .await;
            let progress = quiz.round_progress().await;

            debug!(
                guild_id = self.guild_id.get(),
                round = progress.round_number,
                total_rounds = progress.total_rounds,
                "Starting music quiz round"
            );

            let outcome = tokio::try_join!(
                self.notifier.send_round_start(&quiz),
                wait_for_playback_round(
                    &quiz,
                    ready_at,
                    &mut playback.state,
                    &mut playback.disconnected,
                )
            )
            .map(|(_, result)| result);
            // Stop this exact track on every exit path, including cancellation.
            drop(playback);
            let (round_end, completion) = outcome?;
            if let Some(completion) = completion {
                self.notifier.send_round_completion(&completion).await?;
            }
            debug!(
                guild_id = self.guild_id.get(),
                round = progress.round_number,
                reason = round_end.as_str(),
                "Music quiz round finished"
            );
            delay_between_rounds(&quiz).await;
        }

        self.notifier.send_final_results(&quiz).await
    }
}

struct RuntimeCleanup {
    voice: MusicQuizVoice,
    notifier: MusicQuizNotifier,
}

#[async_trait]
impl SessionCleanup for RuntimeCleanup {
    async fn cleanup_voice(&self) -> Result<(), MusicQuizCommandError> {
        self.voice.cleanup().await
    }

    async fn notify_failure(
        &self,
        error: &MusicQuizCommandError,
    ) -> Result<(), MusicQuizCommandError> {
        self.notifier.send_failure(error).await
    }

    async fn notify_cancelled(&self) -> Result<(), MusicQuizCommandError> {
        self.notifier.send_cancelled().await
    }
}

#[derive(Debug)]
enum RoundEndReason {
    GuessedEarly,
    TimedOut,
    TrackEnded,
}

impl RoundEndReason {
    fn as_str(&self) -> &'static str {
        match self {
            Self::GuessedEarly => "guessed_early",
            Self::TimedOut => "timed_out",
            Self::TrackEnded => "track_ended",
        }
    }
}

pub(super) fn stop_reason_to_worker_exit(reason: StopReason) -> WorkerExit {
    match reason {
        StopReason::Cancelled | StopReason::GuildUnavailable => WorkerExit::Cancelled,
        StopReason::BotDisconnected => {
            WorkerExit::Failed(MusicQuizCommandError::PlaybackDisconnected)
        }
        StopReason::BotMoved => WorkerExit::Failed(MusicQuizCommandError::BotMovedFromVoiceChannel),
        StopReason::BotServerMuted => WorkerExit::Failed(MusicQuizCommandError::BotServerMuted),
        StopReason::VoiceChannelEmpty => {
            WorkerExit::Failed(MusicQuizCommandError::VoiceChannelEmpty)
        }
        StopReason::ChannelDeleted => {
            WorkerExit::Failed(MusicQuizCommandError::VoiceChannelDeleted)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceMembershipSnapshot {
    pub voice_channel_id: ChannelId,
    pub participants: Vec<UserId>,
}

pub fn capture_voice_membership(
    ctx: &Context<'_>,
    guild_id: GuildId,
    caller_id: UserId,
) -> Result<VoiceMembershipSnapshot, MusicQuizCommandError> {
    let guild = guild_id
        .to_guild_cached(&ctx.serenity_context().cache)
        .ok_or(MusicQuizCommandError::GuildNotCached)?;

    resolve_voice_membership(&guild, caller_id)
}

pub fn resolve_voice_membership(
    guild: &Guild,
    caller_id: UserId,
) -> Result<VoiceMembershipSnapshot, MusicQuizCommandError> {
    let voice_state = guild
        .voice_states
        .get(&caller_id)
        .ok_or(MusicQuizCommandError::UserNotInVoiceChannel)?;

    let voice_channel_id = voice_state
        .channel_id
        .ok_or(MusicQuizCommandError::UserHasNoChannelId)?;

    let participants = human_voice_channel_participants(guild, voice_channel_id);
    if participants.is_empty() {
        return Err(MusicQuizCommandError::TooFewUsersInChannel { actual: 0 });
    }

    Ok(VoiceMembershipSnapshot {
        voice_channel_id,
        participants,
    })
}

pub fn human_voice_channel_participants(guild: &Guild, channel_id: ChannelId) -> Vec<UserId> {
    guild
        .voice_states
        .values()
        .filter(|voice_state| voice_state.channel_id == Some(channel_id))
        .map(|voice_state| voice_state.user_id)
        .filter(|user_id| {
            guild
                .members
                .get(user_id)
                .map(|member| !member.user.bot)
                .unwrap_or(false)
        })
        .collect()
}

#[cfg(test)]
async fn wait_for_round_completion_or_timeout(
    quiz: &MusicQuizHandle,
) -> (RoundEndReason, Option<RoundCompletion>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    wait_for_round_until(quiz, deadline).await
}

async fn wait_for_round_until(
    quiz: &MusicQuizHandle,
    deadline: tokio::time::Instant,
) -> (RoundEndReason, Option<RoundCompletion>) {
    quiz.set_round_deadline(deadline).await;
    let reason = tokio::select! {
        Ok(()) = quiz.wait_for_round_complete() => RoundEndReason::GuessedEarly,
        _ = tokio::time::sleep_until(deadline) => RoundEndReason::TimedOut,
    };

    // Close under the guess mutex before any stop/reveal/intermission awaits.
    let completion = quiz.close_round().await;
    (reason, completion)
}

async fn wait_for_playback_round(
    quiz: &MusicQuizHandle,
    ready_at: tokio::time::Instant,
    state: &mut tokio::sync::watch::Receiver<PlaybackState>,
    disconnected: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(RoundEndReason, Option<RoundCompletion>), MusicQuizCommandError> {
    tokio::select! {
        biased;
        result = wait_until_ended(state, disconnected) => {
            let completion = quiz.close_round().await;
            result.map(|()| (RoundEndReason::TrackEnded, completion))
        }
        result = wait_for_round_until(quiz, ready_at + Duration::from_secs(25)) => Ok(result),
    }
}

async fn delay_between_rounds(quiz: &MusicQuizHandle) {
    let is_finished = quiz.is_finished().await;

    if !is_finished {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
