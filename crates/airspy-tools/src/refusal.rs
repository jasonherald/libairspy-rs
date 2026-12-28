//! The answer to a command line that the option parser refuses.
//!
//! Left to itself, clap prints its message and a one-line usage on
//! stderr and ends the process with status 2. No C tool does that.
//! `airspy_info.c`, `airspy_rx.c`, `airspy_spiflash.c` and
//! `airspy_calibrate.c` print a line and their usage and return
//! `EXIT_FAILURE`. `airspy_gpio.c`, `airspy_gpiodir.c`,
//! `airspy_r820t.c` and `airspy_si5351c.c` return 0, some after
//! `getopt`'s line alone, and all four open the first board when
//! their `-s` value is no number.
//!
//! Unlike clap and unlike those four, every tool here answers such a
//! command line as it answers a command that it refuses itself: the
//! line that says what is wrong, then its usage, and status 1, before
//! any radio is opened. Status 1 is what the C tools return where they
//! report a failure at all. Status 0 hides the refusal from a script
//! (#288, #289).
//!
//! The line is clap's, which names the argument and says what is
//! wrong with it. The C tools' own lines for an unknown option,
//! `opt error: 63` and `unknown argument '-? (null)'`, do not name it.
//!
//! Each tool prints the answer where it prints its other refusals:
//! `airspy_gpio`, `airspy_gpiodir`, `airspy_r820t` and `airspy_si5351c`
//! on stdout, like every line of their C originals, and the other four
//! on stderr. `airspy_info.c` prints this one answer on stdout. Here it
//! stays on stderr with the tool's other errors, so that stdout holds
//! nothing but the inventory that a script reads. `airspy_spiflash.c`
//! and `airspy_calibrate.c` print their line on stderr and their usage
//! on stdout. Here the two stay together on stderr.

use std::io::{self, Write};
use std::process::ExitCode;

use clap::error::{ContextKind, ContextValue};

/// Whether `error` refuses the command line. A request for help comes
/// from clap as an error too, and is none: its answer is the help text
/// on stdout and status 0.
#[must_use]
pub fn is_refusal(error: &clap::Error) -> bool {
    error.use_stderr()
}

/// The parser's message without the parser's usage line, for a tool
/// that prints a usage text of its own after it.
#[must_use]
pub fn message(mut error: clap::Error) -> String {
    error.remove(ContextKind::Usage);
    error.render().to_string()
}

/// `error` with the parser's usage line, for a tool that has no usage
/// text of its own. clap adds that line for an unknown option and
/// leaves it out for a missing or a wrong value. The C tools print
/// their usage after each of these.
#[must_use]
pub fn with_usage(mut error: clap::Error, command: &mut clap::Command) -> clap::Error {
    if error.get(ContextKind::Usage).is_none() {
        error.insert(
            ContextKind::Usage,
            ContextValue::StyledStr(command.render_usage()),
        );
    }
    error
}

/// Answer `error` for a tool that has a usage text of its own: the
/// parser's message and then `usage`, on `out`, and status 1. A
/// request for help gets clap's help on stdout and status 0.
pub fn answer_with<W: Write>(
    error: clap::Error,
    out: &mut W,
    usage: impl FnOnce(&mut W) -> io::Result<()>,
) -> io::Result<ExitCode> {
    if !is_refusal(&error) {
        return Ok(help(&error));
    }
    out.write_all(message(error).as_bytes())?;
    usage(out)?;
    Ok(ExitCode::FAILURE)
}

/// The process's command line as `command` reads it, for a tool that
/// prints on stdout and has a usage text of its own, or the status of
/// the answer to a command line that `command` does not accept.
pub fn matches_or_answer(
    command: clap::Command,
    usage: impl FnOnce(&mut io::Stdout) -> io::Result<()>,
) -> Result<clap::ArgMatches, ExitCode> {
    command
        .try_get_matches()
        .map_err(|error| crate::output::finish(answer_with(error, &mut io::stdout(), usage)))
}

/// Answer `error` for a tool whose usage is the parser's: the parser's
/// message, its usage line and its pointer to `--help`, on stderr, and
/// status 1. A request for help gets clap's help on stdout and
/// status 0.
pub fn answer(error: clap::Error, command: &mut clap::Command) -> ExitCode {
    if !is_refusal(&error) {
        return help(&error);
    }
    // As clap does when it ends the process itself: a closed stderr
    // changes nothing about the status.
    let _ = with_usage(error, command).print();
    ExitCode::FAILURE
}

/// Print clap's help as clap does before it ends the process itself,
/// where a closed stdout is not an error.
fn help(error: &clap::Error) -> ExitCode {
    let _ = error.print();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    /// One option with a value and a `--help`, as every tool has.
    fn command() -> clap::Command {
        clap::Command::new("tool")
            .disable_help_flag(true)
            .arg(
                clap::Arg::new("help")
                    .long("help")
                    .action(clap::ArgAction::Help),
            )
            .arg(
                clap::Arg::new("count")
                    .long("count")
                    .value_parser(clap::value_parser!(u8)),
            )
    }

    /// Each refusal with clap's line for it, which names the argument
    /// and, for a wrong value, gives the value parser's reason. clap
    /// adds its usage line to the first two and to none of the others.
    const REFUSALS: [(&[&str], ErrorKind, &str); 5] = [
        (
            &["--bogus"],
            ErrorKind::UnknownArgument,
            "error: unexpected argument '--bogus' found",
        ),
        (
            &["stray"],
            ErrorKind::UnknownArgument,
            "error: unexpected argument 'stray' found",
        ),
        (
            &["--count"],
            ErrorKind::InvalidValue,
            "error: a value is required for '--count <count>' but none was supplied",
        ),
        (
            &["--count", "x"],
            ErrorKind::ValueValidation,
            "error: invalid value 'x' for '--count <count>': invalid digit found in string",
        ),
        (
            &["--count", "1", "--count", "2"],
            ErrorKind::ArgumentConflict,
            "error: the argument '--count <count>' cannot be used multiple times",
        ),
    ];

    fn refusal(args: &[&str], kind: ErrorKind) -> (clap::Error, clap::Command) {
        let mut command = command();
        let error = command
            .try_get_matches_from_mut(std::iter::once(&"tool").chain(args))
            .expect_err("a refused command line");
        assert_eq!(error.kind(), kind, "{args:?}");
        (error, command)
    }

    fn usage_lines(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|line| line.starts_with("Usage:"))
            .collect()
    }

    #[test]
    fn the_message_names_the_argument_and_leaves_the_usage_to_the_tool() {
        for (args, kind, line) in REFUSALS {
            let message = message(refusal(args, kind).0);
            assert_eq!(message.lines().next(), Some(line), "{args:?}: {message}");
            assert_eq!(usage_lines(&message), [""; 0], "{args:?}: {message}");
            assert!(message.ends_with("try '--help'.\n"), "{args:?}: {message}");
        }
    }

    #[test]
    fn the_tools_usage_follows_the_message_and_the_status_is_1() {
        for (args, kind, _) in REFUSALS {
            let mut out = Vec::new();
            let status = answer_with(refusal(args, kind).0, &mut out, |out| {
                out.write_all(b"Usage:\n\t--count\n")
            })
            .expect("answer");
            assert_eq!(status, ExitCode::FAILURE, "{args:?}");
            let expected = format!("{}Usage:\n\t--count\n", message(refusal(args, kind).0));
            assert_eq!(String::from_utf8(out).expect("text"), expected, "{args:?}");
        }
    }

    #[test]
    fn an_answer_that_cannot_be_written_is_an_output_error() {
        let (error, _) = refusal(&["--bogus"], ErrorKind::UnknownArgument);
        let failed = answer_with(error, &mut Vec::new(), |_| {
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .expect_err("the usage was not written");
        assert_eq!(failed.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn the_parsers_usage_follows_every_refusal_once() {
        for (args, kind, line) in REFUSALS {
            let (error, mut command) = refusal(args, kind);
            let answer = with_usage(error, &mut command).render().to_string();
            assert_eq!(answer.lines().next(), Some(line), "{args:?}: {answer}");
            assert_eq!(
                usage_lines(&answer),
                ["Usage: tool [OPTIONS]"],
                "{args:?}: {answer}"
            );
            assert!(answer.ends_with("try '--help'.\n"), "{args:?}: {answer}");
        }
    }

    #[test]
    fn a_usage_line_that_clap_fitted_to_the_refusal_is_kept() {
        // For an option that is missing, clap's line names that option
        // and leaves out the others. The command's own line has both.
        let mut command = command().arg(clap::Arg::new("need").long("need").required(true));
        let error = command
            .try_get_matches_from_mut(["tool"])
            .expect_err("--need is missing");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert_eq!(
            command.render_usage().to_string(),
            "Usage: tool [OPTIONS] --need <need>"
        );
        let answer = with_usage(error, &mut command).render().to_string();
        assert_eq!(
            usage_lines(&answer),
            ["Usage: tool --need <need>"],
            "{answer}"
        );
    }

    #[test]
    fn a_request_for_help_is_no_refusal() {
        let help = command()
            .try_get_matches_from(["tool", "--help"])
            .expect_err("help");
        assert!(!is_refusal(&help));
        for (args, kind, _) in REFUSALS {
            assert!(is_refusal(&refusal(args, kind).0), "{args:?}");
        }
    }
}
