use super::{PlaybackState, TrackObserver, wait_until_ended, wait_until_ready};
use crate::commands::MusicQuizCommandError;
use songbird::{
    Event, EventContext, EventHandler, TrackEvent,
    driver::Driver,
    input::Input,
    tracks::{PlayError, PlayMode, Track, TrackState},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, advance},
};

fn dummy_track_handle() -> (Driver, songbird::tracks::TrackHandle) {
    let mut driver = Driver::default();
    let handle = driver.play_only(Track::from(Input::from(Vec::<u8>::new())));
    (driver, handle)
}

#[tokio::test(start_paused = true)]
async fn playable_transitions_preparing_to_ready_and_cancels_listener() {
    let (tx, rx) = watch::channel(PlaybackState::Preparing);
    let observer = TrackObserver {
        state: tx,
        event: TrackEvent::Playable,
    };

    advance(Duration::from_secs(2)).await;
    let expected = Instant::now();
    let action = observer.act(&EventContext::Track(&[])).await;

    assert_eq!(action, Some(Event::Cancel));
    assert_eq!(*rx.borrow(), PlaybackState::Ready(expected));
}

#[tokio::test(start_paused = true)]
async fn duplicate_playable_does_not_overwrite_initial_ready_instant() {
    let first = Instant::now();
    let (tx, rx) = watch::channel(PlaybackState::Ready(first));
    let observer = TrackObserver {
        state: tx,
        event: TrackEvent::Playable,
    };

    advance(Duration::from_secs(4)).await;
    let action = observer.act(&EventContext::Track(&[])).await;

    assert_eq!(action, Some(Event::Cancel));
    assert_eq!(*rx.borrow(), PlaybackState::Ready(first));
}

#[tokio::test]
async fn error_event_marks_failed_and_subsequent_end_cannot_mask_it() {
    let (tx, rx) = watch::channel(PlaybackState::Preparing);
    let error_observer = TrackObserver {
        state: tx.clone(),
        event: TrackEvent::Error,
    };
    let end_observer = TrackObserver {
        state: tx,
        event: TrackEvent::End,
    };

    assert_eq!(
        error_observer.act(&EventContext::Track(&[])).await,
        Some(Event::Cancel)
    );
    assert_eq!(*rx.borrow(), PlaybackState::Failed);

    assert_eq!(
        end_observer.act(&EventContext::Track(&[])).await,
        Some(Event::Cancel)
    );
    assert_eq!(*rx.borrow(), PlaybackState::Failed);
}

#[tokio::test]
async fn end_event_with_errored_track_state_records_failed_even_before_error_event() {
    let (_driver, handle) = dummy_track_handle();
    let (tx, rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let end_observer = TrackObserver {
        state: tx,
        event: TrackEvent::End,
    };
    let track_state = TrackState {
        playing: PlayMode::Errored(PlayError::Parse(Arc::new(
            symphonia::core::errors::Error::Unsupported("corrupt stream"),
        ))),
        ..TrackState::default()
    };

    let action = end_observer
        .act(&EventContext::Track(&[(&track_state, &handle)]))
        .await;

    assert_eq!(action, Some(Event::Cancel));
    assert_eq!(*rx.borrow(), PlaybackState::Failed);
}

#[tokio::test]
async fn error_event_after_end_still_upgrades_state_to_failed() {
    let (tx, rx) = watch::channel(PlaybackState::Ended);
    let error_observer = TrackObserver {
        state: tx,
        event: TrackEvent::Error,
    };

    assert_eq!(
        error_observer.act(&EventContext::Track(&[])).await,
        Some(Event::Cancel)
    );
    assert_eq!(*rx.borrow(), PlaybackState::Failed);
}

#[tokio::test]
async fn late_playable_after_end_or_failure_is_ignored() {
    for terminal in [PlaybackState::Ended, PlaybackState::Failed] {
        let (tx, rx) = watch::channel(terminal);
        let playable_observer = TrackObserver {
            state: tx,
            event: TrackEvent::Playable,
        };

        assert_eq!(
            playable_observer.act(&EventContext::Track(&[])).await,
            Some(Event::Cancel)
        );
        assert_eq!(*rx.borrow(), terminal);
    }
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_returns_ready_instant_before_startup_timeout() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let ready_task = async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let ready_at = Instant::now();
        state_tx.send_replace(PlaybackState::Ready(ready_at));
        ready_at
    };

    let (result, expected_ready_at) = tokio::join!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx),
        ready_task
    );

    assert_eq!(result.unwrap(), expected_ready_at);
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_times_out_after_ten_seconds() {
    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);
    let started_at = Instant::now();

    let error = wait_until_ready(&mut state_rx, &mut disconnect_rx)
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        MusicQuizCommandError::PlaybackStartupTimedOut
    ));
    assert_eq!(Instant::now() - started_at, Duration::from_secs(10));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_fails_when_track_errors() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let fail_task = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        state_tx.send_replace(PlaybackState::Failed);
    };

    let (result, ()) = tokio::join!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx),
        fail_task
    );

    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::PlaybackFailed
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_fails_when_track_ends_before_playable() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let end_task = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        state_tx.send_replace(PlaybackState::Ended);
    };

    let (result, ()) = tokio::join!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx),
        end_task
    );

    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::PlaybackEndedBeforeReady
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_fails_when_voice_disconnects_before_or_during_startup() {
    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(true);
    assert!(matches!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx)
            .await
            .unwrap_err(),
        MusicQuizCommandError::PlaybackDisconnected
    ));

    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);
    let disconnect_task = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        disconnect_tx.send_replace(true);
    };

    let (result, ()) = tokio::join!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx),
        disconnect_task
    );

    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::PlaybackDisconnected
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_fails_when_event_channels_drop() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);
    drop(state_tx);

    assert!(matches!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx)
            .await
            .unwrap_err(),
        MusicQuizCommandError::PlaybackEventsLost
    ));

    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);
    drop(disconnect_tx);

    assert!(matches!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx)
            .await
            .unwrap_err(),
        MusicQuizCommandError::PlaybackEventsLost
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ended_succeeds_when_track_ends_naturally() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let end_task = async {
        tokio::time::sleep(Duration::from_secs(12)).await;
        state_tx.send_replace(PlaybackState::Ended);
    };

    let (result, ()) = tokio::join!(
        wait_until_ended(&mut state_rx, &mut disconnect_rx),
        end_task
    );

    assert!(result.is_ok());
}

#[tokio::test(start_paused = true)]
async fn wait_until_ended_fails_on_error_disconnect_or_dropped_events() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);
    let fail_task = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        state_tx.send_replace(PlaybackState::Failed);
    };
    let (result, ()) = tokio::join!(
        wait_until_ended(&mut state_rx, &mut disconnect_rx),
        fail_task
    );
    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::PlaybackFailed
    ));

    let (_state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);
    let disconnect_task = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        disconnect_tx.send_replace(true);
    };
    let (result, ()) = tokio::join!(
        wait_until_ended(&mut state_rx, &mut disconnect_rx),
        disconnect_task
    );
    assert!(matches!(
        result.unwrap_err(),
        MusicQuizCommandError::PlaybackDisconnected
    ));

    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Ready(Instant::now()));
    let (_disconnect_tx, mut disconnect_rx) = watch::channel(false);
    drop(state_tx);
    assert!(matches!(
        wait_until_ended(&mut state_rx, &mut disconnect_rx)
            .await
            .unwrap_err(),
        MusicQuizCommandError::PlaybackEventsLost
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_ready_and_ended_ignore_false_disconnect_updates() {
    let (state_tx, mut state_rx) = watch::channel(PlaybackState::Preparing);
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);

    let ready_task = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        disconnect_tx.send_replace(false);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let ready_at = Instant::now();
        state_tx.send_replace(PlaybackState::Ready(ready_at));
        ready_at
    };

    let (ready_result, expected_ready_at) = tokio::join!(
        wait_until_ready(&mut state_rx, &mut disconnect_rx),
        ready_task
    );
    assert_eq!(ready_result.unwrap(), expected_ready_at);

    let end_task = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        disconnect_tx.send_replace(false);
        tokio::time::sleep(Duration::from_secs(1)).await;
        state_tx.send_replace(PlaybackState::Ended);
    };

    let (end_result, ()) = tokio::join!(
        wait_until_ended(&mut state_rx, &mut disconnect_rx),
        end_task
    );
    assert!(end_result.is_ok());
}
