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

    #[test]
    fn unknown_options_fail_on_stderr_for_every_tool() {
        const INVALID: &str = "--invalid-option";
        for (name, binary) in TOOLS {
            let output = Command::new(binary)
                .arg(INVALID)
                .output()
                .expect("bad option");
            assert_eq!(output.status.code(), Some(2), "{name}: {output:?}");
            assert!(output.stdout.is_empty(), "{name}: {output:?}");
            let error = String::from_utf8(output.stderr).expect("argument error");
            assert!(error.contains(INVALID), "{name}: {error}");
            assert_usage(&error, name);
        }
    }
}
