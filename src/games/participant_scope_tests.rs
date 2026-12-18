use super::{Feedback, GameState, assert_ignored, message, quiz};
use crate::games::music_quiz::{MusicQuizHandle, QuizTrack, quiz::MusicQuiz};
use serenity::all::{ChannelId, GuildId, UserId};
use url::Url;

#[tokio::test]
async fn outsider_messages_in_the_quiz_channel_produce_no_scores_or_feedback() {
    let state = GameState::new();
    let quiz = quiz("Africa").await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
        .unwrap();

    for content in ["Africa", "Toto", "Toto Africa", "wrong"] {
        let mut msg = message(GuildId::new(1), content);
        msg.author.id = UserId::new(99);
        assert_ignored(&state, &feedback, &msg, &quiz).await;
    }

    state
        .handle_message(&feedback.http, &message(GuildId::new(1), "Toto Africa"))
        .await
        .unwrap();
    assert_eq!(feedback.count(), 1);
    assert_eq!(quiz.leaderboard().await, vec![(UserId::new(1), 3)]);
}

#[tokio::test]
async fn outsider_cannot_steal_remaining_answers_or_suppress_participant_feedback() {
    for (first, remaining) in [("Africa", "Toto"), ("Toto", "Africa")] {
        let state = GameState::new();
        let quiz = quiz("Africa").await;
        let feedback = Feedback::new().await;
        state
            .start_quiz(GuildId::new(1), ChannelId::new(2), quiz.clone())
            .unwrap();
        state
            .handle_message(&feedback.http, &message(GuildId::new(1), first))
            .await
            .unwrap();
        assert_eq!(feedback.count(), 1);

        for content in [first, remaining, "Toto Africa", "wrong"] {
            let mut msg = message(GuildId::new(1), content);
            msg.author.id = UserId::new(99);
            assert_ignored(&state, &feedback, &msg, &quiz).await;
        }

        state
            .handle_message(&feedback.http, &message(GuildId::new(1), remaining))
            .await
            .unwrap();
        assert_eq!(feedback.count(), 2);
        let round = quiz.round_completion().await.unwrap();
        assert_eq!(round.track_guessed_by, Some(UserId::new(1)));
        assert_eq!(round.artist_guessed_by, Some(UserId::new(1)));
        assert_eq!(quiz.leaderboard().await, vec![(UserId::new(1), 3)]);
    }
}

#[tokio::test]
async fn replacement_quiz_enforces_its_own_roster_not_the_previous_roster() {
    let state = GameState::new();
    let original = quiz("Africa").await;
    let replacement = MusicQuizHandle::new(MusicQuiz::new(1, vec![UserId::new(2)]));
    replacement
        .start_round(QuizTrack::new(
            "Africa".into(),
            "Toto".into(),
            Url::parse("https://example.com/preview.mp3").unwrap(),
        ))
        .await;
    let feedback = Feedback::new().await;
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), original.clone())
        .unwrap();
    state.end_game(GuildId::new(1));
    state
        .start_quiz(GuildId::new(1), ChannelId::new(2), replacement.clone())
        .unwrap();

    for content in ["Toto Africa", "wrong"] {
        assert_ignored(
            &state,
            &feedback,
            &message(GuildId::new(1), content),
            &replacement,
        )
        .await;
    }
    let mut msg = message(GuildId::new(1), "Toto Africa");
    msg.author.id = UserId::new(2);
    state.handle_message(&feedback.http, &msg).await.unwrap();
    assert_eq!(feedback.count(), 1);
    assert_eq!(replacement.leaderboard().await, vec![(UserId::new(2), 3)]);
    assert_eq!(original.leaderboard().await, vec![(UserId::new(1), 0)]);
}
