//! Validate the requested sample count and track bytes left during capture.

use libairspy_rs::commands::SampleType;

use crate::wav::WavParams;

/// `unpack_samples` in airspy.c advances eight samples per three
/// little-endian 32-bit words. Some samples span word boundaries.
const PACKED_GROUP_SAMPLES: u64 = 8;
const PACKED_GROUP_BYTES: u64 = 12;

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

/// The `-n` limiting from `rx_callback` in `airspy_rx.c`: clamp the
/// block to the remaining budget and deduct what will be written.
/// Returns the byte count to write. A `None` budget allows the whole block.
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

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{SampleType, apply_byte_budget, bytes_to_xfer};
    use crate::rx_cli::{Args, Config, build_config};

    #[test]
    fn raw_size_requires_whole_wire_groups_only_when_packed() {
        assert_eq!(bytes_to_xfer(1000, SampleType::Raw, false), Ok(2000));
        assert_eq!(bytes_to_xfer(1000, SampleType::Raw, true), Ok(1500));
        assert_eq!(bytes_to_xfer(3, SampleType::Raw, false), Ok(6));
        let error = bytes_to_xfer(3, SampleType::Raw, true).expect_err("partial group");
        assert!(error.contains("multiple of 8"), "{error}");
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

    fn config_for_count(format: &str, packing: &str, count: u64) -> Result<Config, String> {
        let count = count.to_string();
        let args = Args::try_parse_from([
            "airspy_rx",
            "-r",
            "-",
            "-t",
            format,
            "-p",
            packing,
            "-n",
            &count,
        ])
        .expect("valid count syntax");
        build_config(&args, jiff::Timestamp::UNIX_EPOCH)
    }

    // Independent wire dimensions from airspy.c's unpack_samples.
    const PACKED_BITS: u64 = 12;
    const GROUP_SAMPLES: u64 = 8;
    const GROUP_BYTES: u64 = 3 * size_of::<u32>() as u64;
    const MAX_PACKED_SAMPLES: u64 = u64::MAX / GROUP_BYTES * GROUP_SAMPLES;

    #[test]
    fn sample_count_boundaries_for_every_output_format() {
        // Output bits per frame for each -t. Packing only changes RAW.
        for (format, unpacked_bits) in [
            ("0", 64_u64),
            ("1", 32),
            ("2", 32),
            ("3", 16),
            ("4", 16),
            ("5", 16),
        ] {
            for packing in ["0", "1"] {
                let packed_raw = format == "5" && packing == "1";
                let (bits, step, max) = if packed_raw {
                    (PACKED_BITS, GROUP_SAMPLES, MAX_PACKED_SAMPLES)
                } else {
                    (unpacked_bits, 1, u64::MAX / (unpacked_bits / 8))
                };
                // Check both sides of the old intermediate bit-count overflow.
                let last_fit = u64::MAX / bits / step * step;
                for count in [0, step, 1000, last_fit, last_fit + step, max] {
                    let expected = u128::from(count) * u128::from(bits) / 8;
                    let capture =
                        config_for_count(format, packing, count).expect("representable byte count");
                    assert!(capture.limit_num_samples);
                    assert_eq!(
                        u128::from(capture.bytes_to_xfer),
                        expected,
                        "-t {format} -p {packing} -n {count}"
                    );
                }
                let error = config_for_count(format, packing, max + step)
                    .expect_err("unrepresentable byte count");
                assert!(
                    error.contains(&format!("num_samples must be at most {max}")),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn packed_raw_limit_reports_the_largest_complete_group() {
        let max = MAX_PACKED_SAMPLES;
        assert_eq!(max, 12_297_829_382_473_034_408);
        for count in [max + 1, u64::MAX] {
            let error = config_for_count("5", "1", count).expect_err("over limit");
            assert!(error.contains(&format!("at most {max}")), "{error}");
        }
    }
}
