//! Port of `airspy_r820t.c`: read, write, and dump the R820T tuner
//! registers, plus the `-c` default-mode register configuration.
//! Output goes to stdout with the C tool's exact formats so the two
//! are diffable.

use airspy_tools::gpio_cli::open_from_matches;
use airspy_tools::output::{self, OperationError};
use airspy_tools::reg_cli::{R820T_SPEC, reg_command, run_reg_command};
use libairspy_rs::Device;
use std::io::{self, Write};

/// `CONF_R820T_START_REG` in `airspy_r820t.c`.
const CONF_R820T_START_REG: u8 = 5;

/// `conf_r820t` in `airspy_r820t.c` — the "default mode for test"
/// register values for registers 5 through 31.
const CONF_R820T: [u8; 27] = [
    0x12, 0x32, 0x75, // 05 to 07
    0xc0, 0x40, 0xd6, 0x6c, // 08 to 11
    0x40, 0x63, 0x75, 0x68, // 12 to 15
    0x6c, 0x83, 0x80, 0x00, // 16 to 19
    0x0f, 0x00, 0xc0, 0x30, // 20 to 23
    0x48, 0xcc, 0x60, 0x00, // 24 to 27
    0x54, 0xae, 0x4a, 0xc0, // 28 to 31
];

/// The C tool's `usage()`.
fn usage() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "Usage:")?;
    writeln!(
        out,
        "\t-n, --register <n>: set register <n>[0,{}] for subsequent read/write operations",
        R820T_SPEC.register_max
    )?;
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
fn dump_register(device: &Device, register: u8) -> Result<(), OperationError> {
    let value = output::device_result(
        io::stdout(),
        "airspy_r820t_read()",
        device.r820t_read(register),
    )?;
    writeln!(io::stdout(), "[{register:3}] -> 0x{value:02X}")?;
    Ok(())
}

/// `write_register` in `airspy_r820t.c` (zero-padded uppercase hex).
fn write_register(device: &Device, register: u8, value: u8) -> Result<(), OperationError> {
    output::device_result(
        io::stdout(),
        "airspy_r820t_write()",
        device.r820t_write(register, value),
    )?;
    writeln!(io::stdout(), "0x{value:02X} -> [{register:3}]")?;
    Ok(())
}

/// `configure_registers` in `airspy_r820t.c`: write the default
/// table to registers 5..=31, printing each, stopping on failure.
fn configure_registers(device: &Device) -> Result<(), OperationError> {
    for (i, value) in CONF_R820T.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let register = CONF_R820T_START_REG + i as u8;
        write_register(device, register, *value)?;
    }
    Ok(())
}

fn command() -> clap::Command {
    reg_command(
        "airspy_r820t",
        "Read and write the Airspy R820T tuner registers",
        false,
    )
}

fn main() -> std::process::ExitCode {
    let matches = command().get_matches();
    output::finish(run_reg_command(
        R820T_SPEC,
        &matches,
        || open_from_matches(&matches),
        dump_register,
        write_register,
        configure_registers,
        usage,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    #[test]
    fn register_dump_failure_stops_before_configuration() {
        let matches = command()
            .try_get_matches_from(["t", "-r", "-n", "5", "-w", "42", "-c"])
            .expect("parse");
        for failure in [Some(5), None] {
            let mut reads = Vec::new();
            let mut writes = Vec::new();
            let mut configured = false;
            let code = run_reg_command(
                R820T_SPEC,
                &matches,
                || Ok(Some(())),
                |(), register| {
                    reads.push(register);
                    if Some(register) == failure {
                        Err(libairspy_rs::Error::NotFound.into())
                    } else {
                        Ok(())
                    }
                },
                |(), register, value| {
                    writes.push((register, value));
                    Ok(())
                },
                |()| {
                    configured = true;
                    Ok(())
                },
                usage,
            )
            .expect("output");
            if let Some(register) = failure {
                assert_eq!(code, ExitCode::FAILURE);
                assert_eq!(reads, (0..=register).collect::<Vec<_>>());
                assert_eq!(writes, []);
                assert!(!configured);
            } else {
                assert_eq!(code, ExitCode::SUCCESS);
                assert_eq!(reads, (0..=R820T_SPEC.register_max).collect::<Vec<_>>());
                assert_eq!(writes, [(5, 42)]);
                assert!(configured);
            }
        }
    }
}
