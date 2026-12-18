mod general;
mod music_quiz;

use poise::Command;

use crate::{Data, Error};

pub fn get_commands() -> Vec<Command<Data, Error>> {
    vec![general::ping::ping(), music_quiz::music_quiz()]
}

pub use music_quiz::MusicQuizCommandError;

#[cfg(test)]
mod tests {
    #[test]
    fn module_renames_preserve_registered_command_names() {
        let names: Vec<_> = super::get_commands()
            .into_iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(names, ["ping", "music_quiz"]);
    }
}
