//! Shared flash access for `airspy_spiflash` and `airspy_calibrate`.
//! Reads can span the whole flash. Firmware and calibration each
//! have a fixed start address and a bounded replacement size.

mod backup;
mod calibration;
#[cfg(test)]
mod fake;
mod firmware;
#[cfg(test)]
mod pipe_tests;
mod program;

pub use backup::read_backup;
pub use calibration::write_calibration;
pub use firmware::write_firmware;
pub use libairspy_rs::spiflash::CAPACITY as MAX_LENGTH;
use libairspy_rs::{Device, SelectionError, spiflash};
use std::io::{self, Write};

/// Open a radio for calibration or flash reads. Only unfiltered reads
/// may use the first available radio. A requested serial must be verified
/// before displaying a record or creating a backup file.
pub fn open_flash_reader(matches: &clap::ArgMatches) -> io::Result<Device> {
    open_reader_with(
        matches,
        Device::open,
        Device::open_verified,
        &mut io::stdout(),
    )
}

fn open_reader_with<T>(
    matches: &clap::ArgMatches,
    first: impl FnOnce() -> libairspy_rs::Result<T>,
    verified: impl FnOnce(Option<u64>) -> Result<(T, u64), SelectionError>,
    out: &mut impl Write,
) -> io::Result<T> {
    let Some(&requested) = matches.get_one::<u64>("serial") else {
        return first().map_err(|err| io::Error::other(SelectionError::from(err)));
    };
    let (device, serial) = verified(Some(requested)).map_err(io::Error::other)?;
    writeln!(out, "Target Airspy serial 0x{serial:016X}")?;
    Ok(device)
}

/// Why a requested range is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashRangeError {
    /// C's "Requested transfer of zero bytes." check.
    ZeroLength,
    /// C's "Request exceeds size of flash memory." check — with the
    /// address included (deviation: C tests only `length >
    /// MAX_LENGTH`, so an offset transfer could erase and then fail
    /// partway through the writes).
    ExceedsFlash,
}

/// Validate a read anywhere in flash. Writes require a firmware plan.
pub fn validate_range(address: u32, length: u32) -> Result<(), FlashRangeError> {
    spiflash::validate_range(address, length as usize).map_err(|_| {
        if length == 0 {
            FlashRangeError::ZeroLength
        } else {
            FlashRangeError::ExceedsFlash
        }
    })
}

/// The C read/write loop shape: `(address, xfer_len)` pairs walking
/// the range in transfers up to one flash page. Invalid ranges yield
/// no chunks. Call [`validate_range`] first to distinguish errors.
pub fn transfer_chunks(address: u32, length: u32) -> impl Iterator<Item = (u32, u16)> {
    let mut address = address;
    let mut remaining = if validate_range(address, length).is_ok() {
        length as usize
    } else {
        0
    };
    std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        let xfer = u16::try_from(remaining.min(spiflash::PAGE_SIZE)).ok()?;
        let chunk = (address, xfer);
        address += u32::from(xfer);
        remaining -= usize::from(xfer);
        Some(chunk)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash_args::flash_command;

    #[test]
    fn max_length_matches_c_define() {
        // "8 Mbit flash" — MAX_LENGTH 0x100000 in airspy_spiflash.c.
        assert_eq!(MAX_LENGTH, 0x0010_0000);
    }

    #[test]
    fn chunks_walk_the_range_in_256_byte_transfers() {
        // The C read/write loops: xfer_len = min(remaining, 256),
        // advancing address and remaining together.
        let chunks: Vec<(u32, u16)> = transfer_chunks(0x100, 600).collect();
        assert_eq!(chunks, [(0x100, 256), (0x200, 256), (0x300, 88)]);
        let chunks: Vec<(u32, u16)> = transfer_chunks(0, 256).collect();
        assert_eq!(chunks, [(0, 256)]);
        assert_eq!(transfer_chunks(5, 0).count(), 0);
        // Do not yield a valid prefix of an invalid range.
        assert_eq!(transfer_chunks(MAX_LENGTH - 256, 257).next(), None);
        assert_eq!(transfer_chunks(u32::MAX, 1).next(), None);
    }

    #[test]
    fn full_backup_visits_every_flash_byte_once() {
        let mut next = 0;
        for (address, length) in transfer_chunks(0, MAX_LENGTH) {
            assert_eq!(address, next);
            assert_eq!(length, 256);
            next += u32::from(length);
        }
        assert_eq!(next, MAX_LENGTH);
    }

    #[test]
    fn range_validation_covers_c_checks_and_the_address_fix() {
        // C checks length == 0 and length > MAX_LENGTH; deviation:
        // the flash-size check includes the address, so a transfer
        // cannot run off the end of the flash mid-operation (C would
        // erase, then fail partway through the writes).
        assert_eq!(validate_range(0, 0), Err(FlashRangeError::ZeroLength));
        assert_eq!(validate_range(0, MAX_LENGTH), Ok(()));
        assert_eq!(
            validate_range(1, MAX_LENGTH),
            Err(FlashRangeError::ExceedsFlash)
        );
        assert_eq!(
            validate_range(0x000F_0000, 0x0002_0000),
            Err(FlashRangeError::ExceedsFlash)
        );
        assert_eq!(validate_range(0x000F_0000, 0x0001_0000), Ok(()));
        // u32 overflow cannot sneak past the check.
        assert_eq!(
            validate_range(u32::MAX, u32::MAX),
            Err(FlashRangeError::ExceedsFlash)
        );
    }

    #[test]
    fn unfiltered_read_still_opens_the_first_available_radio() {
        let args = crate::calib_args::calib_command()
            .try_get_matches_from(["t", "-r"])
            .expect("parse");
        let result = open_reader_with(
            &args,
            || Ok("first"),
            |_| Err(SelectionError::Ambiguous),
            &mut io::sink(),
        );
        assert_eq!(result.expect("unfiltered read"), "first");
    }

    #[test]
    fn board_specific_reads_require_a_verified_match_without_fallback() {
        let calibration = crate::calib_args::calib_command()
            .try_get_matches_from(["t", "-r", "--serial", "42"])
            .expect("calibration");
        let flash = flash_command()
            .try_get_matches_from(["t", "-r", "backup", "-l", "12", "-s", "42"])
            .expect("flash");
        for args in [calibration, flash] {
            let mut fallback = false;
            for error in [
                SelectionError::Ambiguous,
                SelectionError::Mismatch {
                    descriptor: 42,
                    board: 7,
                },
            ] {
                let result = open_reader_with(
                    &args,
                    || {
                        fallback = true;
                        Ok("wrong")
                    },
                    |requested| {
                        assert_eq!(requested, Some(42));
                        Err(error)
                    },
                    &mut io::sink(),
                );
                assert!(result.is_err());
            }
            assert!(!fallback);
            let mut output = Vec::new();
            let selected =
                open_reader_with(&args, || Ok("first"), |_| Ok(("selected", 42)), &mut output);
            assert_eq!(output, b"Target Airspy serial 0x000000000000002A\n");
            assert_eq!(selected.expect("verified read"), "selected");
        }
    }

    #[test]
    fn a_closed_serial_output_releases_the_verified_reader() {
        let args = crate::calib_args::calib_command()
            .try_get_matches_from(["t", "-r", "-s", "42"])
            .expect("parse");
        let mut flash = fake::FakeFlash::new();
        let (reader, mut writer) = io::pipe().expect("serial pipe");
        drop(reader);
        let result = open_reader_with(
            &args,
            || Err(libairspy_rs::Error::NotFound),
            |_| Ok((flash.open(), 42)),
            &mut writer,
        );
        assert_eq!(
            result.err().expect("closed pipe").kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.reads, []);
    }

    #[test]
    fn flash_tools_accept_the_same_serial_selectors() {
        for (flag, input, value) in [
            ("-s", "42", 42),
            ("--serial", "0x123456789ABCDEF0", 0x1234_5678_9abc_def0),
            ("-s", "0B101010", 42),
            ("-s", "18446744073709551615", u64::MAX),
        ] {
            let read = crate::calib_args::calib_command()
                .try_get_matches_from(["t", "-r", flag, input])
                .expect("calibration selector");
            let write = flash_command()
                .try_get_matches_from(["t", "-w", "fw", "--force", flag, input])
                .expect("firmware selector");
            for matches in [read, write] {
                assert_eq!(matches.get_one::<u64>("serial"), Some(&value));
            }
        }
    }

    #[test]
    fn flash_selectors_reject_wildcards_partial_parses_and_overflow() {
        for value in [
            "0",
            "0x0",
            "0b0",
            "0x",
            "-1",
            "0x+1",
            " 1",
            "42bad",
            "0x0x12",
            "18446744073709551616",
            "0x10000000000000000",
        ] {
            for command in [crate::calib_args::calib_command(), flash_command()] {
                assert!(
                    command
                        .try_get_matches_from(["t", "-w", "1", "--force", "-s", value])
                        .is_err(),
                    "accepted serial {value}"
                );
            }
        }
    }

    #[test]
    fn flash_ranges_reject_signed_inputs_and_overflow() {
        for flag in ["--address", "--length"] {
            for input in [
                "+1",
                "0x-ffffffffffffffff",
                "0b+1",
                "0x0x1",
                "4294967296",
                "0x100000001",
                "18446744073709551616",
            ] {
                let parsed =
                    flash_command().try_get_matches_from(["t", flag, input, "-r", "backup"]);
                assert!(parsed.is_err(), "accepted {flag} {input}");
            }
        }
        let args = flash_command()
            .try_get_matches_from(["t", "-a", "0b1000", "-l", "0XFF", "-r", "backup"])
            .expect("valid range");
        assert_eq!(args.get_one::<u32>("address"), Some(&8));
        assert_eq!(args.get_one::<u32>("length"), Some(&255));
    }

    #[test]
    fn write_address_cannot_alias_zero() {
        for input in ["0x-0", "0b+0", "0x0x0", "0x100000000", "4294967296"] {
            let result = flash_command()
                .try_get_matches_from(["t", "-a", input, "-w", "firmware", "--force"]);
            assert!(result.is_err(), "accepted address {input}");
        }
    }

    #[test]
    fn firmware_requires_confirmation_and_uses_the_whole_input_file() {
        for args in [
            vec!["t"],
            vec!["t", "-w", "fw.bin"],
            vec!["t", "-w", "fw.bin", "--force", "-r", "backup.bin"],
            vec!["t", "-w", "fw.bin", "--force", "-l", "256"],
        ] {
            assert!(flash_command().try_get_matches_from(args).is_err());
        }
        assert!(
            flash_command()
                .try_get_matches_from(["t", "-a", "0", "-w", "fw.bin", "--force"])
                .is_ok()
        );
    }

    #[test]
    fn command_mirrors_c_getopt_flags() {
        // getopt_long "a:l:r:w:s:" — the C long_options table also
        // lists { "reset", 't' }, but the option string and switch
        // have no 't', so --reset only ever hits C's error path;
        // deviation: it is omitted here.
        let matches = flash_command()
            .try_get_matches_from(["t", "-a", "0x1000", "-l", "256", "-r", "dump.bin"])
            .expect("parse");
        assert_eq!(matches.get_one::<u32>("address"), Some(&0x1000));
        assert_eq!(matches.get_one::<u32>("length"), Some(&256));
        assert_eq!(
            matches.get_one::<String>("read").map(String::as_str),
            Some("dump.bin")
        );
        assert!(
            flash_command()
                .try_get_matches_from(["t", "--reset"])
                .is_err()
        );
        // Deviation: values past u32 reject instead of C's strtoul
        // truncation (-a 0x100000000 became address 0 in C).
        assert!(
            flash_command()
                .try_get_matches_from(["t", "-a", "0x100000000", "-r", "f"])
                .is_err()
        );
        // --force is the write-confirmation deviation.
        let matches = flash_command()
            .try_get_matches_from(["t", "-w", "fw.bin", "--force"])
            .expect("parse");
        assert!(matches.get_flag("force"));
    }
}
