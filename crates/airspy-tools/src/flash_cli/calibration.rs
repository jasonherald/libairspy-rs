//! Stage a calibration record and display the verified target before erase.

use std::io::Write;

use jiff::Timestamp;
use libairspy_rs::{Device, SelectionError};

use super::program::{Flash, Target, protect_write, replace};
use crate::calib_cli::{CALIB_HEADER, CALIB_LEN, CALIB_OFFSET, CALIB_SECTOR, Calib, format_calib};

/// Replace and verify the full calibration record on the selected radio.
/// This erases sector 2 after a successful plan flush and requires `--force`.
/// Installs process-wide interrupt protection until the CLI exits.
pub fn write_calibration(matches: &clap::ArgMatches) -> Result<(), String> {
    write_from_args(
        matches,
        Device::open_verified,
        &mut std::io::stdout(),
        protect_write,
    )
}

/// Finish target identification and all pre-write output before erase.
pub(super) fn write_from_args<T: Flash>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> Result<(T, u64), SelectionError>,
    output: &mut impl Write,
    protect: impl FnOnce() -> Result<(), String>,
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
    replace(device, Target::Calibration, &calib.to_le_bytes(), protect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib_args::calib_command;
    use crate::flash_cli::fake::{FakeFlash, FakeHandle, RECORD, RECORD_TRANSFER};

    #[test]
    fn unconfirmed_calibration_never_opens_the_device_even_without_clap_validation() {
        let matches = crate::flash_cli::fake::unconfirmed_write(calib_command(), "210");
        let mut flash = FakeFlash::new();
        let mut out = Vec::new();
        let result = write_from_args(
            &matches,
            |_| Ok((flash.open(), 42)),
            &mut out,
            || unreachable!("protected an unconfirmed erase"),
        );
        assert_eq!(
            result.expect_err("unconfirmed write"),
            "calibration replacement requires --force"
        );
        assert_eq!(flash.releases, 0);
        assert_eq!(flash.erases, 0);
        assert_eq!(flash.writes, []);
        assert_eq!(out, []);
    }

    #[test]
    fn serial_and_signed_correction_reach_the_selected_board() {
        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force", "-s", "0x1234"])
            .expect("parse calibration");
        let mut output = Vec::new();
        let mut flash = FakeFlash::new();
        write_from_args(
            &matches,
            |requested| {
                assert_eq!(requested, Some(0x1234));
                Ok((flash.open(), 0x1234))
            },
            &mut output,
            || Ok(()),
        )
        .expect("calibration");
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.reads, [RECORD_TRANSFER]);
        let raw = flash.memory[RECORD].try_into().expect("record");
        let record = Calib::from_le_bytes(&raw);
        assert_eq!(record.correction_ppb, -1500);
        assert!(record.header_valid());
        let message = String::from_utf8(output).expect("plan");
        assert!(message.contains("0x0000000000001234"));
        assert!(message.contains("erase of sector 2"));
        assert!(message.contains(&format_calib(&record)));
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
        let mut flash = FakeFlash::new();
        write_from_args(&matches, |_| Ok((flash.open(), 42)), &mut &pipe, || Ok(()))
            .expect("programming result");
        assert!(pipe.closed.get());
        assert_eq!(flash.reads, [RECORD_TRANSFER]);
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
            let mut flash = FakeFlash::new();
            let result =
                write_from_args(&matches, |_| Ok((flash.open(), 42)), &mut output, || Ok(()));
            assert!(result.is_err());
            assert_eq!(flash.releases, 1);
            assert_eq!(flash.off_attempts, 0);
            assert_eq!(flash.erases, 0);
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
            let mut output = Vec::new();
            let result = write_from_args::<FakeHandle<'_>>(
                &matches,
                |requested| {
                    assert_eq!(requested, None);
                    Err(error)
                },
                &mut output,
                || Ok(()),
            );
            assert!(result.is_err());
            assert_eq!(output, []);
        }
    }
}
