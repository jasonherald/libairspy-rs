//! Check WAV encoding, frame limits and finalization with small captures.

use std::fs;
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use libairspy_rs::{Samples, commands::SampleType, stream::Transfer};

use super::super::prepare_output;
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, WAV_HEADER_LEN, capture_config, finalize,
    record, start_file,
};
use crate::tests::scripted_selection;
use crate::{Destination, Durable, StopReason, apply_byte_budget, wav_header_placeholder};

// The real-mode converter in airspy.c delivers (ADC - 2048) << 4
// for INT16_REAL and the original ADC words for UINT16_REAL.
const ADC_MIDPOINT: i32 = 2048;
const SAMPLE_SHIFT: u32 = 4;
const ADC_CODES: [u16; 8] = [0, 2048, 4095, 2049, 1, 2047, 4094, 1024];

fn record_adc(options: &[&str]) -> Vec<u8> {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("capture");
    let mut config = capture_config(options);
    config.path = path.to_str().expect("fixture path").to_owned();
    let (format, rate) = scripted_selection(&config, FIXTURE_RATE_HZ);
    let pcm = ADC_CODES.map(|word| {
        i16::try_from((i32::from(word) - ADC_MIDPOINT) << SAMPLE_SHIFT).expect("12-bit ADC")
    });
    let samples = match format {
        SampleType::Uint16Real => Samples::Uint16(&ADC_CODES),
        SampleType::Int16Real => Samples::Int16(&pcm),
        _ => unreachable!("unexpected real stream format {format:?}"),
    };
    let transfer = Transfer {
        samples,
        sample_type: format,
        dropped_samples: 0,
    };
    let writer = crate::open_output(&config).expect("open output");
    let mut output = prepare_output(&config, writer, rate).expect("setup");
    output.settling_frames = 0;
    let shared = Mutex::new(output);
    start_file(&shared);
    assert!(!crate::on_transfer(
        &shared,
        Duration::ZERO,
        format,
        config.packing,
        &transfer
    ));
    assert!(finalize(&config, &shared, rate));
    fs::read(path).expect("recording")
}

#[test]
fn unsigned_adc_is_centered_only_in_wav_recordings() {
    // Request three samples from one full group to check the byte budget too.
    for packing in ["0", "1"] {
        let binary = record_adc(&["-t", "4", "-p", packing, "-n", "3"]);
        assert_eq!(
            binary,
            ADC_CODES[..3]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<_>>()
        );
        let wav = record_adc(&["-w", "-t", "4", "-p", packing, "-n", "3"]);
        let (header, data) = wav.split_at(WAV_HEADER_LEN);
        let params = airspy_tools::wav::WavParams::for_sample_type(SampleType::Int16Real);
        assert_eq!(
            header,
            crate::wav_header_finalized(wav.len() as u64, &params, FIXTURE_RATE_HZ)
                .expect("mono PCM")
        );
        let (words, tail) = data.as_chunks::<2>();
        assert_eq!(tail, []);
        let decoded: Vec<_> = words.iter().copied().map(i16::from_le_bytes).collect();
        assert_eq!(decoded, [i16::MIN, 0, 32752]);
        assert_eq!(
            wav,
            record_adc(&["-w", "-t", "3", "-p", packing, "-n", "3"])
        );
    }
}

#[test]
fn wav_limits_with_and_without_a_count_stop_on_the_last_frame() {
    for (kind, width) in [("0", 8_u64), ("1", 4), ("2", 4), ("3", 2), ("4", 2)] {
        let frames = (u64::from(u32::MAX) - WAV_HEADER_LEN as u64) / width;
        let remaining = |options: &[&str]| {
            let config = capture_config(options);
            prepare_output(
                &config,
                Destination::wav(io::Cursor::new(Vec::new())),
                FIXTURE_RATE_HZ,
            )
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
    let mut config = capture_config(&["-w", "-t", "2", "-n", "0"]);
    let partial_frames = WAV_HEADER_LEN + 1..WAV_HEADER_LEN + size_of_val(&SETTLED_IQ);
    for len in [0, WAV_HEADER_LEN - 1].into_iter().chain(partial_frames) {
        let path = dir.path().join(format!("truncated-{len}.wav"));
        config.path = path.to_str().expect("fixture path").to_owned();
        let writer = crate::open_output(&config).expect("open WAV");
        let output = prepare_output(&config, writer, FIXTURE_RATE_HZ).expect("setup");
        let original = vec![0x5a; len];
        fs::write(&path, &original).expect("truncate");
        let ok = finalize(&config, &Mutex::new(output), FIXTURE_RATE_HZ);
        let end = StopReason::classify(&config, None, Some(0), true, ok);
        assert_eq!(end.status(true, 0), 1, "{len} bytes");
        assert_eq!(fs::read(&path).expect("original file"), original);
    }
}

/// A full disk can accept the header and just part of the last block.
struct ShortWriter {
    file: fs::File,
    left: usize,
}

impl ShortWriter {
    fn destination(self, buffered: bool) -> Destination {
        if buffered {
            Destination::wav(self)
        } else {
            Destination::Wav(io::BufWriter::with_capacity(0, Box::new(self)))
        }
    }
}

impl Durable for ShortWriter {
    fn sync(&mut self) -> io::Result<()> {
        self.file.sync()
    }
}

impl io::Seek for ShortWriter {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        // Rewriting an existing header needs no extra disk space.
        if pos == io::SeekFrom::Start(0) {
            self.left = WAV_HEADER_LEN;
        }
        self.file.seek(pos)
    }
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
    // Exercise both direct callback writes and a short final buffer flush.
    for (payload, buffered) in [
        (whole, false),
        (whole + 1, false),
        (whole, true),
        (whole + 1, true),
    ] {
        let script = Script::default();
        let mut radio = FakeRadio::new(&script);
        radio.settled_drops = &[0; FRAMES];
        let writer = ShortWriter {
            file: fs::File::create(&path).expect("fixture"),
            left: WAV_HEADER_LEN + payload,
        };
        let status = record(
            radio,
            &config,
            FIXTURE_RATE_HZ,
            |_| Ok(writer.destination(buffered)),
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
