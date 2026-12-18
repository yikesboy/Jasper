use super::{GuessOutcome, MusicQuiz};
use crate::games::music_quiz::{MusicQuizError, MusicQuizHandle, QuizTrack};
use serenity::all::UserId;
use std::time::Duration;
use tokio::time::timeout;
use url::Url;

fn user(id: u64) -> UserId {
    UserId::new(id)
}

fn track() -> QuizTrack {
    QuizTrack::new(
        "Africa".into(),
        "Toto".into(),
        Url::parse("https://example.com/preview.mp3").unwrap(),
    )
}

fn quiz() -> MusicQuiz {
    let mut quiz = MusicQuiz::new(2, vec![user(1), user(2)]);
    quiz.session_mut().start_round(track());
    quiz
}

#[test]
fn outsiders_cannot_claim_any_answer_or_publish_completion() {
    let mut quiz = quiz();
    let completion = quiz
        .session()
        .current_round()
        .unwrap()
        .subscribe_completion();
    for guess in ["Africa", "Toto", "Toto Africa", "wrong"] {
        assert!(matches!(
            quiz.make_guess(user(99), guess),
            Err(MusicQuizError::NotParticipant)
        ));
        let round = quiz.session().current_round().unwrap();
        assert_eq!(round.track_guessed_by(), None);
        assert_eq!(round.artist_guessed_by(), None);
        assert!(!*completion.borrow());
        assert_eq!(
            quiz.session().get_leaderboard(),
            vec![(user(1), 0), (user(2), 0)]
        );
    }
}

#[test]
fn participants_can_still_claim_answers_rejected_from_an_outsider() {
    let mut quiz = quiz();
    assert!(matches!(
        quiz.make_guess(user(99), "Toto Africa"),
        Err(MusicQuizError::NotParticipant)
    ));
    assert!(matches!(
        quiz.make_guess(user(1), "Africa").unwrap(),
        GuessOutcome::Track { points: 1 }
    ));
    assert!(matches!(
        quiz.make_guess(user(2), "Toto").unwrap(),
        GuessOutcome::Artist { points: 1 }
    ));
    let round = quiz.session().current_round().unwrap();
    assert_eq!(round.track_guessed_by(), Some(user(1)));
    assert_eq!(round.artist_guessed_by(), Some(user(2)));
    assert!(quiz.is_round_complete());
    assert_eq!(
        quiz.session().get_leaderboard(),
        vec![(user(1), 1), (user(2), 1)]
    );
}

#[test]
fn outsiders_cannot_take_remaining_answers_or_replace_partial_winners() {
    for first in ["Africa", "Toto"] {
        let mut quiz = quiz();
        quiz.make_guess(user(1), first).unwrap();
        let round = quiz.session().current_round().unwrap();
        let winners = (round.track_guessed_by(), round.artist_guessed_by());
        let completion = round.subscribe_completion();
        for _ in 0..100 {
            for guess in ["Africa", "Toto", "Toto Africa", "wrong"] {
                assert!(matches!(
                    quiz.make_guess(user(99), guess),
                    Err(MusicQuizError::NotParticipant)
                ));
            }
        }
        let round = quiz.session().current_round().unwrap();
        assert_eq!(
            (round.track_guessed_by(), round.artist_guessed_by()),
            winners
        );
        assert!(!*completion.borrow());
        assert_eq!(
            quiz.session().get_leaderboard(),
            vec![(user(1), 1), (user(2), 0)]
        );
        assert!(matches!(
            quiz.make_guess(user(1), "Toto Africa").unwrap(),
            GuessOutcome::Artist { points: 2 } | GuessOutcome::Track { points: 2 }
        ));
        assert_eq!(
            quiz.session().get_leaderboard(),
            vec![(user(1), 3), (user(2), 0)]
        );
    }
}

#[test]
fn empty_roster_cannot_award_invisible_points() {
    let mut quiz = MusicQuiz::new(1, vec![]);
    quiz.session_mut().start_round(track());
    assert!(matches!(
        quiz.make_guess(user(1), "Toto Africa"),
        Err(MusicQuizError::NotParticipant)
    ));
    assert!(!quiz.is_round_complete());
    assert!(quiz.session().get_leaderboard().is_empty());
}

#[test]
fn participant_validation_happens_before_round_processing() {
    let mut quiz = MusicQuiz::new(1, vec![user(1)]);
    assert!(matches!(
        quiz.make_guess(user(99), "Toto Africa"),
        Err(MusicQuizError::NotParticipant)
    ));
    assert!(matches!(
        quiz.make_guess(user(1), "Toto Africa"),
        Err(MusicQuizError::NoRoundInProgress)
    ));
}

#[tokio::test]
async fn fixed_roster_remains_authoritative_across_rounds() {
    let handle = MusicQuizHandle::new(quiz());
    assert!(matches!(
        handle.guess(user(99), "Toto Africa").await,
        Err(MusicQuizError::NotParticipant)
    ));
    handle.guess(user(1), "Toto Africa").await.unwrap();
    let previous = handle.close_round().await.unwrap();
    assert!(matches!(
        handle.guess(user(99), "Toto Africa").await,
        Err(MusicQuizError::NotParticipant)
    ));
    handle.start_round(track()).await;
    assert!(matches!(
        handle.guess(user(99), "Toto Africa").await,
        Err(MusicQuizError::NotParticipant)
    ));
    handle.guess(user(2), "Toto Africa").await.unwrap();

    assert_eq!(previous.track_guessed_by, Some(user(1)));
    assert_eq!(previous.artist_guessed_by, Some(user(1)));
    let current = handle.round_completion().await.unwrap();
    assert_eq!(current.track_guessed_by, Some(user(2)));
    assert_eq!(current.artist_guessed_by, Some(user(2)));
    assert_eq!(handle.leaderboard().await, vec![(user(1), 3), (user(2), 3)]);
}

#[tokio::test(start_paused = true)]
async fn competing_outsider_cannot_consume_answers_or_finish_the_round() {
    for participant_first in [false, true] {
        let handle = MusicQuizHandle::new(quiz());
        let other = handle.clone();
        let (participant, outsider) = if participant_first {
            tokio::join!(
                handle.guess(user(1), "Africa"),
                other.guess(user(99), "Toto Africa")
            )
        } else {
            let (outsider, participant) = tokio::join!(
                other.guess(user(99), "Toto Africa"),
                handle.guess(user(1), "Africa")
            );
            (participant, outsider)
        };
        assert!(matches!(
            participant.unwrap(),
            GuessOutcome::Track { points: 1 }
        ));
        assert!(matches!(outsider, Err(MusicQuizError::NotParticipant)));
        let round = handle.round_completion().await.unwrap();
        assert_eq!(round.track_guessed_by, Some(user(1)));
        assert_eq!(round.artist_guessed_by, None);
        assert!(
            timeout(Duration::from_millis(1), handle.wait_for_round_complete())
                .await
                .is_err()
        );
        assert!(matches!(
            handle.guess(user(2), "Toto").await.unwrap(),
            GuessOutcome::Artist { points: 1 }
        ));
        handle.wait_for_round_complete().await.unwrap();
        assert_eq!(handle.leaderboard().await, vec![(user(1), 1), (user(2), 1)]);
    }
}
