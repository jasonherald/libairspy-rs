//! Port of `airspy_gpio.c`: read and write GPIO pin levels (reads
//! also show the pin direction). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_levels, gpio_command,
    open_from_matches, ops_from_matches, replay_ops,
};
use airspy_tools::output::{self, OperationError};
use libairspy_rs::commands::{GpioPin, GpioPort};
use libairspy_rs::{Device, Error};
use std::io::{self, Write};

/// The C tool's `usage()` (stdout, like every print in this tool).
fn usage() -> io::Result<()> {
    let mut out = io::stdout().lock();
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
        "\t-r, --read: read port number/pin number value and direction specified by last -n argument, or all port/pin"
    )?;
    writeln!(
        out,
        "\t-w, --write <v>: write value specified by last -n argument with value<v>[0,1]"
    )?;
    writeln!(
        out,
        "\t[-s serial_number_64bits]: Open board with specified 64bits serial number."
    )?;
    writeln!(out, "\nExamples:")?;
    writeln!(
        out,
        "\t<command> -p 0 -n 12 -r # reads from port 0 pin number 12"
    )?;
    writeln!(out, "\t<command> -r          # reads all pins on all ports")?;
    writeln!(
        out,
        "\t<command> -p 0 -n 10 -w 1 # writes port 0 pin number 10 with 1 decimal"
    )?;
    writeln!(out, "\nHardware Info AirSpy:")?;
    writeln!(out, "LED1(out): -p 0 -n 12 (0=OFF, 1=ON)")?;
    writeln!(out, "Enable R820T(out): -p 1 -n 7 (0=OFF, 1=ON)")?;
    writeln!(out, "Enable BiasT(out): -p 1 -n 13 (0=OFF, 1=ON)")?;
    Ok(())
}

/// `write_port_pin` in `airspy_gpio.c`.
fn write_port_pin(
    device: &Device,
    port: GpioPort,
    pin: GpioPin,
    value: u8,
) -> Result<(), OperationError> {
    output::device_result(
        io::stdout(),
        "airspy_gpio_write()",
        device.gpio_write(port, pin, value),
    )?;
    writeln!(
        io::stdout(),
        "0x{:02X} -> gpio[{}][{:2}]",
        value,
        port as u8,
        pin as u8
    )?;
    Ok(())
}

fn command() -> clap::Command {
    gpio_command("airspy_gpio", "Read and write Airspy GPIO pins")
}

fn main() -> std::process::ExitCode {
    let matches = command().get_matches();
    output::finish(run(
        &matches,
        || open_from_matches(&matches),
        Device::gpio_read,
        Device::gpiodir_read,
        write_port_pin,
    ))
}

fn run<D, Level, Direction, Write>(
    matches: &clap::ArgMatches,
    open: impl FnOnce() -> io::Result<Option<D>>,
    mut level: Level,
    mut direction: Direction,
    write: Write,
) -> io::Result<std::process::ExitCode>
where
    Level: FnMut(&D, GpioPort, GpioPin) -> Result<u8, Error>,
    Direction: FnMut(&D, GpioPort, GpioPin) -> Result<u8, Error>,
    Write: FnMut(&D, GpioPort, GpioPin, u8) -> Result<(), OperationError>,
{
    replay_ops(
        &ops_from_matches(matches),
        GpioMode::Levels,
        open,
        |device, scope| {
            dump_levels(
                scope,
                |port, pin| level(device, port, pin),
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
    fn failed_level_read_skips_following_write() {
        let matches = command()
            .try_get_matches_from(["t", "-p", "0", "-n", "1", "-r", "-w", "1"])
            .expect("parse");
        for (result, expected) in [
            (Ok(1), ExitCode::SUCCESS),
            (Err(Error::NotFound), ExitCode::FAILURE),
        ] {
            let mut writes = Vec::new();
            let code = run(
                &matches,
                || Ok(Some(())),
                |(), _, _| result.clone(),
                |(), _, _| Ok(1),
                |(), port, pin, value| {
                    writes.push((port, pin, value));
                    Ok(())
                },
            )
            .expect("output");
            assert_eq!(code, expected);
            if expected == ExitCode::SUCCESS {
                assert_eq!(writes, [(GpioPort::Port0, GpioPin::Pin1, 1)]);
            } else {
                assert_eq!(writes, []);
            }
        }
    }
}
