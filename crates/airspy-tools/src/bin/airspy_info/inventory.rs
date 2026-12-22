//! Report all available identities and rates, retaining any earlier failure.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::output::{self, OperationError};
use libairspy_rs::commands::BoardId;
use libairspy_rs::{Device, PartIdSerial, lib_version};

use super::discovery::open_devices;

/// The `0.000001f` Hz→MSPS factor in `airspy_info.c`'s sample-rate
/// printout, kept in f32 to match the C tool's float arithmetic.
const HZ_TO_MSPS: f32 = 0.000_001;

// Only the reads used by airspy_info. Keep the requests lazy so a failed
// read or output stops that board before the next USB transaction.
pub(super) trait Board {
    fn board_id(&self) -> libairspy_rs::Result<u8>;
    fn version_string(&self) -> libairspy_rs::Result<String>;
    fn partid_serialno(&self) -> libairspy_rs::Result<PartIdSerial>;
    fn try_samplerates(&self) -> libairspy_rs::Result<Vec<u32>>;
    fn samplerates_inferred(&self) -> bool;
}

impl Board for Device {
    fn board_id(&self) -> libairspy_rs::Result<u8> {
        Device::board_id(self)
    }

    fn version_string(&self) -> libairspy_rs::Result<String> {
        Device::version_string(self)
    }

    fn partid_serialno(&self) -> libairspy_rs::Result<PartIdSerial> {
        Device::partid_serialno(self)
    }

    fn try_samplerates(&self) -> libairspy_rs::Result<Vec<u32>> {
        Device::try_samplerates(self)
    }

    fn samplerates_inferred(&self) -> bool {
        Device::samplerates_inferred(self)
    }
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
    errors: &mut impl Write,
) -> io::Result<Option<Vec<u32>>> {
    Ok(match rates {
        Ok(rates) => Some(rates),
        Err(err) => {
            writeln!(errors, "Sample rates unavailable on board {board}: {err}")?;
            *status = ExitCode::FAILURE;
            None
        }
    })
}

fn print_identity(
    device: &impl Board,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> Result<(), OperationError> {
    let board_id =
        output::device_result(&mut *errors, "airspy_board_id_read()", device.board_id())?;
    let name = BoardId::from_u8(board_id).map_or("Unknown Board ID", BoardId::name);
    writeln!(out, "Board ID Number: {board_id} ({name})")?;

    let version = output::device_result(
        &mut *errors,
        "airspy_version_string_read()",
        device.version_string(),
    )?;
    writeln!(out, "Firmware Version: {version}")?;

    let ids = output::device_result(
        &mut *errors,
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
    device: &impl Board,
    board: usize,
    status: &mut ExitCode,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> Result<(), OperationError> {
    let rates = inventory_rates(board, device.try_samplerates(), status, errors)?;
    print_identity(device, out, errors)?;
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

pub(super) fn run<D: Board>(
    serial_number: Option<u64>,
    mut open: impl FnMut(Option<u64>) -> libairspy_rs::Result<D>,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> io::Result<ExitCode> {
    if let Some(serial) = serial_number {
        // C: "Board serial number to open: 0x%08X%08X"
        writeln!(
            out,
            "Board serial number to open: 0x{:08X}{:08X}",
            (serial >> 32) as u32,
            (serial & 0xFFFF_FFFF) as u32
        )?;
    }

    let v = lib_version();
    writeln!(
        out,
        "airspy_lib_version: {}.{}.{}",
        v.major, v.minor, v.revision
    )?;

    let (devices, status) = open_devices(|| open(serial_number), errors)?;
    report(devices, status, out, |device, board, status, out| {
        describe(device, board, status, out, errors)
    })
}

fn report<D, W: Write>(
    devices: Vec<D>,
    mut status: ExitCode,
    out: &mut W,
    mut describe_board: impl FnMut(&D, usize, &mut ExitCode, &mut W) -> Result<(), OperationError>,
) -> io::Result<ExitCode> {
    // Each iteration drops its device. An early return also drops every
    // board still owned by the iterator before main handles SIGPIPE.
    for (i, device) in devices.into_iter().enumerate() {
        let board_num = i + 1;
        writeln!(out, "\nFound AirSpy board {board_num}")?;
        match describe_board(&device, board_num, &mut status, out) {
            Ok(()) => writeln!(out, "Close board {board_num}")?,
            Err(OperationError::Device(_)) => status = ExitCode::FAILURE,
            Err(OperationError::Output(error)) => return Err(error),
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests;
