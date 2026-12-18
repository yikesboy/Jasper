use crate::{AppError, commands::MusicQuizCommandError};
use std::error::Error;

fn transport_error() -> serenity::Error {
    serenity::Error::Io(std::io::Error::other("test transport failure"))
}

#[test]
fn serenity_conversion_preserves_display_and_source() {
    let original = transport_error();
    let expected_display = original.to_string();
    let expected_source = original.source().unwrap().to_string();
    let error = AppError::from(original);

    assert!(matches!(&error, AppError::Serenity(_)));
    assert_eq!(error.to_string(), expected_display);
    assert_eq!(error.source().unwrap().to_string(), expected_source);
}

#[test]
fn boxed_quiz_errors_preserve_context_and_source() {
    for (error, context) in [
        (
            MusicQuizCommandError::SendingMessageFailed(Box::new(transport_error())),
            "Sending message failed",
        ),
        (
            MusicQuizCommandError::ErrorCreatingResponse(Box::new(transport_error())),
            "Error creating response",
        ),
    ] {
        assert_eq!(
            error.to_string(),
            format!("{context}: test transport failure")
        );
        assert_eq!(
            error.source().unwrap().to_string(),
            "test transport failure"
        );
    }
}

#[test]
fn application_errors_stay_within_clippy_result_size_limit() {
    assert!(std::mem::size_of::<MusicQuizCommandError>() <= 128);
    assert!(std::mem::size_of::<AppError>() <= 128);
}
