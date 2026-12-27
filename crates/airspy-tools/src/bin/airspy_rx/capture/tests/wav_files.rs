//! File identity and error handling across WAV setup, streaming and close.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

use super::super::{prepare_output, validate_output_rate};
use super::Step::{Handler, Off, Open, Stop};
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, WAV_HEADER_LEN, capture_config, finalize,
    record,
};
use crate::tests::{assert_wav_rates, scripted_selection};
use crate::{
    Config, Destination, Durable, open_output, wav_header_finalized, wav_header_placeholder,
};

// A replacement large enough to pass both the header and alignment checks.
const ONE_FRAME_FILE: usize = WAV_HEADER_LEN + size_of_val(&SETTLED_IQ);
const OTHER: [u8; ONE_FRAME_FILE] = [0x5a; ONE_FRAME_FILE];
// First Float32 IQ rate that needs 2^32 bytes per second in WAV (#175).
const FLOAT32_IQ_OVERFLOW_HZ: u32 = 536_870_912;

fn automatic_config(directory: &Path) -> Config {
    let mut config = capture_config(&["-w", "-b", "1", "-n", "1"]);
    let path = directory.join(&config.path);
    config.path = path.to_str().expect("fixture path").to_owned();
    config
}

fn capture(config: &Config, script: &Script, after_open: impl FnOnce()) -> i32 {
    record(
        FakeRadio::new(script),
        config,
        FIXTURE_RATE_HZ,
        open_output,
        || {
            after_open();
            script.install_handler()
        },
        &script.interrupted,
    )
}

fn record_at_index_zero(config: &Config, selected_hz: u32, script: &Script) -> i32 {
    assert_eq!(config.sample_rate_val, 0);
    let (_, rate) = scripted_selection(config, selected_hz);
    record(
        FakeRadio::new(script),
        config,
        rate,
        |config| {
            script.step(Open);
            open_output(config)
        },
        || script.install_handler(),
        &script.interrupted,
    )
}

#[test]
fn wav_byte_rate_is_checked_before_open_for_every_frame_width() {
    let dir = tempfile::tempdir().expect("WAV directory");
    // Inject output Hz directly to test the exact limit even when it's
    // odd and the firmware's doubled real rates could never reach it.
    for (kind, width) in [("0", 8_u32), ("1", 4), ("2", 4), ("3", 2), ("4", 2)] {
        let mut config = capture_config(&["-w", "-a", "0", "-t", kind, "-b", "1"]);
        let path = dir.path().join(format!("type-{kind}.wav"));
        config.path = path.to_str().expect("fixture path").to_owned();
        let max_hz = u32::MAX / width;
        let overflow = Script::default();
        assert_eq!(record_at_index_zero(&config, max_hz + 1, &overflow), 1);
        assert_eq!(overflow.steps(), [], "-t {kind}");
        assert!(!path.try_exists().expect("check destination"));

        // Cancel after open to finalize an empty file without streaming at
        // the synthetic rate. Check both fields independently of the writer.
        let at_limit = Script {
            interrupt_at: Some(Handler),
            ..Default::default()
        };
        assert_eq!(record_at_index_zero(&config, max_hz, &at_limit), 0);
        let header = fs::read(&path).expect("finalized WAV");
        assert_eq!(header.len(), WAV_HEADER_LEN);
        assert_wav_rates(&header, max_hz, width);

        let retry = Script::default();
        assert_eq!(record_at_index_zero(&config, max_hz + 1, &retry), 1);
        assert_eq!(retry.steps(), []);
        assert_eq!(fs::read(path).expect("preserved WAV"), header);
    }
}

#[test]
fn overflow_diagnostic_reports_resolved_hz_and_frame_width() {
    // Index zero reports the same output Hz for these two IQ formats.
    // At this rate four-byte frames fit, while eight-byte frames overflow.
    let config = capture_config(&["-w", "-a", "0", "-t", "0"]);
    let (_, rate) = scripted_selection(&config, FLOAT32_IQ_OVERFLOW_HZ);
    let message = validate_output_rate(&config, rate).expect_err("Float32 IQ overflow");
    assert_eq!(
        message,
        "WAV byte rate exceeds 32 bits (536870912 Hz, 8 bytes per frame). Select a lower sample rate."
    );
    let pcm = capture_config(&["-w", "-a", "0", "-t", "2"]);
    let (_, rate) = scripted_selection(&pcm, FLOAT32_IQ_OVERFLOW_HZ);
    assert_eq!(validate_output_rate(&pcm, rate), Ok(()));
}

#[test]
fn non_wav_output_accepts_the_same_indexed_rate() {
    let config = capture_config(&["-a", "0", "-t", "0"]);
    let script = Script {
        interrupt_at: Some(Handler),
        ..Default::default()
    };
    assert_eq!(
        record_at_index_zero(&config, FLOAT32_IQ_OVERFLOW_HZ, &script),
        0
    );
    assert_eq!(script.steps(), [Open, Handler, Stop]);
}

#[test]
fn colliding_automatic_capture_stops_before_handler_tuning_or_bias() {
    let dir = tempfile::tempdir().expect("WAV directory");
    let config = automatic_config(dir.path());
    assert_eq!(capture(&config, &Script::default(), || {}), 0);
    let original = fs::read(&config.path).expect("first recording");
    let script = Script::default();
    assert_eq!(capture(&config, &script, || {}), 1);
    assert_eq!(script.steps(), []);
    assert_eq!(
        fs::read(&config.path).expect("preserved recording"),
        original
    );
}

#[cfg(unix)]
#[test]
fn automatic_capture_never_follows_an_existing_or_dangling_symlink() {
    let dir = tempfile::tempdir().expect("WAV directory");
    let config = automatic_config(dir.path());
    let target = dir.path().join("other.wav");
    std::os::unix::fs::symlink(&target, &config.path).expect("symlink");
    let script = Script::default();
    assert_eq!(capture(&config, &script, || {}), 1);
    assert!(!target.try_exists().expect("missing target"));
    fs::write(&target, OTHER).expect("create target");
    assert_eq!(capture(&config, &script, || {}), 1);
    assert_eq!(script.steps(), []);
    assert_eq!(fs::read_link(&config.path).expect("symlink"), target);
    assert_eq!(fs::read(target).expect("preserved target"), OTHER);
}

#[test]
fn moving_a_recording_keeps_its_samples_and_header_together() {
    for replace in [false, true] {
        let dir = tempfile::tempdir().expect("WAV directory");
        let config = automatic_config(dir.path());
        let moved = dir.path().join("moved.wav");
        let status = capture(&config, &Script::default(), || {
            assert_eq!(
                fs::read(&config.path).expect("placeholder"),
                wav_header_placeholder()
            );
            fs::rename(&config.path, &moved).expect("move open recording");
            if replace {
                fs::write(&config.path, OTHER).expect("reuse original name");
            }
        });
        assert_eq!(status, 0);
        let bytes = fs::read(moved).expect("moved recording");
        let (header, samples) = bytes.split_at(WAV_HEADER_LEN);
        assert_eq!(samples, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
        let expected =
            wav_header_finalized(bytes.len() as u64, &config.wav_params, FIXTURE_RATE_HZ);
        assert_eq!(header, expected.expect("one frame"));
        if replace {
            assert_eq!(
                fs::read(&config.path).expect("untouched replacement"),
                OTHER
            );
        } else {
            assert!(!Path::new(&config.path).try_exists().expect("old name"));
        }
    }
}

#[test]
fn finalization_consumes_the_output_and_cannot_reopen_a_reused_name() {
    let dir = tempfile::tempdir().expect("WAV directory");
    let config = automatic_config(dir.path());
    let writer = open_output(&config).expect("open WAV");
    let state = prepare_output(&config, writer, FIXTURE_RATE_HZ).expect("prepare WAV");
    let shared = Mutex::new(state);
    assert!(finalize(&config, &shared, FIXTURE_RATE_HZ));
    fs::rename(&config.path, dir.path().join("saved.wav")).expect("move closed WAV");
    fs::write(&config.path, OTHER).expect("reuse filename");
    assert!(!finalize(&config, &shared, FIXTURE_RATE_HZ));
    assert_eq!(
        fs::read(&config.path).expect("preserved replacement"),
        OTHER
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Placeholder,
    Samples,
    Header,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Write(Stage),
    Flush(Stage),
    Seek(SeekFrom),
    /// Every write succeeded. The filesystem then did not store them.
    Sync,
}

struct FaultyFile {
    file: File,
    stage: Stage,
    failure: Failure,
}

impl FaultyFile {
    fn check(&self, operation: Failure) -> io::Result<()> {
        if self.failure == operation {
            return Err(io::Error::other("scripted WAV failure"));
        }
        Ok(())
    }
}

impl Write for FaultyFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check(Failure::Write(self.stage))?;
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check(Failure::Flush(self.stage))?;
        self.file.flush()?;
        self.stage = Stage::Samples;
        Ok(())
    }
}

impl Durable for FaultyFile {
    fn sync(&mut self) -> io::Result<()> {
        self.check(Failure::Sync)?;
        self.file.sync()
    }
}

impl Seek for FaultyFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check(Failure::Seek(pos))?;
        self.stage = Stage::Header;
        self.file.seek(pos)
    }
}

fn failed_capture(failure: Failure) -> (Vec<u8>, Script) {
    let dir = tempfile::tempdir().expect("WAV directory");
    let config = automatic_config(dir.path());
    let script = Script::default();
    let output = FaultyFile {
        file: File::create_new(&config.path).expect("create WAV"),
        stage: Stage::Placeholder,
        failure,
    };
    let status = record(
        FakeRadio::new(&script),
        &config,
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::wav(output)),
        || script.install_handler(),
        &script.interrupted,
    );
    assert_eq!(status, 1, "{failure:?}");
    (fs::read(config.path).expect("failed WAV"), script)
}

#[test]
fn failed_placeholder_never_reaches_the_receiver() {
    let (bytes, script) = failed_capture(Failure::Write(Stage::Placeholder));
    assert_eq!(bytes, []);
    assert_eq!(script.steps(), []);
    let (bytes, script) = failed_capture(Failure::Flush(Stage::Placeholder));
    assert_eq!(bytes, wav_header_placeholder());
    assert_eq!(script.steps(), []);
}

#[test]
fn a_wav_file_that_was_not_stored_fails_with_a_complete_header() {
    let (bytes, script) = failed_capture(Failure::Sync);
    assert!(script.steps().ends_with(&[Off, Stop]));
    let (header, samples) = bytes.split_at(WAV_HEADER_LEN);
    assert_eq!(samples, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
    let params = capture_config(&["-w"]).wav_params;
    let finalized = wav_header_finalized(ONE_FRAME_FILE as u64, &params, FIXTURE_RATE_HZ);
    assert_eq!(header, finalized.expect("one complete frame"));
}

#[test]
fn failed_finalization_reports_failure_after_bias_and_receiver_shutdown() {
    for failure in [
        Failure::Seek(SeekFrom::End(0)),
        Failure::Seek(SeekFrom::Start(0)),
        Failure::Write(Stage::Header),
        Failure::Flush(Stage::Samples),
        Failure::Flush(Stage::Header),
    ] {
        let (bytes, script) = failed_capture(failure);
        assert!(script.steps().ends_with(&[Off, Stop]));
        let (header, samples) = bytes.split_at(WAV_HEADER_LEN);
        assert_eq!(samples, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
        if matches!(failure, Failure::Flush(_)) {
            let params = capture_config(&["-w"]).wav_params;
            assert_eq!(
                header,
                wav_header_finalized(ONE_FRAME_FILE as u64, &params, FIXTURE_RATE_HZ)
                    .expect("one complete frame")
            );
        } else {
            assert_eq!(header, wav_header_placeholder());
        }
    }
}
