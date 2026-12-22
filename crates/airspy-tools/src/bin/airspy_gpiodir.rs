//! Port of `airspy_gpiodir.c`: read and write GPIO pin directions
//! (0 = input, 1 = output). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_directions, gpio_command,
    open_from_matches, ops_from_matches, replay_ops,
};
use airspy_tools::output::{self, OperationError};
use libairspy_rs::commands::{GpioPin, GpioPort};
use libairspy_rs::{Device, Error};
use std::io::{self, Write};

/// The C tool's `usage()`, including its reconfiguration warning.
fn usage() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "WARNING this tool reconfigure GPIO Direction IN/OUT and can destroy GPIO/MCU in case of mistake"
    )?;
    writeln!(out, "Usage:")?;
    writeln!(
        out,
        "\t-p, --port_no <p>: set port number<p>[{PORT_NUM_MIN},{PORT_NUM_MAX}] for subsequent read/write operations"
    )?;
    writeln!(
        out,
        "\t-n, --pin_no <n>: set pin number<n>[{PIN_NUM_MIN},{PIN_NUM_MAX}] for subsequent read/write operations"
    )?;
    writeln!(
        out,
        "\t-r, --read: read port number/pin number direction specified by last -n argument, or all port/pin"
    )?;
    writeln!(
        out,
        "\t-w, --write <v>: write value port direction specified by last -n argument with value<v>[0,1](0=IN,1=OUT)"
    )?;
    writeln!(
        out,
        "\t[-s serial_number_64bits]: Open board with specified 64bits serial number."
    )?;
    writeln!(out, "\nExamples:")?;
    writeln!(
        out,
        "\t<command> -p 0 -n 12 -r # reads gpio direction from port 0 pin number 12"
    )?;
    writeln!(
        out,
        "\t<command> -r          # reads gpio direction on all pins and all ports"
    )?;
    writeln!(
        out,
        "\t<command> -p 0 -n 10 -w 1 # writes gpio direction port 0 pin number 10 with 1(output) decimal"
    )?;
    Ok(())
}

/// `write_port_pin` in `airspy_gpiodir.c`.
fn write_port_pin(
    device: &Device,
    port: GpioPort,
    pin: GpioPin,
    value: u8,
) -> Result<(), OperationError> {
    output::device_result(
        io::stdout(),
        "airspy_gpiodir_write()",
        device.gpiodir_write(port, pin, value),
    )?;
    writeln!(
        io::stdout(),
        "0x{:02X} -> gpiodir[{}][{:2}]",
        value,
        port as u8,
        pin as u8
    )?;
    Ok(())
}

fn command() -> clap::Command {
    gpio_command(
        "airspy_gpiodir",
        "Read and write Airspy GPIO pin directions",
    )
    .arg(
        clap::Arg::new("force")
            .long("force")
            .action(clap::ArgAction::SetTrue)
            .help("confirm direction writes (-w) — they can damage the GPIO/MCU"),
    )
}

fn main() -> std::process::ExitCode {
    let matches = command().get_matches();
    output::finish(run(
        &matches,
        || open_from_matches(&matches),
        Device::gpiodir_read,
        write_port_pin,
    ))
}

fn run<D>(
    matches: &clap::ArgMatches,
    open: impl FnOnce() -> io::Result<Option<D>>,
    mut direction: impl FnMut(&D, GpioPort, GpioPin) -> Result<u8, Error>,
    write: impl FnMut(&D, GpioPort, GpioPin, u8) -> Result<(), OperationError>,
) -> io::Result<std::process::ExitCode> {
    replay_ops(
        &ops_from_matches(matches),
        GpioMode::Directions {
            force: matches.get_flag("force"),
        },
        open,
        |device, scope| {
            dump_directions(
                scope,
                |port, pin| direction(device, port, pin),
                |line| writeln!(io::stdout(), "{line}"),
            )
        },
        write,
        |line| writeln!(io::stdout(), "{line}"),
    )?
    .finish(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    #[test]
    fn confirmed_direction_write_failure_skips_following_read() {
        let matches = command()
            .try_get_matches_from(["t", "--force", "-p", "0", "-n", "1", "-w", "1", "-r"])
            .expect("parse");
        for (result, expected) in [
            (Ok(()), ExitCode::SUCCESS),
            (Err(Error::NotFound), ExitCode::FAILURE),
        ] {
            let mut reads = Vec::new();
            let code = run(
                &matches,
                || Ok(Some(())),
                |(), port, pin| {
                    reads.push((port, pin));
                    Ok(1)
                },
                |(), _, _, _| result.clone().map_err(OperationError::Device),
            )
            .expect("output");
            assert_eq!(code, expected);
            if expected == ExitCode::SUCCESS {
                assert_eq!(reads, [(GpioPort::Port0, GpioPin::Pin1)]);
            } else {
                assert_eq!(reads, []);
            }
        }
    }
}
