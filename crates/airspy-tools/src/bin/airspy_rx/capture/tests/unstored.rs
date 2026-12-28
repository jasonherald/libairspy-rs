//! A filesystem can take every sample and say only afterwards that it
//! did not store them. Such a recording must not end with status 0.

use std::io::{self, Seek, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::super::{record_prepared, setup_capture};
use super::{FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, WAV_HEADER_LEN, capture_config, tick};
use crate::{Config, DeferredFile, Destination, Durable, wav_header_finalized};

/// What the file held when the worker synced it.
type Held = Arc<Mutex<Option<Vec<u8>>>>;

/// A regular file in memory. It takes every write and then answers the
/// sync like a mount whose quota ran out.
pub(super) struct Unstored {
    file: io::Cursor<Vec<u8>>,
    held: Held,
}

impl Unstored {
    pub(super) fn new() -> (Self, Held) {
        let held = Held::default();
        let file = Self {
            file: io::Cursor::default(),
            held: Arc::clone(&held),
        };
        (file, held)
    }
}

impl Write for Unstored {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Unstored {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

impl DeferredFile for Unstored {
    fn begin(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Durable for Unstored {
    fn sync(&mut self) -> io::Result<()> {
        *self.held.lock().expect("copy") = Some(self.file.get_ref().clone());
        Err(io::Error::new(
            io::ErrorKind::QuotaExceeded,
            "disk quota exceeded",
        ))
    }
}

/// Record one frame to `open(file)`. Return the exit status and what
/// the file held when it was synced.
pub(super) fn unstored_capture(
    config: &Config,
    open: impl FnOnce(Unstored) -> Destination,
) -> (i32, Vec<u8>) {
    let (file, held) = Unstored::new();
    let output = open(file);
    let script = Script::default();
    let install = || script.install_handler();
    let shared = setup_capture(config, FIXTURE_RATE_HZ, |_| Ok(output), install);
    let shared = shared.expect("output setup");
    let mut radio = FakeRadio::new(&script);
    // A named recording starts with the first samples. Wait for it.
    radio.output = Some(Arc::clone(&shared));
    let started = Instant::now();
    let status = record_prepared(
        radio,
        config,
        FIXTURE_RATE_HZ,
        &shared,
        &script.interrupted,
        move || started.elapsed(),
        tick,
    );
    let held = held.lock().expect("copy").take();
    (status, held.expect("the worker synced the file"))
}

#[test]
fn a_recording_that_was_not_stored_fails_with_every_sample_written() {
    let config = capture_config(&["-n", "1"]);
    let samples = SETTLED_IQ.map(i16::to_le_bytes);
    let (status, held) = unstored_capture(&config, Destination::file);
    assert_eq!((status, held.as_slice()), (1, samples.as_flattened()));
    // `-r - > FILE` is such a recording too.
    let (status, held) = unstored_capture(&config, Destination::storage);
    assert_eq!((status, held.as_slice()), (1, samples.as_flattened()));
}

#[test]
fn a_wav_file_that_was_not_stored_fails_after_its_header_was_finalized() {
    let config = capture_config(&["-w", "-n", "1"]);
    let (status, held) = unstored_capture(&config, Destination::wav);
    assert_eq!(status, 1);
    let (header, samples) = held.split_at(WAV_HEADER_LEN);
    assert_eq!(samples, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
    let finalized = wav_header_finalized(held.len() as u64, &config.wav_params, FIXTURE_RATE_HZ);
    assert_eq!(header, finalized.expect("one complete frame"));
}
