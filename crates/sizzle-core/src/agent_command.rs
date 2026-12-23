//! The command line of an agent preset.

use std::fmt;

/// A program and its arguments. The program is never empty.
///
/// The command line is split into words with shell quoting rules (quotes,
/// backslashes, and `#` starting a comment), but no shell runs it: variables,
/// `~`, globs, pipes and `FOO=1 cmd` prefixes are passed through or treated as
/// ordinary words, not expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    program: String,
    args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCommandError {
    /// There is no program to run.
    Empty,
    /// A quote is opened but never closed.
    UnbalancedQuotes,
}

impl fmt::Display for AgentCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the command does not name a program to run",
            Self::UnbalancedQuotes => "the command has a quote that is never closed",
        })
    }
}

impl std::error::Error for AgentCommandError {}

impl AgentCommand {
    pub fn parse(command_line: &str) -> Result<Self, AgentCommandError> {
        let mut words = shell_words::split(command_line)
            .map_err(|_| AgentCommandError::UnbalancedQuotes)?
            .into_iter();
        match words.next() {
            Some(program) if !program.is_empty() => Ok(Self {
                program,
                args: words.collect(),
            }),
            _ => Err(AgentCommandError::Empty),
        }
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// The program, then its arguments preceded by `leading_args`.
    pub fn into_parts_with(self, leading_args: Vec<String>) -> (String, Vec<String>) {
        let args = leading_args.into_iter().chain(self.args).collect();
        (self.program, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(command_line: &str) -> Vec<String> {
        let command = AgentCommand::parse(command_line).unwrap();
        let (program, args) = command.into_parts_with(Vec::new());
        std::iter::once(program).chain(args).collect()
    }

    #[test]
    fn splits_a_program_from_its_arguments() {
        assert_eq!(words("claude"), ["claude"]);
        assert_eq!(words("  claude   --foo\tbar  "), ["claude", "--foo", "bar"]);
    }

    #[test]
    fn quotes_and_backslashes_keep_words_together() {
        assert_eq!(
            words(r#""/a b/claude" --say 'two words' x\ y """#),
            ["/a b/claude", "--say", "two words", "x y", ""]
        );
    }

    #[test]
    fn nothing_is_expanded() {
        assert_eq!(
            words("FOO=1 ~/bin/x $HOME *"),
            ["FOO=1", "~/bin/x", "$HOME", "*"]
        );
    }

    #[test]
    fn a_command_without_a_program_is_rejected() {
        for command_line in ["", "   ", "''", "\"\" --foo", "# comment"] {
            assert_eq!(
                AgentCommand::parse(command_line),
                Err(AgentCommandError::Empty),
                "{command_line:?}"
            );
        }
    }

    #[test]
    fn unbalanced_quotes_are_rejected() {
        for command_line in ["claude 'oops", "claude \"oops", "'"] {
            assert_eq!(
                AgentCommand::parse(command_line),
                Err(AgentCommandError::UnbalancedQuotes),
                "{command_line:?}"
            );
        }
    }

    #[test]
    fn leading_args_go_before_the_commands_own() {
        let command = AgentCommand::parse("claude --foo -- prompt").unwrap();
        let (program, args) = command.into_parts_with(vec!["--settings".into(), "s".into()]);
        assert_eq!(program, "claude");
        assert_eq!(args, ["--settings", "s", "--foo", "--", "prompt"]);
    }
}
