//! Run the GPIO binaries on paths that stop before device discovery.

#[cfg(test)]
mod tests {
    use std::process::Command;

    const GPIO: &str = env!("CARGO_BIN_EXE_airspy_gpio");
    const GPIODIR: &str = env!("CARGO_BIN_EXE_airspy_gpiodir");

    #[test]
    fn unknown_option_fails_with_usage_before_any_read() {
        // The C tools run the -r first, print getopt's line for the
        // unknown option and return 0. These refuse the whole command
        // like any other that they refuse (#289).
        for binary in [GPIO, GPIODIR] {
            let output = Command::new(binary)
                .args(["-r", "--invalid-flag"])
                .output()
                .expect("run GPIO tool");
            // The answer comes first: a read would have printed its
            // rows before it.
            assert_refused(&output, "error: unexpected argument '--invalid-flag' found");
        }
    }

    /// The tool's own answer to a wrong value: its line first, then usage,
    /// all on stdout, and status 1. Opening by serial would print the
    /// selection before that line.
    fn assert_refused(output: &std::process::Output, line: &str) {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stderr, b"", "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.starts_with(&format!("{line}\n")), "{text}");
        assert!(text.lines().any(|line| line == "Usage:"), "{text}");
    }

    #[test]
    fn nonbinary_writes_fail_before_opening_either_gpio_tool() {
        for binary in [GPIO, GPIODIR] {
            for (flag, value, line) in [
                ("-w", "2", r#"error: -w "2" is not 0 or 1"#),
                ("--write", "255", r#"error: -w "255" is not 0 or 1"#),
            ] {
                // Keep the target unspecified even if validation regresses.
                let mut command = Command::new(binary);
                if binary == GPIODIR {
                    command.arg("--force");
                }
                let output = command
                    .args(["-s", "1", flag, value])
                    .output()
                    .expect("run GPIO tool");
                // Like a port or pin outside its range, and unlike the
                // C tools, which send 2 and 255 to the radio.
                assert_refused(&output, line);
            }
        }
    }

    #[test]
    fn negative_selectors_get_the_range_message_of_the_c_tools() {
        // airspy_gpio.c and airspy_gpiodir.c: getopt passes "-1" on,
        // parse_u8 refuses it, and the tool prints its range message and
        // usage (#282). The C tools then return 0. These return 1.
        for binary in [GPIO, GPIODIR] {
            for (flag, message) in [
                ("-p", "Error parameter -p shall be between 0 and 7"),
                ("--port_no", "Error parameter -p shall be between 0 and 7"),
                ("-n", "Error parameter -n shall be between 0 and 31"),
                ("--pin_no", "Error parameter -n shall be between 0 and 31"),
            ] {
                let output = Command::new(binary)
                    .args(["-s", "1", flag, "-1", "-r"])
                    .output()
                    .expect("run GPIO tool");
                assert_refused(&output, message);
            }
        }
    }

    #[test]
    fn a_negative_write_value_is_refused_like_any_other_wrong_value() {
        // -1 reaches the same check as 2 above and is named, where the
        // option parser took it for an unknown option (#282).
        for binary in [GPIO, GPIODIR] {
            for write in ["-w", "--write"] {
                let mut command = Command::new(binary);
                if binary == GPIODIR {
                    command.arg("--force");
                }
                let output = command
                    .args(["-s", "1", "-p", "0", "-n", "1", write, "-1"])
                    .output()
                    .expect("run GPIO tool");
                assert_refused(&output, r#"error: -w "-1" is not 0 or 1"#);
            }
        }
    }

    #[test]
    fn an_option_after_a_selector_is_not_its_value() {
        for binary in [GPIO, GPIODIR] {
            for flag in ["-p", "-n", "-w"] {
                let output = Command::new(binary)
                    .args(["-s", "1", flag, "-r"])
                    .output()
                    .expect("run GPIO tool");
                assert_eq!(output.status.code(), Some(1), "{flag} {output:?}");
                assert_eq!(output.stderr, b"", "{flag} {output:?}");
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(
                    text.starts_with("error: a value is required for "),
                    "{flag} {text}"
                );
                assert!(text.lines().any(|line| line == "Usage:"), "{flag} {text}");
            }
        }
    }

    #[test]
    fn direction_write_requires_force_before_opening_the_device() {
        // No port or pin is selected, so a regressed guard cannot write a
        // valid target. Opening by serial would print the selection first.
        for write in ["-w", "--write"] {
            let output = Command::new(GPIODIR)
                .args(["-s", "1", write, "1", "-r"])
                .output()
                .expect("run airspy_gpiodir");
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let message = String::from_utf8(output.stdout).expect("direction warning");
            assert!(
                message.starts_with("error: -w reconfigures GPIO direction"),
                "{message}"
            );
            assert!(message.contains("--force"), "{message}");
            assert!(message.lines().any(|line| line == "Usage:"), "{message}");
        }
    }

    #[test]
    fn an_unconfirmed_direction_write_is_refused_before_its_value_is_judged() {
        // The command is not confirmed, whatever it would write. The
        // value gets its own line once --force is there, as above.
        let output = Command::new(GPIODIR)
            .args(["-s", "1", "-p", "0", "-n", "0", "-w", "2"])
            .output()
            .expect("run airspy_gpiodir");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stderr, b"", "{output:?}");
        let message = String::from_utf8_lossy(&output.stdout);
        assert!(
            message.starts_with("error: -w reconfigures GPIO direction"),
            "{message}"
        );
        assert!(!message.contains("is not 0 or 1"), "{message}");
    }
}
