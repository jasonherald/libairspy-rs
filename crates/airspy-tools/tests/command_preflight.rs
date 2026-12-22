//! Exercise the binary entry points without a valid write or configuration
//! request. Opening by serial would print the selection before discovery.

#[cfg(test)]
mod tests {
    use std::process::Command;

    const GPIO: &str = env!("CARGO_BIN_EXE_airspy_gpio");
    const GPIODIR: &str = env!("CARGO_BIN_EXE_airspy_gpiodir");
    const R820T: &str = env!("CARGO_BIN_EXE_airspy_r820t");
    const SI5351C: &str = env!("CARGO_BIN_EXE_airspy_si5351c");

    fn check(binary: &str, args: &[&str], status: i32) -> String {
        let output = Command::new(binary)
            .args(["-s", "1"])
            .args(args)
            .output()
            .expect("run CLI");
        assert_eq!(
            output.status.code(),
            Some(status),
            "{binary} {args:?} {output:?}"
        );
        assert!(output.stderr.is_empty(), "{output:?}");
        let text = String::from_utf8(output.stdout).expect("tool output");
        assert!(!text.contains("Board serial number to open"), "{text}");
        text
    }

    #[test]
    fn serial_alone_shows_usage_and_valid_selectors_alone_are_quiet() {
        for binary in [GPIO, GPIODIR, R820T, SI5351C] {
            assert!(check(binary, &[], 0).contains("Usage:"));
            assert_eq!(check(binary, &["-n", "1"], 0), "");
        }
    }

    #[test]
    fn invalid_trailing_selectors_prevent_earlier_reads() {
        for (binary, invalid) in [
            (GPIO, "32"),
            (GPIODIR, "32"),
            (R820T, "32"),
            (SI5351C, "256"),
        ] {
            let text = check(binary, &["-n", "1", "-r", "-n", invalid], 1);
            assert!(text.contains("Usage:"), "{text}");
            if binary != SI5351C {
                assert!(text.starts_with("Error parameter -n"), "{text}");
            }
        }
    }
}
