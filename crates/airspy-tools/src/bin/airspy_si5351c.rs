//! Port of `airspy_si5351c.c`: read, write, and dump the si5351c
//! clock generator's registers, plus the `-c` multisynth
//! configuration decode. Output goes to stdout with the C tool's
//! exact formats so the two are diffable.

use airspy_tools::gpio_cli::open_from_matches;
use airspy_tools::output::{self, OperationError};
use airspy_tools::reg_cli::{
    DIV_LUT, SI5351C_SPEC, ms_int_output_mhz, ms_output_mhz, ms_params, reg_command,
    run_reg_command,
};
use libairspy_rs::{Device, Error};
use std::io::{self, Write};

/// `reg_base = 42 + (ms_number * 8)` in `dump_multisynth_config`.
const MS_FRACTIONAL_REG_BASE: u8 = 42;
/// The MS6/MS7 register base (`reg_base = 90`).
const MS_INTEGER_REG_BASE: u8 = 90;
/// MS6 and MS7 each use the `i < 3` loop in `dump_multisynth_config`
/// in `airspy_si5351c.c`.
const MS_INTEGER_REG_COUNT: u8 = 3;

/// The C tool's `usage()` (note its leading blank line).
fn usage() -> io::Result<()> {
    let mut out = io::stdout().lock();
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
fn dump_register(device: &Device, register: u8) -> Result<(), OperationError> {
    let value = output::device_result(
        io::stdout(),
        "airspy_si5351c_read()",
        device.si5351c_read(register),
    )?;
    writeln!(io::stdout(), "[{register:3}] -> 0x{value:02x}")?;
    Ok(())
}

/// `write_register` in `airspy_si5351c.c` — note C's `%2x`
/// (space-padded, lowercase, no `0` fill).
fn write_register(device: &Device, register: u8, value: u8) -> Result<(), OperationError> {
    output::device_result(
        io::stdout(),
        "airspy_si5351c_write()",
        device.si5351c_write(register, value),
    )?;
    writeln!(io::stdout(), "0x{value:2x} -> [{register:3}]")?;
    Ok(())
}

fn fractional_multisynth(
    read: &mut impl FnMut(u8) -> Result<u8, Error>,
    ms_number: u8,
    out: &mut impl Write,
) -> Result<u32, OperationError> {
    let reg_base = MS_FRACTIONAL_REG_BASE + ms_number * 8;
    let mut parameters = [0u8; 8];
    for (i, slot) in parameters.iter_mut().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let register = reg_base + i as u8;
        *slot = read(register)?;
    }
    let params = ms_params(&parameters);
    writeln!(out, "\tp1 = {}", params.p1)?;
    writeln!(out, "\tp2 = {}", params.p2)?;
    writeln!(out, "\tp3 = {}", params.p3)?;
    if params.p3 != 0 {
        writeln!(
            out,
            "\tOutput (800Mhz PLL): {:.10} Mhz",
            ms_output_mhz(&params)
        )?;
    }

    Ok(params.r_div)
}

fn integer_multisynth(
    read: &mut impl FnMut(u8) -> Result<u8, Error>,
    ms_number: u8,
    out: &mut impl Write,
) -> Result<u32, OperationError> {
    // MS6 and 7 are integer only.
    let mut parameters = [0u8; MS_INTEGER_REG_COUNT as usize];
    for (i, slot) in parameters.iter_mut().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let register = MS_INTEGER_REG_BASE + i as u8;
        *slot = read(register)?;
    }
    let r_div = if ms_number == 6 {
        u32::from(parameters[2] & 0x7)
    } else {
        u32::from((parameters[2] & 0x70) >> 4)
    };
    let parms = if ms_number == 6 {
        parameters[0]
    } else {
        parameters[1]
    };
    writeln!(out, "\tp1_int = {parms}")?;
    if parms != 0 {
        writeln!(
            out,
            "\tOutput (800Mhz PLL): {:.10} Mhz",
            f64::from(ms_int_output_mhz(parms, r_div))
        )?;
    }

    Ok(r_div)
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
    let r_div = if ms_number < 6 {
        fractional_multisynth(read, ms_number, out)?
    } else {
        integer_multisynth(read, ms_number, out)?
    };
    writeln!(out, "\toutput divider = {}", DIV_LUT[r_div as usize])?;
    Ok(())
}

/// `dump_configuration` in `airspy_si5351c.c`: all eight multisynth
/// blocks, stopping at the first failure.
fn dump_configuration(
    mut read: impl FnMut(u8) -> Result<u8, Error>,
    out: &mut impl Write,
) -> Result<(), OperationError> {
    for ms_number in 0..8 {
        let result = dump_multisynth_config(&mut read, ms_number, out);
        if let Err(OperationError::Device(err)) = &result {
            output::device_error(&mut *out, " airspy_si5351c_read()", err)?;
        }
        result?;
    }
    Ok(())
}

fn command() -> clap::Command {
    reg_command(
        "airspy_si5351c",
        "Read and write the Airspy si5351c clock generator registers",
        true,
    )
}

fn main() -> std::process::ExitCode {
    let matches = command().get_matches();
    output::finish(run_reg_command(
        SI5351C_SPEC,
        &matches,
        || open_from_matches(&matches),
        dump_register,
        write_register,
        |device| dump_configuration(|register| device.si5351c_read(register), &mut io::stdout()),
        usage,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    #[derive(Default)]
    struct Trace {
        configuration: Vec<u8>,
        reads: Vec<u8>,
        writes: Vec<(u8, u8)>,
        output: Vec<u8>,
    }

    fn run_configuration(failure: Option<u8>) -> (ExitCode, Trace) {
        let matches = command()
            .try_get_matches_from(["t", "-n", "5", "-c", "-r", "-w", "42"])
            .expect("parse");
        let mut trace = Trace::default();
        let mut read = |register| {
            trace.configuration.push(register);
            if Some(register) == failure {
                Err(Error::NotFound)
            } else {
                Ok(1)
            }
        };
        let code = run_reg_command(
            SI5351C_SPEC,
            &matches,
            || Ok(Some(())),
            |(), register| {
                trace.reads.push(register);
                Ok(())
            },
            |(), register, value| {
                trace.writes.push((register, value));
                Ok(())
            },
            |()| dump_configuration(&mut read, &mut trace.output),
            usage,
        )
        .expect("output");
        (code, trace)
    }

    #[test]
    fn zero_divisors_keep_the_parameters_and_skip_the_frequency() {
        let mut out = Vec::new();
        for number in [0, 6, 7] {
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

    #[test]
    fn configuration_failure_reports_the_read_and_skips_later_operations() {
        for register in [MS_FRACTIONAL_REG_BASE, MS_INTEGER_REG_BASE] {
            let (code, trace) = run_configuration(Some(register));
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(
                trace.configuration,
                (MS_FRACTIONAL_REG_BASE..=register).collect::<Vec<_>>()
            );
            let text = String::from_utf8(trace.output).expect("configuration");
            assert!(text.ends_with(" airspy_si5351c_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n"));
            assert_eq!(text.matches("failed").count(), 1);
            assert_eq!(trace.reads, []);
            assert_eq!(trace.writes, []);
        }
    }

    #[test]
    fn complete_configuration_preserves_the_register_for_later_reads_and_writes() {
        // Independent trace from dump_multisynth_config in airspy_si5351c.c.
        // MS0–5 each read eight registers. MS6 and MS7 repeat the same three.
        const FRACTIONAL_REGISTERS: std::ops::Range<u8> = 42..90;
        const INTEGER_REGISTERS: [u8; 3] = [90, 91, 92];
        let (code, trace) = run_configuration(None);
        let expected = FRACTIONAL_REGISTERS
            .chain(INTEGER_REGISTERS)
            .chain(INTEGER_REGISTERS);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(trace.configuration, expected.collect::<Vec<_>>());
        assert_eq!(trace.reads, [5]);
        assert_eq!(trace.writes, [(5, 42)]);
        let text = String::from_utf8(trace.output).expect("configuration");
        assert!(!text.contains("failed"));
        assert_eq!(text.matches("output divider").count(), 8);
    }
}
