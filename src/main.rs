mod app;
mod commands;
mod config;
mod events;
mod games;
mod services;

#[cfg(test)]
mod error_tests;

use crate::app::music_quiz::SHUTDOWN_DRAIN_TIMEOUT;
use crate::commands::MusicQuizCommandError;
use crate::config::{Config, ConfigError};
use crate::events::{
    MessageEventError, handle_channel_delete, handle_guild_delete, handle_message,
    handle_voice_state_update,
};
use crate::games::state::GameState;
use crate::services::itunes::ItunesClient;
use crate::services::spotify::{SpotifyClient, SpotifyClientError};
use dotenvy::dotenv;
use poise::builtins::{register_globally, register_in_guild};
use poise::{Framework, FrameworkOptions};
use serenity::Client;
use serenity::all::{FullEvent, GatewayIntents, GuildId};
use songbird::SerenityInit;
use std::sync::Arc;
use thiserror::Error;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
pub struct Data {
    pub game_state: Arc<GameState>,
    pub itunes: Arc<ItunesClient>,
    pub spotify: Arc<SpotifyClient>,
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Serenity(#[from] Box<serenity::Error>),

    #[error(transparent)]
    Spotify(#[from] SpotifyClientError),

    #[error(transparent)]
    MusicQuizCommand(#[from] MusicQuizCommandError),

    #[error(transparent)]
    MessageEvent(#[from] MessageEventError),
}

type Error = AppError;
type Context<'a> = poise::Context<'a, Data, Error>;

impl From<serenity::Error> for AppError {
    fn from(error: serenity::Error) -> Self {
        Self::Serenity(Box::new(error))
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    dotenv().ok();

    init_tracing();

    if let Err(error) = run().await {
        error!(error = %error, ?error, "Application terminated with an error");
        return Err(error);
    }

    Ok(())
}

async fn run() -> Result<(), Error> {
    let config = Config::from_env()?;
    info!(
        environment = if config.is_dev() {
            "development"
        } else {
            "production"
        },
        "Loaded configuration"
    );

    let game_state = Arc::new(GameState::new());
    let framework = create_framework(config.clone(), Arc::clone(&game_state));
    let intents = GatewayIntents::non_privileged()
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::MESSAGE_CONTENT;
    let mut client = Client::builder(&config.discord_token, intents)
        .framework(framework)
        .register_songbird()
        .await?;

    let shard_manager = Arc::clone(&client.shard_manager);
    let shutdown_game_state = Arc::clone(&game_state);
    let shutdown_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        info!("Shutdown signal received; draining active music quiz sessions");
        shutdown_game_state.shutdown(SHUTDOWN_DRAIN_TIMEOUT).await;
        shard_manager.shutdown_all().await;
    });

    info!("Starting Discord client");
    let start_result = client.start().await;
    shutdown_task.abort();
    game_state.shutdown(SHUTDOWN_DRAIN_TIMEOUT).await;
    start_result?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    result = tokio::signal::ctrl_c() => {
                        if let Err(error) = result {
                            warn!(error = %error, "Failed to listen for Ctrl+C shutdown signal");
                        }
                    }
                    _ = sigterm.recv() => {}
                }
            }
            Err(error) => {
                warn!(error = %error, "Failed to register SIGTERM handler; falling back to Ctrl+C");
                if let Err(ctrl_c_error) = tokio::signal::ctrl_c().await {
                    warn!(error = %ctrl_c_error, "Failed to listen for Ctrl+C shutdown signal");
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!(error = %error, "Failed to listen for Ctrl+C shutdown signal");
        }
    }
}

fn init_tracing() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .compact()
        .init();
}

fn create_framework(config: Config, game_state: Arc<GameState>) -> Framework<Data, Error> {
    Framework::builder()
        .options(FrameworkOptions {
            commands: commands::get_commands(),
            event_handler: |ctx, event, _framework, data| {
                Box::pin(async move { handle_discord_event(ctx, event, data).await })
            },
            ..Default::default()
        })
        .setup(move |context, ready, framework| {
            let config = config.clone();
            let game_state = Arc::clone(&game_state);
            let commands = &framework.options().commands;
            Box::pin(async move {
                info!(
                    user_id = ready.user.id.get(),
                    username = %ready.user.name,
                    "Connected to Discord and beginning framework setup"
                );
                register_commands(context, &config, commands).await?;

                let spotify = SpotifyClient::new(
                    &config.spotify_client_id,
                    &config.spotify_client_secret,
                    config.spotify_refresh_token.as_deref(),
                    None,
                )
                .await?;

                info!("Initialized shared application state");
                Ok(Data {
                    game_state,
                    itunes: Arc::new(ItunesClient::new(None)),
                    spotify: Arc::new(spotify),
                })
            })
        })
        .build()
}

async fn register_commands(
    context: &serenity::all::Context,
    config: &Config,
    commands: &[poise::Command<Data, Error>],
) -> Result<(), Error> {
    if config.is_dev() {
        let guild_id = config.discord_testing_guild_id.ok_or_else(|| {
            ConfigError::MissingEnvironmentVariable("DISCORD_TESTING_GUILD_ID".to_string())
        })?;

        info!(guild_id, "Registering development guild commands");
        register_in_guild(context, commands, GuildId::new(guild_id)).await?;
    } else {
        info!("Registering global commands");
        register_globally(context, commands).await?;
    }

    info!("Command registration complete");
    Ok(())
}

async fn handle_discord_event(
    ctx: &serenity::all::Context,
    event: &FullEvent,
    data: &Data,
) -> Result<(), Error> {
    match event {
        FullEvent::Message { new_message } => {
            handle_message(ctx, new_message, Arc::clone(&data.game_state))
                .await
                .map_err(|error| {
                    error!(
                        author_id = new_message.author.id.get(),
                        guild_id = new_message.guild_id.map(|id| id.get()),
                        message_id = new_message.id.get(),
                        error = %error,
                        "Discord message event handling failed"
                    );
                    Error::from(error)
                })?;
        }
        FullEvent::VoiceStateUpdate { old, new } => {
            handle_voice_state_update(ctx, old.as_ref(), new, &data.game_state);
        }
        FullEvent::ChannelDelete { channel, .. } => {
            handle_channel_delete(channel.guild_id, channel.id, &data.game_state);
        }
        FullEvent::GuildDelete { incomplete, .. } => {
            handle_guild_delete(incomplete.id, &data.game_state);
        }
        _ => {}
    }

    Ok(())
}
