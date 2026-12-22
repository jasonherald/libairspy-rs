//! Port of `airspy_calibrate.c`: read or write the calibration
//! record stored in the SPI flash (offset 0x20000, sector 2).
//! The writer prints and flushes the complete plan before erasing.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::calib_args::calib_command;
use airspy_tools::calib_cli::{CALIB_HEADER, CALIB_LEN, CALIB_OFFSET, Calib, format_calib};
use airspy_tools::flash_cli::{open_flash_reader, write_calibration};

/// The `-r` path: one 12-byte flash read, then the display.
fn read_calibration(
    read: impl FnOnce(u32, &mut [u8]) -> libairspy_rs::Result<()>,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> io::Result<ExitCode> {
    writeln!(out, "Reading {CALIB_LEN} bytes from 0x{CALIB_OFFSET:06x}.")?;
    let mut raw = [0u8; CALIB_LEN];
    if let Err(err) = read(CALIB_OFFSET, &mut raw) {
        airspy_tools::output::device_error(errors, "airspy_spiflash_read()", &err)?;
        return Ok(ExitCode::FAILURE);
    }
    let calib = Calib::from_le_bytes(&raw);
    // Deviation: C prints whatever it read; warn when the magic is
    // missing (erased flash reads as all 0xFF) but display as C does.
    if !calib.header_valid() {
        writeln!(
            errors,
            "warning: calibration header 0x{:08X} does not match 0x{CALIB_HEADER:08X}; the record may be unprogrammed",
            calib.header
        )?;
    }
    writeln!(out, "{}", format_calib(&calib))?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let matches = calib_command().get_matches();
    run(
        &matches,
        || match open_flash_reader(&matches) {
            Ok(device) => read_calibration(
                |addr, buf| device.spiflash_read(addr, buf),
                &mut io::stdout(),
                &mut io::stderr(),
            ),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Err(error),
            Err(error) => {
                writeln!(io::stderr(), "Cannot open Airspy for reading: {error}")?;
                Ok(ExitCode::FAILURE)
            }
        },
        || write_calibration(&matches),
        &mut std::io::stderr(),
    )
}

fn run(
    matches: &clap::ArgMatches,
    read: impl FnOnce() -> io::Result<ExitCode>,
    write: impl FnOnce() -> Result<(), String>,
    errors: &mut impl Write,
) -> ExitCode {
    if matches.get_flag("read") {
        return airspy_tools::output::finish(read());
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
    fn closed_progress_pipe_prevents_the_read() {
        let (reader, mut writer) = io::pipe().expect("progress pipe");
        drop(reader);
        let mut called = false;
        let result = read_calibration(
            |_, _| {
                called = true;
                Ok(())
            },
            &mut writer,
            &mut io::sink(),
        );
        assert_eq!(
            result.expect_err("closed pipe").kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(!called);
    }

    #[test]
    fn failed_warning_stops_before_displaying_the_record() {
        let (reader, mut writer) = io::pipe().expect("diagnostic pipe");
        drop(reader);
        let mut out = Vec::new();
        let result = read_calibration(
            |address, page| {
                assert_eq!(address, CALIB_OFFSET);
                assert_eq!(page.len(), CALIB_LEN);
                page.fill(0xff);
                Ok(())
            },
            &mut out,
            &mut writer,
        );
        assert_eq!(
            result.expect_err("closed warning pipe").kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(out, b"Reading 12 bytes from 0x020000.\n");
    }

    #[test]
    fn calibration_read_keeps_the_record_and_diagnostics_separate() {
        let record = Calib {
            header: CALIB_HEADER,
            timestamp: 0,
            correction_ppb: 210,
        };
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let status = read_calibration(
            |_, page| {
                page.copy_from_slice(&record.to_le_bytes());
                Ok(())
            },
            &mut out,
            &mut errors,
        )
        .expect("display record");
        assert_eq!(status, ExitCode::SUCCESS);
        assert_eq!(
            out,
            format!(
                "Reading 12 bytes from 0x020000.\n{}\n",
                format_calib(&record)
            )
            .as_bytes()
        );
        assert_eq!(errors, []);

        out.clear();
        let status = read_calibration(
            |_, _| Err(libairspy_rs::Error::NotFound),
            &mut out,
            &mut errors,
        )
        .expect("display read failure");
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(out, b"Reading 12 bytes from 0x020000.\n");
        assert_eq!(
            errors,
            b"airspy_spiflash_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n"
        );
    }

    #[test]
    fn read_failure_returns_failure_without_a_write_diagnostic() {
        let read = calib_command()
            .try_get_matches_from(["t", "-r"])
            .expect("read");
        let mut errors = Vec::new();
        let status = run(&read, || Ok(ExitCode::FAILURE), || Ok(()), &mut errors);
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
                || Ok(ExitCode::SUCCESS),
                || Err("unexpected write".into()),
                &mut full
            ),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(&write, || Ok(ExitCode::FAILURE), || Ok(()), &mut full),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &write,
                || Ok(ExitCode::SUCCESS),
                || Err("verification failed".into()),
                &mut full
            ),
            ExitCode::FAILURE
        );
    }
}
