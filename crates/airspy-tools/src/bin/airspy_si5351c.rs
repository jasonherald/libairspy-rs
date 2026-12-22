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
        let mut parameters = [0u8; 3];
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

    // MS6 and MS7 read the same three integer registers.
    fn configuration_registers() -> Vec<u8> {
        let integer = MS_INTEGER_REG_BASE..MS_INTEGER_REG_BASE + 3;
        (MS_FRACTIONAL_REG_BASE..MS_INTEGER_REG_BASE)
            .chain(integer.clone())
            .chain(integer)
            .collect()
    }

    #[test]
    fn configuration_failure_reports_the_read_and_skips_later_operations() {
        let matches = command()
            .try_get_matches_from(["t", "-n", "5", "-c", "-r", "-w", "42"])
            .expect("parse");
        // Fail in a fractional block and an integer block, then run to completion.
        let failures = [MS_FRACTIONAL_REG_BASE, MS_INTEGER_REG_BASE];
        for failure in failures.map(Some).into_iter().chain([None]) {
            let mut reads = Vec::new();
            let mut selected = Vec::new();
            let mut writes = Vec::new();
            let mut errors = Vec::new();
            let mut read = |register| {
                reads.push(register);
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
                    selected.push(register);
                    Ok(())
                },
                |(), register, value| {
                    writes.push((register, value));
                    Ok(())
                },
                |()| dump_configuration(&mut read, |line| errors.push(line)),
                usage,
            );
            if let Some(register) = failure {
                assert_eq!(code, ExitCode::FAILURE);
                assert_eq!(
                    reads,
                    (MS_FRACTIONAL_REG_BASE..=register).collect::<Vec<_>>()
                );
                assert_eq!(
                    errors,
                    [" airspy_si5351c_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)"]
                );
                assert_eq!(selected, []);
                assert_eq!(writes, []);
            } else {
                assert_eq!(code, ExitCode::SUCCESS);
                assert_eq!(reads, configuration_registers());
                assert_eq!(selected, [5]);
                assert_eq!(errors, Vec::<String>::new());
                assert_eq!(writes, [(5, 42)]);
            }
        }
    }
}
