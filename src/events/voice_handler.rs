use crate::app::music_quiz::human_voice_channel_participants;
use crate::games::state::{GameState, VoiceStateChange};
use serenity::all::{ChannelId, Context, GuildId, VoiceState};
use tracing::info;

pub fn handle_voice_state_update(
    ctx: &Context,
    old: Option<&VoiceState>,
    new: &VoiceState,
    game_state: &GameState,
) {
    let Some(guild_id) = new
        .guild_id
        .or_else(|| old.and_then(|state| state.guild_id))
    else {
        return;
    };

    let Some(status) = game_state.session_status(guild_id) else {
        return;
    };
    let Some(quiz_voice_channel_id) = status.voice_channel_id else {
        return;
    };

    let bot_user_id = ctx.cache.current_user().id;
    let remaining_humans = guild_id
        .to_guild_cached(&ctx.cache)
        .map(|guild| human_voice_channel_participants(&guild, quiz_voice_channel_id).len());

    let change = VoiceStateChange {
        user_id: new.user_id,
        old_channel_id: old.and_then(|state| state.channel_id),
        new_channel_id: new.channel_id,
        server_muted: new.mute,
        suppressed: new.suppress,
    };

    if let Some(reason) =
        game_state.handle_voice_state_update(guild_id, bot_user_id, change, remaining_humans)
    {
        info!(
            guild_id = guild_id.get(),
            session_id = status.session_id.get(),
            ?reason,
            "Interrupting active music quiz due to voice state update"
        );
    }
}

pub fn handle_channel_delete(
    guild_id: GuildId,
    deleted_channel_id: ChannelId,
    game_state: &GameState,
) {
    if let Some(session_id) = game_state.handle_channel_delete(guild_id, deleted_channel_id) {
        info!(
            guild_id = guild_id.get(),
            session_id = session_id.get(),
            deleted_channel_id = deleted_channel_id.get(),
            "Interrupting active music quiz because its channel was deleted"
        );
    }
}

pub fn handle_guild_delete(guild_id: GuildId, game_state: &GameState) {
    if let Some(session_id) = game_state.handle_guild_delete(guild_id) {
        info!(
            guild_id = guild_id.get(),
            session_id = session_id.get(),
            "Interrupting active music quiz because guild became unavailable"
        );
    }
}
