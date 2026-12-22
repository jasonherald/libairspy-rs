//! Port of `airspy_gpio.c`: read and write GPIO pin levels (reads
//! also show the pin direction). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_levels, gpio_command,
    open_from_matches, ops_from_matches, replay_ops,
};
use libairspy_rs::commands::{GpioPin, GpioPort};
use libairspy_rs::{Device, Error};

/// The C tool's `usage()` (stdout, like every print in this tool).
fn usage() {
    println!("Usage:");
    println!(
        "\t-p, --port_no <p>: set port number<p>[{PORT_NUM_MIN},{PORT_NUM_MAX}] for subsequent read/write operations"
    );
    println!(
        "\t-n, --pin_no <n>: set pin number<n>[{PIN_NUM_MIN},{PIN_NUM_MAX}] for subsequent read/write operations"
    );
    println!(
        "\t-r, --read: read port number/pin number value and direction specified by last -n argument, or all port/pin"
    );
    println!("\t-w, --write <v>: write value specified by last -n argument with value<v>[0,1]");
    println!("\t[-s serial_number_64bits]: Open board with specified 64bits serial number.");
    println!("\nExamples:");
    println!("\t<command> -p 0 -n 12 -r # reads from port 0 pin number 12");
    println!("\t<command> -r          # reads all pins on all ports");
    println!("\t<command> -p 0 -n 10 -w 1 # writes port 0 pin number 10 with 1 decimal");
    println!("\nHardware Info AirSpy:");
    println!("LED1(out): -p 0 -n 12 (0=OFF, 1=ON)");
    println!("Enable R820T(out): -p 1 -n 7 (0=OFF, 1=ON)");
    println!("Enable BiasT(out): -p 1 -n 13 (0=OFF, 1=ON)");
}

/// `write_port_pin` in `airspy_gpio.c`.
fn write_port_pin(device: &Device, port: GpioPort, pin: GpioPin, value: u8) -> Result<(), Error> {
    match device.gpio_write(port, pin, value) {
        Ok(()) => {
            println!("0x{:02X} -> gpio[{}][{:2}]", value, port as u8, pin as u8);
            Ok(())
        }
        Err(err) => {
            println!(
                "airspy_gpio_write() failed: {} ({})",
                err.name(),
                err.code()
            );
            Err(err)
        }
    }
}

fn command() -> clap::Command {
    gpio_command("airspy_gpio", "Read and write Airspy GPIO pins")
}

fn main() -> std::process::ExitCode {
    airspy_tools::reset_sigpipe();
    let matches = command().get_matches();
    run(
        &matches,
        || open_from_matches(&matches),
        Device::gpio_read,
        Device::gpiodir_read,
        write_port_pin,
    )
}

fn run<D, Level, Direction, Write>(
    matches: &clap::ArgMatches,
    open: impl FnOnce() -> Option<D>,
    mut level: Level,
    mut direction: Direction,
    write: Write,
) -> std::process::ExitCode
where
    Level: FnMut(&D, GpioPort, GpioPin) -> Result<u8, Error>,
    Direction: FnMut(&D, GpioPort, GpioPin) -> Result<u8, Error>,
    Write: FnMut(&D, GpioPort, GpioPin, u8) -> Result<(), Error>,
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
                |line| println!("{line}"),
            )
        },
        write,
        |line| println!("{line}"),
    )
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
                || Some(()),
                |(), _, _| result.clone(),
                |(), _, _| Ok(1),
                |(), port, pin, value| {
                    writes.push((port, pin, value));
                    Ok(())
                },
            );
            assert_eq!(code, expected);
            if expected == ExitCode::SUCCESS {
                assert_eq!(writes, [(GpioPort::Port0, GpioPin::Pin1, 1)]);
            } else {
                assert_eq!(writes, []);
            }
        }
    }
}
