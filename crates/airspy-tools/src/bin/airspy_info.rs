//! Port of `airspy_info.c`: enumerate Airspy boards and print their
//! identity — board id, firmware version, part id, serial number, and
//! supported sample rates. Output format tracks the C tool so the two
//! can be diffed against the same hardware.

use std::io;
use std::process::ExitCode;

use airspy_tools::{output, parse_u64, refusal};
use clap::{CommandFactory, Parser};
use libairspy_rs::Device;

#[path = "airspy_info/discovery.rs"]
mod discovery;
#[path = "airspy_info/inventory.rs"]
mod inventory;

#[derive(Parser)]
#[command(
    name = "airspy_info",
    about = "Print information about attached Airspy boards"
)]
struct Args {
    /// Open board with specified 64bits serial number
    #[arg(short = 's', value_name = "serial_number_64bits", value_parser = parse_u64)]
    serial_number: Option<u64>,
}

fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => return refusal::answer(error, &mut Args::command()),
    };
    output::finish(inventory::run(
        args.serial_number,
        discovery::inventory_opener(Device::open_available, Device::open_serial),
        &mut io::stdout(),
        &mut io::stderr(),
    ))
}
