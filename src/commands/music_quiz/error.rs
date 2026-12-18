use crate::games::music_quiz::MusicQuizError;
use crate::services::itunes::ItunesClientError;
use crate::services::spotify::SpotifyClientError;
use serenity::Error as SerenityError;
use songbird::error::JoinError;
use thiserror::Error;
use url::ParseError;

#[derive(Error, Debug)]
pub enum MusicQuizCommandError {
    #[error("Music quiz was cancelled.")]
    QuizCancelled,

    #[error("Music quiz encountered an unexpected internal error.")]
    RuntimePanicked,

    #[error("Bot is shutting down; cannot start a new music quiz.")]
    ServiceShuttingDown,

    #[error(
        "Previous music quiz is still cleaning up its voice connection. Please try again shortly."
    )]
    VoiceCleanupPending,

    #[error("Timed out preparing music quiz tracks. Please try again with a smaller playlist.")]
    PreparationTimedOut,

    #[error("Audio preview did not become playable within 10 seconds.")]
    PlaybackStartupTimedOut,

    #[error("Audio preview failed to load or decode.")]
    PlaybackFailed,

    #[error("Audio preview ended before becoming playable.")]
    PlaybackEndedBeforeReady,

    #[error("Voice connection was lost during preview playback.")]
    PlaybackDisconnected,

    #[error("Music quiz ended because the bot was moved out of the quiz voice channel.")]
    BotMovedFromVoiceChannel,

    #[error("Music quiz ended because the bot was server-muted.")]
    BotServerMuted,

    #[error("Music quiz ended because everyone left the voice channel.")]
    VoiceChannelEmpty,

    #[error("Music quiz ended because its voice or text channel was deleted.")]
    VoiceChannelDeleted,

    #[error("Audio playback event stream was lost.")]
    PlaybackEventsLost,

    #[error("Guild not cached")]
    GuildNotCached,

    #[error("User is not in a voice channel")]
    UserNotInVoiceChannel,

    #[error("User has no ChannelId")]
    UserHasNoChannelId,

    #[error("Songbird call does not exist")]
    SongbirdCallDoesNotExist,

    #[error("Sending message failed: {0}")]
    SendingMessageFailed(#[source] Box<SerenityError>),

    #[error(transparent)]
    MusicQuiz(#[from] MusicQuizError),

    #[error("Spotify API request failed: {0}")]
    Spotify(#[source] SpotifyClientError),

    #[error("iTunes API request failed: {0}")]
    Itunes(#[source] ItunesClientError),

    #[error("Could not leave channel: {0}")]
    CouldNotLeaveChannel(#[source] JoinError),

    #[error("Invalid URL: {0}")]
    InvalidUrl(#[source] ParseError),

    #[error("Error creating response: {0}")]
    ErrorCreatingResponse(#[source] Box<SerenityError>),

    #[error("Command must be used in a guild")]
    MustBeUsedInGuild,

    #[error("Songbird not initialized")]
    SongbirdNotInitialized,

    #[error("Game is already running on the server.")]
    GameAlreadyRunningInGuild,

    #[error("A music quiz is already being prepared on this server.")]
    QuizAlreadyPreparing,

    #[error("Too many music quizzes are being prepared right now. Please try again shortly.")]
    TooManyQuizzesPreparing,

    #[error("Too few users in channel. Need at least 1 human user, found {actual}.")]
    TooFewUsersInChannel { actual: usize },

    #[error("Playlist contains not enough songs. Expected: {expected} Actual: {actual}")]
    PlaylistContainsNotEnoughSongs { expected: u32, actual: u32 },

    #[error(
        "Playlist contains not enough previewable songs. Expected: {expected} Actual: {actual}"
    )]
    PlaylistContainsNotEnoughPreviewableSongs { expected: u32, actual: u32 },

    #[error("Failed to join voice channel: {0}")]
    FailedToJoinVoiceChannel(#[source] JoinError),
}
