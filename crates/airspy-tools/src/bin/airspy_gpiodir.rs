//! Port of `airspy_gpiodir.c`: read and write GPIO pin directions
//! (0 = input, 1 = output). Successful rows keep the C
//! tool's format. Read failures include the port and pin.

use airspy_tools::gpio_cli::{
    GpioMode, PIN_NUM_MAX, PIN_NUM_MIN, PORT_NUM_MAX, PORT_NUM_MIN, dump_directions, gpio_command,
    open_from_matches, ops_from_matches, replay_ops,
};
use libairspy_rs::commands::{GpioPin, GpioPort};
use libairspy_rs::{Device, Error};

/// The C tool's `usage()`, including its reconfiguration warning.
fn usage() {
    println!(
        "WARNING this tool reconfigure GPIO Direction IN/OUT and can destroy GPIO/MCU in case of mistake"
    );
    println!("Usage:");
    println!(
        "\t-p, --port_no <p>: set port number<p>[{PORT_NUM_MIN},{PORT_NUM_MAX}] for subsequent read/write operations"
    );
    println!(
        "\t-n, --pin_no <n>: set pin number<n>[{PIN_NUM_MIN},{PIN_NUM_MAX}] for subsequent read/write operations"
    );
    println!(
        "\t-r, --read: read port number/pin number direction specified by last -n argument, or all port/pin"
    );
    println!(
        "\t-w, --write <v>: write value port direction specified by last -n argument with value<v>[0,1](0=IN,1=OUT)"
    );
    println!("\t[-s serial_number_64bits]: Open board with specified 64bits serial number.");
    println!("\nExamples:");
    println!("\t<command> -p 0 -n 12 -r # reads gpio direction from port 0 pin number 12");
    println!("\t<command> -r          # reads gpio direction on all pins and all ports");
    println!(
        "\t<command> -p 0 -n 10 -w 1 # writes gpio direction port 0 pin number 10 with 1(output) decimal"
    );
}

/// `write_port_pin` in `airspy_gpiodir.c`.
fn write_port_pin(device: &Device, port: GpioPort, pin: GpioPin, value: u8) -> Result<(), Error> {
    match device.gpiodir_write(port, pin, value) {
        Ok(()) => {
            println!(
                "0x{:02X} -> gpiodir[{}][{:2}]",
                value, port as u8, pin as u8
            );
            Ok(())
        }
        Err(err) => {
            println!(
                "airspy_gpiodir_write() failed: {} ({})",
                err.name(),
                err.code()
            );
            Err(err)
        }
    }
}

fn main() -> std::process::ExitCode {
    airspy_tools::reset_sigpipe();
    let matches = gpio_command(
        "airspy_gpiodir",
        "Read and write Airspy GPIO pin directions",
    )
    .arg(
        clap::Arg::new("force")
            .long("force")
            .action(clap::ArgAction::SetTrue)
            .help("confirm direction writes (-w) — they can damage the GPIO/MCU"),
    )
    .get_matches();

    replay_ops(
        &ops_from_matches(&matches),
        GpioMode::Directions {
            force: matches.get_flag("force"),
        },
        || open_from_matches(&matches),
        |device, scope| {
            dump_directions(
                scope,
                |port, pin| device.gpiodir_read(port, pin),
                |line| println!("{line}"),
            )
        },
        write_port_pin,
        |line| println!("{line}"),
    )
    .finish(usage)
}
