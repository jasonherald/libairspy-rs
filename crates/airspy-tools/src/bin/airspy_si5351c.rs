//! Port of `airspy_si5351c.c`: read, write, and dump the si5351c
//! clock generator's registers, plus the `-c` multisynth
//! configuration decode. Output goes to stdout with the C tool's
//! exact formats so the two are diffable.

use airspy_tools::gpio_cli::open_from_matches;
use airspy_tools::reg_cli::{
    DIV_LUT, SI5351C_SPEC, ms_int_output_mhz, ms_output_mhz, ms_params, reg_command,
    run_reg_command,
};
use libairspy_rs::{Device, Error};

/// `reg_base = 42 + (ms_number * 8)` in `dump_multisynth_config`.
const MS_FRACTIONAL_REG_BASE: u8 = 42;
/// The MS6/MS7 register base (`reg_base = 90`).
const MS_INTEGER_REG_BASE: u8 = 90;
/// MS6 and MS7 each use the `i < 3` loop in `dump_multisynth_config`
/// in `airspy_si5351c.c`.
const MS_INTEGER_REG_COUNT: u8 = 3;

/// The C tool's `usage()` (note its leading blank line).
fn usage() {
    println!("\nUsage:");
    println!("\t-c, --config: print textual configuration information");
    println!("\t-n, --register <n>: set register number for subsequent read/write operations");
    println!("\t-r, --read: read register specified by last -n argument, or all registers");
    println!("\t-w, --write <v>: write register specified by last -n argument with value <v>");
    println!("\t[-s serial_number_64bits]: Open board with specified 64bits serial number.");
    println!("\nExamples:");
    println!("\t<command> -n 12 -r    # reads from register 12");
    println!("\t<command> -r          # reads all registers");
    println!("\t<command> -n 10 -w 22 # writes register 10 with 22 decimal");
}

/// `dump_register` in `airspy_si5351c.c` (lowercase hex).
fn dump_register(device: &Device, register: u8) -> Result<(), Error> {
    match device.si5351c_read(register) {
        Ok(value) => {
            println!("[{register:3}] -> 0x{value:02x}");
            Ok(())
        }
        Err(err) => {
            println!(
                "airspy_si5351c_read() failed: {} ({})",
                err.name(),
                err.code()
            );
            Err(err)
        }
    }
}

/// `write_register` in `airspy_si5351c.c` — note C's `%2x`
/// (space-padded, lowercase, no `0` fill).
fn write_register(device: &Device, register: u8, value: u8) -> Result<(), Error> {
    match device.si5351c_write(register, value) {
        Ok(()) => {
            println!("0x{value:2x} -> [{register:3}]");
            Ok(())
        }
        Err(err) => {
            println!(
                "airspy_si5351c_write() failed: {} ({})",
                err.name(),
                err.code()
            );
            Err(err)
        }
    }
}

/// `dump_multisynth_config` in `airspy_si5351c.c`. The caller finishes
/// the pending `MS%d:` line if a register read fails.
fn dump_multisynth_config(
    read: &mut impl FnMut(u8) -> Result<u8, Error>,
    ms_number: u8,
) -> Result<(), Error> {
    print!("MS{ms_number}:");
    let r_div;
    if ms_number < 6 {
        let reg_base = MS_FRACTIONAL_REG_BASE + ms_number * 8;
        let mut parameters = [0u8; 8];
        for (i, slot) in parameters.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let register = reg_base + i as u8;
            *slot = read(register)?;
        }
        let params = ms_params(&parameters);
        r_div = params.r_div;
        println!("\tp1 = {}", params.p1);
        println!("\tp2 = {}", params.p2);
        println!("\tp3 = {}", params.p3);
        if params.p3 != 0 {
            println!("\tOutput (800Mhz PLL): {:.10} Mhz", ms_output_mhz(&params));
        }
    } else {
        // MS6 and 7 are integer only.
        let mut parameters = [0u8; MS_INTEGER_REG_COUNT as usize];
        for (i, slot) in parameters.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let register = MS_INTEGER_REG_BASE + i as u8;
            *slot = read(register)?;
        }
        r_div = if ms_number == 6 {
            u32::from(parameters[2] & 0x7)
        } else {
            u32::from((parameters[2] & 0x70) >> 4)
        };
        let parms = if ms_number == 6 {
            parameters[0]
        } else {
            parameters[1]
        };
        println!("\tp1_int = {parms}");
        if parms != 0 {
            println!(
                "\tOutput (800Mhz PLL): {:.10} Mhz",
                f64::from(ms_int_output_mhz(parms, r_div))
            );
        }
    }
    println!("\toutput divider = {}", DIV_LUT[r_div as usize]);
    Ok(())
}

/// `dump_configuration` in `airspy_si5351c.c`: all eight multisynth
/// blocks, stopping at the first failure.
fn dump_configuration(
    mut read: impl FnMut(u8) -> Result<u8, Error>,
    mut report: impl FnMut(String),
) -> Result<(), Error> {
    for ms_number in 0..8 {
        dump_multisynth_config(&mut read, ms_number).inspect_err(|err| {
            report(format!(
                " airspy_si5351c_read() failed: {} ({})",
                err.name(),
                err.code()
            ));
        })?;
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
    airspy_tools::reset_sigpipe();
    let matches = command().get_matches();
    run_reg_command(
        SI5351C_SPEC,
        &matches,
        || open_from_matches(&matches),
        dump_register,
        write_register,
        |device| {
            dump_configuration(
                |register| device.si5351c_read(register),
                |line| println!("{line}"),
            )
        },
        usage,
    )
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
        errors: Vec<String>,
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
            || Some(()),
            |(), register| {
                trace.reads.push(register);
                Ok(())
            },
            |(), register, value| {
                trace.writes.push((register, value));
                Ok(())
            },
            |()| dump_configuration(&mut read, |line| trace.errors.push(line)),
            usage,
        );
        (code, trace)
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
            assert_eq!(
                trace.errors,
                [" airspy_si5351c_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)"]
            );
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
        assert_eq!(trace.errors, Vec::<String>::new());
    }
}
