//! Shared logic for the `airspy_rx` binary, ported from
//! `airspy-tools/src/airspy_rx.c`: WAV header handling,
//! argument parsing helpers, transfer byte accounting, and the
//! streaming-rate tracker. Everything here is hardware-free and
//! unit-tested; the binary wires it to a live device.

use libairspy_rs::Samples;
use libairspy_rs::commands::SampleType;

pub use crate::parse_u32;
use crate::wav::WavParams;

/// `FREQ_ONE_MHZ` in `airspy_rx.c`.
pub const FREQ_ONE_MHZ: u32 = 1_000_000;
/// `DEFAULT_FREQ_HZ` (900 MHz) in `airspy_rx.c`.
pub const DEFAULT_FREQ_HZ: u32 = 900_000_000;
/// `FREQ_HZ_MIN` (24 MHz) in `airspy_rx.c`.
pub const FREQ_HZ_MIN: u32 = 24_000_000;
/// `FREQ_HZ_MAX` in `airspy_rx.c` — "1900MHz (officially 1750MHz)".
pub const FREQ_HZ_MAX: u32 = 1_900_000_000;
/// `DEFAULT_VGA_IF_GAIN` in `airspy_rx.c`.
pub const DEFAULT_VGA_IF_GAIN: u32 = 5;
/// `DEFAULT_LNA_GAIN` in `airspy_rx.c`.
pub const DEFAULT_LNA_GAIN: u32 = 1;
/// `DEFAULT_MIXER_GAIN` in `airspy_rx.c`.
pub const DEFAULT_MIXER_GAIN: u32 = 5;
/// `VGA_GAIN_MAX` in `airspy_rx.c`.
pub const VGA_GAIN_MAX: u32 = 15;
/// `MIXER_GAIN_MAX` in `airspy_rx.c`.
pub const MIXER_GAIN_MAX: u32 = 15;
/// `LNA_GAIN_MAX` in `airspy_rx.c`.
pub const LNA_GAIN_MAX: u32 = 14;
/// `LINEARITY_GAIN_MAX` in `airspy_rx.c`.
pub const LINEARITY_GAIN_MAX: u32 = 21;
/// `SENSITIVITY_GAIN_MAX` in `airspy_rx.c`.
pub const SENSITIVITY_GAIN_MAX: u32 = 21;
/// `BIAST_MAX` in `airspy_rx.c`.
pub const BIAST_MAX: u32 = 1;
/// `FD_BUFFER_SIZE` in `airspy_rx.c` — the `setvbuf` output buffer.
pub const FD_BUFFER_SIZE: usize = 16 * 1024;

/// `unpack_samples` in airspy.c advances eight samples per three
/// little-endian 32-bit words. Some samples span word boundaries.
const PACKED_GROUP_SAMPLES: u64 = 8;
const PACKED_GROUP_BYTES: u64 = 12;

/// The per-buffer window of the C rate average (`buffer_count == 50`
/// in `rx_callback`).
const RATE_WINDOW_BUFFERS: u32 = 50;
/// The EWMA weight in `rx_callback`'s
/// `average_rate += 0.2f * (rate - average_rate)`.
const RATE_EWMA_WEIGHT: f32 = 0.2;

/// Accumulate a hex significand (digits around an optional point).
/// Returns `(mantissa, scale, consumed)` where `scale` is a binary
/// exponent correction: digits beyond f64 precision shift the scale
/// up instead of overflowing the mantissa, and fraction digits shift
/// it down — so a long token like `0x1` + 300 zeros + `p-1193` keeps
/// its value (128.0) instead of degenerating to `inf * 0 = NaN`.
/// `None` when no hex digit is present (strtod's no-conversion case).
fn hex_significand(bytes: &[u8]) -> Option<(f64, i32, usize)> {
    /// Beyond 2^52 another hex digit no longer fits f64's mantissa.
    const MANTISSA_CAP: f64 = 4_503_599_627_370_496.0; // 2^52
    let mut mantissa = 0.0f64;
    let mut scale = 0i32;
    let mut digits = 0usize;
    let mut pos = 0usize;
    while let Some(d) = bytes.get(pos).and_then(|b| char::from(*b).to_digit(16)) {
        if mantissa < MANTISSA_CAP {
            mantissa = mantissa * 16.0 + f64::from(d);
        } else {
            // The digit is below f64 precision; keep its place value.
            scale = scale.saturating_add(4);
        }
        digits += 1;
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'.') {
        let mut after = pos + 1;
        while let Some(d) = bytes.get(after).and_then(|b| char::from(*b).to_digit(16)) {
            if mantissa < MANTISSA_CAP {
                mantissa = mantissa * 16.0 + f64::from(d);
                scale = scale.saturating_sub(4);
            }
            // Fraction digits beyond precision are below one ulp.
            digits += 1;
            after += 1;
        }
        // The point joins the token only when digits exist at all
        // (strtod: "0x.p" has no significand and does not convert).
        if digits > 0 {
            pos = after;
        }
    }
    (digits > 0).then_some((mantissa, scale, pos))
}

/// The optional `p`/`P` binary-exponent suffix; returns the exponent,
/// or 0 when `p` is absent or followed by no digit (longest match —
/// a bare `p` is not part of the token).
fn binary_exponent(bytes: &[u8]) -> i32 {
    if !matches!(bytes.first(), Some(b'p' | b'P')) {
        return 0;
    }
    let mut pos = 1;
    let negative = match bytes.get(pos) {
        Some(b'-') => {
            pos += 1;
            true
        }
        Some(b'+') => {
            pos += 1;
            false
        }
        _ => false,
    };
    let mut exp_digits = 0usize;
    let mut value = 0i32;
    while let Some(d) = bytes.get(pos).and_then(|b| char::from(*b).to_digit(10)) {
        // Saturating: powi over/underflows to inf/0 exactly as strtod
        // does for out-of-range exponents.
        #[allow(clippy::cast_possible_wrap)]
        let d = d as i32;
        value = value.saturating_mul(10).saturating_add(d);
        exp_digits += 1;
        pos += 1;
    }
    if exp_digits == 0 {
        return 0;
    }
    if negative { -value } else { value }
}

/// C99's `0x` significand with an optional `p`/`P` binary exponent
/// (`strtod` accepts e.g. `0x1p10` = 1024.0 and `0x1A` = 26.0):
/// the significand's scale correction and the exponent combine into
/// one `powi`. `None` when no hex digit follows the prefix —
/// strtod's longest match is then the bare `0`.
fn hex_float_prefix(bytes: &[u8]) -> Option<f64> {
    let (mantissa, scale, consumed) = hex_significand(bytes)?;
    let exponent = binary_exponent(&bytes[consumed..]);
    Some(mantissa * 2.0f64.powi(exponent.saturating_add(scale)))
}

/// `strtod(s, NULL)`'s longest-valid-prefix parse over the forms the
/// tool sees: optional whitespace and sign, then either a decimal
/// significand with an optional `e` exponent or a C99 `0x` hex float
/// with an optional `p` binary exponent. The `inf`/`nan` spellings
/// are not recognized (they parse as 0; both 0 and the C values fail
/// the frequency range check identically).
fn strtod_prefix(s: &str) -> f64 {
    let trimmed = s.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
    let bytes = trimmed.as_bytes();
    let mut pos = 0;
    let negative = bytes.first() == Some(&b'-');
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'0')
        && matches!(bytes.get(pos + 1), Some(b'x' | b'X'))
        && let Some(value) = hex_float_prefix(&bytes[pos + 2..])
    {
        return if negative { -value } else { value };
    }
    let int_digits = bytes[pos..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    pos += int_digits;
    let mut frac_digits = 0;
    if bytes.get(pos) == Some(&b'.') {
        frac_digits = bytes[pos + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        pos += 1 + frac_digits;
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0.0;
    }
    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        let mut exp_pos = pos + 1;
        if matches!(bytes.get(exp_pos), Some(b'+' | b'-')) {
            exp_pos += 1;
        }
        let exp_digits = bytes[exp_pos..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        // The exponent is only part of the number when at least one
        // digit follows, matching strtod's longest-match rule.
        if exp_digits > 0 {
            pos = exp_pos + exp_digits;
        }
    }
    trimmed[..pos].parse().unwrap_or(0.0)
}

/// The `-f` branch in `airspy_rx.c` `main()`: `strtod(optarg, NULL) *
/// FREQ_ONE_MHZ`, with results above `FREQ_HZ_MAX` becoming
/// `UINT_MAX` so the later range check rejects them. (Rust's
/// saturating float→int cast replaces C's out-of-range cast UB; both
/// land outside the accepted range.)
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn parse_freq_mhz(s: &str) -> u32 {
    let freq_hz = strtod_prefix(s) * f64::from(FREQ_ONE_MHZ);
    if freq_hz <= f64::from(FREQ_HZ_MAX) {
        freq_hz as u32
    } else {
        u32::MAX
    }
}

/// Compute the uncapped `-n` byte count from the output format.
///
/// Unlike `airspy_rx.c`, count unpacked RAW as 16-bit words and require
/// whole eight-sample groups for packed RAW. A byte prefix can omit
/// high bits of a little-endian word needed to decode the last sample.
///
/// # Errors
///
/// Rejects partial packed RAW groups and counts above the largest
/// complete output that fits in `u64` bytes, before any WAV size cap.
pub fn bytes_to_xfer(
    samples_to_xfer: u64,
    sample_type: SampleType,
    packing: bool,
) -> Result<u64, String> {
    let (group_samples, group_bytes) = match sample_type {
        SampleType::Raw if packing => (PACKED_GROUP_SAMPLES, PACKED_GROUP_BYTES),
        SampleType::Raw => (1, u64::from(u16::BITS / u8::BITS)),
        _ => (
            1,
            u64::from(WavParams::for_sample_type(sample_type).block_align()),
        ),
    };
    // Each group has at least one byte per sample. Divide first so
    // both the sample limit and the validated byte count fit in u64.
    let max = u64::MAX / group_bytes * group_samples;
    if samples_to_xfer > max {
        return Err(format!(
            "argument error: num_samples must be at most {max} for this output format"
        ));
    }
    if !samples_to_xfer.is_multiple_of(group_samples) {
        return Err(format!(
            "argument error: num_samples must be a multiple of {group_samples} for packed RAW (-t 5 -p 1)"
        ));
    }
    Ok(samples_to_xfer / group_samples * group_bytes)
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

/// The `-n` limiting from `rx_callback` in `airspy_rx.c`: clamp the
/// block to the remaining budget and deduct what will be written.
/// Returns the byte count to write; `None` means unlimited.
#[allow(clippy::cast_possible_truncation)]
pub fn apply_byte_budget(remaining: &mut Option<u64>, block_len: usize) -> usize {
    let Some(remaining) = remaining.as_mut() else {
        return block_len;
    };
    // C: if (bytes_to_write >= bytes_to_xfer) bytes_to_write =
    // bytes_to_xfer; bytes_to_xfer -= bytes_to_write;
    let bytes_to_write = if block_len as u64 >= *remaining {
        *remaining as usize
    } else {
        block_len
    };
    *remaining -= bytes_to_write as u64;
    bytes_to_write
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
    fn parse_freq_mhz_uses_strtod_prefix_semantics() {
        // The -f branch: strtod(optarg, NULL) * 1e6, then values above
        // FREQ_HZ_MAX become UINT_MAX (rejected by the later range
        // check); strtod parses the longest valid prefix and yields 0
        // when nothing parses.
        assert_eq!(parse_freq_mhz("100"), 100_000_000);
        assert_eq!(parse_freq_mhz("0.1"), 100_000);
        assert_eq!(parse_freq_mhz("12.5e1"), 125_000_000);
        assert_eq!(parse_freq_mhz(" 100"), 100_000_000);
        assert_eq!(parse_freq_mhz("100abc"), 100_000_000);
        assert_eq!(parse_freq_mhz("1900"), 1_900_000_000);
        assert_eq!(parse_freq_mhz("2000"), u32::MAX);
        assert_eq!(parse_freq_mhz("abc"), 0);
        assert_eq!(parse_freq_mhz(""), 0);
        // A negative parse cannot reach the valid range either way.
        assert!(parse_freq_mhz("-100") < FREQ_HZ_MIN);
    }

    #[test]
    fn parse_freq_mhz_accepts_c99_hex_floats() {
        // strtod accepts the C99 hexadecimal form: 0x1p10 = 1024.0
        // (so -f 0x1p10 is a valid 1024 MHz in the C tool), 0x1A = 26.0
        // (binary exponent optional), 0x.8p1 = 1.0.
        assert_eq!(parse_freq_mhz("0x1p10"), 1_024_000_000);
        assert_eq!(parse_freq_mhz("0x1A"), 26_000_000);
        assert_eq!(parse_freq_mhz("0x.8p1"), 1_000_000);
        // Longest match: a bare `p` or trailing garbage is not
        // consumed.
        assert_eq!(parse_freq_mhz("0x1Ap"), 26_000_000);
        assert_eq!(parse_freq_mhz("0x1p1zz"), 2_000_000);
        assert_eq!(parse_freq_mhz("0x1p+4"), 16_000_000);
        // No hex digit after 0x: strtod's longest match is the bare
        // leading zero.
        assert_eq!(parse_freq_mhz("0xp3"), 0);
        assert_eq!(parse_freq_mhz("0x.p3"), 0);
        // Sign applies; negatives cannot reach the valid range.
        assert!(parse_freq_mhz("-0x1p10") < FREQ_HZ_MIN);
        // Out-of-range binary exponents saturate like strtod's
        // overflow (rejected by the caller's range check either way).
        assert_eq!(parse_freq_mhz("0x1p99999"), u32::MAX);
        // A long significand must not overflow before the exponent
        // applies: 0x1 followed by 300 zeros with p-1193 is exactly
        // 2^(1200 - 1193) = 128.0, i.e. a valid 128 MHz.
        let long = format!("0x1{}p-1193", "0".repeat(300));
        assert_eq!(parse_freq_mhz(&long), 128_000_000);
        // The same shifting on the fraction side: a long fraction
        // tail below precision does not disturb the value.
        let frac = format!("0x1.{}p3", "0".repeat(300));
        assert_eq!(parse_freq_mhz(&frac), 8_000_000);
    }

    #[test]
    fn raw_size_requires_whole_wire_groups_only_when_packed() {
        assert_eq!(bytes_to_xfer(1000, SampleType::Raw, false), Ok(2000));
        assert_eq!(bytes_to_xfer(1000, SampleType::Raw, true), Ok(1500));
        assert_eq!(bytes_to_xfer(3, SampleType::Raw, false), Ok(6));
        let error = bytes_to_xfer(3, SampleType::Raw, true).expect_err("partial group");
        assert!(error.contains("multiple of 8"), "{error}");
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
    fn apply_byte_budget_clamps_and_deducts_like_c() {
        // No -n: everything is written, nothing tracked.
        let mut unlimited = None;
        assert_eq!(apply_byte_budget(&mut unlimited, 4096), 4096);
        assert_eq!(unlimited, None);
        // Budget larger than the block: full write, deducted.
        let mut remaining = Some(10_000u64);
        assert_eq!(apply_byte_budget(&mut remaining, 4096), 4096);
        assert_eq!(remaining, Some(5904));
        // Budget smaller than the block: clamp, then exhausted.
        let mut remaining = Some(100u64);
        assert_eq!(apply_byte_budget(&mut remaining, 4096), 100);
        assert_eq!(remaining, Some(0));
        // Exhausted budget writes nothing.
        assert_eq!(apply_byte_budget(&mut remaining, 4096), 0);
        assert_eq!(remaining, Some(0));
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
