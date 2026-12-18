mod notifier;
mod playback;
mod preparation;
mod runtime;
mod supervisor;
mod voice;

pub use runtime::human_voice_channel_participants;
pub use supervisor::SHUTDOWN_DRAIN_TIMEOUT;

use crate::Context;
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::quiz::MusicQuiz;
use preparation::MusicQuizPreparationService;
use runtime::{MusicQuizRuntime, PreparedMusicQuiz, capture_voice_membership};
use std::sync::Arc;
use supervisor::run_cancellable_preparation;
use tracing::{info, warn};
use url::Url;

const TOTAL_ROUNDS_DEFAULT: u32 = 5;

pub async fn start_from_command(
    ctx: Context<'_>,
    playlist: String,
    total_rounds: Option<u32>,
) -> Result<(), MusicQuizCommandError> {
    let guild_id = ctx
        .guild_id()
        .ok_or(MusicQuizCommandError::MustBeUsedInGuild)?;
    let requested_rounds = total_rounds.unwrap_or(TOTAL_ROUNDS_DEFAULT);

    info!(
        guild_id = guild_id.get(),
        user_id = ctx.author().id.get(),
        requested_rounds,
        "Received music quiz command"
    );

    let spotify_playlist = Url::parse(&playlist).map_err(MusicQuizCommandError::InvalidUrl)?;
    let initial_membership = capture_voice_membership(&ctx, guild_id, ctx.author().id)?;
    validate_participant_count(initial_membership.participants.len())?;

    let runtime = MusicQuizRuntime::new(
        ctx.serenity_context().clone(),
        ctx.channel_id(),
        guild_id,
        Arc::clone(&ctx.data().game_state),
    );

    // Reserve guild ownership and a global preparation permit before external Spotify/iTunes I/O.
    let reservation = runtime.reserve_preparation().await.map_err(|error| {
        warn!(
            guild_id = guild_id.get(),
            user_id = ctx.author().id.get(),
            error = %error,
            "Music quiz guild reservation rejected"
        );
        error
    })?;

    info!(
        guild_id = guild_id.get(),
        session_id = reservation.session_id().get(),
        voice_channel_id = initial_membership.voice_channel_id.get(),
        participant_count = initial_membership.participants.len(),
        total_rounds = requested_rounds,
        "Prepared music quiz context"
    );

    let tracks = match run_cancellable_preparation(
        &reservation,
        MusicQuizPreparationService::fetch_quiz_tracks(
            ctx.data(),
            spotify_playlist,
            requested_rounds,
        ),
    )
    .await
    {
        Ok(tracks) => tracks,
        Err(error) => {
            warn!(
                guild_id = guild_id.get(),
                session_id = reservation.session_id().get(),
                user_id = ctx.author().id.get(),
                error = %error,
                "Music quiz preparation failed"
            );
            return Err(error);
        }
    };

    // Revalidate the caller's voice channel and current human roster right before joining
    // so moves or departures during preparation cannot leave the quiz on a stale snapshot.
    let current_membership = capture_voice_membership(&ctx, guild_id, ctx.author().id)?;
    validate_participant_count(current_membership.participants.len())?;
    if current_membership.voice_channel_id != initial_membership.voice_channel_id
        || current_membership.participants.len() != initial_membership.participants.len()
    {
        info!(
            guild_id = guild_id.get(),
            session_id = reservation.session_id().get(),
            voice_channel_id = current_membership.voice_channel_id.get(),
            participant_count = current_membership.participants.len(),
            "Updated music quiz voice channel or roster after preparation"
        );
    }

    let prepared = PreparedMusicQuiz::new(
        MusicQuiz::new(requested_rounds, current_membership.participants),
        current_membership.voice_channel_id,
        tracks,
    );

    ctx.say("🎵 Starting Music Quiz! Joining voice channel...")
        .await
        .map_err(|error| {
            warn!(
                guild_id = guild_id.get(),
                session_id = reservation.session_id().get(),
                user_id = ctx.author().id.get(),
                error = %error,
                "Failed to send music quiz startup response"
            );
            MusicQuizCommandError::ErrorCreatingResponse(Box::new(error))
        })?;

    runtime
        .start(reservation, prepared)
        .await
        .map_err(|error| {
            warn!(
                guild_id = guild_id.get(),
                user_id = ctx.author().id.get(),
                error = %error,
                "Failed to launch music quiz runtime"
            );
            error
        })?;

    info!(
        guild_id = guild_id.get(),
        user_id = ctx.author().id.get(),
        requested_rounds,
        "Music quiz runtime launched"
    );

    Ok(())
}

fn validate_participant_count(participant_count: usize) -> Result<(), MusicQuizCommandError> {
    if participant_count < 1 {
        return Err(MusicQuizCommandError::TooFewUsersInChannel {
            actual: participant_count,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_participant_count;
    use crate::commands::MusicQuizCommandError;

    #[test]
    fn one_human_user_is_enough_to_start_quiz() {
        assert!(validate_participant_count(1).is_ok());
    }

    #[test]
    fn multiple_human_users_are_still_allowed() {
        assert!(validate_participant_count(3).is_ok());
    }

    #[test]
    fn zero_human_users_is_rejected() {
        let error = validate_participant_count(0).unwrap_err();

        assert!(matches!(
            error,
            MusicQuizCommandError::TooFewUsersInChannel { actual: 0 }
        ));
    }
}
