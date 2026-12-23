//! Decode packed Airspy ADC words and count the samples they contain.

/// Bytes per packed 32-bit word (`uint32_t *input` in
/// `unpack_samples`, airspy.c).
const WORD_BYTES: usize = 4;
/// Input words per group (`i += 3` in `unpack_samples`, airspy.c).
const WORDS_PER_GROUP: usize = 3;
const BYTES_PER_GROUP: usize = WORDS_PER_GROUP * WORD_BYTES;
/// Samples produced per group (`j += 8` in `unpack_samples`,
/// airspy.c).
const SAMPLES_PER_GROUP: usize = 8;

/// Unpack 12-bit packed samples from the raw USB byte stream: each
/// 12-byte group (three little-endian 32-bit words) yields eight
/// 12-bit samples, bit layout transcribed from `unpack_samples`
/// (airspy.c). C casts the byte buffer to `uint32_t*` and relies on a
/// little-endian host; loading through `u32::from_le_bytes` gives the
/// identical values portably and without alignment requirements.
///
/// Any input length and output capacity are valid. Ignore trailing bytes
/// that do not complete a word. Write and return the smaller of
/// [`unpacked_sample_count`] and the output length, leaving spare slots untouched.
// Every assembled value is at most 12 bits ((0xFF << 4) | 0xF =
// 0xFFF), but clippy cannot prove it through the shift-or pairs.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn unpack_samples(input: &[u8], output: &mut [u16]) -> usize {
    let (byte_groups, _) = input.as_chunks::<BYTES_PER_GROUP>();
    let (sample_groups, _) = output.as_chunks_mut::<SAMPLES_PER_GROUP>();
    let groups = byte_groups.len().min(sample_groups.len());
    let word = |chunk: &[u8], i: usize| -> u32 {
        // Full groups have three words. Tail reads are length-checked below.
        let (words, _) = chunk.as_chunks::<WORD_BYTES>();
        words.get(i).copied().map_or(0, u32::from_le_bytes)
    };
    for (bytes, samples) in byte_groups.iter().zip(sample_groups) {
        let (w0, w1, w2) = (word(bytes, 0), word(bytes, 1), word(bytes, 2));
        // Bit expressions transcribed 1:1 from the C loop body; the
        // literal masks/shifts keep the side-by-side parity audit
        // against airspy.c trivial.
        samples[0] = ((w0 >> 20) & 0xFFF) as u16;
        samples[1] = ((w0 >> 8) & 0xFFF) as u16;
        samples[2] = (((w0 & 0xFF) << 4) | ((w1 >> 28) & 0xF)) as u16;
        samples[3] = ((w1 & 0x0FFF_0000) >> 16) as u16;
        samples[4] = ((w1 & 0xFFF0) >> 4) as u16;
        samples[5] = (((w1 & 0xF) << 8) | ((w2 & 0xFF00_0000) >> 24)) as u16;
        samples[6] = ((w2 >> 12) & 0xFFF) as u16;
        samples[7] = (w2 & 0xFFF) as u16;
    }

    // Partial tail: decode the samples fully contained in the
    // remaining in-bounds words (a 4-byte tail carries s0/s1, an
    // 8-byte tail s0..s4 of the C layout above).
    let mut written = groups * SAMPLES_PER_GROUP;
    // Same bit expressions as the group loop above (s0..s4 of the C
    // layout), applied to however many complete tail words exist.
    let tail = &input[groups * BYTES_PER_GROUP..];
    if tail.len() >= WORD_BYTES {
        let w0 = word(tail, 0);
        let mut push = |v: u32| {
            if let Some(slot) = output.get_mut(written) {
                *slot = v as u16;
                written += 1;
            }
        };
        push((w0 >> 20) & 0xFFF);
        push((w0 >> 8) & 0xFFF);
        if tail.len() >= 2 * WORD_BYTES {
            let w1 = word(tail, 1);
            push(((w0 & 0xFF) << 4) | ((w1 >> 28) & 0xF));
            push((w1 & 0x0FFF_0000) >> 16);
            push((w1 & 0xFFF0) >> 4);
            if tail.len() >= BYTES_PER_GROUP {
                // A full group landed in the tail because the output
                // bound (not the input) limited the group loop.
                let w2 = word(tail, 2);
                push(((w1 & 0xF) << 8) | ((w2 & 0xFF00_0000) >> 24));
                push((w2 >> 12) & 0xFFF);
                push(w2 & 0xFFF);
            }
        }
    }
    written
}

/// Number of complete 12-bit samples [`unpack_samples`] can decode from
/// `len` bytes with sufficient output space. Each full group yields eight
/// samples. One or two remaining complete words yield two or five more.
pub(crate) const fn unpacked_sample_count(len: usize) -> usize {
    let words = len / WORD_BYTES;
    let groups = words / WORDS_PER_GROUP;
    let tail_words = words % WORDS_PER_GROUP;
    // Divide before multiplying so even usize::MAX bytes fit. The tail
    // product is at most 2 * 8 and the total never exceeds the byte count.
    let tail_samples = tail_words.strict_mul(SAMPLES_PER_GROUP) / WORDS_PER_GROUP;
    groups
        .strict_mul(SAMPLES_PER_GROUP)
        .strict_add(tail_samples)
}

/// Test-only inverse of the unpacker: pack eight 12-bit samples
/// into three words exactly as the firmware lays them out
/// (derived by inverting the C bit expressions).
#[cfg(test)]
pub(super) fn pack_group(s: [u16; 8]) -> Vec<u8> {
    let s: Vec<u32> = s.iter().map(|&v| u32::from(v & 0x0FFF)).collect();
    let words = [
        (s[0] << 20) | (s[1] << 8) | (s[2] >> 4),
        ((s[2] & 0xF) << 28) | (s[3] << 16) | (s[4] << 4) | (s[5] >> 8),
        ((s[5] & 0xFF) << 24) | (s[6] << 12) | s[7],
    ];
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_one_group_matching_c_bit_layout() {
        let samples = [0x123, 0x456, 0x789, 0xABC, 0xDEF, 0x135, 0x790, 0x246];
        let input = pack_group(samples);
        let mut output = [0u16; 8];
        assert_eq!(unpack_samples(&input, &mut output), 8);
        assert_eq!(output, samples);
    }

    #[test]
    fn unpacks_hardcoded_fixture_derived_from_c() {
        // Independent of pack_group: words 0x12345678, 0x9ABCDEF0,
        // 0x13579BDF pushed through the C expressions by hand —
        //   s0=(w0>>20)&FFF=0x123      s1=(w0>>8)&FFF=0x456
        //   s2=((w0&FF)<<4)|(w1>>28)=0x789
        //   s3=(w1&0FFF0000)>>16=0xABC s4=(w1&FFF0)>>4=0xDEF
        //   s5=((w1&F)<<8)|(w2>>24)=0x013
        //   s6=(w2>>12)&FFF=0x579      s7=w2&FFF=0xBDF
        let input: [u8; 12] = [
            0x78, 0x56, 0x34, 0x12, // w0 LE
            0xF0, 0xDE, 0xBC, 0x9A, // w1 LE
            0xDF, 0x9B, 0x57, 0x13, // w2 LE
        ];
        let mut output = [0u16; 8];
        assert_eq!(unpack_samples(&input, &mut output), 8);
        assert_eq!(
            output,
            [0x123, 0x456, 0x789, 0xABC, 0xDEF, 0x013, 0x579, 0xBDF]
        );
    }

    #[test]
    fn unpacks_multiple_groups_in_order() {
        let a = [1, 2, 3, 4, 5, 6, 7, 8];
        let b = [0xFFF, 0, 0xAAA, 0x555, 0x0F0, 0xF0F, 0x800, 0x7FF];
        let mut input = Vec::new();
        input.extend_from_slice(&pack_group(a));
        input.extend_from_slice(&pack_group(b));
        let mut output = [0u16; 16];
        assert_eq!(unpack_samples(&input, &mut output), 16);
        assert_eq!(&output[..8], &a);
        assert_eq!(&output[8..], &b);
    }

    /// A partial group can still hold complete samples in its final words.
    #[test]
    fn decodes_partial_tail_without_overrun() {
        // A 4-byte tail yields s0/s1 and an 8-byte tail yields s0..s4.
        // C's full-group loop would read past the end of either tail.
        let mut input = pack_group([9, 8, 7, 6, 5, 4, 3, 2]);
        // 4-byte tail: w0 = 0x12345678 → s0=0x123, s1=0x456.
        input.extend_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        let mut output = [0u16; 16];
        assert_eq!(unpack_samples(&input, &mut output), 10);
        assert_eq!(&output[..8], &[9, 8, 7, 6, 5, 4, 3, 2]);
        assert_eq!(&output[8..10], &[0x123, 0x456]);

        // 8-byte tail: w0=0x12345678, w1=0x9ABCDEF0 → s0..s4.
        let mut input8 = pack_group([9, 8, 7, 6, 5, 4, 3, 2]);
        input8.extend_from_slice(&[0x78, 0x56, 0x34, 0x12, 0xF0, 0xDE, 0xBC, 0x9A]);
        let mut output = [0u16; 16];
        assert_eq!(unpack_samples(&input8, &mut output), 13);
        assert_eq!(&output[8..13], &[0x123, 0x456, 0x789, 0xABC, 0xDEF]);

        // Output shorter than available samples: tail fills what fits.
        let mut short_out = [0u16; 11];
        assert_eq!(unpack_samples(&input8, &mut short_out), 11);
        assert_eq!(&short_out[8..], &[0x123, 0x456, 0x789]);
    }

    #[test]
    fn output_bounded_decoding_fills_every_slot() {
        // With ample input, an output of 7 gets 7 samples (s0..s6 of
        // the first group), and an output of 15 gets a full group plus
        // s0..s6 of the next — the output bound, not the group shape,
        // limits what is written.
        let g1 = [0x111, 0x222, 0x333, 0x444, 0x555, 0x666, 0x777, 0x888];
        let g2 = [0x999, 0xAAA, 0xBBB, 0xCCC, 0xDDD, 0xEEE, 0xFFF, 0x123];
        let mut input = pack_group(g1);
        input.extend_from_slice(&pack_group(g2));

        let mut out7 = [0u16; 7];
        assert_eq!(unpack_samples(&input, &mut out7), 7);
        assert_eq!(out7, g1[..7]);

        let mut out15 = [0u16; 15];
        assert_eq!(unpack_samples(&input, &mut out15), 15);
        assert_eq!(&out15[..8], &g1);
        assert_eq!(&out15[8..], &g2[..7]);
    }

    // Independent of the unpacker's group masks and shifts. Consume each
    // complete little-endian word MSB first, then take whole 12-bit samples.
    fn reference_samples(input: &[u8]) -> Vec<u16> {
        let (words, _) = input.as_chunks::<4>();
        let bits: Vec<_> = words
            .iter()
            .flat_map(|word| word.iter().rev())
            .flat_map(|&byte| (0..8).rev().map(move |bit| (byte >> bit) & 1))
            .collect();
        let (samples, _) = bits.as_chunks::<12>();
        samples
            .iter()
            .map(|sample| sample.iter().fold(0, |n, &bit| (n << 1) | u16::from(bit)))
            .collect()
    }

    #[test]
    fn packed_prefixes_match_the_bitstream_at_every_output_capacity() {
        // Five groups and three trailing bytes. Vary the data across word
        // boundaries and exercise both extremes of the 12-bit mask.
        let varied: Vec<_> = (0..63_u8).map(|i| i.wrapping_mul(73)).collect();
        for input in [&varied[..], &[0xff; 63], &[0; 63]] {
            let max_capacity = reference_samples(input).len() + 1;
            let mut output = vec![u16::MAX; max_capacity + 1];
            for len in 0..=input.len() {
                let bytes = &input[..len];
                let expected = reference_samples(bytes);
                assert_eq!(unpacked_sample_count(len), expected.len(), "{len} bytes");

                for capacity in 0..=max_capacity {
                    output.fill(u16::MAX);
                    let written = unpack_samples(bytes, &mut output[..capacity]);
                    let want = capacity.min(expected.len());
                    assert_eq!(written, want, "{len} bytes, capacity {capacity}");
                    assert_eq!(&output[..written], &expected[..want]);
                    assert!(output[..written].iter().all(|&value| value <= 0x0fff));
                    assert!(output[written..].iter().all(|&value| value == u16::MAX));
                }
            }
        }
    }

    #[test]
    fn packed_counts_fit_near_the_usize_limit() {
        for len in usize::MAX - 24..=usize::MAX {
            let bits = (len as u128 / 4) * 32;
            assert_eq!(unpacked_sample_count(len) as u128, bits / 12, "{len} bytes");
        }
    }

    #[test]
    fn empty_input_or_output_writes_nothing() {
        let mut output = [0u16; 8];
        assert_eq!(unpack_samples(&[], &mut output), 0);
        assert_eq!(unpack_samples(&[1u8; 12], &mut []), 0);
    }

    #[test]
    fn all_ones_and_all_zeros_survive() {
        let ones = [0xFFF_u16; 8];
        let input = pack_group(ones);
        assert_eq!(input, vec![0xFF; 12]); // fully-set bytes
        let mut output = [0u16; 8];
        unpack_samples(&input, &mut output);
        assert_eq!(output, ones);

        let mut output = [0xBEEF_u16; 8];
        unpack_samples(&[0u8; 12], &mut output);
        assert_eq!(output, [0u16; 8]);
    }
}
