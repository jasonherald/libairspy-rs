//! Port of `airspy_r820t.c`: read, write, and dump the R820T tuner
//! registers, plus the `-c` default-mode register configuration.
//! Register output uses the C tool's formats. Help and validation
//! distinguish readable status registers from writable settings.

use airspy_tools::gpio_cli::open_from_matches;
use airspy_tools::output::{self, OperationError};
use airspy_tools::refusal;
use airspy_tools::reg_cli::{R820T_SPEC, RegAction, reg_command, run_reg_command};
use libairspy_rs::Device;
use std::io::{self, Write};

/// `conf_r820t` in `airspy_r820t.c` — the "default mode for test"
/// register values for registers 5 through 31.
const CONF_R820T: [u8; (R820T_SPEC.register_max - R820T_SPEC.write_min + 1) as usize] = [
    0x12, 0x32, 0x75, // 05 to 07
    0xc0, 0x40, 0xd6, 0x6c, // 08 to 11
    0x40, 0x63, 0x75, 0x68, // 12 to 15
    0x6c, 0x83, 0x80, 0x00, // 16 to 19
    0x0f, 0x00, 0xc0, 0x30, // 20 to 23
    0x48, 0xcc, 0x60, 0x00, // 24 to 27
    0x54, 0xae, 0x4a, 0xc0, // 28 to 31
];

fn register_help() -> String {
    format!(
        "set register for subsequent operations (read 0–{max}, write {min}–{max})",
        min = R820T_SPEC.write_min,
        max = R820T_SPEC.register_max
    )
}

/// What `-c` does here, for `--help`. `configure_registers` writes
/// the radio, which the word "configuration" alone does not say.
fn config_help() -> String {
    format!(
        "write the default tuner values to registers {min}–{max}",
        min = R820T_SPEC.write_min,
        max = R820T_SPEC.register_max
    )
}

/// The C tool's `usage()` with distinct read and write ranges.
fn usage(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "Usage:")?;
    writeln!(out, "\t-n, --register <n>: {}", register_help())?;
    writeln!(
        out,
        "\t-r, --read: read register specified by last -n argument, or all registers"
    )?;
    writeln!(
        out,
        "\t-w, --write <v>: write register specified by last -n argument with value <v>[0,255]"
    )?;
    writeln!(
        out,
        "\t-c, --config: configure registers to r820t default mode for test"
    )?;
    writeln!(
        out,
        "\t[-s serial_number_64bits]: Open board with specified 64bits serial number."
    )?;
    writeln!(out, "\nExamples:")?;
    writeln!(out, "\t<command> -n 12 -r    # reads from register 12")?;
    writeln!(out, "\t<command> -r          # reads all registers")?;
    writeln!(
        out,
        "\t<command> -n 10 -w 22 # writes register 10 with 22 decimal"
    )?;
    Ok(())
}

/// `dump_register` in `airspy_r820t.c` (uppercase hex).
fn dump_register(
    out: &mut impl Write,
    register: u8,
    result: libairspy_rs::Result<u8>,
) -> Result<(), OperationError> {
    let value = output::device_result(&mut *out, "airspy_r820t_read()", result)?;
    writeln!(out, "[{register:3}] -> 0x{value:02X}")?;
    Ok(())
}

/// `write_register` in `airspy_r820t.c` (zero-padded uppercase hex).
fn write_register(
    out: &mut impl Write,
    register: u8,
    value: u8,
    result: libairspy_rs::Result<()>,
) -> Result<(), OperationError> {
    output::device_result(&mut *out, "airspy_r820t_write()", result)?;
    writeln!(out, "0x{value:02X} -> [{register:3}]")?;
    Ok(())
}

/// `configure_registers` in `airspy_r820t.c`: write the default
/// table to registers 5..=31, printing each, stopping on failure.
fn configure_registers(
    out: &mut impl Write,
    write: impl Fn(u8, u8) -> libairspy_rs::Result<()>,
) -> Result<(), OperationError> {
    let registers = R820T_SPEC.write_min..=R820T_SPEC.register_max;
    for (register, value) in registers.zip(CONF_R820T) {
        write_register(out, register, value, write(register, value))?;
    }
    Ok(())
}

fn command() -> clap::Command {
    reg_command(
        "airspy_r820t",
        "Read and write the Airspy R820T tuner registers",
        &config_help(),
        false,
    )
    .mut_arg("register", |arg| arg.help(register_help()))
}

fn main() -> std::process::ExitCode {
    let matches = match refusal::matches_or_answer(command(), usage) {
        Ok(matches) => matches,
        Err(status) => return status,
    };
    output::finish(run(
        &matches,
        airspy_tools::open_device,
        Device::r820t_read,
        Device::r820t_write,
        &mut io::stdout(),
    ))
}

fn run<D>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
    read: impl Fn(&D, u8) -> libairspy_rs::Result<u8>,
    write: impl Fn(&D, u8, u8) -> libairspy_rs::Result<()>,
    out: &mut impl Write,
) -> io::Result<std::process::ExitCode> {
    run_reg_command(
        R820T_SPEC,
        matches,
        |out| open_from_matches(matches, open, out),
        |device, action, out| match action {
            RegAction::Read(register) => dump_register(out, register, read(device, register)),
            RegAction::Write(register, value) => {
                write_register(out, register, value, write(device, register, value))
            }
            RegAction::Config => {
                configure_registers(out, |register, value| write(device, register, value))
            }
        },
        out,
    )?
    .finish(|| usage(out))
}

#[cfg(test)]
#[path = "tests/usage.rs"]
mod usage_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use libairspy_rs::Error;
    use std::cell::{Cell, RefCell};
    use std::process::ExitCode;

    struct Radio<'a>(&'a Cell<usize>);

    impl Drop for Radio<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    struct Trace {
        code: ExitCode,
        opened: bool,
        reads: Vec<u8>,
        writes: Vec<(u8, u8)>,
        text: String,
    }

    fn trace_command(args: &[&str], failure: Option<u8>) -> Trace {
        let matches = command().try_get_matches_from(args).expect("parse");
        let mut opened = false;
        let reads = RefCell::new(Vec::new());
        let writes = RefCell::new(Vec::new());
        let mut out = Vec::new();
        let code = run(
            &matches,
            |serial| {
                assert_eq!(serial, None);
                opened = true;
                Ok(())
            },
            |(), register| {
                reads.borrow_mut().push(register);
                if Some(register) == failure {
                    Err(Error::NotFound)
                } else {
                    Ok(0xab)
                }
            },
            |(), register, value| {
                writes.borrow_mut().push((register, value));
                Ok(())
            },
            &mut out,
        )
        .expect("output");
        Trace {
            code,
            opened,
            reads: reads.into_inner(),
            writes: writes.into_inner(),
            text: String::from_utf8(out).expect("register dump"),
        }
    }

    #[test]
    fn invalid_trailing_write_reports_the_limits_before_opening() {
        let help = command().render_help().to_string();
        let ranges = "read 0–31, write 5–31";
        assert!(help.contains(ranges), "{help}");
        for (register, diagnostic) in [
            ("4", "error: -w requires a register between 5 and 31"),
            ("32", "Error parameter -n shall be between 0 and 31"),
        ] {
            let trace = trace_command(&["t", "-c", "--register", register, "--write", "1"], None);
            assert_eq!(trace.code, ExitCode::FAILURE);
            assert!(!trace.opened);
            assert_eq!(trace.reads, []);
            assert_eq!(trace.writes, []);
            assert!(trace.text.starts_with(&format!("{diagnostic}\nUsage:")));
            assert!(trace.text.contains(ranges));
        }
    }

    #[test]
    fn a_negative_number_gets_the_range_message_of_the_c_tool() {
        // airspy_r820t.c: getopt passes "-1" on, parse_u8 refuses it and
        // the tool prints the range.
        for (args, diagnostic) in [
            (
                ["t", "-c", "-n", "-1", "-r"],
                "Error parameter -n shall be between 0 and 31",
            ),
            (
                ["t", "-n", "5", "-w", "-1"],
                "Error parameter -w shall be between 0 and 255",
            ),
        ] {
            let trace = trace_command(&args, None);
            assert_eq!(trace.code, ExitCode::FAILURE);
            assert!(!trace.opened);
            assert_eq!(trace.writes, []);
            assert!(trace.text.starts_with(&format!("{diagnostic}\nUsage:")));
        }
    }

    #[test]
    fn help_says_that_config_writes_the_tuner_registers() {
        let help = command().render_help().to_string();
        let config = "write the default tuner values to registers 5–31";
        assert!(help.contains(config), "{help}");
        // And that is what it does.
        let trace = trace_command(&["t", "-c"], None);
        let written: Vec<u8> = trace.writes.iter().map(|(register, _)| *register).collect();
        assert_eq!(written, (5..=31).collect::<Vec<_>>());
        assert_eq!(trace.reads, []);
    }

    fn dump_then_configure(failure: Option<u8>) -> Trace {
        trace_command(&["t", "-r", "-n", "5", "-w", "42", "-c"], failure)
    }

    #[test]
    fn register_dump_failure_stops_before_configuration() {
        let trace = dump_then_configure(Some(5));
        assert_eq!(trace.code, ExitCode::FAILURE);
        assert_eq!(trace.reads, (0..=5).collect::<Vec<_>>());
        assert_eq!(trace.writes, []);
        assert!(trace.text.starts_with("[  0] -> 0xAB\n"));
        assert!(
            trace
                .text
                .contains("airspy_r820t_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\nUsage:")
        );
    }

    #[test]
    fn complete_dump_precedes_the_write_and_configuration() {
        let trace = dump_then_configure(None);
        assert_eq!(trace.code, ExitCode::SUCCESS);
        assert!(trace.opened);
        assert_eq!(trace.reads, (0..=31).collect::<Vec<_>>());
        assert!(trace.text.starts_with("[  0] -> 0xAB\n"));
        // Independent fixture from conf_r820t in airspy_r820t.c, registers 5–31.
        let defaults = [
            0x12, 0x32, 0x75, 0xc0, 0x40, 0xd6, 0x6c, 0x40, 0x63, 0x75, 0x68, 0x6c, 0x83, 0x80,
            0x00, 0x0f, 0x00, 0xc0, 0x30, 0x48, 0xcc, 0x60, 0x00, 0x54, 0xae, 0x4a, 0xc0,
        ];
        let mut expected = vec![(5, 42)];
        expected.extend((5..=31).zip(defaults));
        assert_eq!(trace.writes, expected);
        assert!(trace.text.contains("0x2A -> [  5]\n0x12 -> [  5]\n"));
        assert!(trace.text.ends_with("0xC0 -> [ 31]\n"));
    }

    #[test]
    fn failed_configuration_stops_before_the_next_request_and_releases_the_radio() {
        let matches = command()
            .try_get_matches_from(["t", "-s", "0x2a", "-c", "-r"])
            .expect("parse");
        for failed in 5..=31 {
            let releases = Cell::new(0);
            let writes = RefCell::new(Vec::new());
            let mut out = Vec::new();
            let code = run(
                &matches,
                |serial| {
                    assert_eq!(serial, Some(42));
                    Ok(Radio(&releases))
                },
                |_, _| unreachable!("read after failed configuration"),
                |_, register, _| {
                    writes.borrow_mut().push(register);
                    if register == failed {
                        Err(Error::NotFound)
                    } else {
                        Ok(())
                    }
                },
                &mut out,
            )
            .expect("diagnostic");
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(releases.get(), 1);
            assert_eq!(writes.into_inner(), (5..=failed).collect::<Vec<_>>());
            let text = String::from_utf8(out).expect("diagnostic");
            assert!(text.starts_with("Board serial number to open: 0x000000000000002A\n"));
            assert_eq!(
                text.matches("airspy_r820t_write() failed: AIRSPY_ERROR_NOT_FOUND (-5)")
                    .count(),
                1
            );
        }
    }
}
