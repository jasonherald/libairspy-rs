//! A radio that delivers from a thread of its own, as the driver does,
//! and an owner whose wait for the next second never ends by itself. Such
//! a capture finishes only if its owner is woken, and it prints a
//! progress line only when the test lets a second pass (#240).
//!
//! Like the driver, the radio keeps the first cause that anyone records
//! for the end of its stream, and it lets go of the callback only after
//! it has recorded its own.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use libairspy_rs::stream::MAX_RX_BACKLOG_BLOCKS;
use libairspy_rs::{Error, RxStopReason, TransferError};

use super::super::{Radio, ReceiverStop, prepare_output, progress_line, record, record_prepared};
use super::Step::{Data, Flush, Off, On, Start, Stop, Tune};
use super::stall::{SlowFile, slow_file};
use super::{
    FIXTURE_RATE_HZ, SETTLED_IQ, Script, Step, Transfer, WATCHDOG, block, capture_config,
    start_file,
};
use crate::{Destination, LOOP_SLEEP, RxShared, SampleType, lock_shared, on_transfer};

/// The unit of the fixtures' loss reports.
const UNIT: &str = "I/Q pairs";

/// How long the owner waits when nothing wakes it. Longer than a test
/// waits for its capture, so a wake that is missing fails the test.
const NO_TICK: Duration = Duration::from_secs(2 * WATCHDOG.as_secs());

/// The callback as the driver holds it.
type Callback = Box<dyn FnMut(Transfer<'_>) -> bool + Send>;

/// What the owner does next, as the radio's thread learns of it.
enum Owner {
    /// It waits for its next look at the stream. The handle wakes it.
    Waits(Thread),
    /// It stops RX.
    Stops,
}

/// What the radio's thread can see and do.
struct Air {
    callback: Callback,
    /// What the owner does, in order.
    owner: Receiver<Owner>,
    /// Why the stream ended. The first cause stays.
    cause: Arc<OnceLock<RxStopReason>>,
    shared: Arc<Mutex<RxShared>>,
    /// The capture's clock in microseconds.
    clock: Arc<AtomicU64>,
}

impl Air {
    /// Block until the owner waits or stops RX.
    fn next_move(&self) -> Owner {
        self.owner
            .recv_timeout(WATCHDOG)
            .expect("the owner neither waited nor stopped RX")
    }

    /// Block until the owner waits for its next look at the stream.
    fn owner_waits(&self) -> Thread {
        match self.next_move() {
            Owner::Waits(owner) => Some(owner),
            Owner::Stops => None,
        }
        .expect("the owner stopped RX instead of waiting")
    }

    /// One block of one frame, a microsecond after the last.
    fn deliver(&mut self, dropped_samples: u64) -> bool {
        self.clock.fetch_add(1, Ordering::SeqCst);
        (self.callback)(block(&SETTLED_IQ, dropped_samples))
    }

    /// A second passes and nothing ends the capture: the owner's wait
    /// runs out, the owner looks at the stream and waits again.
    fn tick(&self, owner: &Thread) -> Thread {
        owner.unpark();
        self.owner_waits()
    }

    /// Delivery is over. In the driver's order: record why, unless a
    /// stop got there first, and only then let go of the callback.
    fn end(self, cause: RxStopReason) {
        let _ = self.cause.set(cause);
        drop(self.callback);
    }
}

/// What the radio's thread does with the callback.
type Delivery = Box<dyn FnOnce(Callback) + Send>;

struct LiveRadio {
    script: Script,
    delivery: Option<Delivery>,
    /// Shared with the radio's thread.
    cause: Arc<OnceLock<RxStopReason>>,
    /// Tells the radio's thread of a stop.
    owner: Sender<Owner>,
    worker: Option<JoinHandle<()>>,
}

impl LiveRadio {
    /// `delivery` runs on the radio's thread, with the callback and the
    /// cause that the radio shares with it.
    fn new(
        script: Script,
        owner: Sender<Owner>,
        delivery: impl FnOnce(Callback, Arc<OnceLock<RxStopReason>>) + Send + 'static,
    ) -> Self {
        let cause = Arc::new(OnceLock::new());
        let theirs = Arc::clone(&cause);
        Self {
            script,
            delivery: Some(Box::new(move |callback| delivery(callback, theirs))),
            cause,
            owner,
            worker: None,
        }
    }
}

impl Radio for LiveRadio {
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        self.script.step(Start);
        let delivery = self.delivery.take().expect("one start");
        self.worker = Some(std::thread::spawn(move || delivery(Box::new(callback))));
        Ok(())
    }

    fn tune(&mut self, _: u32) -> Result<(), Error> {
        self.script.step(Tune);
        Ok(())
    }

    fn bias(&mut self, enabled: bool) -> Result<(), Error> {
        self.script.step(if enabled { On } else { Off });
        Ok(())
    }

    /// The driver reports a stream until it has a cause for its end.
    /// This radio reports one until it is stopped, so a capture here
    /// ends on the release of the callback alone.
    fn streaming(&mut self) -> bool {
        true
    }

    fn stop(&mut self) -> ReceiverStop {
        self.script.step(Stop);
        // A stop is the cause only of a stream that has none yet.
        let _ = self.cause.set(RxStopReason::Requested);
        let _ = self.owner.send(Owner::Stops);
        if let Some(thread) = self.worker.take() {
            thread.join().expect("radio thread");
        }
        ReceiverStop {
            reason: self.cause.get().copied(),
            ..ReceiverStop::default()
        }
    }
}

/// Run a capture on a thread of its own, its owner, and return its
/// status. One frame settles the stream.
fn capture(
    options: &'static [&'static str],
    script: &Script,
    destination: Destination,
    delivery: impl FnOnce(Air) + Send + 'static,
) -> i32 {
    let (moves, owner) = mpsc::channel();
    let (done, status) = mpsc::channel();
    let script = script.clone();
    std::thread::spawn(move || {
        let config = capture_config(options);
        let mut state = prepare_output(&config, destination, FIXTURE_RATE_HZ).expect("setup");
        state.settling_frames = 1;
        let shared = Arc::new(Mutex::new(state));
        let clock = Arc::new(AtomicU64::new(0));
        let air = (Arc::clone(&shared), Arc::clone(&clock));
        let radio = LiveRadio::new(script.clone(), moves.clone(), move |callback, cause| {
            let (shared, clock) = air;
            delivery(Air {
                callback,
                owner,
                cause,
                shared,
                clock,
            });
        });
        let status = record_prepared(
            radio,
            &config,
            FIXTURE_RATE_HZ,
            &shared,
            &script.interrupted,
            move || Duration::from_micros(clock.load(Ordering::SeqCst)),
            move || {
                let _ = moves.send(Owner::Waits(std::thread::current()));
                std::thread::park_timeout(NO_TICK);
            },
        );
        let _ = done.send(status);
    });
    status
        .recv_timeout(WATCHDOG)
        .expect("the capture never finished: nothing woke its owner")
}

#[test]
fn the_owner_wakes_when_the_callback_ends_the_capture() {
    for (bias, drained, end) in [
        ("0", 0, &[Data, Stop, Flush][..]),
        (
            "1",
            MAX_RX_BACKLOG_BLOCKS + 1,
            &[Data, Off, Stop, Flush][..],
        ),
    ] {
        let script = Script::default();
        let status = capture(
            if bias == "1" {
                &["-n", "1", "-b", "1"]
            } else {
                &["-n", "1"]
            },
            &script,
            Destination::stream(script.clone()),
            move |mut air| {
                // Nothing arrives before the owner waits, so only a wake
                // can end that wait. A second that passes does not end
                // the capture.
                let owner = air.owner_waits();
                air.tick(&owner);
                // With bias on, the blocks of the radio's backlog first.
                for _ in 0..=drained {
                    assert!(air.deliver(0));
                }
                // This frame reaches the count. The radio still reports
                // a stream when it lets go of the callback.
                assert!(!air.deliver(0));
                air.end(RxStopReason::Callback);
            },
        );
        assert_eq!(status, 0, "-b {bias}");
        let steps = script.steps();
        assert!(steps.ends_with(end), "-b {bias} {steps:?}");
        assert_eq!(count(&steps, On), usize::from(bias == "1"));
    }
}

fn count(steps: &[Step], step: Step) -> usize {
    steps.iter().filter(|&&item| item == step).count()
}

#[test]
fn the_owner_leaves_rx_alone_until_the_radio_has_recorded_the_end() {
    let script = Script::default();
    let status = capture(
        &["-n", "1"],
        &script,
        Destination::stream(script.clone()),
        |mut air| {
            let owner = air.owner_waits();
            // One frame settles the stream.
            assert!(air.deliver(0));
            // This frame reaches the count. The radio has yet to record
            // that the callback ended the stream: a stop that arrives
            // now is the first cause, and it stays.
            assert!(!air.deliver(0));
            // A second passes. The owner looks at the stream and waits
            // again, or it stops RX. The report shows which it was.
            owner.unpark();
            air.next_move();
            air.end(RxStopReason::Callback);
        },
    );
    // The count was reached, and that is what the capture reports.
    assert_eq!(status, 0);
    let steps = script.steps();
    assert!(steps.ends_with(&[Data, Stop, Flush]), "{steps:?}");
}

#[test]
fn the_owner_wakes_when_the_driver_ends_rx_itself() {
    let script = Script::default();
    let status = capture(
        &[],
        &script,
        Destination::stream(script.clone()),
        |mut air| {
            air.owner_waits();
            assert!(air.deliver(0));
            // Recorded, and the callback asks for more. The radio is
            // then unplugged: the driver records that, its thread ends
            // and lets go of the callback, which never returned `false`.
            assert!(air.deliver(0));
            air.end(RxStopReason::Transfer(TransferError::Disconnected));
        },
    );
    assert_eq!(status, 1);
    let steps = script.steps();
    assert!(steps.ends_with(&[Data, Stop, Flush]), "{steps:?}");
}

/// A radio whose stream ends while the owner looks at it. The look
/// still shows a stream, and the radio has let go of the callback before
/// the owner can wait.
struct LateBlock {
    callback: Option<Callback>,
    looks: usize,
}

impl Radio for LateBlock {
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        self.callback = Some(Box::new(callback));
        Ok(())
    }

    fn tune(&mut self, _: u32) -> Result<(), Error> {
        Ok(())
    }

    fn bias(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    fn streaming(&mut self) -> bool {
        self.looks += 1;
        // The first look is the check after startup.
        if self.looks == 2
            && let Some(mut callback) = self.callback.take()
        {
            assert!(callback(block(&SETTLED_IQ, 0)));
            assert!(!callback(block(&SETTLED_IQ, 0)));
        }
        true
    }

    fn stop(&mut self) -> ReceiverStop {
        ReceiverStop {
            reason: Some(RxStopReason::Callback),
            ..ReceiverStop::default()
        }
    }
}

#[test]
fn the_owner_does_not_wait_once_the_capture_is_over() {
    let config = capture_config(&["-n", "1"]);
    let output = Destination::stream(std::io::sink());
    let mut state = prepare_output(&config, output, FIXTURE_RATE_HZ).expect("setup");
    state.settling_frames = 1;
    let mut waits = 0;
    let status = record_prepared(
        LateBlock {
            callback: None,
            looks: 0,
        },
        &config,
        FIXTURE_RATE_HZ,
        &Arc::new(Mutex::new(state)),
        &Script::default().interrupted,
        || Duration::ZERO,
        || waits += 1,
    );
    assert_eq!(status, 0);
    // A wake can be used up before the owner waits. The flag still counts.
    assert_eq!(waits, 0);
}

/// A radio that streams on while the owner looks at it, as a wake for
/// the owner arrives, and whose stream has failed by the next look.
struct WokenOwner<'a> {
    callback: Option<Callback>,
    looks: usize,
    /// When the wake arrived.
    woken: Option<Instant>,
    /// How long the owner then took to look again.
    waited: &'a Cell<Option<Duration>>,
}

impl Radio for WokenOwner<'_> {
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        // Kept until the stop, so that only the wake can end the wait.
        self.callback = Some(Box::new(callback));
        Ok(())
    }

    fn tune(&mut self, _: u32) -> Result<(), Error> {
        Ok(())
    }

    fn bias(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    fn streaming(&mut self) -> bool {
        self.looks += 1;
        match self.looks {
            // The check after startup.
            1 => true,
            2 => {
                std::thread::current().unpark();
                self.woken = Some(Instant::now());
                true
            }
            3 => {
                self.waited.set(self.woken.map(|at| at.elapsed()));
                false
            }
            _ => false,
        }
    }

    fn stop(&mut self) -> ReceiverStop {
        self.callback = None;
        ReceiverStop {
            reason: Some(RxStopReason::Transfer(TransferError::Disconnected)),
            ..ReceiverStop::default()
        }
    }
}

/// The other captures here replace the owner's wait. This one runs
/// `record` with the wait of the tool itself, a second long.
#[test]
fn a_wake_ends_the_tools_own_wait_before_its_second_is_over() {
    let waited = Cell::new(None);
    let status = record(
        WokenOwner {
            callback: None,
            looks: 0,
            woken: None,
            waited: &waited,
        },
        &capture_config(&[]),
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::stream(std::io::sink())),
        || Ok(()),
        &Script::default().interrupted,
    );
    // The stream failed with nothing recorded.
    assert_eq!(status, 1);
    let waited = waited.get().expect("a look after the wait");
    assert!(waited < LOOP_SLEEP, "{waited:?}");
}

/// A recording of 53 frames to a file that is slow to start. The test
/// lets four seconds pass: one before the file is ready, one after the
/// first recorded block, one after the first measured rate and one
/// after a loss.
fn slow_start_capture() -> i32 {
    let SlowFile {
        file,
        starting,
        release,
        ..
    } = slow_file();
    capture(&["-n", "53"], &Script::default(), file, move |mut air| {
        let owner = air.owner_waits();
        // The first samples start the file on the worker, and more
        // arrive while the worker is still at it.
        assert!(air.deliver(0));
        starting
            .recv_timeout(WATCHDOG)
            .expect("file start requested");
        assert!(air.deliver(0));
        let owner = air.tick(&owner);
        release.send(()).expect("finish start");
        start_file(&air.shared);
        // Recorded, and nothing is measured yet.
        assert!(air.deliver(0));
        let owner = air.tick(&owner);
        // Fifty more blocks complete the first window: 50 frames in
        // 50 microseconds, and 6 MSPS moves a fifth of the way to 1.
        for _ in 0..50 {
            assert!(air.deliver(0));
        }
        let owner = air.tick(&owner);
        assert!(air.deliver(5));
        air.tick(&owner);
        assert!(!air.deliver(0));
        air.end(RxStopReason::Callback);
    })
}

#[cfg(target_os = "linux")]
#[test]
fn progress_lines_report_measured_rates_only_and_on_stderr() {
    // Isolate the process-wide diagnostics from other concurrent tests.
    const CHILD: &str = "AIRSPY_RX_PROGRESS_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // The loss makes this a failed capture, as for any other.
        assert_eq!(slow_start_capture(), 1);
        return;
    }
    let output = std::process::Command::new("/proc/self/exe")
        .args([
            "--exact",
            "capture::tests::live::progress_lines_report_measured_rates_only_and_on_stderr",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("run the capture");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let progress: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("Streaming at"))
        .collect();
    assert_eq!(
        progress,
        [
            "Streaming at 5.000 MSPS",
            "Streaming at 5.000 MSPS, dropped 5 I/Q pairs"
        ],
        "{log}"
    );
    assert!(log.contains("Sample count reached"), "{log}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Streaming at"), "{stdout}");
}

// Other systems run the same capture without a look at its diagnostics.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_capture_to_a_slow_file_reaches_its_count() {
    assert_eq!(slow_start_capture(), 1);
}

#[test]
fn there_is_no_progress_line_before_a_rate_is_measured() {
    let SlowFile {
        file,
        starting,
        release,
        ..
    } = slow_file();
    let config = capture_config(&["-n", "100"]);
    let mut state = prepare_output(&config, file, FIXTURE_RATE_HZ).expect("setup");
    state.settling_frames = 1;
    let shared = Mutex::new(state);
    let line = || progress_line(&lock_shared(&shared), UNIT);
    let mut micros = 0;
    let mut deliver = |dropped_samples| {
        micros += 1;
        on_transfer(
            &shared,
            Duration::from_micros(micros),
            SampleType::Int16Iq,
            false,
            &block(&SETTLED_IQ, dropped_samples),
        )
    };

    // Nothing has arrived. The nominal 6 MSPS is not a measurement.
    assert_eq!(line(), None);
    // Samples arrive while the worker still starts the file.
    assert!(deliver(0));
    starting
        .recv_timeout(WATCHDOG)
        .expect("file start requested");
    assert!(deliver(0));
    assert!(deliver(0));
    assert_eq!(line(), None);

    release.send(()).expect("finish start");
    start_file(&shared);
    // The first recorded block starts the first window of fifty.
    assert!(deliver(0));
    assert_eq!(line(), None);
    for _ in 0..49 {
        assert!(deliver(0));
    }
    assert_eq!(line(), None);
    // 50 frames in 50 microseconds: 6 MSPS moves a fifth of the way to 1.
    assert!(deliver(0));
    assert_eq!(line().as_deref(), Some("Streaming at 5.000 MSPS"));
    assert!(deliver(5));
    assert_eq!(
        line().as_deref(),
        Some("Streaming at 5.000 MSPS, dropped 5 I/Q pairs")
    );
}
