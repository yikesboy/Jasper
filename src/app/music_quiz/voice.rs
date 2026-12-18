use super::playback::{self, PreviewPlayback};
use crate::commands::MusicQuizCommandError;
use crate::services::http::{StreamingHttpTimeouts, build_streaming_client};
use reqwest::Client;
use serenity::all::{ChannelId, GuildId};
use serenity::async_trait;
use serenity::client::Context as SerenityContext;
use songbird::error::JoinError;
use songbird::input::HttpRequest;
use songbird::{CoreEvent, Event, EventContext, EventHandler, Songbird, tracks::Track};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tracing::debug;
use url::Url;

#[derive(Clone)]
pub struct MusicQuizVoice {
    serenity_ctx: SerenityContext,
    guild_id: GuildId,
    preview_http: Client,
    disconnected: watch::Receiver<bool>,
    disconnect_sender: watch::Sender<bool>,
}

impl MusicQuizVoice {
    pub fn new(serenity_ctx: SerenityContext, guild_id: GuildId) -> Self {
        let (disconnect_sender, disconnected) = watch::channel(false);
        Self {
            serenity_ctx,
            guild_id,
            preview_http: build_streaming_client(StreamingHttpTimeouts::default()),
            disconnected,
            disconnect_sender,
        }
    }

    pub async fn join(&self, voice_channel_id: ChannelId) -> Result<(), MusicQuizCommandError> {
        debug!(
            guild_id = self.guild_id.get(),
            voice_channel_id = voice_channel_id.get(),
            "Joining music quiz voice channel"
        );
        let songbird = songbird::get(&self.serenity_ctx)
            .await
            .ok_or(MusicQuizCommandError::SongbirdNotInitialized)?;

        join_songbird(
            &songbird,
            self.guild_id,
            voice_channel_id,
            self.disconnect_sender.clone(),
        )
        .await?;

        debug!(
            guild_id = self.guild_id.get(),
            voice_channel_id = voice_channel_id.get(),
            "Joined music quiz voice channel"
        );
        Ok(())
    }

    pub(super) async fn play_preview(
        &self,
        preview_url: &Url,
    ) -> Result<PreviewPlayback, MusicQuizCommandError> {
        debug!(
            guild_id = self.guild_id.get(),
            "Starting music quiz preview playback"
        );
        let handler_lock = self.get_handler().await?;
        let mut handler = handler_lock.lock().await;
        let source = HttpRequest::new(self.preview_http.clone(), preview_url.to_string());

        let mut track = Track::from(source);
        // Install observers before submission, so even immediate failures persist.
        let state = playback::observe(&mut track);
        let handle = handler.play_only(track);
        Ok(PreviewPlayback {
            state,
            disconnected: self.disconnected.clone(),
            handle,
        })
    }

    pub async fn cleanup(&self) -> Result<(), MusicQuizCommandError> {
        debug!(
            guild_id = self.guild_id.get(),
            "Stopping playback and removing music quiz voice call"
        );
        let songbird = songbird::get(&self.serenity_ctx)
            .await
            .ok_or(MusicQuizCommandError::SongbirdNotInitialized)?;

        cleanup_songbird_call(&songbird, self.guild_id).await?;

        debug!(
            guild_id = self.guild_id.get(),
            "Removed music quiz voice call"
        );
        Ok(())
    }

    async fn get_handler(&self) -> Result<Arc<Mutex<songbird::Call>>, MusicQuizCommandError> {
        let songbird = songbird::get(&self.serenity_ctx)
            .await
            .ok_or(MusicQuizCommandError::SongbirdNotInitialized)?;

        songbird
            .get(self.guild_id)
            .ok_or(MusicQuizCommandError::SongbirdCallDoesNotExist)
    }
}

pub(super) async fn join_songbird(
    songbird: &Songbird,
    guild_id: GuildId,
    voice_channel_id: ChannelId,
    disconnect_sender: watch::Sender<bool>,
) -> Result<(), MusicQuizCommandError> {
    let call = songbird
        .join(guild_id, voice_channel_id)
        .await
        .map_err(MusicQuizCommandError::FailedToJoinVoiceChannel)?;

    call.lock().await.add_global_event(
        Event::Core(CoreEvent::DriverDisconnect),
        DisconnectObserver(disconnect_sender),
    );
    Ok(())
}

pub(super) async fn cleanup_songbird_call(
    songbird: &Songbird,
    guild_id: GuildId,
) -> Result<(), MusicQuizCommandError> {
    let Some(call_lock) = songbird.get(guild_id) else {
        return Ok(());
    };

    // Explicitly stop active tracks and clear global event handlers before
    // dropping the lock and removing the call from Songbird.
    {
        let mut call = call_lock.lock().await;
        call.stop();
        call.remove_all_global_events();
    }

    match songbird.remove(guild_id).await {
        Ok(()) | Err(JoinError::NoCall) => Ok(()),
        Err(error) => Err(MusicQuizCommandError::CouldNotLeaveChannel(error)),
    }
}

struct DisconnectObserver(watch::Sender<bool>);

#[async_trait]
impl EventHandler for DisconnectObserver {
    async fn act(&self, _: &EventContext<'_>) -> Option<Event> {
        self.0.send_replace(true);
        Some(Event::Cancel)
    }
}

#[cfg(test)]
#[path = "voice_tests.rs"]
mod tests;
