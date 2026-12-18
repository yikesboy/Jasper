use super::{
    PlaybackState, RoundEndReason, wait_for_playback_round, wait_for_round_completion_or_timeout,
};
use crate::commands::MusicQuizCommandError;
use crate::games::music_quiz::{
    MusicQuizError, MusicQuizHandle, QuizTrack,
    quiz::{GuessOutcome, MusicQuiz},
};
use serenity::all::UserId;
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, advance},
};
use url::Url;

async fn handle() -> MusicQuizHandle {
    let handle = MusicQuizHandle::new(MusicQuiz::new(1, vec![UserId::new(1)]));
    handle
        .start_round(QuizTrack::new(
            "Africa".into(),
            "Toto".into(),
            Url::parse("https://example.com/preview.mp3").unwrap(),
        ))
        .await;
    handle
}

#[tokio::test(start_paused = true)]
async fn timeout_returns_a_closed_result_before_reveal_or_intermission() {
    let handle = handle().await;
    let (reason, result) = wait_for_round_completion_or_timeout(&handle).await;
    assert!(matches!(reason, RoundEndReason::TimedOut));
    let result = result.unwrap();
    assert_eq!(result.track_name, "Africa");
    assert_eq!(result.artist_name, "Toto");
    assert_eq!(result.track_guessed_by, None);
    assert_eq!(result.artist_guessed_by, None);

    for elapsed in [Duration::ZERO, Duration::from_secs(3)] {
        advance(elapsed).await;
        assert!(matches!(
            handle.guess(UserId::new(1), "Toto Africa").await,
            Err(MusicQuizError::RoundClosed)
        ));
    }
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 0)]);
    assert_eq!(handle.round_completion().await.unwrap(), result);
}

#[tokio::test(start_paused = true)]
async fn timeout_preserves_partial_scores_and_unanswered_fields() {
    let handle = handle().await;
    handle.guess(UserId::new(1), "Africa").await.unwrap();
    let (reason, result) = wait_for_round_completion_or_timeout(&handle).await;
    assert!(matches!(reason, RoundEndReason::TimedOut));
    let result = result.unwrap();
    assert_eq!(result.track_guessed_by, Some(UserId::new(1)));
    assert_eq!(result.artist_guessed_by, None);
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 1)]);
}

#[tokio::test(start_paused = true)]
async fn early_completion_also_closes_and_captures_the_winning_result() {
    let handle = handle().await;
    let started_at = Instant::now();
    let complete = async {
        tokio::task::yield_now().await;
        handle.guess(UserId::new(1), "Toto Africa").await.unwrap()
    };
    let ((reason, result), outcome) =
        tokio::join!(wait_for_round_completion_or_timeout(&handle), complete);
    assert!(matches!(outcome, GuessOutcome::Both { points: 3 }));
    assert!(matches!(reason, RoundEndReason::GuessedEarly));
    assert!(Instant::now() - started_at < Duration::from_secs(25));
    let result = result.unwrap();
    assert_eq!(result.track_guessed_by, Some(UserId::new(1)));
    assert_eq!(result.artist_guessed_by, Some(UserId::new(1)));
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test(start_paused = true)]
async fn completed_before_runtime_wait_does_not_consume_the_timeout() {
    let handle = handle().await;
    handle.guess(UserId::new(1), "Toto Africa").await.unwrap();
    let started = Instant::now();
    let (reason, result) = wait_for_round_completion_or_timeout(&handle).await;

    assert!(matches!(reason, RoundEndReason::GuessedEarly));
    assert_eq!(Instant::now(), started);
    let result = result.unwrap();
    assert_eq!(result.track_guessed_by, Some(UserId::new(1)));
    assert_eq!(result.artist_guessed_by, Some(UserId::new(1)));
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test(start_paused = true)]
async fn separate_answers_completed_before_wait_are_also_remembered() {
    let handle = handle().await;
    handle.guess(UserId::new(1), "Africa").await.unwrap();
    handle.guess(UserId::new(1), "Toto").await.unwrap();
    let started = Instant::now();
    let (reason, _) = wait_for_round_completion_or_timeout(&handle).await;

    assert!(matches!(reason, RoundEndReason::GuessedEarly));
    assert_eq!(Instant::now(), started);
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test(start_paused = true)]
async fn previous_round_completion_cannot_short_circuit_the_next_round() {
    let handle = handle().await;
    handle.guess(UserId::new(1), "Toto Africa").await.unwrap();
    wait_for_round_completion_or_timeout(&handle).await;
    handle
        .start_round(QuizTrack::new(
            "Africa".into(),
            "Toto".into(),
            Url::parse("https://example.com/preview.mp3").unwrap(),
        ))
        .await;

    let started = Instant::now();
    let (reason, result) = wait_for_round_completion_or_timeout(&handle).await;
    assert!(matches!(reason, RoundEndReason::TimedOut));
    assert_eq!(Instant::now() - started, Duration::from_secs(25));
    let result = result.unwrap();
    assert_eq!(result.track_guessed_by, None);
    assert_eq!(result.artist_guessed_by, None);
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test(start_paused = true)]
async fn guess_at_timeout_cannot_publish_a_false_early_completion() {
    let handle = handle().await;
    let guess = async {
        tokio::time::sleep(Duration::from_secs(25)).await;
        handle.guess(UserId::new(1), "Toto Africa").await
    };
    let ((reason, result), guess) =
        tokio::join!(wait_for_round_completion_or_timeout(&handle), guess);
    assert!(matches!(reason, RoundEndReason::TimedOut));
    assert!(matches!(guess, Err(MusicQuizError::RoundClosed)));
    let result = result.unwrap();
    assert_eq!(result.track_guessed_by, None);
    assert_eq!(result.artist_guessed_by, None);
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 0)]);
}

#[tokio::test(start_paused = true)]
async fn missing_round_is_not_mistaken_for_a_successful_completion() {
    let handle = MusicQuizHandle::new(MusicQuiz::new(1, vec![UserId::new(1)]));
    let (reason, result) = wait_for_round_completion_or_timeout(&handle).await;
    assert!(matches!(reason, RoundEndReason::TimedOut));
    assert!(result.is_none());
}

#[tokio::test(start_paused = true)]
async fn playback_round_deadline_is_measured_from_ready_at_not_startup_delay() {
    advance(Duration::from_secs(6)).await;
    let ready_at = Instant::now();
    let handle = handle().await;
    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let (reason, completion) =
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx)
            .await
            .unwrap();

    assert!(matches!(reason, RoundEndReason::TimedOut));
    assert_eq!(Instant::now() - ready_at, Duration::from_secs(25));
    assert!(completion.is_some());
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test(start_paused = true)]
async fn natural_track_end_closes_round_early_and_preserves_partial_scores() {
    let ready_at = Instant::now();
    let handle = handle().await;
    handle.guess(UserId::new(1), "Africa").await.unwrap();
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let end_track = async {
        tokio::time::sleep(Duration::from_secs(12)).await;
        state_tx.send_replace(PlaybackState::Ended);
    };

    let (outcome, ()) = tokio::join!(
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx),
        end_track
    );

    let (reason, completion) = outcome.unwrap();
    assert!(matches!(reason, RoundEndReason::TrackEnded));
    assert_eq!(Instant::now() - ready_at, Duration::from_secs(12));
    let completion = completion.unwrap();
    assert_eq!(completion.track_guessed_by, Some(UserId::new(1)));
    assert_eq!(completion.artist_guessed_by, None);
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto").await,
        Err(MusicQuizError::RoundClosed)
    ));
    assert_eq!(handle.leaderboard().await, vec![(UserId::new(1), 1)]);
}

#[tokio::test(start_paused = true)]
async fn playback_failure_mid_round_closes_round_and_returns_error() {
    let ready_at = Instant::now();
    let handle = handle().await;
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let fail_track = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        state_tx.send_replace(PlaybackState::Failed);
    };

    let (outcome, ()) = tokio::join!(
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx),
        fail_track
    );

    assert!(matches!(
        outcome.unwrap_err(),
        MusicQuizCommandError::PlaybackFailed
    ));
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test(start_paused = true)]
async fn voice_disconnect_mid_round_closes_round_and_returns_error() {
    let ready_at = Instant::now();
    let handle = handle().await;
    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let disconnect = async {
        tokio::time::sleep(Duration::from_secs(7)).await;
        disconnect_tx.send_replace(true);
    };

    let (outcome, ()) = tokio::join!(
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx),
        disconnect
    );

    assert!(matches!(
        outcome.unwrap_err(),
        MusicQuizCommandError::PlaybackDisconnected
    ));
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}

#[tokio::test(start_paused = true)]
async fn early_guess_finishes_playback_round_before_track_end_or_timeout() {
    let ready_at = Instant::now();
    let handle = handle().await;
    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let guess = async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        handle.guess(UserId::new(1), "Toto Africa").await.unwrap()
    };

    let (outcome, guess_outcome) = tokio::join!(
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx),
        guess
    );

    assert!(matches!(guess_outcome, GuessOutcome::Both { points: 3 }));
    let (reason, completion) = outcome.unwrap();
    assert!(matches!(reason, RoundEndReason::GuessedEarly));
    assert_eq!(Instant::now() - ready_at, Duration::from_secs(4));
    let completion = completion.unwrap();
    assert_eq!(completion.track_guessed_by, Some(UserId::new(1)));
    assert_eq!(completion.artist_guessed_by, Some(UserId::new(1)));
}

#[tokio::test(start_paused = true)]
async fn playback_events_lost_mid_round_closes_round_and_returns_error() {
    let ready_at = Instant::now();
    let handle = handle().await;
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(ready_at));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let drop_events = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(state_tx);
    };

    let (outcome, ()) = tokio::join!(
        wait_for_playback_round(&handle, ready_at, &mut state_rx, &mut disconnect_rx),
        drop_events
    );

    assert!(matches!(
        outcome.unwrap_err(),
        MusicQuizCommandError::PlaybackEventsLost
    ));
    assert!(matches!(
        handle.guess(UserId::new(1), "Toto Africa").await,
        Err(MusicQuizError::RoundClosed)
    ));
}
