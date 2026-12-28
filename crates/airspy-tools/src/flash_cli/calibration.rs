//! Stage a calibration record. Display the verified target, the record
//! that the sector holds and the planned one before erase.

use std::io::Write;

use jiff::Timestamp;
use libairspy_rs::{Device, SelectionError};

use super::program::{Flash, Target, protect_write, replace};
use crate::calib_cli::{
    CALIB_HEADER, CALIB_LEN, CALIB_OFFSET, CALIB_SECTOR, CORRECTION_LIMIT_PPB, Calib, format_calib,
};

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

/// What the sector holds before the erase, for the plan. The erase
/// leaves no other copy of it, so after a failed write these lines are
/// where the user finds the old values (#247).
///
/// A sector without the header holds no record that `-w` could write
/// again. Its bytes are shown as they are. Neither could `-w` write
/// again a correction past [`CORRECTION_LIMIT_PPB`], which the C tool
/// may have left. It is shown like any other.
fn describe_current(raw: &[u8; CALIB_LEN]) -> String {
    let current = Calib::from_le_bytes(raw);
    if current.header_valid() {
        return format!(
            "Current calibration record at 0x{CALIB_OFFSET:06x}:\n{}",
            format_calib(&current)
        );
    }
    let bytes: Vec<String> = raw.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "No calibration record at 0x{CALIB_OFFSET:06x}: header 0x{:08X} is not 0x{CALIB_HEADER:08X}.\n\
         Current bytes: {}",
        current.header,
        bytes.join(" ")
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
    // The parser checks this too. An erase does not rest on one check.
    if correction_ppb.unsigned_abs() > CORRECTION_LIMIT_PPB.unsigned_abs() {
        return Err(format!(
            "calibration must be between -{CORRECTION_LIMIT_PPB} and {CORRECTION_LIMIT_PPB} ppb"
        ));
    }
    let requested = matches.get_one::<u64>("serial").copied();
    let (mut device, serial) = open(requested).map_err(|e| format!("cannot verify target: {e}"))?;
    // Deviation: the C tool erases without a look at what it erases.
    let mut current = [0; CALIB_LEN];
    device
        .read(CALIB_OFFSET, &mut current)
        .map_err(|e| format!("cannot read the current calibration record: {e}"))?;
    // C: calib.timestamp = (uint32_t)time(NULL).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let calib = Calib {
        header: CALIB_HEADER,
        timestamp: Timestamp::now().as_second() as u32,
        correction_ppb,
    };
    writeln!(
        output,
        "Target Airspy serial 0x{serial:016X}\n{}\n\
         Planned erase of sector {CALIB_SECTOR} and write of {CALIB_LEN} calibration bytes \
         at 0x{CALIB_OFFSET:06x}.\n{}",
        describe_current(&current),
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
    use crate::flash_cli::fake::{
        FakeFlash, FakeHandle, Fault, RECORD, RECORD_ADDRESS, RECORD_TRANSFER, Step,
        selection_failures,
    };

    /// What an earlier calibration left in the sector.
    const EARLIER: Calib = Calib {
        header: CALIB_HEADER,
        timestamp: 1_787_655_909,
        correction_ppb: 210,
    };

    fn flash_holding(record: &Calib) -> FakeFlash {
        let mut flash = FakeFlash::new();
        flash.memory[RECORD].copy_from_slice(&record.to_le_bytes());
        flash
    }

    fn write_request(correction: &str) -> clap::ArgMatches {
        calib_command()
            .try_get_matches_from(["t", "-w", correction, "--force"])
            .expect("parse calibration")
    }

    #[test]
    fn the_record_that_a_write_replaces_is_shown_before_the_erase() {
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Shown(Rc<RefCell<Vec<u8>>>);

        impl Write for Shown {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let shown = Rc::new(RefCell::new(Vec::new()));
        let at_erase = Rc::new(RefCell::new(None));
        let mut flash = flash_holding(&EARLIER);
        let (output, seen) = (Rc::clone(&shown), Rc::clone(&at_erase));
        flash.on_step = Box::new(move |step| {
            if matches!(step, Step::Erased(_)) {
                *seen.borrow_mut() = Some(output.borrow().clone());
            }
        });
        write_from_args(
            &write_request("-1500"),
            |_| Ok((flash.open(), 42)),
            &mut Shown(shown),
            || Ok(()),
        )
        .expect("calibration");
        let plan = at_erase.borrow_mut().take().expect("erased");
        let plan = String::from_utf8(plan).expect("plan");
        let (before, planned) = plan.split_once("Planned erase").expect("plan");
        let current = format!(
            "Current calibration record at 0x020000:\n{}\n",
            format_calib(&EARLIER)
        );
        assert!(before.ends_with(&current), "{plan}");
        assert!(planned.contains("Calibration correction in ppb: -1500"));
        assert_eq!(flash.reads_before_erase, [RECORD_TRANSFER]);
        assert_eq!(flash.reads, [RECORD_TRANSFER]);
    }

    #[test]
    fn a_sector_without_a_record_is_shown_as_its_bytes() {
        let mut output = Vec::new();
        // Every byte of this flash is 0x55.
        let mut flash = FakeFlash::new();
        write_from_args(
            &write_request("42"),
            |_| Ok((flash.open(), 42)),
            &mut output,
            || Ok(()),
        )
        .expect("calibration");
        let plan = String::from_utf8(output).expect("plan");
        let current = "No calibration record at 0x020000: header 0x55555555 is not 0xCA1B0001.\n\
                       Current bytes: 55 55 55 55 55 55 55 55 55 55 55 55\n\
                       Planned erase";
        assert!(plan.contains(current), "{plan}");
    }

    #[test]
    fn a_record_that_cannot_be_read_is_not_erased() {
        let mut flash = flash_holding(&EARLIER);
        flash.fault = Some(Fault::Disconnect(RECORD_ADDRESS));
        let mut output = Vec::new();
        let error = write_from_args(
            &write_request("42"),
            |_| Ok((flash.open(), 42)),
            &mut output,
            || unreachable!("protected a write that cannot start"),
        )
        .expect_err("unreadable record");
        let reason = "cannot read the current calibration record: ";
        assert!(error.starts_with(reason), "{error}");
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.off_attempts, 0);
        assert_eq!(flash.erases, 0);
        assert_eq!(output, []);
        assert_eq!(flash.memory[RECORD], EARLIER.to_le_bytes());
    }

    #[test]
    fn a_failed_write_points_to_the_record_shown_before_the_erase() {
        let mut flash = flash_holding(&EARLIER);
        flash.fault = Some(Fault::Write(RECORD_ADDRESS));
        let mut output = Vec::new();
        let error = write_from_args(
            &write_request("42"),
            |_| Ok((flash.open(), 42)),
            &mut output,
            || Ok(()),
        )
        .expect_err("failed write");
        let advice = "Calibration may be incomplete. The previous record was printed before \
                      the erase. Read the record with -r before retrying.";
        assert!(error.ends_with(advice), "{error}");
        let plan = String::from_utf8(output).expect("plan");
        assert!(plan.contains(&format_calib(&EARLIER)), "{plan}");
    }

    #[test]
    fn a_correction_past_the_limit_never_opens_the_device_even_without_clap_validation() {
        for correction in ["1000001", "-1000001", "2147483647", "-2147483648"] {
            // The parser refuses it first. Take that check away alone.
            let matches = calib_command()
                .mut_arg("write", |arg| arg.value_parser(clap::value_parser!(i32)))
                .try_get_matches_from(["t", "-w", correction, "--force"])
                .expect("simulate a missing range check");
            let mut flash = FakeFlash::new();
            let mut out = Vec::new();
            let result = write_from_args(
                &matches,
                |_| Ok((flash.open(), 42)),
                &mut out,
                || unreachable!("protected an implausible write"),
            );
            assert_eq!(
                result.expect_err("implausible correction"),
                "calibration must be between -1000000 and 1000000 ppb"
            );
            assert_eq!(flash.releases, 0);
            assert_eq!(out, []);
        }
        for correction in [1_000_000, -1_000_000] {
            let mut flash = FakeFlash::new();
            write_from_args(
                &write_request(&correction.to_string()),
                |_| Ok((flash.open(), 42)),
                &mut Vec::new(),
                || Ok(()),
            )
            .expect("largest correction");
            let raw = flash.memory[RECORD].try_into().expect("record");
            assert_eq!(Calib::from_le_bytes(&raw).correction_ppb, correction);
        }
    }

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
        assert_eq!(flash.reads_before_erase, [RECORD_TRANSFER]);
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
        for error in selection_failures() {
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
