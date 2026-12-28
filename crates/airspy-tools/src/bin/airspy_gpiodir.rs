//! Port of `airspy_gpiodir.c`: read and write GPIO pin directions
//! (0 = input, 1 = output). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioAction, GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_directions,
    gpio_command, open_from_matches, ops_from_matches, replay_ops,
};
use airspy_tools::output::{self, OperationError};
use airspy_tools::refusal;
use libairspy_rs::Device;
use libairspy_rs::commands::{GpioPin, GpioPort};
use std::io::{self, Write};

/// The C tool's `usage()`, including its reconfiguration warning.
fn usage(out: &mut impl Write) -> io::Result<()> {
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
    out: &mut impl Write,
    result: libairspy_rs::Result<()>,
    port: GpioPort,
    pin: GpioPin,
    value: u8,
) -> Result<(), OperationError> {
    output::device_result(&mut *out, "airspy_gpiodir_write()", result)?;
    writeln!(
        out,
        "0x{:02X} -> gpiodir[{}][{:2}]",
        value, port as u8, pin as u8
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

struct Directions<Direction, Set> {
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
        Directions {
            direction: Device::gpiodir_read,
            write: Device::gpiodir_write,
        },
        &mut io::stdout(),
    ))
}

fn run<D, Direction, Set>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
    mut pins: Directions<Direction, Set>,
    out: &mut impl Write,
) -> io::Result<std::process::ExitCode>
where
    Direction: FnMut(&D, GpioPort, GpioPin) -> libairspy_rs::Result<u8>,
    Set: FnMut(&D, GpioPort, GpioPin, u8) -> libairspy_rs::Result<()>,
{
    replay_ops(
        &ops_from_matches(matches),
        GpioMode::Directions {
            force: matches.get_flag("force"),
        },
        |out| open_from_matches(matches, open, out),
        |device, action, out| match action {
            GpioAction::Read(scope) => dump_directions(
                scope,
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
    fn confirmed_direction_write_failure_skips_following_read() {
        let matches = command()
            .try_get_matches_from(["t", "--force", "-p", "0", "-n", "1", "-w", "1", "-r"])
            .expect("parse");
        for (result, expected) in [
            (Ok(()), ExitCode::SUCCESS),
            (Err(Error::NotFound), ExitCode::FAILURE),
        ] {
            let mut reads = Vec::new();
            let mut out = Vec::new();
            let code = run(
                &matches,
                |_| Ok(()),
                Directions {
                    direction: |(): &(), port, pin| {
                        reads.push((port, pin));
                        Ok(1)
                    },
                    write: |(): &(), _, _, _| result.clone(),
                },
                &mut out,
            )
            .expect("output");
            assert_eq!(code, expected);
            if expected == ExitCode::SUCCESS {
                assert_eq!(out, b"0x01 -> gpiodir[0][ 1]\ngpiodir[0][ 1] -> out(1)\n");
                assert_eq!(reads, [(GpioPort::Port0, GpioPin::Pin1)]);
            } else {
                let text = String::from_utf8(out).expect("diagnostic");
                assert!(
                    text.starts_with("airspy_gpiodir_write() failed: AIRSPY_ERROR_NOT_FOUND (-5)"),
                    "{text}"
                );
                assert!(text.contains("Usage:"), "{text}");
                assert_eq!(reads, []);
            }
        }
    }

    #[test]
    fn missing_confirmation_rejects_even_a_valid_target_before_open() {
        let matches = command()
            .try_get_matches_from(["t", "-p", "0", "-n", "1", "-r", "-w", "1"])
            .expect("parse");
        let mut out = Vec::new();
        let status = run(
            &matches,
            |_| -> libairspy_rs::Result<()> { unreachable!("unconfirmed write opened a device") },
            Directions {
                direction: |(): &(), _, _| unreachable!(),
                write: |(): &(), _, _, _| unreachable!(),
            },
            &mut out,
        )
        .expect("diagnostic");
        assert_eq!(status, ExitCode::FAILURE);
        let text = String::from_utf8(out).expect("warning");
        assert!(text.starts_with("error: -w reconfigures GPIO direction"));
        assert!(text.contains("--force"));
    }
}
