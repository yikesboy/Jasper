use crate::Data;
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::QuizTrack;
use crate::services::itunes::ItunesClient;
use crate::services::spotify::SpotifyClient;
use rand::seq::SliceRandom;
use std::time::Duration;
use tracing::{debug, info};
use url::Url;

pub const DEFAULT_PREPARATION_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_MAX_PREVIEW_LOOKUPS: usize = 40;

#[derive(Clone, Copy, Debug)]
pub struct PreparationLimits {
    pub total_timeout: Duration,
    pub max_preview_lookups: usize,
}

impl Default for PreparationLimits {
    fn default() -> Self {
        Self {
            total_timeout: DEFAULT_PREPARATION_TIMEOUT,
            max_preview_lookups: DEFAULT_MAX_PREVIEW_LOOKUPS,
        }
    }
}

pub struct MusicQuizPreparationService;

impl MusicQuizPreparationService {
    pub async fn fetch_quiz_tracks(
        data: &Data,
        playlist_link: Url,
        count: u32,
    ) -> Result<Vec<QuizTrack>, MusicQuizCommandError> {
        Self::fetch_quiz_tracks_with_limits(
            &data.spotify,
            &data.itunes,
            playlist_link,
            count,
            PreparationLimits::default(),
        )
        .await
    }

    pub(crate) async fn fetch_quiz_tracks_with_limits(
        spotify: &SpotifyClient,
        itunes: &ItunesClient,
        playlist_link: Url,
        count: u32,
        limits: PreparationLimits,
    ) -> Result<Vec<QuizTrack>, MusicQuizCommandError> {
        tokio::time::timeout(limits.total_timeout, async {
            debug!(
                playlist_url = %playlist_link,
                requested_rounds = count,
                "Fetching music quiz playlist tracks"
            );
            let mut track_list = spotify
                .get_playlist_tracks(playlist_link)
                .await
                .map_err(MusicQuizCommandError::Spotify)?;

            debug!(
                spotify_track_count = track_list.len(),
                requested_rounds = count,
                "Fetched Spotify playlist tracks for music quiz"
            );

            if track_list.len() < count as usize {
                return Err(MusicQuizCommandError::PlaylistContainsNotEnoughSongs {
                    expected: count,
                    actual: u32::try_from(track_list.len()).unwrap_or(u32::MAX),
                });
            }

            track_list.shuffle(&mut rand::rng());

            let mut result = Vec::with_capacity(count as usize);
            let lookup_budget = limits.max_preview_lookups.max(count as usize);

            for track in track_list.into_iter().take(lookup_budget) {
                if result.len() >= count as usize {
                    break;
                }

                let preview_track = itunes
                    .search_preview_track(&track.into_search_query())
                    .await
                    .map_err(MusicQuizCommandError::Itunes)?;

                let Some(preview_track) = preview_track else {
                    continue;
                };

                let (title, artist, preview_url) = preview_track.into_parts();
                result.push(QuizTrack::new(title, artist, preview_url));
            }

            if result.len() < count as usize {
                return Err(
                    MusicQuizCommandError::PlaylistContainsNotEnoughPreviewableSongs {
                        expected: count,
                        actual: u32::try_from(result.len()).unwrap_or(u32::MAX),
                    },
                );
            }

            info!(
                selected_tracks = result.len(),
                requested_rounds = count,
                "Prepared previewable music quiz tracks"
            );
            Ok(result)
        })
        .await
        .map_err(|_| MusicQuizCommandError::PreparationTimedOut)?
    }
}

#[cfg(test)]
#[path = "preparation_tests.rs"]
mod tests;
