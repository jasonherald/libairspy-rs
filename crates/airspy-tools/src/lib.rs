//! Shared helpers for the airspy-tools CLI binaries.
//!
//! The binaries themselves (`airspy_info`, `airspy_rx`, …) are added as
//! `[[bin]]` targets while the port progresses; this library target
//! holds the argument-parsing and output-formatting code they share.
#![warn(missing_docs)]

pub mod calib_args;
pub mod calib_cli;
pub mod flash_args;
pub mod flash_cli;
pub mod gpio_cli;
pub mod output;
pub mod refusal;
pub mod reg_cli;
pub mod rx;
pub mod rx_cli;
pub mod signals;
#[cfg(test)]
mod test_io;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/support/signals.rs"]
mod test_signals;
pub mod wav;

/// Open a receiver for an ordinary CLI command, using the first available
/// board when the serial is absent or zero. Flash writes use the stricter
/// [`libairspy_rs::Device::open_verified`] instead.
pub fn open_device(serial: Option<u64>) -> libairspy_rs::Result<libairspy_rs::Device> {
    open_with(
        serial,
        libairspy_rs::Device::open,
        libairspy_rs::Device::open_serial,
    )
}

fn open_with<D>(
    serial: Option<u64>,
    first: impl FnOnce() -> libairspy_rs::Result<D>,
    selected: impl FnOnce(u64) -> libairspy_rs::Result<D>,
) -> libairspy_rs::Result<D> {
    serial.map_or_else(first, selected)
}

/// Invalid syntax or overflow in an unsigned CLI argument
/// (C returns `AIRSPY_ERROR_INVALID_PARAM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseU64Error;

impl std::fmt::Display for ParseU64Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AIRSPY_ERROR_INVALID_PARAM (-2)")
    }
}

impl std::error::Error for ParseU64Error {}

/// Parse unsigned decimal, hexadecimal (`0x` or `0X`) or binary (`0b` or
/// `0B`) input. Require digits immediately after the optional prefix.
/// Unlike C's `strtoull`, never wrap a negative value or clamp overflow
/// to a valid serial number or sample count.
pub fn parse_u64(s: &str) -> Result<u64, ParseU64Error> {
    let (digits, radix) = match s.get(..2) {
        Some("0x" | "0X") => (&s[2..], 16),
        Some("0b" | "0B") => (&s[2..], 2),
        _ => (s, 10),
    };
    // Unsigned from_str_radix accepts a leading plus, even after a prefix.
    if digits.starts_with('+') {
        return Err(ParseU64Error);
    }
    u64::from_str_radix(digits, radix).map_err(|_| ParseU64Error)
}

/// Parse the same forms as [`parse_u64`] and require a 32-bit result.
/// C's narrowing cast can turn 2^32 + 1 into an instruction to enable
/// bias power, or 2^32 into flash address zero.
pub fn parse_u32(s: &str) -> Result<u32, ParseU64Error> {
    u32::try_from(parse_u64(s)?).map_err(|_| ParseU64Error)
}

/// The shared `-s serial_number_64bits` argument. Callers can add a
/// long form and stricter validation for destructive commands.
pub fn serial_arg() -> clap::Arg {
    clap::Arg::new("serial")
        .short('s')
        .value_name("serial_number_64bits")
        .value_parser(parse_u64)
        .help("Open board with specified 64bits serial number")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_selection_never_falls_back_to_another_board() {
        assert_eq!(
            open_with(None, || Ok(42), |_| unreachable!()).expect("first board"),
            42
        );
        for serial in [0, 42, u64::MAX] {
            assert_eq!(
                open_with(Some(serial), || unreachable!(), Ok).expect("selected board"),
                serial
            );
            let denied = open_with(
                Some(serial),
                || unreachable!(),
                |requested| {
                    assert_eq!(requested, serial);
                    Err::<(), _>(libairspy_rs::Error::Busy)
                },
            );
            assert!(matches!(denied, Err(libairspy_rs::Error::Busy)));
        }
    }

    #[test]
    fn parses_decimal_hex_and_binary_like_c_parse_u64() {
        // parse_u64 in airspy_info.c (and the other C tools): a 0x/0X
        // prefix selects base 16, 0b/0B selects base 2, otherwise
        // base 10 — and the whole string must be consumed.
        assert_eq!(parse_u64("644064DC"), Err(ParseU64Error));
        assert_eq!(parse_u64("12345"), Ok(12345));
        assert_eq!(parse_u64("0x644064DC"), Ok(0x6440_64DC));
        assert_eq!(parse_u64("0X644064DC"), Ok(0x6440_64DC));
        assert_eq!(parse_u64("0b1010"), Ok(10));
        assert_eq!(parse_u64("0B1010"), Ok(10));
    }

    #[test]
    fn requires_full_string_consumption() {
        // C checks (s != s_end) && (*s_end == 0).
        assert_eq!(parse_u64("123abc"), Err(ParseU64Error));
        assert_eq!(parse_u64("0x12ZZ"), Err(ParseU64Error));
        assert_eq!(parse_u64(""), Err(ParseU64Error));
        assert_eq!(parse_u64("0x"), Err(ParseU64Error));
    }

    #[test]
    fn unsigned_arguments_require_digits_without_signs_or_whitespace() {
        for input in [
            "-0",
            "-1",
            "+1",
            " 10",
            "10 ",
            "0x 1",
            "0b+1",
            "0X-1",
            "0b-0",
            "0x0x10",
            "0B0b1",
            "0b2",
            "0b",
            "0x+1",
            "0x-ffffffffffffffff",
            "0x10_",
            "0é",
            "０１２",
        ] {
            assert_eq!(parse_u64(input), Err(ParseU64Error), "{input:?}");
        }
    }

    #[test]
    fn unsigned_limits_are_exact_in_each_radix() {
        for (input, expected) in [
            ("0", 0),
            ("00042", 42),
            ("0x0B", 11),
            ("18446744073709551615", u64::MAX),
            ("0XFFFFFFFFFFFFFFFF", u64::MAX),
        ] {
            assert_eq!(parse_u64(input), Ok(expected));
        }
        assert_eq!(parse_u64(&format!("0b{:b}", u64::MAX)), Ok(u64::MAX));
        for input in [
            "18446744073709551616",
            "0x10000000000000000",
            "99999999999999999999999",
        ] {
            assert_eq!(parse_u64(input), Err(ParseU64Error));
        }
        assert_eq!(
            parse_u64(&format!("0B1{}", "0".repeat(64))),
            Err(ParseU64Error)
        );

        assert_eq!(parse_u32("4294967295"), Ok(u32::MAX));
        assert_eq!(parse_u32("0xffffffff"), Ok(u32::MAX));
        assert_eq!(parse_u32(&format!("0b{:b}", u32::MAX)), Ok(u32::MAX));
        for input in ["4294967296", "0x100000000", "18446744073709551615", "-1"] {
            assert_eq!(parse_u32(input), Err(ParseU64Error));
        }
        assert_eq!(
            parse_u32(&format!("0b1{}", "0".repeat(32))),
            Err(ParseU64Error)
        );
    }
}
