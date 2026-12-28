//! Run the GPIO binaries on paths that stop before device discovery.

#[cfg(test)]
mod tests {
    use std::process::Command;

    const GPIO: &str = env!("CARGO_BIN_EXE_airspy_gpio");
    const GPIODIR: &str = env!("CARGO_BIN_EXE_airspy_gpiodir");

    #[test]
    fn unknown_option_fails_with_usage_before_any_read() {
        for (binary, name) in [(GPIO, "airspy_gpio"), (GPIODIR, "airspy_gpiodir")] {
            let output = Command::new(binary)
                .args(["-r", "--invalid-flag"])
                .output()
                .expect("run GPIO tool");
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert_eq!(output.stdout, b"");
            let error = String::from_utf8(output.stderr).expect("usage");
            assert!(error.contains(&format!("Usage: {name} ")), "{error}");
            assert!(error.contains("--invalid-flag"), "{error}");
        }
    }

    #[test]
    fn nonbinary_writes_fail_before_opening_either_gpio_tool() {
        for binary in [GPIO, GPIODIR] {
            for (flag, value) in [("-w", "2"), ("--write", "255")] {
                // Keep the target unspecified even if validation regresses.
                // Opening by serial would print the selection on stdout.
                let mut command = Command::new(binary);
                if binary == GPIODIR {
                    command.arg("--force");
                }
                let output = command
                    .args(["-s", "1", flag, value])
                    .output()
                    .expect("run GPIO tool");
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                assert_eq!(output.stdout, b"");
                let error = String::from_utf8(output.stderr).expect("write error");
                assert!(error.contains("--write"), "{error}");
                assert!(error.contains("0 or 1"), "{error}");
            }
        }
    }

    #[test]
    fn negative_selectors_get_the_range_message_of_the_c_tools() {
        // airspy_gpio.c and airspy_gpiodir.c: getopt passes "-1" on,
        // parse_u8 refuses it, and the tool prints its range message and
        // usage and returns status 1 (#282). Opening by serial would
        // print the selection first.
        for binary in [GPIO, GPIODIR] {
            for (flag, message) in [
                ("-p", "Error parameter -p shall be between 0 and 7\n"),
                ("--port_no", "Error parameter -p shall be between 0 and 7\n"),
                ("-n", "Error parameter -n shall be between 0 and 31\n"),
                ("--pin_no", "Error parameter -n shall be between 0 and 31\n"),
            ] {
                let output = Command::new(binary)
                    .args(["-s", "1", flag, "-1", "-r"])
                    .output()
                    .expect("run GPIO tool");
                assert_eq!(output.status.code(), Some(1), "{flag} {output:?}");
                assert_eq!(output.stderr, b"", "{flag} {output:?}");
                let text = String::from_utf8(output.stdout).expect("range message");
                assert!(text.starts_with(message), "{flag} {text}");
                assert!(text.lines().any(|line| line == "Usage:"), "{flag} {text}");
            }
        }
    }

    #[test]
    fn a_negative_write_value_is_refused_like_any_other_wrong_value() {
        // -w keeps its check in the parser, as for 2 above. The value
        // -1 reaches that check and is named, where the parser alone
        // took it for an unknown option (#282).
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
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                assert_eq!(output.stdout, b"");
                let error = String::from_utf8(output.stderr).expect("write error");
                assert!(error.contains("invalid value '-1'"), "{error}");
                assert!(error.contains("0 or 1"), "{error}");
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
                assert_eq!(output.status.code(), Some(2), "{flag} {output:?}");
                assert_eq!(output.stdout, b"");
                let error = String::from_utf8(output.stderr).expect("parser error");
                assert!(error.contains("a value is required"), "{flag} {error}");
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
}
