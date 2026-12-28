//! Exercise the actual executables only on clap paths that exit before
//! device selection. Commands that could touch USB run against fakes.

#[cfg(test)]
mod tests {
    use std::process::Command;

    const TOOLS: [(&str, &str); 8] = [
        ("airspy_calibrate", env!("CARGO_BIN_EXE_airspy_calibrate")),
        ("airspy_gpio", env!("CARGO_BIN_EXE_airspy_gpio")),
        ("airspy_gpiodir", env!("CARGO_BIN_EXE_airspy_gpiodir")),
        ("airspy_info", env!("CARGO_BIN_EXE_airspy_info")),
        ("airspy_r820t", env!("CARGO_BIN_EXE_airspy_r820t")),
        ("airspy_rx", env!("CARGO_BIN_EXE_airspy_rx")),
        ("airspy_si5351c", env!("CARGO_BIN_EXE_airspy_si5351c")),
        ("airspy_spiflash", env!("CARGO_BIN_EXE_airspy_spiflash")),
    ];

    /// Where each tool prints what it refuses, as its C original does
    /// for its own messages: the GPIO and register tools on stdout,
    /// the others on stderr.
    const ON_STDOUT: [&str; 4] = [
        "airspy_gpio",
        "airspy_gpiodir",
        "airspy_r820t",
        "airspy_si5351c",
    ];

    /// The tools with a usage text of their own, ported from C. The
    /// other three have the option parser's.
    const OWN_USAGE: [&str; 5] = [
        "airspy_gpio",
        "airspy_gpiodir",
        "airspy_r820t",
        "airspy_rx",
        "airspy_si5351c",
    ];

    fn assert_usage(text: &str, name: &str) {
        // Clap can include the platform executable suffix from argv[0].
        let shown = text
            .lines()
            .find_map(|line| line.strip_prefix("Usage: "))
            .and_then(|usage| usage.split_whitespace().next())
            .expect("usage with executable");
        assert_eq!(shown.strip_suffix(".exe").unwrap_or(shown), name, "{text}");
    }

    #[test]
    fn help_succeeds_on_stdout_for_every_tool() {
        for (name, binary) in TOOLS {
            let output = Command::new(binary).arg("--help").output().expect("help");
            assert!(output.status.success(), "{name}: {output:?}");
            assert!(output.stderr.is_empty(), "{name}: {output:?}");
            let help = String::from_utf8(output.stdout).expect("help text");
            assert_usage(&help, name);
            assert!(help.contains("--help"), "{name}: {help}");
        }
    }

    /// A command line that the option parser refuses is a refused
    /// command: the line that names the argument, then the tool's usage,
    /// and status 1, all before any radio is opened (#289). Returns the
    /// answer.
    fn assert_refused(name: &str, binary: &str, args: &[&str], named: &[&str]) -> String {
        let output = Command::new(binary)
            .args(args)
            .output()
            .expect("refused command");
        assert_eq!(output.status.code(), Some(1), "{name} {args:?}: {output:?}");
        let (answer, other) = if ON_STDOUT.contains(&name) {
            (output.stdout, output.stderr)
        } else {
            (output.stderr, output.stdout)
        };
        assert!(other.is_empty(), "{name} {args:?}: {other:?}");
        let answer = String::from_utf8(answer).expect("answer");
        assert!(answer.starts_with("error: "), "{name} {args:?}: {answer}");
        let first = answer.lines().next().expect("message");
        for word in named {
            assert!(first.contains(word), "{name} {args:?}: {answer}");
        }
        let own = answer.lines().position(|line| line == "Usage:");
        let parsers = answer.lines().position(|line| line.starts_with("Usage: "));
        if OWN_USAGE.contains(&name) {
            assert!(
                own.is_some_and(|line| line > 0),
                "{name} {args:?}: {answer}"
            );
            assert_eq!(parsers, None, "{name} {args:?}: {answer}");
        } else {
            assert_eq!(own, None, "{name} {args:?}: {answer}");
            assert_usage(&answer, name);
        }
        answer
    }

    #[test]
    fn an_unknown_option_is_refused_with_usage_and_status_1_by_every_tool() {
        for (name, binary) in TOOLS {
            assert_refused(name, binary, &["--invalid-option"], &["--invalid-option"]);
        }
    }

    #[test]
    fn a_missing_value_is_refused_with_usage_and_status_1_by_every_tool() {
        for (name, binary) in TOOLS {
            assert_refused(
                name,
                binary,
                &["-s"],
                &["a value is required", "serial_number_64bits"],
            );
        }
    }

    #[test]
    fn a_serial_that_is_no_number_is_refused_with_usage_and_status_1_by_every_tool() {
        // The C GPIO and register tools ignore the failed parse and
        // open the first board. No tool here opens one.
        for (name, binary) in TOOLS {
            assert_refused(
                name,
                binary,
                &["-s", "zzz"],
                &["'zzz'", "serial_number_64bits"],
            );
        }
    }

    #[test]
    fn a_repeated_option_is_refused_with_usage_and_status_1_by_every_tool() {
        for (name, binary) in TOOLS {
            assert_refused(
                name,
                binary,
                &["-s", "1", "-s", "2"],
                &["serial_number_64bits", "multiple times"],
            );
        }
    }

    #[test]
    fn the_rules_between_flash_and_calibration_options_are_refused_the_same_way() {
        // The parser holds three rules of these two tools: one of -r
        // and -w, not both, and --force with -w. Serial 1 is no radio's
        // and the files are in no directory, so a tool that went on
        // would find no radio to write to and no place for a file.
        const FILE: &str = "no-such-directory/image.bin";
        const MISSING: &str = "required arguments were not provided";
        const BOTH: &str = "cannot be used with";
        let cases: [(&str, &[&str], &str, &str); 6] = [
            ("airspy_spiflash", &[], MISSING, "--read <filename>"),
            (
                "airspy_spiflash",
                &["-r", FILE, "-w", FILE],
                BOTH,
                "--write <filename>",
            ),
            ("airspy_spiflash", &["-w", FILE], MISSING, "--force"),
            (
                "airspy_calibrate",
                &[],
                MISSING,
                "<-r|-w <calibration in ppb>>",
            ),
            (
                "airspy_calibrate",
                &["-r", "-w", "0"],
                BOTH,
                "-w <calibration in ppb>",
            ),
            ("airspy_calibrate", &["-w", "0"], MISSING, "--force"),
        ];
        for (name, rest, line, named) in cases {
            let (_, binary) = TOOLS
                .into_iter()
                .find(|(tool, _)| *tool == name)
                .expect("tool");
            let args = [&["-s", "1"], rest].concat();
            let answer = assert_refused(name, binary, &args, &[line]);
            let message = answer.split("Usage: ").next().expect("message");
            assert!(message.contains(named), "{name} {args:?}: {answer}");
        }
    }
}
