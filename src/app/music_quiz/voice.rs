use super::playback::{self, PreviewPlayback};
use crate::commands::MusicQuizCommandError;
use reqwest::Client;
use serenity::all::{ChannelId, GuildId};
use serenity::async_trait;
use serenity::client::Context as SerenityContext;
use songbird::input::HttpRequest;
use songbird::{CoreEvent, Event, EventContext, EventHandler, tracks::Track};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tracing::debug;
use url::Url;

#[derive(Clone)]
pub struct MusicQuizVoice {
    serenity_ctx: SerenityContext,
    guild_id: GuildId,
    disconnected: watch::Receiver<bool>,
    disconnect_sender: watch::Sender<bool>,
}

impl MusicQuizVoice {
    pub fn new(serenity_ctx: SerenityContext, guild_id: GuildId) -> Self {
        let (disconnect_sender, disconnected) = watch::channel(false);
        Self {
            serenity_ctx,
            guild_id,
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

        songbird
            .join(self.guild_id, voice_channel_id)
            .await
            .map_err(MusicQuizCommandError::FailedToJoinVoiceChannel)?;

        self.get_handler().await?.lock().await.add_global_event(
            Event::Core(CoreEvent::DriverDisconnect),
            DisconnectObserver(self.disconnect_sender.clone()),
        );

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
        let client = Client::new();
        let source = HttpRequest::new(client, preview_url.to_string());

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

    pub async fn leave(&self) -> Result<(), MusicQuizCommandError> {
        debug!(
            guild_id = self.guild_id.get(),
            "Leaving music quiz voice channel"
        );
        let songbird = songbird::get(&self.serenity_ctx)
            .await
            .ok_or(MusicQuizCommandError::SongbirdNotInitialized)?;

        songbird
            .leave(self.guild_id)
            .await
            .map_err(MusicQuizCommandError::CouldNotLeaveChannel)?;

        debug!(
            guild_id = self.guild_id.get(),
            "Left music quiz voice channel"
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

struct DisconnectObserver(watch::Sender<bool>);

#[async_trait]
impl EventHandler for DisconnectObserver {
    async fn act(&self, _: &EventContext<'_>) -> Option<Event> {
        self.0.send_replace(true);
        Some(Event::Cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::DisconnectObserver;
    use songbird::{Event, EventContext, EventHandler};
    use tokio::sync::watch;

    #[tokio::test]
    async fn disconnect_observer_signals_disconnect_and_cancels_itself() {
        let (tx, rx) = watch::channel(false);
        let observer = DisconnectObserver(tx);

        let action = observer.act(&EventContext::Track(&[])).await;

        assert_eq!(action, Some(Event::Cancel));
        assert!(*rx.borrow());
    }
}
