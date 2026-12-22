//! Port of `airspy_calibrate.c`: read or write the calibration
//! record stored in the SPI flash (offset 0x20000, sector 2).
//! The writer prints and flushes the complete plan before erasing.

use std::io::Write;
use std::process::ExitCode;

use airspy_tools::calib_args::calib_command;
use airspy_tools::calib_cli::{CALIB_HEADER, CALIB_LEN, CALIB_OFFSET, Calib, format_calib};
use airspy_tools::flash_cli::{open_flash_reader, write_calibration};
use libairspy_rs::Device;

/// The `-r` path: one 12-byte flash read, then the display.
fn read_calibration(device: &Device) -> Result<(), ()> {
    println!("Reading {CALIB_LEN} bytes from 0x{CALIB_OFFSET:06x}.");
    let mut raw = [0u8; CALIB_LEN];
    if let Err(err) = device.spiflash_read(CALIB_OFFSET, &mut raw) {
        eprintln!(
            "airspy_spiflash_read() failed: {} ({})",
            err.name(),
            err.code()
        );
        return Err(());
    }
    let calib = Calib::from_le_bytes(&raw);
    // Deviation: C prints whatever it read; warn when the magic is
    // missing (erased flash reads as all 0xFF) but display as C does.
    if !calib.header_valid() {
        eprintln!(
            "warning: calibration header 0x{:08X} does not match 0x{CALIB_HEADER:08X}; the record may be unprogrammed",
            calib.header
        );
    }
    println!("{}", format_calib(&calib));
    Ok(())
}

fn main() -> ExitCode {
    let matches = calib_command().get_matches();
    run(
        &matches,
        || {
            airspy_tools::reset_sigpipe();
            let device = open_flash_reader(&matches).ok_or(())?;
            read_calibration(&device)
        },
        || write_calibration(&matches),
        &mut std::io::stderr(),
    )
}

fn run(
    matches: &clap::ArgMatches,
    read: impl FnOnce() -> Result<(), ()>,
    write: impl FnOnce() -> Result<(), String>,
    errors: &mut impl Write,
) -> ExitCode {
    if matches.get_flag("read") {
        return match read() {
            Ok(()) => ExitCode::SUCCESS,
            Err(()) => ExitCode::FAILURE,
        };
    }
    match write() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(errors, "Calibration failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_failure_returns_failure_without_a_write_diagnostic() {
        let read = calib_command()
            .try_get_matches_from(["t", "-r"])
            .expect("read");
        let mut errors = Vec::new();
        let status = run(&read, || Err(()), || Ok(()), &mut errors);
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(errors, []);
    }

    #[test]
    fn read_and_confirmed_write_return_the_selected_result() {
        let read = calib_command()
            .try_get_matches_from(["t", "-r"])
            .expect("read");
        let write = calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force"])
            .expect("write");
        let mut full = std::io::Cursor::new([0_u8; 0]);
        assert_eq!(
            run(
                &read,
                || Ok(()),
                || Err("unexpected write".into()),
                &mut full
            ),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(&write, || Err(()), || Ok(()), &mut full),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &write,
                || Ok(()),
                || Err("verification failed".into()),
                &mut full
            ),
            ExitCode::FAILURE
        );
    }
}
