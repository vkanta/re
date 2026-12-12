//! `/continue`, and slash commands as dictation writes them.
//!
//! A turn that stops before the model answers (a rate limit, a quota, a dropped connection)
//! keeps every finished tool round, and each round was saved as it finished. `/continue` asks
//! the model again from there, with no new message.
//!
//! Dictation tends to write a command as `/Continue.` or `/continue!`. When the input is a
//! known command apart from the case, the trailing punctuation or the surrounding space, it
//! is read as that command. Any other input is left as typed.

use super::complete::SLASH_COMMANDS;

/// The note after a turn that stopped before an answer.
pub const HINT: &str =
    "the turn stopped before the model answered; finished tool rounds are kept · /continue resumes";

/// The transcript line when a stopped turn resumes.
pub const CONTINUING: &str = "continuing the stopped turn";

/// True for `/continue` (after [`tidy`]).
pub fn is_continue(text: &str) -> bool {
    text.trim() == "/continue"
}

/// `text` as the command it names, if it names one: lower case, without trailing `.`, `!`, `?`
/// or `,`, and trimmed. `None` when it is not a known command.
pub fn tidy(text: &str) -> Option<String> {
    let t = text.trim();
    let name = t.strip_prefix('/')?;
    let name = name
        .trim_end_matches(['.', '!', '?', ',', ' '])
        .to_lowercase();
    SLASH_COMMANDS
        .iter()
        .any(|(n, _)| *n == name)
        .then(|| format!("/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictated_commands_are_read_as_commands() {
        assert_eq!(tidy("/Continue.").as_deref(), Some("/continue"));
        assert_eq!(tidy("  /continue!  ").as_deref(), Some("/continue"));
        assert_eq!(tidy("/Help?").as_deref(), Some("/help"));
        assert_eq!(tidy("/USAGE:ON.").as_deref(), Some("/usage:on"));
    }

    #[test]
    fn anything_else_is_left_alone() {
        assert_eq!(tidy("/continue the refactor"), None);
        assert_eq!(tidy("continue."), None);
        assert_eq!(tidy("/etc/hosts."), None);
    }

    #[test]
    fn continue_is_a_listed_command() {
        assert!(SLASH_COMMANDS.iter().any(|(n, _)| *n == "continue"));
        assert!(is_continue("/continue"));
        assert!(!is_continue("/continue now"));
    }
}
