//! Floating-point IQ converter, a faithful port of
//! `iqconverter_float.c` from `airspyone_host` at the all-MIT
//! reference revision `bd15be38` (MIT License, Copyright (C) 2014,
//! Youssef Touil — full license text in `iqconverter_int16.rs` and
//! NOTICE; both converters share it).
//!
//! Pipeline (interleaved in place, like the int16 twin): scalar DC
//! removal → fs/4 translation (center-tap scaling on the Q phases) →
//! half-band FIR on I + compensating delay on Q. The reference builds
//! on Linux/GCC compile the scalar paths (neither `USE_SSE2` nor
//! `FIR_STANDARD` is defined there), and with the stock 47-tap kernel
//! (`len` = 24) the FIR dispatch selects `fir_interleaved_24`, whose
//! symmetric-pair summation order this port reproduces term for term
//! so results stay bit-exact against the golden vectors.

use crate::filters::{DELAY_LEN, FIR_LEN, FLOAT_CENTER, HB_KERNEL_FLOAT};

/// `SIZE_FACTOR` (`iqconverter_float.c`) — FIR queue length multiplier
/// (note: 32 here, unlike the int16 converter's 16).
const SIZE_FACTOR: usize = 32;

/// `SCALE` (`iqconverter_float.c`) — the DC-removal averaging factor.
const DC_SCALE: f32 = 0.01;

/// `iqconverter_float_t` — the converter's persistent state.
#[derive(Debug)]
pub(crate) struct IqConverterFloat {
    /// Sliding history for the even-indexed taps on I.
    fir_queue: Box<[f32; FIR_LEN * SIZE_FACTOR]>,
    delay_line: [f32; DELAY_LEN],
    fir_index: usize,
    delay_index: usize,
    /// `avg` — the DC-removal running average.
    avg: f32,
}

impl Default for IqConverterFloat {
    fn default() -> Self {
        Self {
            fir_queue: Box::new([0.0; FIR_LEN * SIZE_FACTOR]),
            delay_line: [0.0; DELAY_LEN],
            fir_index: 0,
            delay_index: 0,
            avg: 0.0,
        }
    }
}

impl IqConverterFloat {
    /// C's `fir_interleaved_24` sums symmetric pairs from the outside
    /// in. Preserve its left-to-right order for bit-exact float output.
    fn fir_interleaved(&mut self, samples: &mut [f32]) {
        let mut fir_index = self.fir_index;
        for i in (0..samples.len()).step_by(2) {
            self.fir_queue[fir_index] = samples[i];
            let queue = &self.fir_queue[fir_index..fir_index + FIR_LEN];

            let mut acc = 0.0f32;
            for k in 0..FIR_LEN / 2 {
                acc += HB_KERNEL_FLOAT[2 * k] * (queue[k] + queue[FIR_LEN - 1 - k]);
            }
            samples[i] = acc;

            if fir_index == 0 {
                fir_index = FIR_LEN * (SIZE_FACTOR - 1);
                self.fir_queue.copy_within(0..FIR_LEN - 1, fir_index + 1);
            } else {
                fir_index -= 1;
            }
        }
        self.fir_index = fir_index;
    }

    /// `delay_interleaved` over the Q (odd) samples.
    fn delay_interleaved(&mut self, samples: &mut [f32]) {
        let half_len = self.delay_line.len();
        let mut index = self.delay_index;
        for i in (1..samples.len()).step_by(2) {
            core::mem::swap(&mut self.delay_line[index], &mut samples[i]);
            index += 1;
            if index >= half_len {
                index = 0;
            }
        }
        self.delay_index = index;
    }

    /// `remove_dc`: running-average DC removal.
    fn remove_dc(&mut self, samples: &mut [f32]) {
        let mut avg = self.avg;
        for s in samples.iter_mut() {
            *s -= avg;
            avg += DC_SCALE * *s;
        }
        self.avg = avg;
    }

    /// `translate_fs_4` (scalar path): phases `[-1, -hbc, +1, +hbc]`
    /// per 4 samples. C's `i < len / 4` loop simply skips a partial
    /// tail (no overrun here, unlike the int16 twin).
    fn translate_fs_4(&mut self, samples: &mut [f32]) {
        let (chunks, _) = samples.as_chunks_mut::<4>();
        for chunk in chunks {
            chunk[0] = -chunk[0];
            chunk[1] = -chunk[1] * FLOAT_CENTER;
            // chunk[2] unchanged
            chunk[3] *= FLOAT_CENTER;
        }
        self.fir_interleaved(samples);
        self.delay_interleaved(samples);
    }

    /// `iqconverter_float_process`: in-place conversion (interleaved
    /// I/Q output, like the int16 twin).
    pub(crate) fn process(&mut self, samples: &mut [f32]) {
        self.remove_dc(samples);
        self.translate_fs_4(samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_vectors::{SCENARIOS, load_scenario};

    /// `(word - 2048) * SAMPLE_SCALE` — the consumer's float input
    /// conversion, mirroring the harness.
    #[allow(clippy::cast_precision_loss)]
    fn to_f32(words: &[u16]) -> Vec<f32> {
        words
            .iter()
            .map(|&w| (i32::from(w) - 2048) as f32 * (1.0 / 2048.0))
            .collect()
    }

    #[test]
    fn matches_c_golden_vectors_bit_for_bit() {
        for name in SCENARIOS {
            let v = load_scenario(name);
            assert_eq!(v.input.len(), v.float.len(), "{name}: fixture lengths");
            assert_eq!(v.input.len() % 2048, 0, "{name}: block alignment");
            let mut cnv = IqConverterFloat::default();
            let mut samples = to_f32(&v.input);
            for (bi, (block, expected)) in samples
                .chunks_mut(2048)
                .zip(v.float.chunks(2048))
                .enumerate()
            {
                cnv.process(block);
                for (i, (got, want)) in block.iter().zip(expected.iter()).enumerate() {
                    assert!(
                        got.to_bits() == want.to_bits(),
                        "{name} block {bi} sample {i}: got {got:e} ({:#010x}) want {want:e} ({:#010x})",
                        got.to_bits(),
                        want.to_bits()
                    );
                }
            }
        }
    }
}
