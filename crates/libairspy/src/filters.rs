//! Half-band FIR kernels transcribed from `filters.h` of
//! `airspyone_host` at the all-MIT reference revision `bd15be38`
//! (MIT License, Copyright (C) 2014, Youssef Touil — see NOTICE).

/// Both stock half-band filters in `filters.h` have 47 taps.
const KERNEL_LEN: usize = 47;

/// The I branch uses the 24 even-indexed taps, including both endpoints.
pub(crate) const FIR_LEN: usize = KERNEL_LEN.div_ceil(2);

/// The Q branch uses only the center tap and a 12-sample delay.
pub(crate) const DELAY_LEN: usize = FIR_LEN / 2;
pub(crate) const FLOAT_CENTER: f32 = HB_KERNEL_FLOAT[KERNEL_LEN / 2];

/// `HB_KERNEL_INT16` (filters.h) — Q15 half-band low-pass taps; every
/// odd tap is zero apart from the center (16384 = 0.5 in Q15).
#[rustfmt::skip]
pub(crate) const HB_KERNEL_INT16: [i16; KERNEL_LEN] = [
    -33, 0, 56, 0, -100, 0, 166, 0, -259, 0, 389, 0, -571, 0, 829, 0,
    -1220, 0, 1885, 0, -3353, 0, 10389, 16384, 10389, 0, -3353, 0,
    1885, 0, -1220, 0, 829, 0, -571, 0, 389, 0, -259, 0, 166, 0,
    -100, 0, 56, 0, -33,
];

/// `HB_KERNEL_FLOAT` (`filters.h`) — the same half-band low-pass in
/// float. The C initializers are unsuffixed double literals narrowed
/// to float; the `f64 → f32` casts and full-precision digits
/// reproduce that exact conversion path (hence the precision allow).
#[allow(clippy::cast_possible_truncation, clippy::excessive_precision)]
#[rustfmt::skip]
pub(crate) const HB_KERNEL_FLOAT: [f32; KERNEL_LEN] = [
    -0.000_998_606_272_947_510_f64 as f32, 0.0,
    0.001_695_637_278_417_295_f64 as f32, 0.0,
    -0.003_054_430_179_754_289_f64 as f32, 0.0,
    0.005_055_504_379_767_936_f64 as f32, 0.0,
    -0.007_901_319_195_893_647_f64 as f32, 0.0,
    0.011_873_357_051_047_719_f64 as f32, 0.0,
    -0.017_411_159_379_930_066_f64 as f32, 0.0,
    0.025_304_817_427_568_772_f64 as f32, 0.0,
    -0.037_225_225_204_559_217_f64 as f32, 0.0,
    0.057_533_286_997_004_301_f64 as f32, 0.0,
    -0.102_327_462_004_259_350_f64 as f32, 0.0,
    0.317_034_472_508_947_400_f64 as f32,
    0.5,
    0.317_034_472_508_947_400_f64 as f32, 0.0,
    -0.102_327_462_004_259_350_f64 as f32, 0.0,
    0.057_533_286_997_004_301_f64 as f32, 0.0,
    -0.037_225_225_204_559_217_f64 as f32, 0.0,
    0.025_304_817_427_568_772_f64 as f32, 0.0,
    -0.017_411_159_379_930_066_f64 as f32, 0.0,
    0.011_873_357_051_047_719_f64 as f32, 0.0,
    -0.007_901_319_195_893_647_f64 as f32, 0.0,
    0.005_055_504_379_767_936_f64 as f32, 0.0,
    -0.003_054_430_179_754_289_f64 as f32, 0.0,
    0.001_695_637_278_417_295_f64 as f32, 0.0,
    -0.000_998_606_272_947_510_f64 as f32,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_kernels_match_the_i_and_q_branches() {
        assert_eq!(FIR_LEN, 24);
        assert_eq!(DELAY_LEN, 12);
        // Only the center survives on Q. The int16 converter applies
        // this gain with a right shift during fs/4 translation.
        for i in (1..KERNEL_LEN).step_by(2) {
            let center = i == KERNEL_LEN / 2;
            assert_eq!(
                HB_KERNEL_INT16[i],
                if center { 16384 } else { 0 },
                "tap {i}"
            );
            let expected: f32 = if center { 0.5 } else { 0.0 };
            assert_eq!(HB_KERNEL_FLOAT[i].to_bits(), expected.to_bits(), "tap {i}");
        }
    }

    #[test]
    fn even_taps_are_symmetric_for_pairwise_accumulation() {
        for i in (0..KERNEL_LEN / 2).step_by(2) {
            let mirror = KERNEL_LEN - 1 - i;
            assert_eq!(
                HB_KERNEL_FLOAT[i].to_bits(),
                HB_KERNEL_FLOAT[mirror].to_bits(),
                "tap {i}"
            );
            assert_eq!(HB_KERNEL_INT16[i], HB_KERNEL_INT16[mirror], "tap {i}");
        }
    }
}
