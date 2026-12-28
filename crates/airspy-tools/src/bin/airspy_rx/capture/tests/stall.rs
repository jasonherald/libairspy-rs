//! Exercise a blocked write with an independent observer of the callback.

use std::io::{self, Write};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::prepare_output;
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, Step, block, capture_config, finalize,
    finalize_within, record,
};
use crate::writer::OUTPUT_TIMEOUT;
use crate::{
    DeferredFile, Destination, Durable, SampleType, finalize_output, lock_shared, on_transfer,
};

#[cfg(target_os = "linux")]
#[path = "pipes.rs"]
mod pipes;

const WATCHDOG: Duration = Duration::from_secs(5);

/// How far past the limit of a stream the slow files of these tests
/// go. The tool has given a stream up by then, with time to spare for
/// a thread that wakes up late.
const PAST_THE_LIMIT: Duration = Duration::from_millis(250);

struct Paused {
    entered: SyncSender<Vec<u8>>,
    resume: Receiver<()>,
    closed: SyncSender<()>,
}

impl Write for Paused {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.entered.try_send(bytes.to_vec()).expect("one block");
        self.resume.recv_timeout(WATCHDOG).expect("release writer");
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        let _ = self.closed.send(());
    }
}

fn start_callback(
    producer: Arc<Mutex<crate::RxShared>>,
) -> (std::thread::JoinHandle<()>, Receiver<bool>) {
    let (sent, result) = mpsc::sync_channel(1);
    let callback = std::thread::spawn(move || {
        let more = on_transfer(
            &producer,
            Duration::ZERO,
            SampleType::Int16Iq,
            false,
            &block(&SETTLED_IQ, 7),
        );
        sent.send(more).expect("callback result");
    });
    (callback, result)
}

fn pause_writer(recover: bool) {
    let (entered, writing) = mpsc::sync_channel(1);
    let (release, resume) = mpsc::sync_channel(1);
    let (closed, dropped) = mpsc::sync_channel(1);
    let writer = Destination::stream(Paused {
        entered,
        resume,
        closed,
    });
    let config = capture_config(&["-n", "2"]);
    let mut state = prepare_output(&config, writer, FIXTURE_RATE_HZ).expect("setup");
    state.settling_frames = 0;
    let shared = Arc::new(Mutex::new(state));
    let (callback, result) = start_callback(Arc::clone(&shared));
    let bytes = writing.recv_timeout(WATCHDOG).expect("entered write");
    assert_eq!(bytes, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
    {
        let state = shared
            .try_lock()
            .expect("statistics available during write");
        assert_eq!(state.remaining, Some(4));
        assert_eq!(state.dropped_frames, 7);
        assert!(state.writer.is_none());
    }
    assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
    if recover {
        release.send(()).expect("resume");
    }
    assert_eq!(
        result.recv_timeout(WATCHDOG).expect("bounded callback"),
        recover
    );
    callback.join().expect("join callback");
    check_result(&shared, recover);
    assert_eq!(finalize(&config, &shared, FIXTURE_RATE_HZ), recover);
    if !recover {
        release.send(()).expect("release after failure");
    }
    dropped
        .recv_timeout(WATCHDOG)
        .expect("worker released handle");
    assert!(writing.try_recv().is_err());
}

fn check_result(shared: &Mutex<crate::RxShared>, recover: bool) {
    let state = shared.lock().expect("state");
    assert_eq!(state.writer.is_some(), recover);
    assert_eq!(
        state.write_error.as_ref().map(io::Error::kind),
        (!recover).then_some(io::ErrorKind::TimedOut)
    );
}

#[test]
fn a_stalled_writer_cannot_lock_statistics_or_queue_more_blocks() {
    pause_writer(false);
}

#[test]
fn temporary_backpressure_returns_the_buffer_and_permits_more_samples() {
    pause_writer(true);
}

/// An output in memory that takes as long to close as `close` runs, on
/// the output worker.
pub(super) struct SlowClose {
    bytes: io::Cursor<Vec<u8>>,
    close: Option<Box<dyn FnOnce() + Send>>,
}

impl SlowClose {
    pub(super) fn new(close: impl FnOnce() + Send + 'static) -> Self {
        Self {
            bytes: io::Cursor::default(),
            close: Some(Box::new(close)),
        }
    }
}

impl Write for SlowClose {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Seek for SlowClose {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.bytes.seek(to)
    }
}

impl DeferredFile for SlowClose {
    fn begin(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Durable for SlowClose {
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SlowClose {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            close();
        }
    }
}

/// The tool clears the stop flag once it has announced that a file is
/// slow to close. Wait for that, as somebody who reads the notice would.
pub(super) fn announced(stop: &AtomicBool) -> bool {
    let started = Instant::now();
    while stop.load(Ordering::SeqCst) {
        if started.elapsed() > WATCHDOG {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// A close that stays blocked until the test sends on `resume`. `done`
/// then tells that the worker finished it.
fn blocked_close() -> (impl FnOnce() + Send, SyncSender<()>, Receiver<()>) {
    let (resume, release) = mpsc::sync_channel(1);
    let (closed, done) = mpsc::sync_channel(1);
    let close = move || {
        if release.recv_timeout(WATCHDOG).is_ok() {
            let _ = closed.send(());
        }
    };
    (close, resume, done)
}

#[test]
fn a_stalled_close_cannot_report_success_or_prevent_shutdown() {
    let (close, resume, done) = blocked_close();
    let output = Destination::stream(SlowClose::new(close));
    let config = capture_config(&["-n", "0"]);
    let state = prepare_output(&config, output, FIXTURE_RATE_HZ).expect("setup");
    // A reader that stopped draining gets one second and no notice. The
    // request that stopped the capture stays as it was.
    let stop = AtomicBool::new(true);
    assert!(!finalize_output(
        &config,
        &Mutex::new(state),
        FIXTURE_RATE_HZ,
        Some(&stop)
    ));
    assert!(stop.load(Ordering::SeqCst));
    resume.send(()).expect("release pending close");
    done.recv_timeout(WATCHDOG).expect("worker closed output");
}

/// Finalize a regular file that closes only after the tool has announced
/// the wait, which it does once a stream's limit has passed.
fn close_after_the_notice(options: &[&str], open: impl FnOnce(SlowClose) -> Destination) {
    // Ctrl-C ended the capture. That request is not about the file.
    let stop = Arc::new(AtomicBool::new(true));
    let (closed, done) = mpsc::sync_channel(1);
    let notice = Arc::clone(&stop);
    let file = SlowClose::new(move || {
        let _ = closed.send(announced(&notice));
    });
    let config = capture_config(options);
    let state = prepare_output(&config, open(file), FIXTURE_RATE_HZ).expect("setup");
    assert!(finalize_output(
        &config,
        &Mutex::new(state),
        FIXTURE_RATE_HZ,
        Some(&stop)
    ));
    assert!(done.recv_timeout(WATCHDOG).expect("worker closed the file"));
}

#[test]
fn a_recording_that_is_slow_to_close_still_succeeds() {
    close_after_the_notice(&["-n", "0"], Destination::file);
}

#[test]
fn a_wav_file_that_is_slow_to_close_still_succeeds() {
    close_after_the_notice(&["-w", "-n", "0"], Destination::wav);
}

#[test]
fn a_regular_file_on_stdout_that_is_slow_to_close_still_succeeds() {
    close_after_the_notice(&["-n", "0"], Destination::storage);
}

/// The capture tests finalize their recordings through `finalize`,
/// and most of those are real files. On a busy disk a sync takes longer
/// than a stream may take to close, which fails no capture (#277).
#[test]
fn the_capture_tests_wait_for_a_slow_file_as_the_tool_does() {
    let (closed, done) = mpsc::sync_channel(1);
    let file = SlowClose::new(move || {
        std::thread::sleep(OUTPUT_TIMEOUT + PAST_THE_LIMIT);
        let _ = closed.send(());
    });
    let config = capture_config(&["-n", "0"]);
    let state = prepare_output(&config, Destination::file(file), FIXTURE_RATE_HZ).expect("setup");
    assert!(finalize(&config, &Mutex::new(state), FIXTURE_RATE_HZ));
    done.recv_timeout(WATCHDOG).expect("worker closed the file");
}

/// Nobody else sets the stop flag of those tests, so a worker that
/// never finishes a file would hold them for good. They fail instead.
#[test]
fn a_file_that_never_closes_fails_a_capture_test_instead_of_holding_it() {
    let (close, resume, done) = blocked_close();
    let file = Destination::file(SlowClose::new(close));
    let config = capture_config(&["-n", "0"]);
    let state = Mutex::new(prepare_output(&config, file, FIXTURE_RATE_HZ).expect("setup"));
    // Overdue at once. The watchdog then asks a second before the tool
    // announces the wait and clears the stop flag, where a single
    // request would be lost.
    let limit = Duration::ZERO;
    let held = std::panic::catch_unwind(AssertUnwindSafe(|| {
        finalize_within(limit, &config, &state, FIXTURE_RATE_HZ)
    }));
    let failure = held.expect_err("the test went on");
    assert_eq!(
        failure.downcast_ref::<&str>(),
        Some(&"the output worker never finished the file")
    );
    // The close is still blocked, so the test was not held until it ended.
    resume.send(()).expect("release pending close");
    done.recv_timeout(WATCHDOG).expect("worker closed the file");
}

#[test]
fn a_stop_request_after_the_notice_ends_the_wait_for_a_file() {
    stop_after_the_notice(Destination::file);
}

#[test]
fn a_stop_request_after_the_notice_ends_the_wait_for_a_file_on_stdout() {
    stop_after_the_notice(Destination::storage);
}

fn stop_after_the_notice(open: impl FnOnce(SlowClose) -> Destination) {
    // Ctrl-C ended the capture. That request is not about the file.
    let stop = Arc::new(AtomicBool::new(true));
    let asked_again = Arc::new(AtomicBool::new(false));
    let (close, resume, done) = blocked_close();
    let (user, asked) = (Arc::clone(&stop), Arc::clone(&asked_again));
    let file = open(SlowClose::new(move || {
        // The filesystem never answers. Told so, the user asks again.
        if announced(&user) {
            asked.store(true, Ordering::SeqCst);
            user.store(true, Ordering::SeqCst);
        }
        close();
    }));
    let config = capture_config(&["-n", "0"]);
    let state = prepare_output(&config, file, FIXTURE_RATE_HZ).expect("setup");
    assert!(!finalize_output(
        &config,
        &Mutex::new(state),
        FIXTURE_RATE_HZ,
        Some(&stop)
    ));
    assert!(asked_again.load(Ordering::SeqCst), "gave up unasked");
    resume.send(()).expect("release pending close");
    done.recv_timeout(WATCHDOG).expect("worker closed the file");
}

#[test]
fn a_failed_handler_cannot_leave_setup_waiting_for_a_file() {
    let (close, resume, done) = blocked_close();
    let file = Destination::wav(SlowClose::new(close));
    let script = Script {
        failures: &[Step::Handler],
        ..Script::default()
    };
    // Without a handler nobody can ask to stop waiting.
    let status = record(
        FakeRadio::new(&script),
        &capture_config(&["-w"]),
        FIXTURE_RATE_HZ,
        |_| Ok(file),
        || script.install_handler(),
        &script.interrupted,
    );
    assert_eq!(status, 1);
    resume.send(()).expect("close still pending");
    done.recv_timeout(WATCHDOG).expect("worker closed the file");
}

/// A regular file whose truncation or creation takes as long as the test
/// holds it, like replacing a recording of several gigabytes.
struct SlowStart {
    entered: SyncSender<()>,
    resume: Receiver<()>,
    recorded: Arc<Mutex<Vec<u8>>>,
    started: bool,
}

impl Write for SlowStart {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.started {
            return Err(io::Error::other("samples written before the file started"));
        }
        self.recorded
            .lock()
            .expect("recording")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Durable for SlowStart {
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl DeferredFile for SlowStart {
    fn begin(&mut self) -> io::Result<()> {
        self.entered.try_send(()).expect("one start");
        self.resume.recv_timeout(WATCHDOG).expect("release start");
        self.started = true;
        Ok(())
    }
}

/// What a test holds of a file that is slow to start.
pub(super) struct SlowFile {
    pub(super) file: Destination,
    /// Receives once the worker has begun to start the file.
    pub(super) starting: Receiver<()>,
    /// Send to let the start finish.
    pub(super) release: SyncSender<()>,
    pub(super) recorded: Arc<Mutex<Vec<u8>>>,
}

pub(super) fn slow_file() -> SlowFile {
    let (entered, starting) = mpsc::sync_channel(1);
    let (release, resume) = mpsc::sync_channel(1);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let file = Destination::file(SlowStart {
        entered,
        resume,
        recorded: Arc::clone(&recorded),
        started: false,
    });
    SlowFile {
        file,
        starting,
        release,
        recorded,
    }
}

#[test]
fn a_slow_file_start_costs_the_recording_no_samples() {
    let SlowFile {
        file,
        starting,
        release,
        recorded,
    } = slow_file();
    let config = capture_config(&["-n", "1"]);
    let mut state = prepare_output(&config, file, FIXTURE_RATE_HZ).expect("setup");
    // Each one-frame block then spans the whole settling interval.
    state.settling_frames = 1;
    let shared = Mutex::new(state);
    let deliver = |dropped_samples| {
        on_transfer(
            &shared,
            Duration::ZERO,
            SampleType::Int16Iq,
            false,
            &block(&SETTLED_IQ, dropped_samples),
        )
    };

    // The first samples start the file on the worker. Nothing waits here.
    assert!(deliver(1));
    starting
        .recv_timeout(WATCHDOG)
        .expect("file start requested");
    // Settling is over and the file is not ready. A callback that waited
    // would overrun the driver, as these loss reports pretend it did.
    assert!(deliver(2));
    assert!(deliver(3));
    assert!(recorded.lock().expect("recording").is_empty());

    release.send(()).expect("finish start");
    // A live radio keeps streaming until a block reaches the ready file.
    let waiting = Instant::now();
    while deliver(0) {
        assert!(waiting.elapsed() < WATCHDOG, "file never became ready");
        std::thread::yield_now();
    }
    assert_eq!(lock_shared(&shared).dropped_frames, 0);
    assert_eq!(
        *recorded.lock().expect("recording"),
        SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
    );
}

#[test]
fn a_stop_request_during_a_slow_file_start_ends_with_an_empty_recording() {
    let SlowFile {
        file,
        starting,
        release,
        recorded,
    } = slow_file();
    let (told, waited) = mpsc::sync_channel(1);
    let script = Script::default();
    let stop = Arc::clone(&script.interrupted);
    let mut radio = FakeRadio::new(&script);
    radio.before_settled = Some(Box::new(move || {
        // Ctrl-C arrives while the worker is still replacing the file.
        starting
            .recv_timeout(WATCHDOG)
            .expect("file start requested");
        stop.store(true, Ordering::SeqCst);
        // The filesystem takes until the tool has said that it waits.
        std::thread::spawn(move || {
            told.send(announced(&stop)).expect("report the notice");
            release.send(()).expect("finish start");
        });
    }));
    let status = record(
        radio,
        &capture_config(&["-n", "1"]),
        FIXTURE_RATE_HZ,
        |_| Ok(file),
        || script.install_handler(),
        &script.interrupted,
    );
    assert!(waited.recv_timeout(WATCHDOG).expect("slow start"));
    assert_eq!(status, 0);
    assert!(recorded.lock().expect("recording").is_empty());
}
