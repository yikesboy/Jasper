use crate::games::music_quiz::MusicQuizHandle;
use crate::{games, Error as AppError};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use serenity::all::{ChannelId, GuildId, Message};
use serenity::http::Http;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum GameStateError {
    #[error("Game is already active in this server.")]
    GameAlreadyActiveInServer,
}

pub struct GameState {
    games: DashMap<GuildId, GuildMusicQuiz>,
}

struct GuildMusicQuiz {
    channel_id: ChannelId,
    quiz: MusicQuizHandle,
}

impl GameState {
    pub fn new() -> Self {
        Self {
            games: DashMap::new(),
        }
    }

    pub fn start_quiz(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        quiz: MusicQuizHandle,
    ) -> Result<(), GameStateError> {
        match self.games.entry(guild_id) {
            Entry::Occupied(_) => Err(GameStateError::GameAlreadyActiveInServer),
            Entry::Vacant(entry) => {
                entry.insert(GuildMusicQuiz { channel_id, quiz });
                Ok(())
            }
        }
    }

    pub async fn handle_message(
        &self,
        http: &Http,
        msg: &Message,
    ) -> Result<(), AppError> {
        let Some(guild_id) = msg.guild_id else {
            return Ok(());
        };

        // Own the handle before awaiting: a DashMap guard would otherwise keep
        // a blocking shard lock held during scoring and Discord HTTP requests.
        let quiz = self
            .games
            .get(&guild_id)
            .filter(|entry| entry.channel_id == msg.channel_id)
            .map(|entry| entry.quiz.clone());
        if let Some(quiz) = quiz {
            games::music_quiz::message_handler::handle_message(http, msg, &quiz).await?;
        }

        Ok(())
    }

    pub fn end_game(&self, guild_id: GuildId) {
        self.games.remove(&guild_id);
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
