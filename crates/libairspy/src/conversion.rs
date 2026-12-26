//! Packed 12-bit ADC decoding and conversion to real or IQ samples.

use crate::commands::SampleType;
use crate::iqconverter_float::IqConverterFloat;
use crate::iqconverter_int16::IqConverterInt16;

mod packed;
pub(crate) use packed::{unpack_samples, unpacked_sample_count};

/// Values per complex sample — IQ slices interleave I and Q, and C
/// halves `sample_count` for the IQ types (`consumer_threadproc`,
/// airspy.c).
const IQ_COMPONENTS: usize = 2;

/// Count complete ADC samples without decoding or allocating a block.
const fn adc_sample_count(packing_enabled: bool, bytes: usize) -> usize {
    if packing_enabled {
        unpacked_sample_count(bytes)
    } else {
        bytes / size_of::<u16>()
    }
}

/// Losses can precede the first callback or outlast the last one. Use
/// the latched stream format to count even blocks we never convert.
pub(crate) const fn samples_per_block(
    sample_type: SampleType,
    packing_enabled: bool,
    bytes: usize,
) -> u64 {
    let words = adc_sample_count(packing_enabled, bytes);
    let count = if sample_type.is_iq() {
        words / IQ_COMPONENTS
    } else {
        words
    };
    count as u64
}

/// `SAMPLE_SHIFT` (airspy.c): `SAMPLE_ENCAPSULATION (16) -
/// SAMPLE_RESOLUTION (12)`.
const SAMPLE_SHIFT: i32 = 4;

/// `SAMPLE_SCALE` (airspy.c): `1.0f / (1 << (15 - SAMPLE_SHIFT))`.
const SAMPLE_SCALE: f32 = 1.0 / 2048.0;

/// `convert_samples_int16` (airspy.c): `(src - 2048) << SAMPLE_SHIFT`,
/// computed in `int` and stored as `int16_t`.
// Truncation is the C cast: the shifted value spans -32768..32752.
#[allow(clippy::cast_possible_truncation)]
fn convert_samples_int16(src: &[u16], dest: &mut [i16]) {
    for (s, d) in src.iter().zip(dest.iter_mut()) {
        *d = ((i32::from(*s) - 2048) << SAMPLE_SHIFT) as i16;
    }
}

/// `convert_samples_float` (airspy.c): `(src - 2048) * SAMPLE_SCALE`.
#[allow(clippy::cast_precision_loss)]
fn convert_samples_float(src: &[u16], dest: &mut [f32]) {
    for (s, d) in src.iter().zip(dest.iter_mut()) {
        *d = (i32::from(*s) - 2048) as f32 * SAMPLE_SCALE;
    }
}

/// One block of delivered samples in the format selected via
/// [`SampleType`] — the typed face of C's `airspy_transfer.samples`
/// `void*`.
#[derive(Debug)]
pub enum Samples<'a> {
    /// `AIRSPY_SAMPLE_FLOAT32_REAL` / `AIRSPY_SAMPLE_FLOAT32_IQ`
    /// (IQ slices interleave I and Q).
    Float32(&'a [f32]),
    /// `AIRSPY_SAMPLE_INT16_REAL` / `AIRSPY_SAMPLE_INT16_IQ`
    /// (IQ slices interleave I and Q).
    Int16(&'a [i16]),
    /// `AIRSPY_SAMPLE_UINT16_REAL` — raw ADC words.
    Uint16(&'a [u16]),
    /// `AIRSPY_SAMPLE_RAW` — the untouched bulk bytes.
    Raw(&'a [u8]),
}

/// One consumer's reusable buffers and stock IQ converters. Each RX
/// stream starts with fresh, zeroed filter state.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    unpacked: Vec<u16>,
    words: Vec<u16>,
    out_i16: Vec<i16>,
    out_f32: Vec<f32>,
    cnv_i: IqConverterInt16,
    cnv_f: IqConverterFloat,
}

impl Scratch {
    /// Preallocate for a stream delivering `buffer_len`-byte blocks in
    /// the latched format, so the consumer loop never grows a vector
    /// on the hot path (C allocates its counterparts at open).
    pub(crate) fn for_stream(
        sample_type: SampleType,
        packing_enabled: bool,
        buffer_len: usize,
    ) -> Self {
        let word_count = adc_sample_count(packing_enabled, buffer_len);
        let mut scratch = Self::default();
        if packing_enabled {
            scratch.unpacked.reserve(word_count);
        } else {
            scratch.words.reserve(word_count);
        }
        match sample_type {
            SampleType::Int16Real | SampleType::Int16Iq => scratch.out_i16.reserve(word_count),
            SampleType::Float32Real | SampleType::Float32Iq => {
                scratch.out_f32.reserve(word_count);
            }
            SampleType::Uint16Real | SampleType::Raw => {}
        }
        scratch
    }
}

/// The sample-type dispatch from `consumer_threadproc` (airspy.c):
/// optional 12-bit unpack, then per-type conversion. Returns the
/// typed samples plus the sample count C would report for the block —
/// halved for IQ types, whose slices hold `count` interleaved I/Q
/// pairs (`2 × count` values).
pub(crate) fn convert_block<'a>(
    sample_type: SampleType,
    packing_enabled: bool,
    bytes: &'a [u8],
    scratch: &'a mut Scratch,
) -> (Samples<'a>, usize) {
    // RAW bypasses all preparation.
    if matches!(sample_type, SampleType::Raw) {
        // Preserve every RAW byte, including any incomplete final word.
        // Report the decodable count (98,304 per 147,456-byte packed block).
        let count = adc_sample_count(packing_enabled, bytes.len());
        return (Samples::Raw(bytes), count);
    }
    let words_len = prepare_words(packing_enabled, bytes, scratch);
    // Field destructuring splits the borrows: the source word buffer
    // stays shared while the per-type output buffer is written.
    let Scratch {
        unpacked,
        words,
        out_i16,
        out_f32,
        cnv_i,
        cnv_f,
    } = scratch;
    let src: &[u16] = if packing_enabled {
        &unpacked[..words_len]
    } else {
        &words[..words_len]
    };
    match sample_type {
        SampleType::Raw => unreachable!("handled by the early return above"),
        SampleType::Float32Iq => {
            // C: convert_samples_float → iqconverter_float_process →
            // sample_count /= 2; complete pairs only, like Int16Iq.
            out_f32.resize(words_len, 0.0);
            convert_samples_float(src, out_f32);
            cnv_f.process(out_f32);
            let pairs = words_len / IQ_COMPONENTS;
            (Samples::Float32(&out_f32[..pairs * IQ_COMPONENTS]), pairs)
        }
        SampleType::Int16Iq => {
            // C: convert_samples_int16 → iqconverter_int16_process →
            // sample_count /= 2. The converter consumes every word
            // (state parity with C), but the delivered slice holds
            // only complete IQ pairs — an odd word count would
            // otherwise dangle an unpaired I component.
            out_i16.resize(words_len, 0);
            convert_samples_int16(src, out_i16);
            cnv_i.process(out_i16);
            let pairs = words_len / IQ_COMPONENTS;
            (Samples::Int16(&out_i16[..pairs * IQ_COMPONENTS]), pairs)
        }
        SampleType::Uint16Real => (Samples::Uint16(src), words_len),
        SampleType::Int16Real => {
            out_i16.resize(words_len, 0);
            convert_samples_int16(src, out_i16);
            (Samples::Int16(out_i16), words_len)
        }
        SampleType::Float32Real => {
            out_f32.resize(words_len, 0.0);
            convert_samples_float(src, out_f32);
            (Samples::Float32(out_f32), words_len)
        }
    }
}

/// The stream-format half of `consumer_threadproc`'s dispatch: fill
/// the scratch word buffer from the raw bytes (12-bit unpack in packed
/// mode, little-endian u16 view otherwise) and return the word count.
fn prepare_words(packing_enabled: bool, bytes: &[u8], scratch: &mut Scratch) -> usize {
    if packing_enabled {
        scratch
            .unpacked
            .resize(unpacked_sample_count(bytes.len()), 0);
        unpack_samples(bytes, &mut scratch.unpacked)
    } else {
        // C casts the buffer to uint16_t*; we copy into the reusable
        // scratch through from_le_bytes.
        scratch.words.clear();
        let (words, _) = bytes.as_chunks::<2>();
        scratch
            .words
            .extend(words.iter().copied().map(u16::from_le_bytes));
        scratch.words.len()
    }
}

#[cfg(test)]
mod tests {
    use super::packed::pack_group;
    use super::*;
    use crate::stream::PACKED_BUFFER_SIZE;
    use crate::test_vectors::{SCENARIOS, Vectors, load_scenario};

    // Keep the test expectations independent of the Rust unpacker.
    // airspy.c unpack_samples reads uint32_t words and advances j by 8.
    const WIRE_WORD_BYTES: usize = size_of::<u32>();
    const WIRE_WORD_BITS: usize = u32::BITS as usize;
    const SAMPLES_PER_GROUP: usize = 8;
    // SAMPLE_RESOLUTION in airspy.c.
    const ADC_SAMPLE_BITS: usize = 12;

    #[test]
    fn packed_raw_keeps_every_byte_and_reports_only_decodable_samples() {
        // Distinct bytes expose reordering and partial-word truncation.
        let input: Vec<u8> = (0..63).collect();
        let mut scratch = Scratch::for_stream(SampleType::Uint16Real, true, input.len());
        for len in 0..=input.len() {
            let bytes = &input[..len];
            let (raw, count) = convert_block(SampleType::Raw, true, bytes, &mut scratch);
            assert!(matches!(raw, Samples::Raw(data) if data == bytes));
            let bits = (len / WIRE_WORD_BYTES) * WIRE_WORD_BITS;
            assert_eq!(count, bits / ADC_SAMPLE_BITS, "{len} bytes");
            let (samples, decoded) =
                convert_block(SampleType::Uint16Real, true, bytes, &mut scratch);
            assert_eq!(count, decoded, "{len} bytes");
            assert!(matches!(samples, Samples::Uint16(words) if words.len() == count));
            assert_eq!(scratch.unpacked.len(), decoded);
        }
    }

    /// The packed count used for RAW delivery must agree with the unpacker.
    #[test]
    fn full_stream_buffer_matches_c_sample_count() {
        // airspy.c: airspy_set_packing sets 6144 * 24 bytes, then
        // consumer_threadproc computes ((buffer_size / 2) * 4) / 3.
        const C_PACKED_SAMPLE_COUNT: usize = 98_304;

        assert_eq!(
            unpacked_sample_count(PACKED_BUFFER_SIZE),
            C_PACKED_SAMPLE_COUNT
        );
        let input = vec![0u8; PACKED_BUFFER_SIZE];
        let mut output = vec![0u16; C_PACKED_SAMPLE_COUNT];
        assert_eq!(unpack_samples(&input, &mut output), C_PACKED_SAMPLE_COUNT);

        let mut scratch = Scratch::default();
        let (_, count) = convert_block(SampleType::Raw, true, &input, &mut scratch);
        assert_eq!(count, C_PACKED_SAMPLE_COUNT);
    }

    #[test]
    fn scale_and_shift_match_c() {
        // SAMPLE_SHIFT = 16 - 12 = 4; SAMPLE_SCALE = 1/(1 << 11).
        assert_eq!(SAMPLE_SHIFT, 4);
        assert!((SAMPLE_SCALE - 1.0 / 2048.0).abs() < f32::EPSILON);
    }

    #[test]
    fn int16_conversion_matches_c_arithmetic() {
        // C: dest = (src - 2048) << 4, computed in int then stored i16.
        let src = [0u16, 2048, 4095, 2049];
        let mut dest = [0i16; 4];
        convert_samples_int16(&src, &mut dest);
        assert_eq!(dest, [-32768, 0, 32752, 16]);
    }

    #[test]
    fn float_conversion_matches_c_arithmetic() {
        // C: dest = (src - 2048) * (1/2048.0f).
        let src = [0u16, 2048, 4095];
        let mut dest = [0f32; 3];
        convert_samples_float(&src, &mut dest);
        assert!((dest[0] + 1.0).abs() < f32::EPSILON);
        assert!(dest[1].abs() < f32::EPSILON);
        assert!((dest[2] - 2047.0 / 2048.0).abs() < f32::EPSILON);
    }

    fn le_bytes(words: &[u16]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn dispatch_raw_passes_bytes_through() {
        let bytes = [1u8, 2, 3, 4];
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Raw, false, &bytes, &mut scratch);
        assert!(matches!(samples, Samples::Raw(b) if b == bytes));
        assert_eq!(count, 2); // buffer_size / 2 semantics: u16 count
    }

    #[test]
    fn dispatch_uint16_real_yields_u16_words() {
        let bytes = le_bytes(&[100, 4095, 0, 2048]);
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Uint16Real, false, &bytes, &mut scratch);
        assert_eq!(count, 4);
        assert!(matches!(samples, Samples::Uint16(w) if w == [100, 4095, 0, 2048]));
    }

    #[test]
    fn dispatch_int16_real_converts() {
        let bytes = le_bytes(&[0, 2048, 4095, 2049]);
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Int16Real, false, &bytes, &mut scratch);
        assert_eq!(count, 4);
        assert!(matches!(samples, Samples::Int16(w) if w == [-32768, 0, 32752, 16]));
    }

    #[test]
    fn dispatch_float32_real_converts() {
        let bytes = le_bytes(&[2048, 0]);
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Float32Real, false, &bytes, &mut scratch);
        assert_eq!(count, 2);
        let Samples::Float32(w) = samples else {
            unreachable!("expected float samples");
        };
        assert!(w[0].abs() < f32::EPSILON);
        assert!((w[1] + 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn dispatch_int16_iq_matches_golden_vectors() {
        // consumer_threadproc INT16_IQ: convert_samples_int16 →
        // iqconverter_int16_process → sample_count/2 (the buffer keeps
        // len interleaved I/Q values).
        let v = load_scenario("noise");
        let bytes: Vec<u8> = v.input[..2048]
            .iter()
            .flat_map(|&w| w.to_le_bytes())
            .collect();
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Int16Iq, false, &bytes, &mut scratch);
        assert_eq!(count, 1024, "IQ halves the sample count");
        let Samples::Int16(out) = samples else {
            unreachable!("Int16Iq delivers i16 samples");
        };
        assert_eq!(out, &v.int16[..2048], "golden-vector mismatch");
    }

    #[track_caller]
    fn assert_iq_block(
        format: SampleType,
        (samples, count): (Samples<'_>, usize),
        expected: &Vectors,
        range: std::ops::Range<usize>,
    ) {
        assert_eq!(count, range.len() / IQ_COMPONENTS, "IQ pair count");
        match (format, samples) {
            (SampleType::Int16Iq, Samples::Int16(out)) => {
                assert_eq!(out, &expected.int16[range.clone()], "samples {range:?}");
            }
            (SampleType::Float32Iq, Samples::Float32(out)) => {
                assert_eq!(out.len(), range.len());
                for (index, got) in range.zip(out) {
                    assert_eq!(
                        got.to_bits(),
                        expected.float[index].to_bits(),
                        "sample {index}"
                    );
                }
            }
            _ => unreachable!("unexpected output for {format:?}"),
        }
    }

    #[test]
    fn packed_iq_matches_c_across_blocks_with_incomplete_trailing_words() {
        // Each C reference block contains 2048 ADC samples (test-data/README.md).
        const BLOCK: usize = 2048;
        const FRAGMENT: [u8; WIRE_WORD_BYTES - 1] = [0x5a, 0xff, 0x81];
        for name in SCENARIOS {
            let v = load_scenario(name);
            assert_eq!(v.input.len() % BLOCK, 0);
            for tail in 0..=FRAGMENT.len() {
                let mut int = Scratch::default();
                let mut float = Scratch::default();
                for (block, words) in v.input.chunks(BLOCK).enumerate() {
                    let (groups, rest) = words.as_chunks::<SAMPLES_PER_GROUP>();
                    assert_eq!(rest, []);
                    let mut bytes: Vec<_> = groups.iter().copied().flat_map(pack_group).collect();
                    bytes.extend_from_slice(&FRAGMENT[..tail]);
                    let start = block * BLOCK;
                    for (format, scratch) in [
                        (SampleType::Int16Iq, &mut int),
                        (SampleType::Float32Iq, &mut float),
                    ] {
                        let output = convert_block(format, true, &bytes, scratch);
                        assert_iq_block(format, output, &v, start..start + BLOCK);
                    }
                }
            }
        }
    }

    #[test]
    fn dispatch_iq_matches_c_across_blocks_and_restarts() {
        for (format, name) in [
            (SampleType::Int16Iq, "tone"),
            (SampleType::Float32Iq, "noise"),
        ] {
            let v = load_scenario(name);
            let bytes = le_bytes(&v.input);
            // Replay with fresh state, first in reference blocks and then
            // one fs/4 period at a time across multiple FIR queue wraps.
            for words in [2048, 4] {
                assert_eq!(v.input.len() % words, 0);
                let mut scratch = Scratch::for_stream(format, false, words * 2);
                for (block, input) in bytes.chunks(words * 2).enumerate() {
                    let start = block * words;
                    let output = convert_block(format, false, input, &mut scratch);
                    assert_iq_block(format, output, &v, start..start + words);
                }
            }
        }
    }

    #[test]
    fn dispatch_int16_iq_delivers_only_complete_pairs() {
        // Eight packed bytes decode to five words: the converter
        // consumes all five, but the callback slice holds two complete
        // IQ pairs (four values).
        let packed_tail: [u8; 8] = [0x78, 0x56, 0x34, 0x12, 0xF0, 0xDE, 0xBC, 0x9A];
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Int16Iq, true, &packed_tail, &mut scratch);
        assert_eq!(count, 2);
        let Samples::Int16(out) = samples else {
            unreachable!("Int16Iq delivers i16 samples");
        };
        assert_eq!(out.len(), 4, "only complete IQ pairs delivered");
    }

    #[test]
    fn dispatch_float32_iq_delivers_only_complete_pairs() {
        let packed_tail: [u8; 8] = [0x78, 0x56, 0x34, 0x12, 0xF0, 0xDE, 0xBC, 0x9A];
        let mut scratch = Scratch::default();
        let (samples, count) =
            convert_block(SampleType::Float32Iq, true, &packed_tail, &mut scratch);
        assert_eq!(count, 2);
        let Samples::Float32(out) = samples else {
            unreachable!("Float32Iq delivers f32 samples");
        };
        assert_eq!(out.len(), 4, "only complete IQ pairs delivered");
    }

    #[test]
    fn packed_adc_preserves_unsigned_codes_and_centers_signed_pcm() {
        // One group in the wire format consumed by airspy.c unpack_samples.
        let codes = [0, 2048, 4095, 2049, 1, 2047, 4094, 1024];
        let packed = pack_group(codes);
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Uint16Real, true, &packed, &mut scratch);
        assert_eq!(count, codes.len());
        assert!(matches!(samples, Samples::Uint16(words) if words == codes));
        let (samples, count) = convert_block(SampleType::Int16Real, true, &packed, &mut scratch);
        assert_eq!(count, codes.len());
        let expected = [i16::MIN, 0, 32752, 16, -32752, -16, 32736, -16384];
        assert!(matches!(samples, Samples::Int16(words) if words == expected));
    }

    #[test]
    fn dispatch_unpacks_before_converting_when_packing_enabled() {
        // consumer_threadproc: packing_enabled && type != RAW → unpack
        // first. One packed group of 2048s converts to eight zeros.
        let packed = pack_group([2048u16; 8]);
        let mut scratch = Scratch::default();
        let (samples, count) = convert_block(SampleType::Int16Real, true, &packed, &mut scratch);
        assert_eq!(count, 8);
        assert!(matches!(samples, Samples::Int16(w) if w == [0i16; 8]));

        // RAW skips the unpack even in packed mode, but reports the
        // packed sample count like C (12 bytes → 8).
        let (samples, count) = convert_block(SampleType::Raw, true, &packed, &mut scratch);
        assert!(matches!(samples, Samples::Raw(b) if b == packed.as_slice()));
        assert_eq!(count, 8);
    }
}
