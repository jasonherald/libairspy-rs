//! `Si5351C` multisynth layout and frequency calculations from
//! `dump_multisynth_config` in `airspy_si5351c.c`.

use libairspy_rs::{Error, Result};

// MS0 through MS5 each occupy eight consecutive registers starting at 42.
const FRACTIONAL_BASE: u8 = 42;
const FRACTIONAL_STRIDE: u8 = 8;
// MS6 and MS7 share registers 90 and 91 (parameters) and 92 (dividers).
const MS6: u8 = 6;
const MS7: u8 = 7;
const INTEGER_BASE: u8 = 90;
/// Number of outputs visited by `dump_configuration` in `airspy_si5351c.c`.
pub const MS_COUNT: u8 = MS7 + 1;

// R_DIV occupies three bits in either the low or high nibble.
// The two 20-bit parameters share a byte of high nibbles.
const R_DIV_MASK: u8 = 0x07;
const HIGH_NIBBLE_SHIFT: u8 = 4;
const P1_MASK: u32 = 0x3_ffff;
const P2_P3_MASK: u32 = 0xf_ffff;

/// `div_lut` in `dump_multisynth_config`, indexed by the three-bit `R_DIV`.
pub const DIV_LUT: [u32; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

// The C tool assumes an 800 MHz PLL. Its fractional formula uses double
// precision and its integer formula uses single precision.
const PLL_FREQ_MHZ: f64 = 800.0;
const PLL_FREQ_MHZ_F32: f32 = 800.0;
// The fractional denominator is (P1 * P3 + P2 + 512 * P3) / (128 * P3).
const P1_OFFSET: f64 = 512.0;
const P1_SCALE: f64 = 128.0;

/// The fractional parameters decoded from one MS0–MS5 block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsParams {
    /// The 18-bit P1 field.
    pub p1: u32,
    /// The 20-bit P2 field.
    pub p2: u32,
    /// The 20-bit P3 field. Zero suppresses the frequency display.
    pub p3: u32,
    /// The three-bit `R_DIV` index into [`DIV_LUT`].
    pub r_div: u32,
}

/// Raw fields to display even when the denominator is zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Multisynth {
    /// MS0 through MS5.
    Fractional(MsParams),
    /// MS6 or MS7.
    Integer {
        /// The selected output's integer parameter.
        p1_int: u8,
        /// The selected output's three-bit `R_DIV` index.
        r_div: u32,
    },
}

/// Decode the eight bytes of a fractional block in register order.
pub fn ms_params(parameters: &[u8; FRACTIONAL_STRIDE as usize]) -> MsParams {
    let [
        p3_mid,
        p3_low,
        control,
        p1_mid,
        p1_low,
        shared,
        p2_mid,
        p2_low,
    ] = *parameters;
    MsParams {
        p1: u32::from_be_bytes([0, control, p1_mid, p1_low]) & P1_MASK,
        p2: u32::from_be_bytes([0, shared, p2_mid, p2_low]) & P2_P3_MASK,
        p3: u32::from_be_bytes([0, shared >> HIGH_NIBBLE_SHIFT, p3_mid, p3_low]),
        r_div: u32::from((control >> HIGH_NIBBLE_SHIFT) & R_DIV_MASK),
    }
}

fn read_block<const N: usize>(
    base: u8,
    read: &mut impl FnMut(u8) -> Result<u8>,
) -> Result<[u8; N]> {
    let mut registers = base..=u8::MAX;
    let mut bytes = [0; N];
    for byte in &mut bytes {
        *byte = read(registers.next().ok_or(Error::InvalidParam)?)?;
    }
    Ok(bytes)
}

/// Read one multisynth in C register order. MS6 and MS7 each read the
/// shared block afresh. Reject an unknown output before the first read.
pub fn read_multisynth(number: u8, read: &mut impl FnMut(u8) -> Result<u8>) -> Result<Multisynth> {
    match number {
        0..MS6 => {
            let base = FRACTIONAL_BASE + number * FRACTIONAL_STRIDE;
            Ok(Multisynth::Fractional(ms_params(&read_block(base, read)?)))
        }
        MS6 | MS7 => {
            let [ms6, ms7, dividers] = read_block(INTEGER_BASE, read)?;
            let (p1_int, bits) = if number == MS6 {
                (ms6, dividers)
            } else {
                (ms7, dividers >> HIGH_NIBBLE_SHIFT)
            };
            Ok(Multisynth::Integer {
                p1_int,
                r_div: u32::from(bits & R_DIV_MASK),
            })
        }
        _ => Err(Error::InvalidParam),
    }
}

/// Return the output divider or [`Error::InvalidParam`] for an index outside 0..=7.
pub fn output_divider(r_div: u32) -> Result<u32> {
    let index = usize::try_from(r_div).map_err(|_| Error::InvalidParam)?;
    DIV_LUT.get(index).copied().ok_or(Error::InvalidParam)
}

/// MS0–MS5 frequency in MHz. Reject out-of-range fields and zero P3,
/// including for parameters constructed directly by a caller.
pub fn ms_output_mhz(params: &MsParams) -> Result<f64> {
    if params.p1 > P1_MASK || params.p2 > P2_P3_MASK || !(1..=P2_P3_MASK).contains(&params.p3) {
        return Err(Error::InvalidParam);
    }
    let output = output_divider(params.r_div)?;
    // Both products are exact in f64 over the full 20-bit P3 range.
    let p3 = f64::from(params.p3);
    let divider =
        (f64::from(params.p1) * p3 + f64::from(params.p2) + P1_OFFSET * p3) / (P1_SCALE * p3);
    Ok((PLL_FREQ_MHZ / divider) / f64::from(output))
}

/// MS6/MS7 frequency in MHz. Reject zero P1 and invalid `R_DIV` indices.
/// Keep both divisions in f32 as in the original C tool.
pub fn ms_int_output_mhz(p1_int: u8, r_div: u32) -> Result<f32> {
    if p1_int == 0 {
        return Err(Error::InvalidParam);
    }
    // All entries in DIV_LUT are powers of two no larger than 128.
    #[allow(clippy::cast_precision_loss)]
    let output = output_divider(r_div)? as f32;
    Ok((PLL_FREQ_MHZ_F32 / f32::from(p1_int)) / output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multisynth_params_decode_c_bit_packing() {
        // dump_multisynth_config in airspy_si5351c.c: an 800/20 MHz
        // divider (40) encodes as p1 = 128*40 - 512 = 4608, p2 = 0,
        // p3 = 1, r_div = 0.
        let params = ms_params(&[0x00, 0x01, 0x00, 0x12, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(
            (params.p1, params.p2, params.p3, params.r_div),
            (4608, 0, 1, 0)
        );
        let mhz = ms_output_mhz(&params).expect("valid divider");
        assert!((mhz - 20.0).abs() < 1e-9);

        // Bit packing across fields: p1 spans params[2..5], p2 low
        // nibble of [5] plus [6..8], p3 high nibble of [5] plus
        // [0..2], r_div bits 4..7 of [2].
        let params = ms_params(&[0x00, 0x01, 0x32, 0x03, 0x04, 0x15, 0x06, 0x07]);
        assert_eq!(params.p1, (0x02 << 16) | (0x03 << 8) | 0x04);
        assert_eq!(params.p2, (0x05 << 16) | (0x06 << 8) | 0x07);
        assert_eq!(params.p3, (0x1 << 16) | 0x01);
        assert_eq!(params.r_div, 3);
    }

    #[test]
    fn divider_bounds_apply_to_both_frequency_helpers() {
        let params = MsParams {
            p1: 4608,
            p2: 0,
            p3: 1,
            r_div: 7,
        };
        assert_eq!(output_divider(7).expect("last index"), 128);
        assert!((ms_output_mhz(&params).expect("MS5") - 0.15625).abs() < f64::EPSILON);
        assert!((ms_int_output_mhz(40, 7).expect("MS6") - 0.15625).abs() < f32::EPSILON);

        for r_div in [8, 256, u32::MAX] {
            assert!(matches!(output_divider(r_div), Err(Error::InvalidParam)));
            assert!(matches!(
                ms_output_mhz(&MsParams { r_div, ..params }),
                Err(Error::InvalidParam)
            ));
            assert!(matches!(
                ms_int_output_mhz(40, r_div),
                Err(Error::InvalidParam)
            ));
        }
    }

    #[test]
    fn zero_denominators_and_oversized_fields_are_rejected() {
        let max = ms_params(&[0xff; 8]);
        assert_eq!(
            (max.p1, max.p2, max.p3, max.r_div),
            (0x3_ffff, 0xf_ffff, 0xf_ffff, 7)
        );
        assert!(ms_output_mhz(&max).expect("maximum fields").is_finite());
        for invalid in [
            ms_params(&[0; 8]),
            MsParams { p3: 0, ..max },
            MsParams {
                p1: max.p1 + 1,
                ..max
            },
            MsParams {
                p2: max.p2 + 1,
                ..max
            },
            MsParams {
                p3: max.p3 + 1,
                ..max
            },
            MsParams {
                p3: u32::MAX,
                ..max
            },
        ] {
            assert!(
                matches!(ms_output_mhz(&invalid), Err(Error::InvalidParam)),
                "{invalid:?}"
            );
        }
        assert!(matches!(ms_int_output_mhz(0, 0), Err(Error::InvalidParam)));
    }

    #[test]
    fn multisynth_reads_stop_at_ms7() {
        // airspy_si5351c.c, dump_multisynth_config (lines 184–188)
        // and dump_configuration (line 209).
        const EXPECTED_REGISTERS: [u8; 3] = [90, 91, 92];
        const FIRST_INVALID: u8 = 8;
        let mut reads = Vec::new();
        let mut read = |register| {
            reads.push(register);
            Ok(0)
        };
        read_multisynth(MS7, &mut read).expect("last output");
        for number in [FIRST_INVALID, u8::MAX] {
            let result = read_multisynth(number, &mut read);
            assert!(matches!(result, Err(Error::InvalidParam)));
        }
        assert_eq!(reads, EXPECTED_REGISTERS);
    }

    #[test]
    fn integer_multisynth_matches_c_float_math() {
        // MS6/MS7 use float (not double) math in C:
        // (800.0f / parms) / div_lut[r_div].
        assert!((ms_int_output_mhz(40, 0).expect("valid divider") - 20.0).abs() < 1e-6);
        assert!((ms_int_output_mhz(40, 1).expect("valid divider") - 10.0).abs() < 1e-6);
        // div_lut is the power-of-two table {1,2,4,...,128}.
        assert_eq!(DIV_LUT, [1, 2, 4, 8, 16, 32, 64, 128]);
    }
}
