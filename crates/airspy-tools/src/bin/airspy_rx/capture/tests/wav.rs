//! Exercise the end of a WAV recording without allocating a 4 GiB file.

use std::fs;
use std::io::{self, Write};
use std::sync::Mutex;

use super::super::prepare_output;
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, WAV_HEADER_LEN, capture_config, record,
};
use crate::{apply_byte_budget, capture_status, finalize_output, wav_header_placeholder};

#[test]
fn wav_limits_with_and_without_a_count_stop_on_the_last_frame() {
    for (kind, width) in [("0", 8_u64), ("1", 4), ("2", 4), ("3", 2), ("4", 2)] {
        let frames = (u64::from(u32::MAX) - WAV_HEADER_LEN as u64) / width;
        let remaining = |options: &[&str]| {
            let config = capture_config(options);
            prepare_output(&config, Box::new(io::sink()), FIXTURE_RATE_HZ)
                .expect("prepare WAV")
                .remaining
                .expect("WAV cap")
        };
        for count in [frames - 1, frames, frames + 1] {
            let limit = remaining(&["-w", "-t", kind, "-n", &count.to_string()]);
            assert_eq!(limit, count.min(frames) * width, "-t {kind} -n {count}");
        }

        // Skip to one frame before the cap, then offer a 16-byte block.
        let limit = remaining(&["-w", "-t", kind]);
        assert_eq!(limit, frames * width);
        let mut tail = Some(limit - (frames - 1) * width);
        assert_eq!(apply_byte_budget(&mut tail, 16) as u64, width);
        assert_eq!(tail, Some(0));
    }
}

#[test]
fn truncated_wav_fails_even_on_cancellation_and_keeps_the_original_bytes() {
    let dir = tempfile::tempdir().expect("WAV directory");
    let path = dir.path().join("truncated.wav");
    let mut config = capture_config(&["-w", "-t", "2", "-n", "0"]);
    config.path = path.to_str().expect("fixture path").to_owned();
    let partial_frames = WAV_HEADER_LEN + 1..WAV_HEADER_LEN + size_of_val(&SETTLED_IQ);
    for len in [0, WAV_HEADER_LEN - 1].into_iter().chain(partial_frames) {
        let output = prepare_output(&config, Box::new(io::sink()), FIXTURE_RATE_HZ).expect("setup");
        let original = vec![0x5a; len];
        fs::write(&path, &original).expect("truncate");
        let ok = finalize_output(&config, &Mutex::new(output), FIXTURE_RATE_HZ);
        assert_eq!(capture_status(ok, Some(0), true), 1, "{len} bytes");
        assert_eq!(fs::read(&path).expect("original file"), original);
    }
}

/// A full disk can accept the header and just part of the last block.
struct ShortWriter {
    file: fs::File,
    left: usize,
}

impl Write for ShortWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(&bytes[..bytes.len().min(self.left)])?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[test]
fn failed_write_only_finalizes_a_whole_number_of_iq_frames() {
    // One initial callback and a full 50-block rate window, then fail
    // the final write after the callback has exhausted the byte budget.
    const FRAMES: usize = 52;
    let dir = tempfile::tempdir().expect("WAV directory");
    let path = dir.path().join("short.wav");
    let mut config = capture_config(&["-w", "-t", "2", "-n", &FRAMES.to_string()]);
    config.path = path.to_str().expect("fixture path").to_owned();
    let expected = SETTLED_IQ
        .map(i16::to_le_bytes)
        .as_flattened()
        .repeat(FRAMES);
    let whole = (FRAMES - 1) * size_of_val(&SETTLED_IQ);
    for payload in [whole, whole + 1] {
        let script = Script::default();
        let mut radio = FakeRadio::new(&script);
        radio.settled_frames = FRAMES;
        let writer = ShortWriter {
            file: fs::File::create(&path).expect("fixture"),
            left: WAV_HEADER_LEN + payload,
        };
        let status = record(
            radio,
            &config,
            FIXTURE_RATE_HZ,
            |_| Ok(Box::new(writer)),
            || Ok(()),
            &script.interrupted,
        );
        assert_eq!(status, 1);
        let bytes = fs::read(&path).expect("short WAV");
        let (header, data) = bytes.split_at(WAV_HEADER_LEN);
        assert_eq!(data, &expected[..payload]);
        let expected_header = if payload == whole {
            crate::wav_header_finalized(
                (WAV_HEADER_LEN + whole) as u64,
                &config.wav_params,
                FIXTURE_RATE_HZ,
            )
            .expect("complete frames")
        } else {
            wav_header_placeholder()
        };
        assert_eq!(header, expected_header);
    }
}
