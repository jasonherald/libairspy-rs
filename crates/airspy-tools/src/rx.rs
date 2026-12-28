//! Shared logic for the `airspy_rx` binary, ported from
//! `airspy-tools/src/airspy_rx.c`: WAV header handling,
//! argument parsing helpers, transfer byte accounting, and the
//! streaming-rate tracker. Everything here is hardware-free and
//! unit-tested; the binary wires it to a live device.

use libairspy_rs::Samples;
use libairspy_rs::commands::SampleType;
use libairspy_rs::device;

mod budget;

pub use crate::parse_u32;
pub use budget::{apply_byte_budget, bytes_to_xfer};

/// `FREQ_ONE_MHZ` in `airspy_rx.c`.
pub const FREQ_ONE_MHZ: u32 = 1_000_000;
/// `DEFAULT_FREQ_HZ` (900 MHz) in `airspy_rx.c`.
pub const DEFAULT_FREQ_HZ: u32 = 900_000_000;
/// `FREQ_HZ_MIN` (24 MHz) in `airspy_rx.c`.
pub const FREQ_HZ_MIN: u32 = device::AIRSPY_RX_FREQ_RANGE_HZ.start;
/// `FREQ_HZ_MAX` in `airspy_rx.c` — "1900MHz (officially 1750MHz)".
pub const FREQ_HZ_MAX: u32 = device::AIRSPY_RX_FREQ_RANGE_HZ.end;
/// `DEFAULT_VGA_IF_GAIN` in `airspy_rx.c`.
pub const DEFAULT_VGA_IF_GAIN: u32 = 5;
/// `DEFAULT_LNA_GAIN` in `airspy_rx.c`.
pub const DEFAULT_LNA_GAIN: u32 = 1;
/// `DEFAULT_MIXER_GAIN` in `airspy_rx.c`.
pub const DEFAULT_MIXER_GAIN: u32 = 5;
/// `VGA_GAIN_MAX` in `airspy_rx.c`.
pub const VGA_GAIN_MAX: u32 = device::VGA_GAIN_MAX as u32;
/// `MIXER_GAIN_MAX` in `airspy_rx.c`.
pub const MIXER_GAIN_MAX: u32 = device::MIXER_GAIN_MAX as u32;
/// `LNA_GAIN_MAX` in `airspy_rx.c`.
pub const LNA_GAIN_MAX: u32 = device::LNA_GAIN_MAX as u32;
/// `LINEARITY_GAIN_MAX` in `airspy_rx.c`.
pub const LINEARITY_GAIN_MAX: u32 = device::LINEARITY_GAIN_MAX as u32;
/// `SENSITIVITY_GAIN_MAX` in `airspy_rx.c`.
pub const SENSITIVITY_GAIN_MAX: u32 = device::SENSITIVITY_GAIN_MAX as u32;
/// `BIAST_MAX` in `airspy_rx.c`.
pub const BIAST_MAX: u32 = 1;
/// `FD_BUFFER_SIZE` in `airspy_rx.c` — the `setvbuf` output buffer.
pub const FD_BUFFER_SIZE: usize = 16 * 1024;

/// The per-buffer window of the C rate average (`buffer_count == 50`
/// in `rx_callback`).
const RATE_WINDOW_BUFFERS: u32 = 50;
/// The EWMA weight in `rx_callback`'s
/// `average_rate += 0.2f * (rate - average_rate)`.
const RATE_EWMA_WEIGHT: f32 = 0.2;

/// Parse the part after `0x`. Like the C tool, allow an optional point
/// and an optional signed decimal exponent in powers of two.
#[allow(clippy::cast_precision_loss)]
fn hex_mhz(input: &str) -> Option<f64> {
    const BITS_PER_DIGIT: i32 = 4;
    let (digits, exponent) = match input.split_once(['p', 'P']) {
        Some((digits, exp)) => (digits, exp.parse::<i32>().ok()?),
        None => (input, 0),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }

    // Fold the point and skipped digits into the exponent before scaling.
    // Even a long significand can represent a valid frequency, e.g. a
    // one followed by 300 zeros with exponent -1193 gives 128 MHz.
    let mut shift = -i32::try_from(fraction.len())
        .ok()?
        .checked_mul(BITS_PER_DIGIT)?;
    let mut mantissa = 0_u64;
    for c in whole.chars().chain(fraction.chars()) {
        let digit = c.to_digit(16)?;
        // Keep at least two bits past f64 precision. A nonzero tail
        // sets the low bit so the final cast rounds ties correctly.
        // Leading zeros leave the accumulator at zero. The last shift
        // takes at most 54 bits to 58, safely inside a u64.
        if mantissa < 1 << (f64::MANTISSA_DIGITS + 1) {
            mantissa = (mantissa << BITS_PER_DIGIT) | u64::from(digit);
        } else {
            mantissa |= u64::from(digit != 0);
            shift = shift.checked_add(BITS_PER_DIGIT)?;
        }
    }
    Some(mantissa as f64 * 2.0_f64.powi(exponent.checked_add(shift)?))
}

/// Parse `airspy_rx -f` in MHz and return whole Hz. Keep the C tool's
/// double-precision scaling and truncation, but require the entire number
/// to parse. Accept decimal (`e` exponent) and hexadecimal (`0x` with
/// optional `p` exponent), including leading C whitespace and a plus sign.
///
/// # Errors
///
/// Rejects malformed, non-finite and out-of-range frequencies. The lower
/// bound is inclusive and the upper bound is exclusive.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn parse_freq_mhz(input: &str) -> Result<u32, String> {
    let number = input.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
    let unsigned = number.strip_prefix('+').unwrap_or(number);
    let mhz = match unsigned.get(..2) {
        Some("0x" | "0X") => hex_mhz(&unsigned[2..]),
        _ => number.parse::<f64>().ok(),
    }
    .ok_or("argument error: frequency_MHz requires a complete decimal or hexadecimal number")?;
    let hz = mhz * f64::from(FREQ_ONE_MHZ);
    if !hz.is_finite() {
        return Err("argument error: frequency_MHz must be finite".into());
    }
    if !(f64::from(FREQ_HZ_MIN)..f64::from(FREQ_HZ_MAX)).contains(&hz) {
        return Err(format!(
            "argument error: expected {} <= frequency_MHz < {}",
            FREQ_HZ_MIN / FREQ_ONE_MHZ,
            FREQ_HZ_MAX / FREQ_ONE_MHZ
        ));
    }
    Ok(hz as u32)
}

/// The streaming-rate bookkeeping from `rx_callback` in `airspy_rx.c`:
/// the first packet latches the start times; afterwards every
/// 50th buffer (`RATE_WINDOW_BUFFERS`) computes the window rate, applies
/// the 0.2 EWMA into `average_rate`, and accumulates
/// `global_average_rate` / `rate_samples` for the exit summary.
#[derive(Debug)]
pub struct RateTracker {
    /// C's `average_rate`, seeded with the nominal sample rate.
    pub average_rate: f32,
    /// C's `global_average_rate` (sum of window averages).
    pub global_average_rate: f32,
    /// C's `rate_samples` (number of completed windows).
    pub rate_samples: u32,
    /// C's `t_start` — the first packet's arrival, for the total-time
    /// summary.
    pub t_start: Option<f64>,
    time_start: f64,
    buffer_count: u32,
    sample_count: u32,
}

impl RateTracker {
    /// `average_rate = (float)wav_sample_per_sec` before the C main
    /// loop.
    pub fn new(nominal_rate: f32) -> Self {
        Self {
            average_rate: nominal_rate,
            global_average_rate: 0.0,
            rate_samples: 0,
            t_start: None,
            time_start: 0.0,
            buffer_count: 0,
            sample_count: 0,
        }
    }

    /// `average_rate`, once a window has measured a rate. Until then
    /// the field holds only the nominal rate that it started from.
    #[must_use]
    pub fn measured_rate(&self) -> Option<f32> {
        (self.rate_samples > 0).then_some(self.average_rate)
    }

    /// One delivered buffer of `samples` samples at time `now`
    /// (seconds; any epoch — only differences are used).
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    pub fn on_block(&mut self, samples: u32, now: f64) {
        if self.t_start.is_none() {
            self.t_start = Some(now);
            self.time_start = now;
            return;
        }
        self.buffer_count += 1;
        self.sample_count += samples;
        if self.buffer_count == RATE_WINDOW_BUFFERS {
            // TimevalDiff returns float; the window rate is float math
            // in C too.
            let time_difference = (now - self.time_start) as f32;
            let rate = self.sample_count as f32 / time_difference;
            self.average_rate += RATE_EWMA_WEIGHT * (rate - self.average_rate);
            self.global_average_rate += self.average_rate;
            self.rate_samples += 1;
            self.time_start = now;
            self.sample_count = 0;
            self.buffer_count = 0;
        }
    }
}

/// C's `transfer->sample_count` for a delivered block: frames (IQ
/// pairs count once) for the converted types, and for RAW the sample
/// count behind the wire bytes — `len * 2 / 3` packed 12-bit,
/// `len / 2` unpacked 16-bit words.
#[allow(clippy::cast_possible_truncation)]
pub fn frame_count(samples: &Samples<'_>, sample_type: SampleType, packing: bool) -> u32 {
    let frames = match samples {
        Samples::Float32(s) if sample_type == SampleType::Float32Iq => s.len() / 2,
        Samples::Int16(s) if sample_type == SampleType::Int16Iq => s.len() / 2,
        Samples::Float32(s) => s.len(),
        Samples::Int16(s) => s.len(),
        Samples::Uint16(s) => s.len(),
        Samples::Raw(s) => {
            if packing {
                s.len() * 2 / 3
            } else {
                s.len() / 2
            }
        }
    };
    frames as u32
}

/// Append a delivered block's bytes as `rx_callback`'s `fwrite` does —
/// the sample memory verbatim, which is little-endian on the wire and
/// in the WAV/raw file formats.
pub fn extend_sample_bytes(out: &mut Vec<u8>, samples: &Samples<'_>) {
    // One up-front reservation instead of a capacity check per
    // element — the caller reuses the buffer, so this is free after
    // the first block.
    match samples {
        Samples::Float32(s) => {
            out.reserve(std::mem::size_of_val(*s));
            for v in *s {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Samples::Int16(s) => {
            out.reserve(std::mem::size_of_val(*s));
            for v in *s {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Samples::Uint16(s) => {
            out.reserve(std::mem::size_of_val(*s));
            for v in *s {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Samples::Raw(s) => out.extend_from_slice(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libairspy_rs::Samples;
    use libairspy_rs::commands::SampleType;

    #[test]
    fn constants_match_c_defines() {
        // airspy_rx.c #defines.
        assert_eq!(FREQ_ONE_MHZ, 1_000_000);
        assert_eq!(DEFAULT_FREQ_HZ, 900_000_000);
        assert_eq!(FREQ_HZ_MIN, 24_000_000);
        assert_eq!(FREQ_HZ_MAX, 1_900_000_000);
        assert_eq!(DEFAULT_VGA_IF_GAIN, 5);
        assert_eq!(DEFAULT_LNA_GAIN, 1);
        assert_eq!(DEFAULT_MIXER_GAIN, 5);
        assert_eq!(VGA_GAIN_MAX, 15);
        assert_eq!(MIXER_GAIN_MAX, 15);
        assert_eq!(LNA_GAIN_MAX, 14);
        assert_eq!(LINEARITY_GAIN_MAX, 21);
        assert_eq!(SENSITIVITY_GAIN_MAX, 21);
        assert_eq!(BIAST_MAX, 1);
        assert_eq!(FD_BUFFER_SIZE, 16 * 1024);
    }

    #[test]
    fn frequency_accepts_complete_decimal_scientific_and_hex_values() {
        for (input, hz) in [
            ("100", 100_000_000),
            (" \t+97.5", 97_500_000),
            ("97.", 97_000_000),
            (".975E+2", 97_500_000),
            ("975e-1", 97_500_000),
            ("0x1A", 26_000_000),
            ("0x1p10", 1_024_000_000),
            ("+0X.8P+6", 32_000_000),
            ("0xC3.p-1", 97_500_000),
            ("0x61.8", 97_500_000),
        ] {
            assert_eq!(parse_freq_mhz(input), Ok(hz), "{input}");
        }
    }

    #[test]
    fn frequency_rejects_suffixes_and_incomplete_numbers() {
        for input in [
            "",
            " ",
            "abc",
            ".",
            "++100",
            "100abc",
            "97.5garbage",
            "100 ",
            "100\n",
            "100\0",
            "97.5µ",
            "97.5.1",
            "9.75e1MHz",
            "97e",
            "97E+",
            "97e-",
            "0x",
            "0xp3",
            "0x.p3",
            "0x+61",
            "0x61.8.0",
            "0x61g",
            "0x1Ap",
            "0x61P-",
            "0x61p+",
            "0x1p7zz",
            "0x61p0p0",
            "0x61p2147483648",
        ] {
            let error = parse_freq_mhz(input).expect_err(input);
            assert!(error.contains("complete"), "{input:?}: {error}");
        }
    }

    #[test]
    fn frequency_rejects_non_finite_values_and_overflow() {
        for input in ["NaN", "+inf", "-Infinity", "1e999", "1e308", "0x1p99999"] {
            let error = parse_freq_mhz(input).expect_err(input);
            assert!(error.contains("finite"), "{input}: {error}");
        }
    }

    #[test]
    fn frequency_range_is_half_open_and_fractional_hz_truncate() {
        for input in [
            "-100",
            "-0x1p10",
            "0",
            "23.9999999",
            "0x17.ffff",
            "1900",
            "0x76c",
            "2e3",
        ] {
            assert!(parse_freq_mhz(input).is_err(), "{input}");
        }
        for (input, hz) in [
            ("24", FREQ_HZ_MIN),
            ("0x18", FREQ_HZ_MIN),
            ("24.0000005", 24_000_000),
            ("97.5000019", 97_500_001),
            ("0x61.80001", 97_500_000),
            ("1899.999999", FREQ_HZ_MAX - 1),
            ("1899.9999999", FREQ_HZ_MAX - 1),
        ] {
            assert_eq!(parse_freq_mhz(input), Ok(hz), "{input}");
        }
    }

    #[test]
    fn frequency_handles_long_runs_of_leading_hex_zeros() {
        let zeros = "0".repeat(4096);
        assert_eq!(parse_freq_mhz(&format!("0x{zeros}61.8")), Ok(97_500_000));
        assert_eq!(parse_freq_mhz(&format!("0X{zeros}C3p-1")), Ok(97_500_000));
        assert!(parse_freq_mhz(&format!("0x{zeros}")).is_err());
        assert!(parse_freq_mhz(&format!("0x{zeros}61g")).is_err());
    }

    #[test]
    fn frequency_accounts_for_the_entire_hex_significand() {
        let long = format!("0x1{}p-1193", "0".repeat(300));
        assert_eq!(parse_freq_mhz(&long), Ok(128_000_000));
        let bad_tail = format!("0x1{}gp-1197", "0".repeat(300));
        assert!(parse_freq_mhz(&bad_tail).is_err());
        let frac = format!("0x.{}8p1208", "0".repeat(300));
        assert_eq!(parse_freq_mhz(&frac), Ok(128_000_000));
        assert!(parse_freq_mhz(&format!("{frac}z")).is_err());
    }

    #[test]
    fn frequency_rounds_to_double_before_truncating_hz_like_c() {
        // 32.000001 MHz scales to 32000000.999999996 Hz in binary64.
        // The hex midpoint rounds to the same even significand. A nonzero
        // tail above the midpoint rounds up, crossing a whole Hz.
        assert_eq!(parse_freq_mhz("32.000001"), Ok(32_000_000));
        assert_eq!(parse_freq_mhz("0x1.0000008637bd08p5"), Ok(32_000_000));
        assert_eq!(parse_freq_mhz("0x1.0000008637bd08001p5"), Ok(32_000_001));
    }

    #[test]
    fn rate_tracker_mirrors_c_averaging() {
        // rx_callback in airspy_rx.c: the first packet only latches
        // the start times; afterwards every 50th buffer computes
        // rate = sample_count / elapsed, applies the 0.2 EWMA, and
        // accumulates the global average.
        let mut tracker = RateTracker::new(0.0);
        tracker.on_block(1000, 0.0);
        assert_eq!(tracker.rate_samples, 0);
        for i in 1..=49 {
            tracker.on_block(1000, f64::from(i) * 0.02);
        }
        assert_eq!(tracker.rate_samples, 0);
        tracker.on_block(1000, 1.0);
        // 50 blocks * 1000 samples over 1 s → rate 50_000; EWMA from
        // 0.0 → 0.2 * 50_000 = 10_000.
        assert_eq!(tracker.rate_samples, 1);
        assert!((tracker.average_rate - 10_000.0).abs() < 1.0);
        assert!((tracker.global_average_rate - 10_000.0).abs() < 1.0);
    }

    #[test]
    fn a_rate_is_measured_once_a_window_is_complete() {
        // The tracker starts from the nominal rate, which nothing has
        // measured (#240).
        let mut tracker = RateTracker::new(6_000_000.0);
        assert_eq!(tracker.measured_rate(), None);
        tracker.on_block(1000, 0.0);
        for i in 1..=49 {
            tracker.on_block(1000, f64::from(i) * 0.02);
        }
        assert_eq!(tracker.measured_rate(), None);
        tracker.on_block(1000, 1.0);
        // 50_000 per second over the window: 6_000_000 moves a fifth of
        // the way there.
        let rate = tracker.measured_rate().expect("one window");
        assert!((rate - 4_810_000.0).abs() < 1.0, "{rate}");
    }

    #[test]
    fn frame_count_matches_c_sample_count() {
        // IQ types count pairs; real types count elements; RAW counts
        // the samples behind the bytes (12-bit packed or 16-bit words).
        let f = [0.0f32; 8];
        assert_eq!(
            frame_count(&Samples::Float32(&f), SampleType::Float32Iq, false),
            4
        );
        assert_eq!(
            frame_count(&Samples::Float32(&f), SampleType::Float32Real, false),
            8
        );
        let i = [0i16; 8];
        assert_eq!(
            frame_count(&Samples::Int16(&i), SampleType::Int16Iq, false),
            4
        );
        assert_eq!(
            frame_count(&Samples::Int16(&i), SampleType::Int16Real, false),
            8
        );
        let u = [0u16; 8];
        assert_eq!(
            frame_count(&Samples::Uint16(&u), SampleType::Uint16Real, false),
            8
        );
        let raw = [0u8; 12];
        assert_eq!(frame_count(&Samples::Raw(&raw), SampleType::Raw, true), 8);
        assert_eq!(frame_count(&Samples::Raw(&raw), SampleType::Raw, false), 6);
    }

    #[test]
    fn extend_sample_bytes_serializes_little_endian() {
        // rx_callback writes the sample buffer's raw memory; the wire
        // and WAV formats are little-endian.
        let mut out = Vec::new();
        extend_sample_bytes(&mut out, &Samples::Int16(&[1, -2]));
        assert_eq!(out, [1, 0, 0xFE, 0xFF]);
        out.clear();
        extend_sample_bytes(&mut out, &Samples::Uint16(&[0x1234]));
        assert_eq!(out, [0x34, 0x12]);
        out.clear();
        extend_sample_bytes(&mut out, &Samples::Float32(&[1.0]));
        assert_eq!(out, 1.0f32.to_le_bytes());
        out.clear();
        extend_sample_bytes(&mut out, &Samples::Raw(&[9, 8, 7]));
        assert_eq!(out, [9, 8, 7]);
    }
}
