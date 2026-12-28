//! Port of `airspy_si5351c.c`: read, write, and dump the si5351c
//! clock generator's registers, plus the `-c` multisynth
//! configuration decode. Output goes to stdout with the C tool's
//! exact formats so the two are diffable.

use airspy_tools::gpio_cli::open_from_matches;
use airspy_tools::output::{self, OperationError};
use airspy_tools::refusal;
use airspy_tools::reg_cli::{
    MS_COUNT, Multisynth, RegAction, SI5351C_SPEC, ms_int_output_mhz, ms_output_mhz,
    output_divider, read_multisynth, reg_command, run_reg_command,
};
use libairspy_rs::{Device, Error};
use std::io::{self, Write};

/// The C tool's `usage()` (note its leading blank line).
fn usage(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "\nUsage:")?;
    writeln!(
        out,
        "\t-c, --config: print textual configuration information"
    )?;
    writeln!(
        out,
        "\t-n, --register <n>: set register number for subsequent read/write operations"
    )?;
    writeln!(
        out,
        "\t-r, --read: read register specified by last -n argument, or all registers"
    )?;
    writeln!(
        out,
        "\t-w, --write <v>: write register specified by last -n argument with value <v>"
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

/// `dump_register` in `airspy_si5351c.c` (lowercase hex).
fn dump_register(
    out: &mut impl Write,
    register: u8,
    result: libairspy_rs::Result<u8>,
) -> Result<(), OperationError> {
    let value = output::device_result(&mut *out, "airspy_si5351c_read()", result)?;
    writeln!(out, "[{register:3}] -> 0x{value:02x}")?;
    Ok(())
}

/// `write_register` in `airspy_si5351c.c` — note C's `%2x`
/// (space-padded, lowercase, no `0` fill).
fn write_register(
    out: &mut impl Write,
    register: u8,
    value: u8,
    result: libairspy_rs::Result<()>,
) -> Result<(), OperationError> {
    output::device_result(&mut *out, "airspy_si5351c_write()", result)?;
    writeln!(out, "0x{value:2x} -> [{register:3}]")?;
    Ok(())
}

/// `dump_multisynth_config` in `airspy_si5351c.c`. The caller finishes
/// the pending `MS%d:` line if a register read fails.
fn dump_multisynth_config(
    read: &mut impl FnMut(u8) -> Result<u8, Error>,
    ms_number: u8,
    out: &mut impl Write,
) -> Result<(), OperationError> {
    write!(out, "MS{ms_number}:")?;
    out.flush()?;
    let r_div = match read_multisynth(ms_number, read)? {
        Multisynth::Fractional(params) => {
            writeln!(out, "\tp1 = {}", params.p1)?;
            writeln!(out, "\tp2 = {}", params.p2)?;
            writeln!(out, "\tp3 = {}", params.p3)?;
            if params.p3 != 0 {
                writeln!(
                    out,
                    "\tOutput (800Mhz PLL): {:.10} Mhz",
                    ms_output_mhz(&params)?
                )?;
            }
            params.r_div
        }
        Multisynth::Integer { p1_int, r_div } => {
            writeln!(out, "\tp1_int = {p1_int}")?;
            if p1_int != 0 {
                writeln!(
                    out,
                    "\tOutput (800Mhz PLL): {:.10} Mhz",
                    f64::from(ms_int_output_mhz(p1_int, r_div)?)
                )?;
            }
            r_div
        }
    };
    writeln!(out, "\toutput divider = {}", output_divider(r_div)?)?;
    Ok(())
}

/// `dump_configuration` in `airspy_si5351c.c`: all eight multisynth
/// blocks, stopping at the first failure.
fn dump_configuration(
    mut read: impl FnMut(u8) -> Result<u8, Error>,
    out: &mut impl Write,
) -> Result<(), OperationError> {
    for ms_number in 0..MS_COUNT {
        let result = dump_multisynth_config(&mut read, ms_number, out);
        if let Err(OperationError::Device(err)) = &result {
            output::device_error(&mut *out, " airspy_si5351c_read()", err)?;
        }
        result?;
    }
    Ok(())
}

/// What `-c` does here, for `--help`. `dump_configuration` reads the
/// multisynth registers and writes none.
const CONFIG_HELP: &str =
    "print the clock generator's configuration (reads registers, writes none)";

fn command() -> clap::Command {
    reg_command(
        "airspy_si5351c",
        "Read and write the Airspy si5351c clock generator registers",
        CONFIG_HELP,
        true,
    )
}

fn main() -> std::process::ExitCode {
    let matches = match refusal::matches_or_answer(command(), usage) {
        Ok(matches) => matches,
        Err(status) => return status,
    };
    output::finish(run(
        &matches,
        airspy_tools::open_device,
        Device::si5351c_read,
        Device::si5351c_write,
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
        SI5351C_SPEC,
        matches,
        |out| open_from_matches(matches, open, out),
        |device, action, out| match action {
            RegAction::Read(register) => dump_register(out, register, read(device, register)),
            RegAction::Write(register, value) => {
                write_register(out, register, value, write(device, register, value))
            }
            RegAction::Config => dump_configuration(|register| read(device, register), out),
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
    use std::cell::RefCell;
    use std::process::ExitCode;

    // airspy_si5351c.c, dump_multisynth_config (lines 147 and 182–195).
    const LAST_FRACTIONAL: u8 = 5;
    const FIRST_INTEGER: u8 = 6;
    const LAST_INTEGER: u8 = 7;

    #[derive(Default)]
    struct Trace {
        configuration: Vec<u8>,
        reads: Vec<u8>,
        writes: Vec<(u8, u8)>,
        output: Vec<u8>,
    }

    fn run_configuration(failure_at: Option<usize>) -> (ExitCode, Trace) {
        let matches = command()
            .try_get_matches_from(["t", "-n", "5", "-c", "-r", "-w", "42"])
            .expect("parse");
        let trace = RefCell::new(Trace::default());
        let mut output = Vec::new();
        let code = run(
            &matches,
            |_| Ok(()),
            |(), register| {
                let mut trace = trace.borrow_mut();
                if register == 5 {
                    trace.reads.push(register);
                    return Ok(0xab);
                }
                trace.configuration.push(register);
                if Some(trace.configuration.len()) == failure_at {
                    Err(Error::NotFound)
                } else {
                    Ok(1)
                }
            },
            |(), register, value| {
                trace.borrow_mut().writes.push((register, value));
                Ok(())
            },
            &mut output,
        )
        .expect("output");
        (
            code,
            Trace {
                output,
                ..trace.into_inner()
            },
        )
    }

    #[test]
    fn a_rejected_number_is_named_before_usage_and_opens_nothing() {
        for (args, reason) in [
            (
                ["t", "-n", "300", "-r", "-c"],
                r#"error: -n "300" is not a register between 0 and 255"#,
            ),
            (
                ["t", "-n", "-1", "-r", "-c"],
                r#"error: -n "-1" is not a register between 0 and 255"#,
            ),
            (
                ["t", "-n", "5", "-w", "-1"],
                r#"error: -w "-1" is not a value between 0 and 255"#,
            ),
        ] {
            let matches = command().try_get_matches_from(args).expect("parse");
            let mut output = Vec::new();
            let code = run(
                &matches,
                |_| -> libairspy_rs::Result<()> { unreachable!("opened the radio") },
                |(), _| unreachable!("read a register"),
                |(), _, _| unreachable!("wrote a register"),
                &mut output,
            )
            .expect("output");
            assert_eq!(code, ExitCode::FAILURE);
            let text = String::from_utf8(output).expect("text");
            assert!(text.starts_with(&format!("{reason}\n\nUsage:\n")), "{text}");
        }
    }

    #[test]
    fn help_says_that_config_reads_and_prints() {
        let help = command().render_help().to_string();
        let config = "print the clock generator's configuration (reads registers, writes none)";
        assert!(help.contains(config), "{help}");
        // And that is what it does: 54 reads, and no write but the -w.
        let (code, trace) = run_configuration(None);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(trace.configuration, expected_registers());
        assert_eq!(trace.writes, [(5, 42)]);
    }

    #[test]
    fn ms5_through_ms7_match_the_c_register_trace_and_output() {
        // From dump_multisynth_config in airspy_si5351c.c. Set unused
        // bits in registers 84 and 92 and use different MS6/MS7 dividers.
        let mut registers = [0u8; 256];
        registers[82..=89].copy_from_slice(&[0, 3, 0xfc, 0x12, 0, 0, 0, 1]);
        registers[90..=92].copy_from_slice(&[40, 3, 0xaf]);
        let mut reads = Vec::new();
        let mut out = Vec::new();
        for number in [LAST_FRACTIONAL, FIRST_INTEGER, LAST_INTEGER] {
            dump_multisynth_config(
                &mut |register| {
                    reads.push(register);
                    Ok(registers[usize::from(register)])
                },
                number,
                &mut out,
            )
            .expect("configuration");
        }
        assert_eq!(
            reads,
            [82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 90, 91, 92]
        );
        assert_eq!(
            out,
            concat!(
                "MS5:\tp1 = 4608\n\tp2 = 1\n\tp3 = 3\n",
                "\tOutput (800Mhz PLL): 0.1562398281 Mhz\n\toutput divider = 128\n",
                "MS6:\tp1_int = 40\n",
                "\tOutput (800Mhz PLL): 0.1562500000 Mhz\n\toutput divider = 128\n",
                "MS7:\tp1_int = 3\n",
                "\tOutput (800Mhz PLL): 66.6666641235 Mhz\n\toutput divider = 4\n"
            )
            .as_bytes()
        );
    }

    #[test]
    fn zero_divisors_keep_the_parameters_and_skip_the_frequency() {
        let mut out = Vec::new();
        for number in [0, FIRST_INTEGER, LAST_INTEGER] {
            dump_multisynth_config(&mut |_| Ok(0), number, &mut out).expect("display parameters");
        }
        assert_eq!(
            out,
            concat!(
                "MS0:\tp1 = 0\n\tp2 = 0\n\tp3 = 0\n\toutput divider = 1\n",
                "MS6:\tp1_int = 0\n\toutput divider = 1\n",
                "MS7:\tp1_int = 0\n\toutput divider = 1\n"
            )
            .as_bytes()
        );
    }

    #[test]
    fn partial_output_errors_propagate_in_both_register_layouts() {
        for number in [LAST_FRACTIONAL, FIRST_INTEGER] {
            let mut expected = Vec::new();
            dump_multisynth_config(&mut |_| Ok(1), number, &mut expected).expect("complete output");
            for limit in 0..expected.len() {
                let mut bytes = vec![0; limit];
                let result =
                    dump_multisynth_config(&mut |_| Ok(1), number, &mut bytes.as_mut_slice());
                assert!(
                    matches!(result, Err(OperationError::Output(error)) if error.kind() == io::ErrorKind::WriteZero),
                    "MS{number} stopped at byte {limit}"
                );
                assert_eq!(bytes, expected[..limit]);
            }
        }
    }

    #[test]
    fn a_failed_prefix_flush_stops_before_the_first_register_read() {
        let (reader, writer) = io::pipe().expect("configuration pipe");
        drop(reader);
        let mut out = io::BufWriter::new(writer);
        let mut reads = Vec::new();
        let result = dump_configuration(
            |register| {
                reads.push(register);
                Ok(1)
            },
            &mut out,
        );
        assert!(
            matches!(result, Err(OperationError::Output(error)) if error.kind() == io::ErrorKind::BrokenPipe)
        );
        assert_eq!(reads, []);
    }

    // Independent trace from dump_multisynth_config in airspy_si5351c.c.
    // MS0–5 each read eight registers. MS6 and MS7 repeat the same three.
    fn expected_registers() -> Vec<u8> {
        const FRACTIONAL_REGISTERS: std::ops::Range<u8> = 42..90;
        const INTEGER_REGISTERS: [u8; 3] = [90, 91, 92];
        FRACTIONAL_REGISTERS
            .chain(INTEGER_REGISTERS)
            .chain(INTEGER_REGISTERS)
            .collect()
    }

    #[test]
    fn configuration_failure_reports_the_read_and_skips_later_operations() {
        // Use positions so both reads of the same MS6/MS7 registers
        // can fail independently. Exercise all 54 requests in C order.
        let expected = expected_registers();
        for count in 1..=expected.len() {
            let (code, trace) = run_configuration(Some(count));
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(trace.configuration, expected[..count]);
            let text = String::from_utf8(trace.output).expect("configuration");
            assert!(
                text.contains(
                    " airspy_si5351c_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n\nUsage:"
                )
            );
            assert_eq!(text.matches("failed").count(), 1);
            assert_eq!(trace.reads, []);
            assert_eq!(trace.writes, []);
        }
    }

    #[test]
    fn complete_configuration_preserves_the_register_for_later_reads_and_writes() {
        let (code, trace) = run_configuration(None);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(trace.configuration, expected_registers());
        assert_eq!(trace.reads, [5]);
        assert_eq!(trace.writes, [(5, 42)]);
        let text = String::from_utf8(trace.output).expect("configuration");
        assert!(!text.contains("failed"));
        assert!(text.ends_with("[  5] -> 0xab\n0x2a -> [  5]\n"), "{text}");
        assert_eq!(text.matches("output divider").count(), 8);
    }

    #[test]
    fn failed_write_confirmation_stops_the_next_read() {
        let matches = command()
            .try_get_matches_from(["t", "-n", "255", "-w", "10", "-r"])
            .expect("parse");
        let writes = RefCell::new(Vec::new());
        let mut bytes = [0; 4];
        let error = run(
            &matches,
            |_| Ok(()),
            |(), _| unreachable!("read after failed output"),
            |(), address, value| {
                writes.borrow_mut().push((address, value));
                Ok(())
            },
            &mut bytes.as_mut_slice(),
        )
        .expect_err("short output");
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(writes.into_inner(), [(255, 10)]);
        assert_eq!(&bytes, b"0x a");
    }
}
