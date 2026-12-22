//! WAV output support for `airspy_rx`, ported from the
//! `t_wav_file_hdr` structures, static initializer, and end-of-main
//! header rewrite in `airspy-tools/src/airspy_rx.c`.

use libairspy_rs::commands::SampleType;

/// `sizeof(t_wav_file_hdr)` — 12-byte RIFF header + 24-byte format
/// chunk + 8-byte data-chunk header, no padding.
pub const WAV_HEADER_LEN: usize = WAV_HEADER_BYTES as usize;
const WAV_HEADER_BYTES: u32 = 44;

/// `wFormatTag` for integer PCM — the "1=PCM8/16" comment on
/// `t_FormatChunk` in `airspy_rx.c`.
pub const FORMAT_TAG_PCM: u16 = 1;
/// `wFormatTag` for IEEE float — the "3=Float32" comment on
/// `t_FormatChunk` in `airspy_rx.c`.
pub const FORMAT_TAG_IEEE_FLOAT: u16 = 3;

/// The fixed `chunkSize` of the format chunk ("16 fixed" in
/// `t_FormatChunk`, set in the `wave_file_hdr` initializer).
const FMT_CHUNK_SIZE: u32 = 16;
/// The RIFF `size` field excludes the 8-byte chunk id + size pair —
/// C's `file_pos - 8` in the header rewrite.
const RIFF_SIZE_EXCLUDED: u32 = 8;

// `wav_nb_channels` in the `-t` switch in airspy_rx.c.
const IQ_CHANNELS: u16 = 2;
const MONO_CHANNELS: u16 = 1;

// Byte offsets of the packed t_wav_file_hdr fields (t_WAVRIFF_hdr,
// then t_FormatChunk, then t_DataChunk — airspy_rx.c):
/// `t_WAVRIFF_hdr.size`.
const RIFF_SIZE_OFFSET: usize = 4;
/// `t_WAVRIFF_hdr.riffType`.
const RIFF_TYPE_OFFSET: usize = 8;
/// `t_FormatChunk.chunkID`.
const FMT_ID_OFFSET: usize = 12;
/// `t_FormatChunk.chunkSize`.
const FMT_SIZE_OFFSET: usize = 16;
/// `t_FormatChunk.wFormatTag`.
const FORMAT_TAG_OFFSET: usize = 20;
/// `t_FormatChunk.wChannels`.
const CHANNELS_OFFSET: usize = 22;
/// `t_FormatChunk.dwSamplesPerSec`.
const SAMPLES_PER_SEC_OFFSET: usize = 24;
/// `t_FormatChunk.dwAvgBytesPerSec`.
const AVG_BYTES_PER_SEC_OFFSET: usize = 28;
/// `t_FormatChunk.wBlockAlign`.
const BLOCK_ALIGN_OFFSET: usize = 32;
/// `t_FormatChunk.wBitsPerSample`.
const BITS_PER_SAMPLE_OFFSET: usize = 34;
/// `t_DataChunk.chunkID`.
const DATA_ID_OFFSET: usize = 36;
/// `t_DataChunk.chunkSize`.
const DATA_SIZE_OFFSET: usize = 40;

// Deviation from airspy_rx.c: keep the entire file position within
// u32 instead of wrapping ftell at 4 GiB. This ceiling includes space
// for a partial frame, so only use it through WavParams::max_data_bytes.
const WAV_MAX_DATA_BYTES: u64 = u32::MAX as u64 - WAV_HEADER_BYTES as u64;

/// The WAV format-chunk fields selected by `-t` in `airspy_rx.c` `main()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavParams {
    /// `wFormatTag`: 1 = PCM, 3 = IEEE float.
    format_tag: u16,
    /// `wChannels`: 2 for IQ, 1 for real/raw.
    channels: u16,
    /// `wBitsPerSample`.
    bits_per_sample: u16,
}

impl WavParams {
    /// The `-t` switch mapping in `airspy_rx.c` `main()`. The RAW case
    /// sets only bits (12) and channels (1) in C; the format tag
    /// keeps the PCM default (RAW is rejected for WAV output anyway).
    pub fn for_sample_type(sample_type: SampleType) -> Self {
        match sample_type {
            SampleType::Float32Iq => Self {
                format_tag: FORMAT_TAG_IEEE_FLOAT,
                channels: IQ_CHANNELS,
                bits_per_sample: 32,
            },
            SampleType::Float32Real => Self {
                format_tag: FORMAT_TAG_IEEE_FLOAT,
                channels: MONO_CHANNELS,
                bits_per_sample: 32,
            },
            SampleType::Int16Iq => Self {
                format_tag: FORMAT_TAG_PCM,
                channels: IQ_CHANNELS,
                bits_per_sample: 16,
            },
            SampleType::Int16Real | SampleType::Uint16Real => Self {
                format_tag: FORMAT_TAG_PCM,
                channels: MONO_CHANNELS,
                bits_per_sample: 16,
            },
            SampleType::Raw => Self {
                format_tag: FORMAT_TAG_PCM,
                channels: MONO_CHANNELS,
                bits_per_sample: 12,
            },
        }
    }

    /// Number of channels in one frame (two for IQ, one for real or RAW).
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// `wav_nb_byte_per_sample` (`wBitsPerSample / 8`).
    pub fn bytes_per_sample(&self) -> u16 {
        self.bits_per_sample / 8
    }

    /// `wBlockAlign` (`wChannels * wBitsPerSample / 8`).
    pub fn block_align(&self) -> u16 {
        self.channels * self.bytes_per_sample()
    }

    /// Compute `dwAvgBytesPerSec` from the selected output rate in frames
    /// per second. The frame size includes every channel.
    ///
    /// # Errors
    ///
    /// Reject rates whose byte count per second exceeds the 32-bit field.
    pub fn byte_rate(&self, samples_per_sec: u32) -> Result<u32, &'static str> {
        samples_per_sec
            .checked_mul(u32::from(self.block_align()))
            .ok_or("WAV byte rate exceeds 32 bits")
    }

    /// Largest whole-frame payload below the 4 GiB file limit.
    pub fn max_data_bytes(&self) -> u64 {
        let frame = u64::from(self.block_align());
        WAV_MAX_DATA_BYTES - WAV_MAX_DATA_BYTES % frame
    }

    /// Keep the C tool's IQ filename layout and integer kHz. Unlike C,
    /// use UTC for the trailing Z and label mono recordings as real.
    pub(crate) fn filename(self, timestamp: jiff::Timestamp, freq_hz: u32) -> String {
        // `freq_hz / 1000ull` in the filename snprintf in airspy_rx.c.
        const HZ_PER_KHZ: u32 = 1_000;
        let utc = timestamp.strftime("%Y%m%d_%H%M%SZ");
        let mode = if self.channels == IQ_CHANNELS {
            "IQ"
        } else {
            "REAL"
        };
        format!("AirSpy_{utc}_{}kHz_{mode}.wav", freq_hz / HZ_PER_KHZ)
    }
}

/// The initial 44-byte header written before streaming — C's static
/// `wave_file_hdr` initializer: chunk IDs and the fixed fmt-chunk size
/// present, every "to update later" field zero.
pub fn wav_header_placeholder() -> [u8; WAV_HEADER_LEN] {
    let mut bytes = [0u8; WAV_HEADER_LEN];
    bytes[0..RIFF_SIZE_OFFSET].copy_from_slice(b"RIFF");
    bytes[RIFF_TYPE_OFFSET..FMT_ID_OFFSET].copy_from_slice(b"WAVE");
    bytes[FMT_ID_OFFSET..FMT_SIZE_OFFSET].copy_from_slice(b"fmt ");
    bytes[FMT_SIZE_OFFSET..FORMAT_TAG_OFFSET].copy_from_slice(&FMT_CHUNK_SIZE.to_le_bytes());
    bytes[DATA_ID_OFFSET..DATA_SIZE_OFFSET].copy_from_slice(b"data");
    bytes
}

/// The end-of-capture header rewrite in `airspy_rx.c` `main()`:
/// `size = file_pos - 8`, `data.chunkSize = file_pos - sizeof(hdr)`,
/// format fields from the `-t` selection.
///
/// Deviation: C writes `dwAvgBytesPerSec = dwSamplesPerSec *
/// wav_nb_byte_per_sample`, dropping the channel count — half the
/// true byte rate for 2-channel IQ captures. The WAV spec value is
/// `dwSamplesPerSec * wBlockAlign`, written here.
///
/// # Errors
///
/// Reject an incomplete header, partial frame, or a file position or
/// byte rate that cannot be represented in 32 bits.
pub fn wav_header_finalized(
    file_len: u64,
    params: &WavParams,
    samples_per_sec: u32,
) -> Result<[u8; WAV_HEADER_LEN], &'static str> {
    let file_pos = u32::try_from(file_len).map_err(|_| "file exceeds the 4 GiB WAV size limit")?;
    let data_len = file_pos
        .checked_sub(WAV_HEADER_BYTES)
        .ok_or("incomplete WAV header")?;
    let block_align = params.block_align();
    if !data_len.is_multiple_of(u32::from(block_align)) {
        return Err("WAV data ends partway through a sample frame");
    }
    let avg_bytes_per_sec = params.byte_rate(samples_per_sec)?;

    let mut bytes = wav_header_placeholder();
    let riff_size = file_pos - RIFF_SIZE_EXCLUDED;
    bytes[RIFF_SIZE_OFFSET..RIFF_TYPE_OFFSET].copy_from_slice(&riff_size.to_le_bytes());
    bytes[FORMAT_TAG_OFFSET..CHANNELS_OFFSET].copy_from_slice(&params.format_tag.to_le_bytes());
    bytes[CHANNELS_OFFSET..SAMPLES_PER_SEC_OFFSET].copy_from_slice(&params.channels.to_le_bytes());
    bytes[SAMPLES_PER_SEC_OFFSET..AVG_BYTES_PER_SEC_OFFSET]
        .copy_from_slice(&samples_per_sec.to_le_bytes());
    bytes[AVG_BYTES_PER_SEC_OFFSET..BLOCK_ALIGN_OFFSET]
        .copy_from_slice(&avg_bytes_per_sec.to_le_bytes());
    bytes[BLOCK_ALIGN_OFFSET..BITS_PER_SAMPLE_OFFSET].copy_from_slice(&block_align.to_le_bytes());
    bytes[BITS_PER_SAMPLE_OFFSET..DATA_ID_OFFSET]
        .copy_from_slice(&params.bits_per_sample.to_le_bytes());
    bytes[DATA_SIZE_OFFSET..WAV_HEADER_LEN].copy_from_slice(&data_len.to_le_bytes());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_params_map_sample_types_like_c() {
        // The -t switch cases in airspy_rx.c main(): format tag 3 is
        // IEEE float, 1 is PCM.
        let float_iq = WavParams::for_sample_type(SampleType::Float32Iq);
        assert_eq!(
            (
                float_iq.format_tag,
                float_iq.channels,
                float_iq.bits_per_sample
            ),
            (3, 2, 32)
        );
        let float_real = WavParams::for_sample_type(SampleType::Float32Real);
        assert_eq!(
            (
                float_real.format_tag,
                float_real.channels,
                float_real.bits_per_sample
            ),
            (3, 1, 32)
        );
        let int16_iq = WavParams::for_sample_type(SampleType::Int16Iq);
        assert_eq!(
            (
                int16_iq.format_tag,
                int16_iq.channels,
                int16_iq.bits_per_sample
            ),
            (1, 2, 16)
        );
        let int16_real = WavParams::for_sample_type(SampleType::Int16Real);
        assert_eq!((int16_real.channels, int16_real.bits_per_sample), (1, 16));
        let uint16_real = WavParams::for_sample_type(SampleType::Uint16Real);
        assert_eq!((uint16_real.channels, uint16_real.bits_per_sample), (1, 16));
        // RAW: 12 bits, mono (the case 5 branch sets only these two).
        let raw = WavParams::for_sample_type(SampleType::Raw);
        assert_eq!((raw.channels, raw.bits_per_sample), (1, 12));
    }

    // Independent widths and payload limits for each -w format. The
    // 44-byte header counts toward the u32 file position limit.
    const FORMATS: [(SampleType, u16, u32); 5] = [
        (SampleType::Float32Iq, 8, 4_294_967_248),
        (SampleType::Float32Real, 4, 4_294_967_248),
        (SampleType::Int16Iq, 4, 4_294_967_248),
        (SampleType::Int16Real, 2, 4_294_967_250),
        (SampleType::Uint16Real, 2, 4_294_967_250),
    ];

    #[test]
    fn wav_size_fields_cover_only_complete_frames_within_the_file_limit() {
        let header_len = u64::from(WAV_HEADER_BYTES);
        for (kind, width, cap) in FORMATS {
            let params = WavParams::for_sample_type(kind);
            assert_eq!(params.max_data_bytes(), u64::from(cap));
            let finalize = |len| wav_header_finalized(len, &params, 2_500_000);
            for data in [0, u32::from(width), cap - u32::from(width), cap] {
                let header = finalize(header_len + u64::from(data)).expect("complete frames");
                let riff = WAV_HEADER_BYTES - RIFF_SIZE_EXCLUDED + data;
                assert_eq!(
                    header[RIFF_SIZE_OFFSET..RIFF_TYPE_OFFSET],
                    riff.to_le_bytes()
                );
                assert_eq!(
                    header[BLOCK_ALIGN_OFFSET..BITS_PER_SAMPLE_OFFSET],
                    width.to_le_bytes()
                );
                assert_eq!(header[DATA_SIZE_OFFSET..], data.to_le_bytes());
            }
            let full = header_len + u64::from(cap);
            assert!(finalize(full + u64::from(width)).is_err());
            for len in (0..header_len).chain([u64::from(u32::MAX), u64::MAX]) {
                assert!(finalize(len).is_err(), "{kind:?}, {len} bytes");
            }
            for partial in 1..u64::from(width) {
                assert!(finalize(header_len + partial).is_err());
                assert!(finalize(full - partial).is_err());
            }
        }
    }

    #[test]
    fn wav_byte_rate_cannot_wrap() {
        let header_len = u64::from(WAV_HEADER_BYTES);
        for (kind, width, _) in FORMATS {
            let params = WavParams::for_sample_type(kind);
            let max_rate = u32::MAX / u32::from(width);
            let header = wav_header_finalized(header_len, &params, max_rate).expect("largest rate");
            assert_eq!(
                header[AVG_BYTES_PER_SEC_OFFSET..BLOCK_ALIGN_OFFSET],
                (max_rate * u32::from(width)).to_le_bytes()
            );
            assert_eq!(
                wav_header_finalized(header_len, &params, max_rate + 1),
                Err("WAV byte rate exceeds 32 bits")
            );
        }
    }

    #[test]
    fn wav_header_placeholder_matches_c_static_initializer() {
        // wave_file_hdr's static initializer: chunk IDs and the fixed
        // fmt-chunk size are set, every "to update later" field is 0.
        let bytes = wav_header_placeholder();
        assert_eq!(bytes.len(), WAV_HEADER_LEN);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(bytes[4..8], [0; 4]);
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(bytes[16..20], 16u32.to_le_bytes());
        assert_eq!(bytes[20..36], [0; 16]);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(bytes[40..44], [0; 4]);
    }

    #[test]
    fn wav_header_finalized_encodes_c_field_updates() {
        // The end-of-main header rewrite in airspy_rx.c: size =
        // file_pos - 8, data chunkSize = file_pos - sizeof(header),
        // fmt fields from the -t selection.
        let params = WavParams::for_sample_type(SampleType::Int16Iq);
        let bytes = wav_header_finalized(10_044, &params, 2_500_000).expect("complete IQ");
        assert_eq!(bytes[4..8], 10_036u32.to_le_bytes());
        assert_eq!(bytes[20..22], 1u16.to_le_bytes()); // wFormatTag
        assert_eq!(bytes[22..24], 2u16.to_le_bytes()); // wChannels
        assert_eq!(bytes[24..28], 2_500_000u32.to_le_bytes());
        // dwAvgBytesPerSec — deviation: C writes dwSamplesPerSec *
        // wav_nb_byte_per_sample (5_000_000 here), dropping the
        // channel count; the WAV spec value is rate * block align.
        assert_eq!(bytes[28..32], 10_000_000u32.to_le_bytes());
        assert_eq!(bytes[32..34], 4u16.to_le_bytes()); // wBlockAlign
        assert_eq!(bytes[34..36], 16u16.to_le_bytes()); // wBitsPerSample
        assert_eq!(bytes[40..44], 10_000u32.to_le_bytes());
    }

    #[test]
    fn iq_filename_preserves_the_c_layout_and_truncates_sub_khz() {
        let instant = "2013-01-01T00:00:00.999Z".parse().expect("UTC instant");
        let iq = WavParams::for_sample_type(SampleType::Int16Iq);
        for hz in [900_000_000, 900_000_999] {
            assert_eq!(
                iq.filename(instant, hz),
                "AirSpy_20130101_000000Z_900000kHz_IQ.wav"
            );
        }
    }
}
