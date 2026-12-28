//! Port of `airspy_gpio.c`: read and write GPIO pin levels (reads
//! also show the pin direction). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioAction, GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_levels,
    gpio_command, open_from_matches, ops_from_matches, replay_ops,
};
use airspy_tools::output::{self, OperationError};
use airspy_tools::refusal;
use libairspy_rs::Device;
use libairspy_rs::commands::{GpioPin, GpioPort};
use std::io::{self, Write};

/// The C tool's `usage()` (stdout, like every print in this tool).
fn usage(out: &mut impl Write) -> io::Result<()> {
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
    out: &mut impl Write,
    result: libairspy_rs::Result<()>,
    port: GpioPort,
    pin: GpioPin,
    value: u8,
) -> Result<(), OperationError> {
    output::device_result(&mut *out, "airspy_gpio_write()", result)?;
    writeln!(
        out,
        "0x{:02X} -> gpio[{}][{:2}]",
        value, port as u8, pin as u8
    )?;
    Ok(())
}

fn command() -> clap::Command {
    gpio_command("airspy_gpio", "Read and write Airspy GPIO pins")
}

struct Levels<Level, Direction, Set> {
    level: Level,
    direction: Direction,
    write: Set,
}

fn main() -> std::process::ExitCode {
    let matches = match refusal::matches_or_answer(command(), usage) {
        Ok(matches) => matches,
        Err(status) => return status,
    };
    output::finish(run(
        &matches,
        airspy_tools::open_device,
        Levels {
            level: Device::gpio_read,
            direction: Device::gpiodir_read,
            write: Device::gpio_write,
        },
        &mut io::stdout(),
    ))
}

fn run<D, Level, Direction, Set>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
    mut pins: Levels<Level, Direction, Set>,
    out: &mut impl Write,
) -> io::Result<std::process::ExitCode>
where
    Level: FnMut(&D, GpioPort, GpioPin) -> libairspy_rs::Result<u8>,
    Direction: FnMut(&D, GpioPort, GpioPin) -> libairspy_rs::Result<u8>,
    Set: FnMut(&D, GpioPort, GpioPin, u8) -> libairspy_rs::Result<()>,
{
    replay_ops(
        &ops_from_matches(matches),
        GpioMode::Levels,
        |out| open_from_matches(matches, open, out),
        |device, action, out| match action {
            GpioAction::Read(scope) => dump_levels(
                scope,
                |port, pin| (pins.level)(device, port, pin),
                |port, pin| (pins.direction)(device, port, pin),
                |line| writeln!(out, "{line}"),
            ),
            GpioAction::Write(port, pin, value) => write_port_pin(
                out,
                (pins.write)(device, port, pin, value),
                port,
                pin,
                value,
            ),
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
            let mut out = Vec::new();
            let code = run(
                &matches,
                |_| Ok(()),
                Levels {
                    level: |(): &(), _, _| result.clone(),
                    direction: |(): &(), _, _| Ok(1),
                    write: |(): &(), port, pin, value| {
                        writes.push((port, pin, value));
                        Ok(())
                    },
                },
                &mut out,
            )
            .expect("output");
            assert_eq!(code, expected);
            if expected == ExitCode::SUCCESS {
                assert_eq!(out, b"gpio[0][ 1] -> 0x01 out(1)\n0x01 -> gpio[0][ 1]\n");
                assert_eq!(writes, [(GpioPort::Port0, GpioPin::Pin1, 1)]);
            } else {
                let text = String::from_utf8(out).expect("diagnostic");
                assert!(
                    text.starts_with(
                        "airspy_gpio_read() failed at port 0 pin 1: AIRSPY_ERROR_NOT_FOUND (-5)"
                    ),
                    "{text}"
                );
                assert!(text.contains("Usage:"), "{text}");
                assert_eq!(writes, []);
            }
        }
    }

    #[test]
    fn serial_selection_and_output_failure_stop_before_mutating_the_radio() {
        let matches = command()
            .try_get_matches_from([
                "t",
                "-s",
                "0x123456789abcdef0",
                "-p",
                "2",
                "-n",
                "4",
                "-w",
                "1",
            ])
            .expect("parse");
        let mut out = Vec::new();
        let status = run(
            &matches,
            |requested| {
                assert_eq!(requested, Some(0x1234_5678_9abc_def0));
                Err::<(), _>(Error::Busy)
            },
            Levels {
                level: |(): &(), _, _| unreachable!(),
                direction: |(): &(), _, _| unreachable!(),
                write: |(): &(), _, _, _| unreachable!(),
            },
            &mut out,
        )
        .expect("diagnostic");
        assert_eq!(status, ExitCode::FAILURE);
        assert!(out.starts_with(b"Board serial number to open: 0x123456789ABCDEF0\nairspy_open_sn() failed: AIRSPY_ERROR_BUSY (-6)\nUsage:"));

        let error = run(
            &matches,
            |_| -> libairspy_rs::Result<()> { unreachable!("open after failed serial output") },
            Levels {
                level: |(): &(), _, _| unreachable!(),
                direction: |(): &(), _, _| unreachable!(),
                write: |(): &(), _, _, _| unreachable!(),
            },
            &mut io::Cursor::new([]),
        )
        .expect_err("serial output");
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    }
}
