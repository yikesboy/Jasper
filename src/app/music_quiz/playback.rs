use crate::commands::MusicQuizCommandError;
use serenity::async_trait;
use songbird::{
    Event, EventContext, EventHandler, TrackEvent,
    events::EventData,
    tracks::{PlayMode, Track, TrackHandle},
};
use std::time::Duration;
use tokio::{sync::watch, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlaybackState {
    Preparing,
    Ready(Instant),
    Ended,
    Failed,
}

struct TrackObserver {
    state: watch::Sender<PlaybackState>,
    event: TrackEvent,
}

#[async_trait]
impl EventHandler for TrackObserver {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        let next = match context {
            EventContext::Track(tracks)
                if tracks
                    .iter()
                    .any(|(state, _)| matches!(state.playing, PlayMode::Errored(_))) =>
            {
                tracing::warn!(?tracks, "Music quiz audio pipeline failed");
                PlaybackState::Failed
            }
            _ => match self.event {
                TrackEvent::Playable => PlaybackState::Ready(Instant::now()),
                TrackEvent::End => PlaybackState::Ended,
                _ => PlaybackState::Failed,
            },
        };
        // Error also emits End; neither End nor a late Playable can hide failure.
        self.state.send_if_modified(|state| {
            if matches!(state, PlaybackState::Failed)
                || (matches!(state, PlaybackState::Ended) && next != PlaybackState::Failed)
                || (matches!(state, PlaybackState::Ready(_))
                    && matches!(next, PlaybackState::Ready(_)))
            {
                return false;
            }
            *state = next;
            true
        });
        Some(Event::Cancel)
    }
}

pub(super) fn observe(track: &mut Track) -> watch::Receiver<PlaybackState> {
    let (state, receiver) = watch::channel(PlaybackState::Preparing);
    for event in [TrackEvent::Playable, TrackEvent::Error, TrackEvent::End] {
        track.events.add_event(
            EventData::new(
                Event::Track(event),
                TrackObserver {
                    state: state.clone(),
                    event,
                },
            ),
            Duration::ZERO,
        );
    }
    receiver
}

pub(super) struct PreviewPlayback {
    pub state: watch::Receiver<PlaybackState>,
    pub disconnected: watch::Receiver<bool>,
    // Keep ownership even while a startup/round future is cancelled.
    pub handle: TrackHandle,
}

impl Drop for PreviewPlayback {
    fn drop(&mut self) {
        let _ = self.handle.stop();
    }
}

pub(super) async fn wait_until_ready(
    state: &mut watch::Receiver<PlaybackState>,
    disconnected: &mut watch::Receiver<bool>,
) -> Result<Instant, MusicQuizCommandError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if *disconnected.borrow_and_update() {
                return Err(MusicQuizCommandError::PlaybackDisconnected);
            }
            match *state.borrow_and_update() {
                PlaybackState::Ready(at) => return Ok(at),
                PlaybackState::Failed => return Err(MusicQuizCommandError::PlaybackFailed),
                PlaybackState::Ended => return Err(MusicQuizCommandError::PlaybackEndedBeforeReady),
                PlaybackState::Preparing => {}
            }
            tokio::select! {
                result = state.changed() => result.map_err(|_| MusicQuizCommandError::PlaybackEventsLost)?,
                result = disconnected.changed() => result.map_err(|_| MusicQuizCommandError::PlaybackEventsLost)?,
            }
        }
    })
    .await
    .map_err(|_| MusicQuizCommandError::PlaybackStartupTimedOut)?
}

pub(super) async fn wait_until_ended(
    state: &mut watch::Receiver<PlaybackState>,
    disconnected: &mut watch::Receiver<bool>,
) -> Result<(), MusicQuizCommandError> {
    loop {
        if *disconnected.borrow_and_update() {
            return Err(MusicQuizCommandError::PlaybackDisconnected);
        }
        match *state.borrow_and_update() {
            PlaybackState::Failed => return Err(MusicQuizCommandError::PlaybackFailed),
            PlaybackState::Ended => return Ok(()),
            _ => {}
        }
        tokio::select! {
            result = state.changed() => result.map_err(|_| MusicQuizCommandError::PlaybackEventsLost)?,
            result = disconnected.changed() => result.map_err(|_| MusicQuizCommandError::PlaybackEventsLost)?,
        }
    }
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
