//! Shared logic for the `airspy_calibrate` binary, ported from
//! `airspy-tools/src/airspy_calibrate.c`: the flash calibration
//! record layout, serialization, and display formatting.

use jiff::{Timestamp, tz::TimeZone};

/// `AIRSPY_FLASH_CALIB_OFFSET` in `airspy_calibrate.c` — "After
/// 128KB (Reserved for Firmware + 64KB Spare)".
pub const CALIB_OFFSET: u32 = CALIB_SECTOR as u32 * libairspy_rs::spiflash::SECTOR_SIZE;
/// `AIRSPY_FLASH_CALIB_HEADER` in `airspy_calibrate.c`.
pub const CALIB_HEADER: u32 = 0xCA1B_0001;
/// `sizeof(airspy_calib_t)` — three packed 32-bit fields.
pub const CALIB_LEN: usize = 12;
/// The calibration sector — the literal `2` in
/// `airspy_spiflash_erase_sector(device, 2)` and the "Erasing
/// sector 2 (calibration)" message (`airspy_calibrate.c`).
pub const CALIB_SECTOR: u16 = 2;

/// The largest correction that `airspy_calibrate -w` writes, in either
/// direction: 1000 ppm, a thousandth of the frequency.
///
/// Deviation: `airspy_calibrate.c` writes any `int` that `atoi`
/// returns. Quartz references are specified in parts per million,
/// and the loosest of them stay near 100 ppm over tolerance,
/// temperature and age. A correction ten times that does not come
/// from a measurement. It is a typing error or a number in another
/// unit, and the erase before the write cannot be undone (#247).
/// Reading is not limited: `-r` shows whatever the record holds.
pub const CORRECTION_LIMIT_PPB: i32 = 1_000_000;

/// `airspy_calib_t` in `airspy_calibrate.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calib {
    /// Shall equal [`CALIB_HEADER`].
    pub header: u32,
    /// Epoch Unix timestamp.
    pub timestamp: u32,
    /// The frequency correction in parts per billion.
    pub correction_ppb: i32,
}

impl Calib {
    /// Decode the 12 flash bytes (C reads the packed struct's raw
    /// memory; little-endian on every supported target).
    pub fn from_le_bytes(raw: &[u8; CALIB_LEN]) -> Self {
        let word = |i: usize| {
            let mut bytes = [0u8; 4];
            bytes.copy_from_slice(&raw[i..i + 4]);
            bytes
        };
        Self {
            header: u32::from_le_bytes(word(0)),
            timestamp: u32::from_le_bytes(word(4)),
            correction_ppb: i32::from_le_bytes(word(8)),
        }
    }

    /// Encode the 12 flash bytes.
    pub fn to_le_bytes(&self) -> [u8; CALIB_LEN] {
        let mut raw = [0u8; CALIB_LEN];
        raw[0..4].copy_from_slice(&self.header.to_le_bytes());
        raw[4..8].copy_from_slice(&self.timestamp.to_le_bytes());
        raw[8..12].copy_from_slice(&self.correction_ppb.to_le_bytes());
        raw
    }

    /// Whether the magic matches. Deviation: C displays whatever it
    /// read; the binary warns when this is false (erased flash reads
    /// as all 0xFF).
    pub fn header_valid(&self) -> bool {
        self.header == CALIB_HEADER
    }
}

/// The timestamp and correction fields shared by reads and write plans.
pub fn format_calib(calib: &Calib) -> String {
    format!(
        "Calibration timestamp: {}\nCalibration correction in ppb: {}",
        format_calib_time(calib.timestamp, TimeZone::system()),
        calib.correction_ppb
    )
}

/// Format the flash record's Unix seconds in the local time zone, matching
/// the `localtime` and `printf` calls in `airspy_calibrate.c`.
pub fn format_calib_time(seconds: u32, zone: TimeZone) -> String {
    // Every u32 timestamp (1970 through 2106) fits in Jiff's range.
    Timestamp::constant(i64::from(seconds), 0)
        .to_zoned_datetime(zone)
        .strftime("%Y/%m/%d %H:%M:%S")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib_args::calib_command;

    #[test]
    fn constants_match_c_defines() {
        // airspy_calibrate.c: "After 128KB (Reserved for Firmware +
        // 64KB Spare)" and the CA1B magic.
        assert_eq!(CALIB_OFFSET, 0x20000);
        assert_eq!(CALIB_HEADER, 0xCA1B_0001);
        assert_eq!(CALIB_LEN, 12);
        assert_eq!(CALIB_SECTOR, 2);
        assert!(libairspy_rs::spiflash::ERASABLE_SECTORS.contains(&CALIB_SECTOR));
    }

    #[test]
    fn calib_round_trips_little_endian() {
        // airspy_calib_t: uint32 header, uint32 timestamp, int32
        // correction_ppb — 12 packed bytes, little-endian on the
        // wire and in flash.
        let calib = Calib {
            header: CALIB_HEADER,
            timestamp: 1_766_620_800,
            correction_ppb: -1500,
        };
        let bytes = calib.to_le_bytes();
        assert_eq!(bytes.len(), CALIB_LEN);
        assert_eq!(bytes[0..4], CALIB_HEADER.to_le_bytes());
        assert_eq!(Calib::from_le_bytes(&bytes), calib);
    }

    #[test]
    fn header_validity_flags_unprogrammed_flash() {
        // Deviation: C displays whatever it read (erased flash is all
        // 0xFF, so garbage timestamps print); the port warns when the
        // magic does not match.
        let good = Calib {
            header: CALIB_HEADER,
            timestamp: 0,
            correction_ppb: 0,
        };
        assert!(good.header_valid());
        let erased = Calib::from_le_bytes(&[0xFF; CALIB_LEN]);
        assert!(!erased.header_valid());
    }

    /// Apply the local offset and preserve zero padding in the C display.
    #[test]
    fn timestamp_formats_like_c_localtime_printf() {
        // 2026-08-25 11:05:09 UTC, displayed at UTC-04:00.
        let zone = TimeZone::fixed(jiff::tz::Offset::constant(-4));
        assert_eq!(
            format_calib_time(1_787_655_909, zone),
            "2026/08/25 07:05:09"
        );
    }

    /// Erased flash contains all ones and is still displayed after a warning.
    #[test]
    fn erased_timestamp_uses_the_full_unsigned_range() {
        assert_eq!(
            format_calib_time(u32::MAX, TimeZone::UTC),
            "2106/02/07 06:28:15"
        );
    }

    #[test]
    fn calibration_requires_one_operation_and_confirmation_for_writes() {
        for args in [
            vec!["t", "-s", "0x1"],
            vec!["t", "-w", "-42"],
            vec!["t", "-r", "-w", "42", "--force"],
        ] {
            assert!(calib_command().try_get_matches_from(args).is_err());
        }
    }

    #[test]
    fn the_parser_names_the_range_of_a_correction_and_help_states_it() {
        assert_eq!(CORRECTION_LIMIT_PPB, 1_000_000);
        for correction in ["1000001", "-1000001", "2147483647", "-2147483648"] {
            let error = calib_command()
                .try_get_matches_from(["t", "-w", correction, "--force"])
                .expect_err("implausible correction");
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            let message = error.to_string();
            assert!(message.contains(correction), "{message}");
            assert!(message.contains("-1000000..=1000000"), "{message}");
        }
        for correction in [1_000_000, -1_000_000, 0] {
            let matches = calib_command()
                .try_get_matches_from(["t", "-w", &correction.to_string(), "--force"])
                .expect("parse");
            assert_eq!(matches.get_one::<i32>("write"), Some(&correction));
        }
        let help = calib_command().render_help().to_string();
        assert!(help.contains("-1000000 to 1000000"), "{help}");
    }

    #[test]
    fn command_mirrors_c_getopt_flags() {
        // Retain C's read flag and signed ppb value.
        let matches = calib_command()
            .try_get_matches_from(["t", "-r"])
            .expect("parse");
        assert!(matches.get_flag("read"));
        let matches = calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force"])
            .expect("parse");
        assert_eq!(matches.get_one::<i32>("write"), Some(&-1500));
        assert!(matches.get_flag("force"));
        // Deviation: C's atoi silently turns garbage into 0 (and
        // "12abc" into 12); a value bound for flash parses strictly.
        assert!(
            calib_command()
                .try_get_matches_from(["t", "-w", "abc", "--force"])
                .is_err()
        );
        assert!(
            calib_command()
                .try_get_matches_from(["t", "-w", "12abc", "--force"])
                .is_err()
        );
    }
}
