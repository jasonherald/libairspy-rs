//! Port of `airspy_calibrate.c`: read or write the calibration
//! record stored in the SPI flash (offset 0x20000, sector 2).
//! The writer prints and flushes the complete plan before erasing.

use std::io::Write;
use std::process::ExitCode;

use airspy_tools::calib_args::calib_command;
use airspy_tools::calib_cli::{
    CALIB_HEADER, CALIB_LEN, CALIB_OFFSET, CALIB_SECTOR, Calib, format_calib_time,
};
use airspy_tools::flash_cli::open_flash_reader;
use jiff::{Timestamp, tz::TimeZone};
use libairspy_rs::{Device, SelectionError};

/// The timestamp and correction fields shared by reads and write plans.
fn format_calib(calib: &Calib) -> String {
    format!(
        "Calibration timestamp: {}\nCalibration correction in ppb: {}",
        format_calib_time(calib.timestamp, TimeZone::system()),
        calib.correction_ppb
    )
}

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

fn program(device: &Device, calib: &Calib) -> Result<(), String> {
    device
        .spiflash_erase_sector(CALIB_SECTOR)
        .map_err(|e| format!("failed to erase sector {CALIB_SECTOR}: {e}"))?;
    device
        .spiflash_write(CALIB_OFFSET, &calib.to_le_bytes())
        .map_err(|e| format!("failed to write calibration at 0x{CALIB_OFFSET:06x}: {e}"))
}

/// Finish target identification and all pre-write output before erase.
fn write_calibration<T>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> Result<(T, u64), SelectionError>,
    program: impl FnOnce(&T, &Calib) -> Result<(), String>,
    output: &mut impl Write,
) -> Result<(), String> {
    let correction_ppb = *matches
        .get_one::<i32>("write")
        .ok_or("missing calibration")?;
    if !matches.get_flag("force") {
        return Err("calibration replacement requires --force".into());
    }
    let requested = matches.get_one::<u64>("serial").copied();
    let (device, serial) = open(requested).map_err(|e| format!("cannot verify target: {e}"))?;
    // C: calib.timestamp = (uint32_t)time(NULL).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let calib = Calib {
        header: CALIB_HEADER,
        timestamp: Timestamp::now().as_second() as u32,
        correction_ppb,
    };
    writeln!(
        output,
        "Target Airspy serial 0x{serial:016X}\n\
         Planned erase of sector {CALIB_SECTOR} and write of {CALIB_LEN} calibration bytes \
         at 0x{CALIB_OFFSET:06x}.\n{}",
        format_calib(&calib)
    )
    .and_then(|()| output.flush())
    .map_err(|e| format!("cannot display the calibration plan: {e}"))?;
    // A closed progress pipe must never mask a completed write.
    program(&device, &calib)
}

fn main() -> ExitCode {
    airspy_tools::reset_sigpipe();
    let matches = calib_command().get_matches();
    if matches.get_flag("read") {
        let Some(device) = open_flash_reader(&matches) else {
            return ExitCode::FAILURE;
        };
        return match read_calibration(&device) {
            Ok(()) => ExitCode::SUCCESS,
            Err(()) => ExitCode::FAILURE,
        };
    }
    match write_calibration(
        &matches,
        Device::open_verified,
        program,
        &mut std::io::stdout(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Calibration failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_and_signed_correction_reach_the_selected_board() {
        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force", "-s", "0x1234"])
            .expect("parse calibration");
        let mut output = Vec::new();
        let mut programmed = false;
        write_calibration(
            &matches,
            |requested| {
                assert_eq!(requested, Some(0x1234));
                Ok(("selected", 0x1234))
            },
            |device, record| {
                assert_eq!(*device, "selected");
                assert_eq!(record.correction_ppb, -1500);
                programmed = true;
                Ok(())
            },
            &mut output,
        )
        .expect("calibration");
        assert!(programmed);
        let message = String::from_utf8(output).expect("plan");
        assert!(message.contains("0x0000000000001234"));
        assert!(message.contains("erase of sector 2"));
        assert!(message.contains("Calibration timestamp:"));
        assert!(message.contains("Calibration correction in ppb: -1500"));
    }

    #[test]
    fn closing_the_output_after_the_plan_does_not_mask_success() {
        use std::cell::Cell;

        #[derive(Default)]
        struct Pipe {
            closed: Cell<bool>,
            late_writes: Cell<usize>,
        }

        impl Write for &Pipe {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.closed.get() {
                    self.late_writes.update(|n| n + 1);
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.closed.set(true);
                Ok(())
            }
        }

        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "42", "--force"])
            .expect("parse calibration");
        let pipe = Pipe::default();
        let mut programmed = false;
        write_calibration(
            &matches,
            |_| Ok(((), 42)),
            |(), _| {
                assert!(pipe.closed.get(), "flush must precede erase");
                programmed = true;
                Ok(())
            },
            &mut &pipe,
        )
        .expect("programming result");
        assert!(programmed);
        assert_eq!(pipe.late_writes.get(), 0);
    }

    #[test]
    fn failed_identity_output_stops_before_calibration_erase() {
        struct FailedFlush;

        impl Write for FailedFlush {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                Ok(data.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }

        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "42", "--force"])
            .expect("parse calibration");
        let mut full = std::io::Cursor::new([0_u8; 0]);
        for mut output in [&mut full as &mut dyn Write, &mut FailedFlush] {
            let mut attempted = false;
            let result = write_calibration(
                &matches,
                |_| Ok(((), 42)),
                |(), _| {
                    attempted = true;
                    Ok(())
                },
                &mut output,
            );
            assert!(result.is_err());
            assert!(!attempted);
        }
    }

    #[test]
    fn selection_failures_never_start_calibration_programming() {
        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "210", "--force"])
            .expect("parse calibration");
        for error in [
            SelectionError::Ambiguous,
            SelectionError::Unidentified,
            SelectionError::Device(libairspy_rs::Error::Busy),
            SelectionError::Mismatch {
                descriptor: 1,
                board: 2,
            },
        ] {
            let mut attempted = false;
            let mut output = Vec::new();
            let result = write_calibration::<()>(
                &matches,
                |requested| {
                    assert_eq!(requested, None);
                    Err(error)
                },
                |(), _| {
                    attempted = true;
                    Ok(())
                },
                &mut output,
            );
            assert!(result.is_err());
            assert!(!attempted);
            assert_eq!(output, []);
        }
    }
}
