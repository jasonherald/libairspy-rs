//! Exercise a blocked write with an independent observer of the callback.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::prepare_output;
use super::{FIXTURE_RATE_HZ, SETTLED_IQ, block, capture_config};
use crate::{DeferredFile, Destination, SampleType, finalize_output, lock_shared, on_transfer};

#[cfg(target_os = "linux")]
#[path = "pipes.rs"]
mod pipes;

const WATCHDOG: Duration = Duration::from_secs(5);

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
    assert_eq!(finalize_output(&config, &shared, FIXTURE_RATE_HZ), recover);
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

struct SlowClose {
    release: Receiver<()>,
    closed: SyncSender<()>,
}

impl Write for SlowClose {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SlowClose {
    fn drop(&mut self) {
        if self.release.recv_timeout(WATCHDOG).is_ok() {
            let _ = self.closed.send(());
        }
    }
}

#[test]
fn a_stalled_close_cannot_report_success_or_prevent_shutdown() {
    let (resume, release) = mpsc::sync_channel(1);
    let (closed, done) = mpsc::sync_channel(1);
    let output = Destination::stream(SlowClose { release, closed });
    let config = capture_config(&["-n", "0"]);
    let state = prepare_output(&config, output, FIXTURE_RATE_HZ).expect("setup");
    assert!(!finalize_output(
        &config,
        &Mutex::new(state),
        FIXTURE_RATE_HZ
    ));
    resume.send(()).expect("release pending close");
    done.recv_timeout(WATCHDOG).expect("worker closed output");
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

impl DeferredFile for SlowStart {
    fn begin(&mut self) -> io::Result<()> {
        self.entered.try_send(()).expect("one start");
        self.resume.recv_timeout(WATCHDOG).expect("release start");
        self.started = true;
        Ok(())
    }
}

#[test]
fn a_slow_file_start_costs_the_recording_no_samples() {
    let (entered, starting) = mpsc::sync_channel(1);
    let (release, resume) = mpsc::sync_channel(1);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let file = Destination::file(SlowStart {
        entered,
        resume,
        recorded: Arc::clone(&recorded),
        started: false,
    });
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
