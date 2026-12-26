//! Packed RAW limits through argument validation and the capture writer.

use std::sync::Mutex;
use std::time::Instant;

use clap::Parser;

use super::super::prepare_output;
use super::{FIXTURE_RATE_HZ, capture_config, deliver_raw, start_file};
use crate::{Args, Config, finalize_output, open_output, run_cli};

// airspy.c: airspy_set_packing selects 6144 * 24 bytes per USB transfer.
const BLOCK_BYTES: usize = 6144 * 24;
const BLOCK_SAMPLES: usize = 98_304;

// Independent of the CLI budget. In airspy.c, unpack_samples advances
// three uint32_t words for every eight 12-bit samples.
const WORD_BYTES: usize = size_of::<u32>();
const GROUP_BYTES: usize = 3 * WORD_BYTES;
const GROUP_SAMPLES: usize = 8;
const SAMPLE_BITS: usize = 12;
const SAMPLE_MASK: u128 = (1 << SAMPLE_BITS) - 1;

#[test]
fn only_whole_groups_reach_radio_and_output_setup() {
    for count in (0..=9).chain([BLOCK_SAMPLES - 1, BLOCK_SAMPLES, BLOCK_SAMPLES + 1]) {
        let args = Args::try_parse_from([
            "airspy_rx",
            "-r",
            "-",
            "-t",
            "5",
            "-p",
            "1",
            "-n",
            &count.to_string(),
        ])
        .expect("valid count syntax");
        let mut started_with = None;
        let status = run_cli(&args, |config| {
            started_with = Some(config.samples_to_xfer);
            0
        });
        let valid = matches!(count, 0 | GROUP_SAMPLES | BLOCK_SAMPLES);
        assert_eq!(started_with, valid.then_some(count as u64), "-n {count}");
        assert_eq!(status, i32::from(!valid), "-n {count}");
    }
}

fn capture(mut config: Config, blocks: &[&[u8]]) -> Vec<u8> {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("packed.raw");
    config.path = path.to_str().expect("fixture path").to_owned();
    let writer = open_output(&config).expect("open output");
    let state = prepare_output(&config, writer, FIXTURE_RATE_HZ).expect("prepare");
    let shared = Mutex::new(state);
    start_file(&shared);
    let started = Instant::now();
    let deliver = |bytes: &[u8]| deliver_raw(&shared, started, &config, bytes);
    assert!(deliver(&vec![0; BLOCK_BYTES])); // settling
    for (index, bytes) in blocks.iter().enumerate() {
        let more = !config.limit_num_samples || index + 1 < blocks.len();
        assert_eq!(deliver(bytes), more, "block {index}");
    }
    assert_eq!(
        crate::lock_shared(&shared).remaining,
        config.limit_num_samples.then_some(0)
    );
    assert!(finalize_output(&config, &shared, FIXTURE_RATE_HZ));
    std::fs::read(path).expect("packed capture")
}

// Independent reference for airspy.c's unpack_samples. Join three
// little-endian words, then read 12-bit samples from the high end.
fn decode(bytes: &[u8]) -> Vec<u16> {
    let (groups, tail) = bytes.as_chunks::<GROUP_BYTES>();
    assert!(tail.is_empty(), "partial packed group");
    let mut samples = Vec::with_capacity(groups.len() * GROUP_SAMPLES);
    for group in groups {
        let (words, _) = group.as_chunks::<WORD_BYTES>();
        let bits = words.iter().fold(0_u128, |bits, word| {
            (bits << u32::BITS) | u128::from(u32::from_le_bytes(*word))
        });
        for i in (0..GROUP_SAMPLES).rev() {
            let value = (bits >> (SAMPLE_BITS * i)) & SAMPLE_MASK;
            samples.push(u16::try_from(value).expect("12 bits"));
        }
    }
    samples
}

#[test]
fn whole_groups_round_trip_at_and_across_usb_boundaries() {
    // Same three words as the driver's hardcoded C decoder fixture.
    let group = [0x1234_5678_u32, 0x9abc_def0, 0x1357_9bdf].map(u32::to_le_bytes);
    let samples = [0x123, 0x456, 0x789, 0xabc, 0xdef, 0x013, 0x579, 0xbdf];
    let first = group.as_flattened().repeat(BLOCK_SAMPLES / GROUP_SAMPLES);
    let second = vec![0xff; BLOCK_BYTES];
    let mut expected = samples.repeat(BLOCK_SAMPLES / GROUP_SAMPLES);
    expected.extend([0xfff; GROUP_SAMPLES]);
    for count in [
        GROUP_SAMPLES,
        BLOCK_SAMPLES - GROUP_SAMPLES,
        BLOCK_SAMPLES,
        BLOCK_SAMPLES + GROUP_SAMPLES,
    ] {
        let config = capture_config(&["-t", "5", "-p", "1", "-n", &count.to_string()]);
        let blocks: &[&[u8]] = if count > BLOCK_SAMPLES {
            &[&first, &second]
        } else {
            &[&first]
        };
        let bytes = capture(config, blocks);
        assert_eq!(bytes.len(), count / GROUP_SAMPLES * GROUP_BYTES);
        assert_eq!(decode(&bytes), expected[..count]);
    }
}

#[test]
fn unlimited_packed_raw_preserves_every_byte_even_in_a_partial_group() {
    let config = capture_config(&["-t", "5", "-p", "1"]);
    let blocks: &[&[u8]] = &[&[1, 2, 3], &[4, 5, 6, 7, 8]];
    assert_eq!(capture(config, blocks), blocks.concat());
}
