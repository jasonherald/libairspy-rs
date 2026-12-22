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
use libairspy_rs::{Device, Error, PartIdSerial, lib_version};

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

// Only the reads used by airspy_info. Keep the requests lazy so a failed
// read or output stops that board before the next USB transaction.
trait Board {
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

fn open_devices<D>(
    mut open: impl FnMut() -> libairspy_rs::Result<D>,
    errors: &mut impl Write,
) -> io::Result<(Vec<D>, ExitCode)> {
    // Hold each claim while scanning so the next open finds another board.
    // NotFound is normal exhaustion only after at least one successful open.
    let mut devices = Vec::new();
    for board in 1..=MAX_DEVICES {
        match open() {
            Ok(device) => devices.push(device),
            Err(Error::NotFound) if !devices.is_empty() => break,
            Err(error) => {
                output::device_error(errors, &format!("airspy_open() board {board}"), &error)?;
                return Ok((devices, ExitCode::FAILURE));
            }
        }
    }
    Ok((devices, ExitCode::SUCCESS))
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

fn main() -> ExitCode {
    output::finish(run(
        Args::parse().serial_number,
        |serial| match serial {
            Some(serial) => Device::open_serial(serial),
            None => Device::open(),
        },
        &mut io::stdout(),
        &mut io::stderr(),
    ))
}

fn run<D: Board>(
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
    inventory(devices, status, out, |device, board, status, out| {
        describe(device, board, status, out, errors)
    })
}

fn inventory<D, W: Write>(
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
mod tests {
    use super::{Board, ExitCode, MAX_DEVICES, inventory_rates, run, samplerate_heading};
    use libairspy_rs::{Error, PartIdSerial};
    use std::io;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Radio {
        Healthy,
        FailedId,
        FailedVersion,
        FailedSerial,
        FailedRates,
    }

    impl Board for Radio {
        fn board_id(&self) -> libairspy_rs::Result<u8> {
            if *self == Self::FailedId {
                return Err(Error::NotFound);
            }
            Ok(0)
        }

        fn version_string(&self) -> libairspy_rs::Result<String> {
            assert_ne!(*self, Self::FailedId);
            if *self == Self::FailedVersion {
                return Err(Error::NotFound);
            }
            Ok("test firmware".into())
        }

        fn partid_serialno(&self) -> libairspy_rs::Result<PartIdSerial> {
            assert!(!matches!(self, Self::FailedId | Self::FailedVersion));
            if *self == Self::FailedSerial {
                return Err(Error::NotFound);
            }
            Ok(PartIdSerial {
                part_id: [1, 2],
                serial_no: [0, 0, 0x1234_5678, 0x90ab_cdef],
            })
        }

        fn try_samplerates(&self) -> libairspy_rs::Result<Vec<u32>> {
            if *self == Self::FailedRates {
                return Err(Error::NotFound);
            }
            Ok(vec![10_000_000, 2_500_000])
        }

        fn samplerates_inferred(&self) -> bool {
            false
        }
    }

    fn capture(
        serial: Option<u64>,
        replies: impl IntoIterator<Item = libairspy_rs::Result<Radio>>,
    ) -> (ExitCode, String, String) {
        let mut replies = replies.into_iter();
        let (mut out, mut errors) = (Vec::new(), Vec::new());
        let status = run(
            serial,
            |requested| {
                assert_eq!(requested, serial);
                replies.next().expect("extra discovery attempt")
            },
            &mut out,
            &mut errors,
        )
        .expect("write inventory");
        assert!(replies.next().is_none(), "missed a discovery attempt");
        (
            status,
            String::from_utf8(out).expect("stdout"),
            String::from_utf8(errors).expect("stderr"),
        )
    }

    fn version_line() -> String {
        let v = libairspy_rs::lib_version();
        format!(
            "airspy_lib_version: {}.{}.{}\n",
            v.major, v.minor, v.revision
        )
    }

    #[test]
    fn no_board_and_missing_serial_fail_without_falling_back() {
        for (serial, prefix) in [
            (None, ""),
            (
                Some(42),
                "Board serial number to open: 0x000000000000002A\n",
            ),
        ] {
            let (code, out, err) = capture(serial, [Err(Error::NotFound)]);
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(out, format!("{prefix}{}", version_line()));
            assert_eq!(
                err,
                "airspy_open() board 1 failed: AIRSPY_ERROR_NOT_FOUND (-5)\n"
            );
        }
    }

    #[test]
    fn exhaustion_after_a_match_is_successful_and_silent() {
        let (code, out, err) = capture(
            Some(0x1234_5678_90ab_cdef),
            [Ok(Radio::Healthy), Err(Error::NotFound)],
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(err, "");
        assert_eq!(
            out,
            format!(
                concat!(
                    "Board serial number to open: 0x1234567890ABCDEF\n",
                    "{}\nFound AirSpy board 1\n",
                    "Board ID Number: 0 (AIRSPY)\nFirmware Version: test firmware\n",
                    "Part ID Number: 0x00000001 0x00000002\n",
                    "Serial Number: 0x1234567890ABCDEF\n",
                    "Supported sample rates:\n\t10.000000 MSPS\n\t2.500000 MSPS\nClose board 1\n"
                ),
                version_line()
            )
        );
    }

    #[test]
    fn a_scan_error_fails_even_if_earlier_boards_can_be_printed() {
        for count in [0, 1] {
            let replies = std::iter::repeat_n(Ok(Radio::Healthy), count).chain([Err(Error::Other)]);
            let (code, out, err) = capture(None, replies);
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(out.matches("Close board").count(), count);
            assert_eq!(
                err,
                format!(
                    "airspy_open() board {} failed: AIRSPY_ERROR_OTHER (-9999)\n",
                    count + 1
                )
            );
        }
    }

    #[test]
    fn any_failed_identity_read_fails_the_inventory() {
        for (radio, request, missing) in [
            (Radio::FailedId, "airspy_board_id_read", "Board ID Number"),
            (
                Radio::FailedVersion,
                "airspy_version_string_read",
                "Firmware Version",
            ),
            (
                Radio::FailedSerial,
                "airspy_board_partid_serialno_read",
                "Part ID Number",
            ),
        ] {
            let (code, out, err) = capture(None, [Ok(radio), Err(Error::NotFound)]);
            assert_eq!(code, ExitCode::FAILURE, "{radio:?}");
            assert!(out.contains("Found AirSpy board 1"));
            assert!(!out.contains(missing));
            assert!(!out.contains("Supported sample rates"));
            assert!(!out.contains("Close board"));
            assert_eq!(
                err,
                format!("{request}() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n")
            );
        }
    }

    #[test]
    fn a_good_board_cannot_mask_an_incomplete_one_in_either_order() {
        for (first, second, good) in [
            (Radio::FailedVersion, Radio::Healthy, 2),
            (Radio::Healthy, Radio::FailedVersion, 1),
        ] {
            let (code, out, err) = capture(None, [Ok(first), Ok(second), Err(Error::NotFound)]);
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(out.matches("Found AirSpy board").count(), 2);
            assert_eq!(out.matches("Serial Number:").count(), 1);
            assert_eq!(out.matches("Close board").count(), 1);
            assert!(out.contains(&format!("Close board {good}\n")));
            assert_eq!(
                err,
                "airspy_version_string_read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n"
            );
        }
    }

    #[test]
    fn a_failed_rate_probe_still_reports_the_identity_and_other_boards() {
        let (code, out, err) = capture(
            None,
            [
                Ok(Radio::FailedRates),
                Ok(Radio::Healthy),
                Err(Error::NotFound),
            ],
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(out.matches("Serial Number:").count(), 2);
        assert_eq!(out.matches("Supported sample rates:").count(), 1);
        assert!(out.ends_with("Close board 2\n"));
        assert!(err.starts_with("Sample rates unavailable on board 1: AIRSPY_ERROR_NOT_FOUND"));
    }

    #[test]
    fn the_inventory_limit_does_not_require_an_extra_open() {
        let (code, out, err) = capture(None, std::iter::repeat_n(Ok(Radio::Healthy), MAX_DEVICES));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out.matches("Close board").count(), MAX_DEVICES);
        assert_eq!(err, "");
    }

    #[test]
    fn diagnostic_failures_propagate_as_output_errors() {
        for replies in [
            vec![Ok(Radio::Healthy), Err(Error::Other)],
            vec![Ok(Radio::FailedVersion), Err(Error::NotFound)],
            vec![Ok(Radio::FailedRates), Err(Error::NotFound)],
        ] {
            let mut replies = replies.into_iter();
            let result = run(
                None,
                |_| replies.next().expect("open"),
                &mut io::sink(),
                &mut io::Cursor::new([]),
            );
            assert_eq!(
                result.expect_err("full stderr").kind(),
                io::ErrorKind::WriteZero
            );
        }
    }

    fn interrupt_inventory() -> std::io::Result<ExitCode> {
        use std::rc::Rc;
        let handles = Rc::new(());
        let boards = vec![handles.clone(), handles.clone()];
        let (reader, mut writer) = io::pipe().expect("inventory pipe");
        let mut reader = Some(reader);
        let mut visited = Vec::new();
        let result = super::inventory(boards, ExitCode::SUCCESS, &mut writer, |_, board, _, _| {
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
                        inventory_rates(board, Err(err), &mut status, &mut std::io::sink())
                            .expect("inventory output"),
                        None
                    );
                } else {
                    assert_eq!(
                        inventory_rates(
                            board,
                            Ok(vec![6_000_000]),
                            &mut status,
                            &mut std::io::sink()
                        )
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
