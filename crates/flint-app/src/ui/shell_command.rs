//! What a shell tab runs (#1168): the default shell, or a command chosen when it was opened. A
//! chosen command is a list of arguments, sent to the cluster as separate exec arguments: Flint
//! never joins them, expands anything in them or hands them to a shell. No GPUI types, so all of
//! it is testable without a window; the dialog is `shell_dialog.rs`.
//!
//! A typed command is split by [`ShellCommand::parse`]:
//!
//! - Spaces, tabs and line breaks separate arguments.
//! - Single quotes keep everything up to the next single quote as it is.
//! - Double quotes keep everything up to the next double quote, where a backslash before `"` or
//!   `\` stands for that character; any other backslash stays.
//! - Outside quotes a backslash stands for the character after it.
//! - Quoted and bare parts without a space between them are one argument, and `''` is an empty one.
//! - Everything else is literal: `$HOME`, `*`, `|`, `;`, `&&`, `>`, `~` and `#` have no meaning.
//! - Nothing typed, an unclosed quote, a trailing backslash, an empty program name and a NUL
//!   character are refused.
//!
//! A command can hold a secret. Its `Debug` gives only how many arguments it has, the reasons
//! for a refusal never quote it, and it is not saved: it lives as long as its tab.

use std::fmt;

use flint_core::display::middle_truncate;

use super::terminal_model::push_visible;

/// The longest command a tab's title shows, in characters, before its middle is cut.
const TITLE_CHARS: usize = 24;
/// The same for a sentence (a question, a failure, the toolbar's state).
const SENTENCE_CHARS: usize = 60;
/// The same for a tooltip.
const TOOLTIP_CHARS: usize = 400;

/// What a shell runs. `Default` is the default shell: `bash`, else `/bin/sh`.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct ShellCommand(Option<Vec<String>>);

impl fmt::Debug for ShellCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            None => f.write_str("Default"),
            Some(args) => write!(f, "Chosen({} args)", args.len()),
        }
    }
}

impl ShellCommand {
    /// The program `name`, without arguments.
    pub fn program(name: &str) -> Self {
        Self(Some(vec![name.to_owned()]))
    }

    /// The command `text` spells, or why it is refused, as a sentence that does not quote it.
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let args = split(text)?;
        match args.first() {
            None => Err("Type a command, such as ash or python3 -i."),
            Some(program) if program.is_empty() => {
                Err("The command starts with an empty name: type the program to run first.")
            }
            Some(_) => Ok(Self(Some(args))),
        }
    }

    /// The arguments to send, the program first; `None` for the default shell.
    pub fn args(&self) -> Option<&[String]> {
        self.0.as_deref()
    }

    /// The command for a tab's title; `None` for the default shell, which titles do not name.
    pub fn in_title(&self) -> Option<String> {
        self.shown(TITLE_CHARS)
    }

    /// The command for a sentence; `None` for the default shell.
    pub fn in_sentence(&self) -> Option<String> {
        self.shown(SENTENCE_CHARS)
    }

    /// The command for a tooltip; `None` for the default shell.
    pub fn in_tooltip(&self) -> Option<String> {
        self.shown(TOOLTIP_CHARS)
    }

    /// The chosen program's name for a sentence; `None` for the default shell.
    pub fn program_name(&self) -> Option<String> {
        let program = self.0.as_ref()?.first()?;
        Some(middle_truncate(&word(program), SENTENCE_CHARS))
    }

    fn shown(&self, max: usize) -> Option<String> {
        Some(middle_truncate(&words(self.0.as_deref()?), max))
    }
}

/// A running command for the toolbar's state.
pub fn running_words(args: &[String]) -> String {
    middle_truncate(&words(args), SENTENCE_CHARS)
}

/// `args` on one line, quoted so that where each starts and ends can be read.
fn words(args: &[String]) -> String {
    args.iter()
        .map(|arg| word(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One argument on one line: bare when it can be read as it is, else in single quotes. Control
/// and invisible characters show as symbols or escapes.
fn word(arg: &str) -> String {
    let bare = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./:=@%+,".contains(c));
    if bare {
        return arg.to_owned();
    }
    let mut shown = String::from("'");
    for c in arg.chars() {
        match c {
            '\'' => shown.push_str("'\\''"),
            c => push_visible(&mut shown, c),
        }
    }
    shown.push('\'');
    shown
}

/// `text` split into arguments (see the module's rules).
fn split(text: &str) -> Result<Vec<String>, &'static str> {
    if text.contains('\0') {
        return Err("The command holds a NUL character, which no argument can.");
    }
    let mut args = Vec::new();
    // `Some` once the argument has started, so `''` is an argument and a space is not.
    let mut arg: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => args.extend(arg.take()),
            '\'' => {
                let arg = arg.get_or_insert_default();
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => arg.push(c),
                        None => return Err("A single quote (') is not closed."),
                    }
                }
            }
            '"' => {
                const OPEN: &str = "A double quote (\") is not closed.";
                let arg = arg.get_or_insert_default();
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => arg.push(c),
                            Some(c) => arg.extend(['\\', c]),
                            None => return Err(OPEN),
                        },
                        Some(c) => arg.push(c),
                        None => return Err(OPEN),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => arg.get_or_insert_default().push(c),
                None => {
                    return Err(
                        "The command ends in a backslash: type the character it is for, or \
                         two backslashes.",
                    );
                }
            },
            c => arg.get_or_insert_default().push(c),
        }
    }
    args.extend(arg);
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::{ShellCommand, running_words};

    fn args(text: &str) -> Vec<String> {
        ShellCommand::parse(text)
            .unwrap_or_else(|e| panic!("{text:?}: {e}"))
            .args()
            .unwrap()
            .to_vec()
    }

    // covers UP-41: how a typed command becomes arguments.
    #[test]
    fn a_typed_command_is_split_into_arguments() {
        for (text, want) in [
            ("ash", &["ash"][..]),
            ("  python3\t-i  ", &["python3", "-i"]),
            ("sh -c 'echo hi; ls'", &["sh", "-c", "echo hi; ls"]),
            (r#"sh -c "echo \"a b\"""#, &["sh", "-c", r#"echo "a b""#]),
            (r#"a "b\\c" "d\e""#, &["a", r"b\c", r"d\e"]),
            (r"a '\' b", &["a", r"\", "b"]),
            (r"my\ tool \'x", &["my tool", "'x"]),
            (r#"--name='a b'"c"d"#, &["--name=a bcd"]),
            (r#"a '' """#, &["a", "", ""]),
            ("a\nb\r\nc", &["a", "b", "c"]),
            (r#"a "it's""#, &["a", "it's"]),
        ] {
            assert_eq!(args(text), want, "{text:?}");
        }
    }

    // Nothing is expanded and nothing ends the command: what a shell would act on stays text.
    #[test]
    fn shell_syntax_is_literal() {
        assert_eq!(
            args("echo $HOME `id` $(id) * ~ | sh ; rm && x > /f # y"),
            [
                "echo", "$HOME", "`id`", "$(id)", "*", "~", "|", "sh", ";", "rm", "&&", "x", ">",
                "/f", "#", "y"
            ]
        );
    }

    #[test]
    fn what_cannot_be_split_is_refused_without_quoting_it() {
        for (text, says) in [
            ("", "Type a command"),
            (" \t\n ", "Type a command"),
            ("sh 'hunter2", "single quote"),
            ("sh \"hunter2", "double quote"),
            ("sh \"hunter2\\", "double quote"),
            ("sh hunter2\\", "backslash"),
            ("'' hunter2", "empty name"),
            ("sh hunter2\0", "NUL"),
        ] {
            let why = ShellCommand::parse(text).unwrap_err();
            assert!(why.contains(says), "{text:?}: {why}");
            assert!(!why.contains("hunter2"), "{why}");
        }
    }

    #[test]
    fn a_command_is_shown_with_its_arguments_told_apart() {
        let shown = |text: &str| ShellCommand::parse(text).unwrap().in_tooltip().unwrap();
        assert_eq!(shown("python3 -i"), "python3 -i");
        assert_eq!(shown("sh -c 'a b'"), "sh -c 'a b'");
        assert_ne!(shown("sh 'a b'"), shown("sh a b"));
        assert_eq!(shown("a '' \"it's\""), r"a '' 'it'\''s'");
        assert_eq!(shown("a 'x\ny\u{202e}'"), "a 'x\u{240a}y\\u{202e}'");
        for text in ["sh -c 'a b'", "a '' \"it's\"", r"x a\\b"] {
            assert_eq!(args(&shown(text)), args(text), "reads back the same");
        }
        assert_eq!(
            running_words(&["/bin/sh".into(), "-i".into()]),
            "/bin/sh -i"
        );
    }

    #[test]
    fn the_default_shell_names_no_command() {
        let default = ShellCommand::default();
        assert_eq!(default.args(), None);
        assert_eq!(default.in_title(), None);
        assert_eq!(default.program_name(), None);
        let bash = ShellCommand::program("bash");
        assert_eq!(bash, ShellCommand::parse("bash").unwrap());
        assert_ne!(bash, default, "chosen bash never falls back to sh");
    }

    #[test]
    fn long_commands_are_cut_and_debug_hides_them() {
        let command = ShellCommand::parse(&format!("sh -c '{}hunter2'", "x ".repeat(500))).unwrap();
        assert_eq!(command.in_title().unwrap().chars().count(), 24);
        assert_eq!(command.in_sentence().unwrap().chars().count(), 60);
        assert_eq!(command.program_name().as_deref(), Some("sh"));
        assert_eq!(format!("{command:?}"), "Chosen(3 args)");
        assert_eq!(format!("{:?}", ShellCommand::default()), "Default");
    }
}
