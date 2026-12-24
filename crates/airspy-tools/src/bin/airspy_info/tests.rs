use super::{Board, ExitCode, inventory_rates, run, samplerate_heading};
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
    use clap::Parser as _;
    let selection = serial.map(|number| format!("-s0x{number:x}"));
    let args =
        crate::Args::try_parse_from(std::iter::once("airspy_info").chain(selection.as_deref()))
            .expect("parse serial");
    let mut replies = replies.into_iter();
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    let status = run(
        args.serial_number,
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
fn exact_selection_stops_after_one_successful_open() {
    let (code, out, err) = capture(Some(0x1234_5678_90ab_cdef), [Ok(Radio::Healthy)]);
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
fn explicit_zero_keeps_scanning_until_exhaustion() {
    let (code, out, err) = capture(
        Some(0),
        [Ok(Radio::Healthy), Ok(Radio::Healthy), Err(Error::NotFound)],
    );
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(out.matches("Found AirSpy board").count(), 2);
    assert_eq!(err, "");
}

#[test]
fn duplicate_serial_fails_without_reporting_either_board() {
    let (code, out, err) = capture(Some(42), [Err(Error::AmbiguousSerial { serial: 42 })]);
    assert_eq!(code, ExitCode::FAILURE);
    assert!(!out.contains("Found AirSpy board"));
    assert!(err.contains("multiple Airspy devices have serial 0x000000000000002A"));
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
fn a_short_stdout_propagates_at_every_position_in_the_report() {
    let serial = Some(0x1234_5678_90ab_cdef);
    let replies = [Ok(Radio::Healthy)];
    let (_, complete, _) = capture(serial, replies.clone());
    let header_len = complete
        .find("\nFound AirSpy board")
        .expect("board heading");

    // A fixed slice accepts the prefix then returns WriteZero. Include
    // failures in the serial and version lines before discovery starts.
    for capacity in 0..complete.len() {
        let mut buffer = vec![0; capacity];
        let mut errors = Vec::new();
        let mut radios = replies.clone().into_iter();
        let result = run(
            serial,
            |_| radios.next().expect("extra discovery attempt"),
            &mut buffer.as_mut_slice(),
            &mut errors,
        );
        assert_eq!(
            result.expect_err("short output").kind(),
            io::ErrorKind::WriteZero,
            "capacity {capacity}"
        );
        assert_eq!(buffer, &complete.as_bytes()[..capacity]);
        assert_eq!(errors, []);
        assert_eq!(
            radios.len(),
            if capacity < header_len {
                replies.len()
            } else {
                0
            }
        );
    }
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
    let result = super::report(boards, ExitCode::SUCCESS, &mut writer, |_, board, _, _| {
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
                    "inventory::tests::inventory_cleanup_precedes_sigpipe_even_when_blocked",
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
