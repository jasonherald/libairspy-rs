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
