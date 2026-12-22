//! Port of `airspy_info.c`: enumerate Airspy boards and print their
//! identity — board id, firmware version, part id, serial number, and
//! supported sample rates. Output format tracks the C tool so the two
//! can be diffed against the same hardware.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::output::{self, OperationError};
use airspy_tools::parse_u64;
use clap::Parser;
use libairspy_rs::commands::BoardId;
use libairspy_rs::{Device, lib_version};

/// `AIRSPY_MAX_DEVICE` in `airspy_info.c`.
const MAX_DEVICES: usize = 32;

/// The `0.000001f` Hz→MSPS factor in `airspy_info.c`'s sample-rate
/// printout, kept in f32 to match the C tool's float arithmetic.
const HZ_TO_MSPS: f32 = 0.000_001;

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

fn samplerate_heading(inferred: bool) -> &'static str {
    if inferred {
        "Supported sample rates (inferred from AirSpy NOS v1.0.0-rc3):"
    } else {
        "Supported sample rates:"
    }
}

// A failed probe on one board must not hide the identities and rates
// of other boards. A later successful probe cannot clear this status.
fn inventory_rates(
    board: usize,
    rates: libairspy_rs::Result<Vec<u32>>,
    status: &mut ExitCode,
) -> io::Result<Option<Vec<u32>>> {
    Ok(match rates {
        Ok(rates) => Some(rates),
        Err(err) => {
            writeln!(
                io::stderr(),
                "Sample rates unavailable on board {board}: {err}"
            )?;
            *status = ExitCode::FAILURE;
            None
        }
    })
}

fn open_devices(serial_number: Option<u64>) -> io::Result<Vec<Device>> {
    // Open every reachable board (each successful open claims its
    // interface, so repeated opens walk the device list like C's loop).
    let mut devices = Vec::new();
    while devices.len() < MAX_DEVICES {
        let result = match serial_number {
            Some(serial) => Device::open_serial(serial),
            None => Device::open(),
        };
        match result {
            Ok(device) => devices.push(device),
            Err(err) => {
                if devices.is_empty() {
                    output::device_error(io::stderr(), "airspy_open() board 1", &err)?;
                }
                break;
            }
        }
    }
    Ok(devices)
}

fn print_identity(device: &Device, out: &mut impl Write) -> Result<(), OperationError> {
    let board_id =
        output::device_result(io::stderr(), "airspy_board_id_read()", device.board_id())?;
    let name = BoardId::from_u8(board_id).map_or("Unknown Board ID", BoardId::name);
    writeln!(out, "Board ID Number: {board_id} ({name})")?;

    let version = output::device_result(
        io::stderr(),
        "airspy_version_string_read()",
        device.version_string(),
    )?;
    writeln!(out, "Firmware Version: {version}")?;

    let ids = output::device_result(
        io::stderr(),
        "airspy_board_partid_serialno_read()",
        device.partid_serialno(),
    )?;
    writeln!(
        out,
        "Part ID Number: 0x{:08X} 0x{:08X}",
        ids.part_id[0], ids.part_id[1]
    )?;
    writeln!(
        out,
        "Serial Number: 0x{:08X}{:08X}",
        ids.serial_no[2], ids.serial_no[3]
    )?;
    Ok(())
}

fn describe(
    device: &Device,
    board: usize,
    status: &mut ExitCode,
    out: &mut impl Write,
) -> Result<(), OperationError> {
    let rates = inventory_rates(board, device.try_samplerates(), status)?;
    print_identity(device, out)?;
    if let Some(rates) = rates {
        writeln!(out, "{}", samplerate_heading(device.samplerates_inferred()))?;
        for rate in rates {
            // C: "\t%f MSPS".
            #[allow(clippy::cast_precision_loss)]
            let msps = rate as f32 * HZ_TO_MSPS;
            writeln!(out, "\t{msps:.6} MSPS")?;
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    output::finish(run(&Args::parse()))
}

fn run(args: &Args) -> io::Result<ExitCode> {
    if let Some(serial) = args.serial_number {
        // C: "Board serial number to open: 0x%08X%08X"
        writeln!(
            io::stdout(),
            "Board serial number to open: 0x{:08X}{:08X}",
            (serial >> 32) as u32,
            (serial & 0xFFFF_FFFF) as u32
        )?;
    }

    let v = lib_version();
    writeln!(
        io::stdout(),
        "airspy_lib_version: {}.{}.{}",
        v.major,
        v.minor,
        v.revision
    )?;

    let devices = open_devices(args.serial_number)?;
    inventory(devices, &mut io::stdout(), describe)
}

fn inventory<D, W: Write>(
    devices: Vec<D>,
    out: &mut W,
    mut describe_board: impl FnMut(&D, usize, &mut ExitCode, &mut W) -> Result<(), OperationError>,
) -> io::Result<ExitCode> {
    // Each iteration drops its device. An early return also drops every
    // board still owned by the iterator before main handles SIGPIPE.
    let mut status = ExitCode::SUCCESS;
    for (i, device) in devices.into_iter().enumerate() {
        let board_num = i + 1;
        writeln!(out, "\nFound AirSpy board {board_num}")?;
        match describe_board(&device, board_num, &mut status, out) {
            Ok(()) => writeln!(out, "Close board {board_num}")?,
            Err(OperationError::Device(_)) => {}
            Err(OperationError::Output(error)) => return Err(error),
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::{ExitCode, inventory_rates, samplerate_heading};
    use libairspy_rs::Error;

    fn interrupt_inventory() -> std::io::Result<ExitCode> {
        use std::{io, rc::Rc};
        let handles = Rc::new(());
        let boards = vec![handles.clone(), handles.clone()];
        let (reader, mut writer) = io::pipe().expect("inventory pipe");
        let mut reader = Some(reader);
        let mut visited = Vec::new();
        let result = super::inventory(boards, &mut writer, |_, board, _, _| {
            visited.push(board);
            drop(reader.take());
            Ok(())
        });
        assert_eq!(visited, [1]);
        assert_eq!(Rc::strong_count(&handles), 1);
        result
    }

    #[test]
    fn broken_inventory_drops_current_and_unvisited_boards() {
        assert_eq!(
            interrupt_inventory().expect_err("close line").kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inventory_cleanup_precedes_sigpipe_even_when_blocked() {
        use nix::sys::signal::{SigSet, Signal};
        use std::os::unix::process::ExitStatusExt;
        use std::process::Command;

        const CASE: &str = "AIRSPY_TEST_INVENTORY_PIPE";
        // Bash's exit-status convention (128 + signal) with Linux SIGPIPE (13).
        const EXPECTED_SIGPIPE_STATUS: u8 = 141;

        if let Ok(mode) = std::env::var(CASE) {
            let mask = SigSet::thread_get_mask().expect("child signal mask");
            assert_eq!(mask.contains(Signal::SIGPIPE), mode == "blocked");
            let result = interrupt_inventory();
            eprintln!("both boards released");
            let status = super::output::finish(result);
            assert_eq!(mode, "blocked");
            assert_eq!(status, ExitCode::from(EXPECTED_SIGPIPE_STATUS));
            return;
        }

        for mode in ["default", "blocked"] {
            // The child inherits its spawning thread's mask. Use a fresh
            // thread so the runner and all its other tests are unaffected.
            let child = std::thread::spawn(move || {
                let mut mask = SigSet::empty();
                mask.add(Signal::SIGPIPE);
                if mode == "blocked" {
                    mask.thread_block().expect("block SIGPIPE");
                } else {
                    mask.thread_unblock().expect("unblock SIGPIPE");
                }
                Command::new("/proc/self/exe")
                    .args([
                        "--exact",
                        "tests::inventory_cleanup_precedes_sigpipe_even_when_blocked",
                        "--nocapture",
                    ])
                    .env(CASE, mode)
                    .output()
                    .expect("spawn inventory child")
            })
            .join()
            .expect("inventory launcher");
            let events = String::from_utf8(child.stderr).expect("inventory events");
            assert_eq!(events, "both boards released\n", "{mode}");
            if mode == "blocked" {
                assert!(child.status.success(), "{}", child.status);
            } else {
                assert_eq!(child.status.signal(), Some(libc::SIGPIPE));
            }
        }
    }

    #[test]
    fn a_failed_probe_marks_the_inventory_incomplete_in_either_order() {
        for failed in [1, 2] {
            let mut status = ExitCode::SUCCESS;
            for board in 1..=2 {
                if board == failed {
                    let err = Error::InvalidSamplerateCount { count: 0 };
                    assert_eq!(
                        inventory_rates(board, Err(err), &mut status).expect("inventory output"),
                        None
                    );
                } else {
                    assert_eq!(
                        inventory_rates(board, Ok(vec![6_000_000]), &mut status)
                            .expect("inventory output"),
                        Some(vec![6_000_000])
                    );
                }
            }
            assert_eq!(status, ExitCode::FAILURE);
        }
    }

    #[test]
    fn only_the_legacy_table_is_labeled_as_inferred() {
        assert_eq!(samplerate_heading(false), "Supported sample rates:");
        assert_eq!(
            samplerate_heading(true),
            "Supported sample rates (inferred from AirSpy NOS v1.0.0-rc3):"
        );
    }
}
