use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use airspy_tools::wav::WAV_HEADER_LEN;
use libairspy_rs::{Error, RxStopReason, Samples, commands::SampleType};

use super::{Radio, ReceiverStop, Session, Transfer, record};
use crate::tests::capture_config;
use crate::{Destination, Durable};
use Step::{Data, Flush, Handler, Header, Off, On, Open, Ready, Start, Stop, Stream, Tune, Worker};

#[path = "tests/command.rs"]
mod command;
#[path = "tests/live.rs"]
mod live;
#[path = "tests/loss.rs"]
mod loss;
#[path = "tests/named.rs"]
mod named;
#[path = "tests/packed.rs"]
mod packed;
#[cfg(target_os = "linux")]
#[path = "tests/reasons.rs"]
mod reasons;
#[path = "tests/stall.rs"]
mod stall;
#[path = "tests/unstored.rs"]
mod unstored;
#[path = "tests/wav.rs"]
mod wav;
#[path = "tests/wav_files.rs"]
mod wav_files;

// Simulated output rate shared by the fake radio and WAV assertions.
const FIXTURE_RATE_HZ: u32 = 6_000_000;

// Called only by isolated children with the actual handler installed.
#[cfg(target_os = "linux")]
fn interrupt() {
    stop_with(rustix::process::Signal::TERM);
}

/// Send `signal` to this process and wait for the handler's stop request.
#[cfg(target_os = "linux")]
fn stop_with(signal: rustix::process::Signal) {
    use rustix::process::{getpid, kill_process};

    let started = Instant::now();
    kill_process(getpid(), signal).expect("signal this process");
    while !crate::DO_EXIT.load(Ordering::SeqCst) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{signal:?} did not request a stop"
        );
        std::thread::yield_now();
    }
}

/// Finalize the output as the tool does after a capture, with a stop
/// flag. A regular file then gets as long to sync and close as its
/// filesystem needs. Without the flag it gets the second that a stream
/// gets, and a sync on a busy disk takes longer (#277).
fn finalize(config: &crate::Config, shared: &Mutex<crate::RxShared>, rate: u32) -> bool {
    finalize_within(FILE_WATCHDOG, config, shared, rate)
}

/// [`finalize`] with the limit of its watchdog. A worker that never
/// finishes the file would hold the test for good. After `limit` the
/// watchdog sets the stop flag, which ends the tool's wait as a second
/// Ctrl-C does, and the test fails.
///
/// The tool clears the flag once, when it announces the wait. A single
/// request from just before that would be lost, so the watchdog asks
/// every [`ASK_AGAIN`] until finalization returns.
fn finalize_within(
    limit: Duration,
    config: &crate::Config,
    shared: &Mutex<crate::RxShared>,
    rate: u32,
) -> bool {
    let stop = AtomicBool::new(false);
    let (finished, watched) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let stop = &stop;
        let watchdog = scope.spawn(move || {
            let waiting = |time| watched.recv_timeout(time) == Err(mpsc::RecvTimeoutError::Timeout);
            let overdue = waiting(limit);
            let mut asking = overdue;
            while asking {
                stop.store(true, Ordering::SeqCst);
                asking = waiting(ASK_AGAIN);
            }
            overdue
        });
        let ok = crate::finalize_output(config, shared, rate, Some(stop));
        // Moved in here, so a panic above releases the watchdog too.
        drop(finished);
        let overdue = watchdog.join().expect("watchdog");
        assert!(!overdue, "the output worker never finished the file");
        ok
    })
}

// At 32 bits per IQ pair, 2^59 pairs overflow a u64 bit counter (#110).
const FIRST_IQ_BIT_OVERFLOW: &str = "576460752303423488";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Select,
    Format,
    Rate,
    Identity,
    Setup(crate::CaptureStep),
    Open,
    Header,
    Flush,
    Handler,
    Start,
    Worker,
    Tune,
    Ready,
    On,
    Stream,
    Data,
    Off,
    Stop,
}

#[derive(Clone, Default)]
struct Script {
    log: Arc<Mutex<Vec<Step>>>,
    failures: &'static [Step],
    interrupt_at: Option<Step>,
    interrupted: Arc<AtomicBool>,
    releases: Arc<AtomicUsize>,
}

impl Script {
    fn step(&self, step: Step) -> bool {
        let mut log = self.log.lock().expect("log");
        log.push(step);
        if self.interrupt_at == Some(step) {
            self.interrupted.store(true, Ordering::SeqCst);
        }
        // Each entry fails one attempt, so a retry can succeed.
        let attempts = log.iter().filter(|&&item| item == step).count();
        attempts > self.failures.iter().filter(|&&item| item == step).count()
    }

    fn steps(&self) -> Vec<Step> {
        self.log.lock().expect("log").clone()
    }

    fn install_handler(&self) -> io::Result<()> {
        self.step(Handler)
            .then_some(())
            .ok_or_else(|| io::Error::other("handler unavailable"))
    }

    fn capture(&self, bias: &str, wav: bool) -> i32 {
        let mut config = capture_config(&["-n", "1", "-b", bias]);
        config.receive_wav = wav;
        record(
            FakeRadio::new(self),
            &config,
            FIXTURE_RATE_HZ,
            |_| {
                if !self.step(Open) {
                    return Err(());
                }
                Ok(if wav {
                    Destination::wav(self.clone())
                } else {
                    Destination::stream(self.clone())
                })
            },
            || self.install_handler(),
            &self.interrupted,
        )
    }
}

// An output in memory has no storage that could fail later.
impl Durable for Script {
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<T> Durable for io::Cursor<T> {
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Seek for Script {
    fn seek(&mut self, _: io::SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Write for Script {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let step = if buf.len() == WAV_HEADER_LEN {
            Header
        } else {
            Data
        };
        self.step(step)
            .then_some(buf.len())
            .ok_or_else(|| io::Error::other("write failed"))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.step(Flush)
            .then_some(())
            .ok_or_else(|| io::Error::other("flush failed"))
    }
}

// At 6 MSPS, two queued 32k-frame blocks straddle the 10 ms boundary.
// The markers make even a one-frame capture sensitive to stale samples.
const QUEUED_FRAMES: usize = 32_768;
const SETTLED_IQ: [i16; 2] = [41, -42];
const STARTING_IQ: [i16; 2] = [28, -29];

/// Longest wait for the output worker before a test gives up.
const WATCHDOG: Duration = Duration::from_secs(5);

/// Longest wait for the output worker to sync and close a file. On a
/// busy disk one sync took seconds, so this is far above [`WATCHDOG`].
/// Only a worker that never finishes reaches it (#277).
const FILE_WATCHDOG: Duration = Duration::from_secs(60);

/// How often that watchdog repeats its stop request once it is overdue.
/// Well under the tenth of a second between two looks of the tool at
/// the stop flag.
const ASK_AGAIN: Duration = Duration::from_millis(10);

/// The wait of the tool itself between two looks at the stream.
fn tick() {
    std::thread::park_timeout(crate::LOOP_SLEEP);
}

/// A live radio streams on while the output worker truncates or creates a
/// file. This script is finite. Stretch its settling interval one frame at
/// a time instead, so that no scripted block arrives before the file is ready.
fn stream_until_ready(
    output: &Mutex<crate::RxShared>,
    callback: &mut impl FnMut(Transfer<'_>) -> bool,
) -> bool {
    let started = Instant::now();
    loop {
        let state = crate::lock_shared(output);
        if state.output_ready() {
            return true;
        }
        assert!(state.settling_frames > 1, "settling ended before the file");
        drop(state);
        assert!(started.elapsed() < WATCHDOG, "the file never became ready");
        if !callback(block(&STARTING_IQ, 1)) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// For tests that call the callback with an exact list of blocks: have
/// the worker start a regular file first, as earlier samples would have.
fn start_file(shared: &Mutex<crate::RxShared>) {
    let started = Instant::now();
    loop {
        let mut state = crate::lock_shared(shared);
        state.start_output().expect("start the file");
        if state.output_ready() {
            return;
        }
        drop(state);
        assert!(started.elapsed() < WATCHDOG, "the file never became ready");
        std::thread::yield_now();
    }
}

struct FakeRadio<'a> {
    script: &'a Script,
    /// The scripted blocks, which own the callback.
    deliver: Option<Box<dyn FnMut(bool) -> bool>>,
    /// The same once delivered, for as long as the radio streams. Like
    /// the driver, the radio lets go of the callback when its stream has
    /// ended, and no sooner.
    held: Option<Box<dyn FnMut(bool) -> bool>>,
    /// One driver loss report per settled one-frame IQ block.
    settled_drops: &'static [u64],
    /// The capture's own state, for a radio that outlasts a file start.
    output: Option<Arc<Mutex<crate::RxShared>>>,
    /// Runs once settling is over, just before the first recorded block.
    before_settled: Option<Box<dyn FnOnce()>>,
    /// Blocks already in flight still arrive after a stop request. The
    /// signal handler only sets a flag for the owner to act on.
    in_flight: bool,
    after_delivery: Option<fn()>,
    end: ReceiverStop,
    powered: bool,
    checked_ready: bool,
}

fn block(samples: &[i16], dropped_samples: u64) -> Transfer<'_> {
    Transfer {
        samples: Samples::Int16(samples),
        sample_type: SampleType::Int16Iq,
        dropped_samples,
    }
}

impl<'a> FakeRadio<'a> {
    fn new(script: &'a Script) -> Self {
        Self {
            script,
            deliver: None,
            held: None,
            settled_drops: &[0],
            output: None,
            before_settled: None,
            in_flight: false,
            after_delivery: None,
            end: ReceiverStop::default(),
            powered: false,
            checked_ready: false,
        }
    }
}

impl Drop for FakeRadio<'_> {
    fn drop(&mut self) {
        self.script.releases.fetch_add(1, Ordering::SeqCst);
    }
}

impl Radio for FakeRadio<'_> {
    fn start(
        &mut self,
        mut callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        if !self.script.step(Start) {
            return Err(Error::Other);
        }
        // Deliver enough early callbacks to exceed the settling interval
        // before start returns, even if a worker then fails to start.
        // Give every discarded block a loss report that must be ignored.
        let early = vec![11; QUEUED_FRAMES * 2];
        for _ in 0..3 {
            assert!(callback(block(&early, 1)));
        }
        if !self.script.step(Worker) {
            return Err(Error::StreamingThread);
        }
        let before_power = vec![17; QUEUED_FRAMES * 2];
        let queued = [vec![22; QUEUED_FRAMES * 2], vec![33; QUEUED_FRAMES * 2]];
        let settled_drops = self.settled_drops;
        let output = self.output.clone();
        let mut before_settled = self.before_settled.take();
        self.deliver = Some(Box::new(move |powered| {
            if powered {
                // The last block includes the tail of the device buffer.
                for _ in 0..=libairspy_rs::stream::MAX_RX_BACKLOG_BLOCKS {
                    if !callback(block(&before_power, 1)) {
                        return false;
                    }
                }
            }
            let [first, last] = &queued;
            if !callback(block(first, 1)) {
                return false;
            }
            if let Some(output) = &output
                && !stream_until_ready(output, &mut callback)
            {
                return false;
            }
            if !callback(block(last, 1)) {
                return false;
            }
            if let Some(check) = before_settled.take() {
                check();
            }
            settled_drops
                .iter()
                .all(|&lost| callback(block(&SETTLED_IQ, lost)))
        }));
        Ok(())
    }

    fn tune(&mut self, _: u32) -> Result<(), Error> {
        self.script.step(Tune).then_some(()).ok_or(Error::Other)
    }

    fn bias(&mut self, enabled: bool) -> Result<(), Error> {
        self.powered = enabled;
        self.script
            .step(if enabled { On } else { Off })
            .then_some(())
            .ok_or(Error::Other)
    }

    fn streaming(&mut self) -> bool {
        if !self.checked_ready {
            self.checked_ready = true;
            return self.script.step(Ready);
        }
        if self.script.step(Stream)
            && (self.in_flight || !self.script.interrupted.load(Ordering::SeqCst))
            && let Some(mut deliver) = self.deliver.take()
        {
            let running = deliver(self.powered);
            if running {
                self.held = Some(deliver);
            } else {
                self.end.reason.get_or_insert(RxStopReason::Callback);
            }
            if let Some(action) = self.after_delivery {
                action();
            }
            return running;
        }
        (self.deliver, self.held) = (None, None);
        false
    }

    fn stop(&mut self) -> ReceiverStop {
        if !self.script.step(Stop) {
            self.end.stop_error = Some(Error::Other);
        }
        if self.checked_ready {
            self.end.reason.get_or_insert(RxStopReason::Requested);
        }
        (self.deliver, self.held) = (None, None);
        std::mem::take(&mut self.end)
    }
}

#[test]
fn wav_cap_applies_to_the_validated_byte_count() {
    for (count, bytes) in [("0", 0), ("1", 4), (FIRST_IQ_BIT_OVERFLOW, 1_u64 << 61)] {
        let config = capture_config(&["-w", "-n", count]);
        assert_eq!(config.bytes_to_xfer, bytes);
        let output = super::prepare_output(
            &config,
            Destination::wav(io::Cursor::new(Vec::new())),
            FIXTURE_RATE_HZ,
        )
        .expect("prepare WAV");
        assert_eq!(
            output.remaining,
            Some(bytes.min(config.wav_params.max_data_bytes()))
        );
    }
}

#[test]
fn non_wav_output_keeps_the_full_budget_and_skips_the_header() {
    let prepare = |options: &[&str]| {
        let config = capture_config(options);
        let script = Script::default();
        let output = super::prepare_output(
            &config,
            Destination::stream(script.clone()),
            FIXTURE_RATE_HZ,
        )
        .expect("prepare non-WAV output");
        assert_eq!(script.steps(), []);
        assert_eq!(
            output.remaining,
            config.limit_num_samples.then_some(config.bytes_to_xfer)
        );
        output.remaining
    };
    for kind in ["0", "1", "2", "3", "4", "5"] {
        for packing in ["0", "1"] {
            assert_eq!(prepare(&["-t", kind, "-p", packing]), None);
            assert_eq!(prepare(&["-t", kind, "-p", packing, "-n", "0"]), Some(0));
            let large = prepare(&["-t", kind, "-p", packing, "-n", FIRST_IQ_BIT_OVERFLOW]);
            assert!(large.expect("explicit budget") > u64::from(u32::MAX));
        }
    }
}

#[test]
fn output_and_signal_handling_must_be_ready_before_rx() {
    for (failures, expected) in [
        (&[Open][..], &[Open][..]),
        (&[Header], &[Open, Header]),
        (&[Flush], &[Open, Header, Flush]),
    ] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(script.capture("1", true), 1);
        assert_eq!(script.steps(), expected);
    }
}

#[test]
fn a_writer_without_seek_can_stream_but_cannot_finalize_wav() {
    let stream = Script::default();
    assert_eq!(stream.capture("0", false), 0);
    let wav = Script::default();
    assert_eq!(wav.capture("0", true), 1);
    assert!(wav.steps().ends_with(&[Stop, Data, Flush]));
}

#[test]
fn setup_failures_replace_the_flushed_wav_placeholder_with_an_empty_header() {
    let directory = tempfile::tempdir().expect("WAV directory");
    let mut config = capture_config(&["-w", "-b", "1"]);
    let expected =
        crate::wav_header_finalized(WAV_HEADER_LEN as u64, &config.wav_params, FIXTURE_RATE_HZ)
            .expect("empty WAV");
    for (failures, steps) in [
        (&[Handler][..], &[Handler][..]),
        (&[Tune], &[Handler, Tune, Stop]),
        (&[Worker], &[Handler, Tune, Start, Worker, Stop]),
        (&[On], &[Handler, Tune, Start, Worker, Ready, On, Off, Stop]),
    ] {
        let path = directory.path().join(format!("{:?}.wav", failures[0]));
        config.path = path.to_str().expect("fixture path").to_owned();
        let script = Script {
            failures,
            ..Script::default()
        };
        let status = record(
            FakeRadio::new(&script),
            &config,
            FIXTURE_RATE_HZ,
            crate::open_output,
            || {
                assert_eq!(
                    std::fs::read(&path).expect("flushed placeholder"),
                    crate::wav_header_placeholder()
                );
                script.install_handler()
            },
            &script.interrupted,
        );
        assert_eq!(status, 1);
        assert_eq!(script.steps(), steps);
        assert_eq!(std::fs::read(&path).expect("empty WAV"), expected);
    }
}

#[test]
fn one_frame_wav_contains_only_settled_iq_after_queued_blocks() {
    let directory = tempfile::tempdir().expect("WAV directory");
    let path = directory.path().join("capture.wav");
    let mut config = capture_config(&["-b", "1", "-n", "1"]);
    config.receive_wav = true;
    config.path = path.to_str().expect("fixture path").to_owned();
    let script = Script::default();
    let status = record(
        FakeRadio::new(&script),
        &config,
        FIXTURE_RATE_HZ,
        crate::open_output,
        || {
            assert_eq!(
                std::fs::read(&path).expect("flushed placeholder"),
                crate::wav_header_placeholder()
            );
            Ok(())
        },
        &script.interrupted,
    );
    assert_eq!(status, 0);
    let bytes = std::fs::read(path).expect("one-frame WAV");
    let (header, iq) = bytes.split_at(WAV_HEADER_LEN);
    assert_eq!(iq, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
    assert_eq!(
        header,
        crate::wav_header_finalized(bytes.len() as u64, &config.wav_params, FIXTURE_RATE_HZ)
            .expect("one-frame WAV")
    );
}

#[test]
fn packed_raw_settling_counts_adc_frames_before_rates_and_byte_limits() {
    check_packed_raw_settling(Instant::now());
}

#[test]
fn delayed_callbacks_cannot_bypass_settling() {
    let started = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("earlier start");
    check_packed_raw_settling(started);
}

fn deliver_raw(
    shared: &Mutex<crate::RxShared>,
    started: Instant,
    config: &crate::Config,
    bytes: &[u8],
) -> bool {
    crate::on_transfer(
        shared,
        started.elapsed(),
        config.sample_type,
        config.packing,
        &Transfer {
            samples: Samples::Raw(bytes),
            sample_type: config.sample_type,
            dropped_samples: 0,
        },
    )
}

fn check_packed_raw_settling(started: Instant) {
    let config = capture_config(&["-t", "5", "-p", "1", "-n", "8"]);
    let script = Script::default();
    // The selected output rate, not the requested index, determines the
    // interval. Round up the fractional frame and discard its entire block.
    let output = super::prepare_output(&config, Destination::stream(script.clone()), 1_000_001)
        .expect("open output");
    let shared = Mutex::new(output);
    let deliver = |bytes: &[u8]| deliver_raw(&shared, started, &config, bytes);
    // 15,000 packed bytes contain 10,000 ADC samples. The next eight
    // samples straddle the cutoff. Neither transfer belongs in the file.
    assert!(deliver(&vec![11; 15_000]));
    assert_eq!(crate::lock_shared(&shared).settling_frames, 1);
    assert!(deliver(&[22; 12]));
    {
        let state = crate::lock_shared(&shared);
        assert_eq!(state.remaining, Some(12));
        assert_eq!(state.tracker.t_start, None);
        assert_eq!(state.settling_frames, 0);
    }
    assert!(!deliver(&[33; 12]));
    let state = crate::lock_shared(&shared);
    assert_eq!(state.remaining, Some(0));
    assert!(state.tracker.t_start.is_some());
    assert_eq!(state.writer.as_ref().expect("writer").buffer, [33; 12]);
    assert_eq!(script.steps(), [Data]);
}

#[test]
fn startup_tuning_and_live_stream_are_required_for_bias() {
    for failures in [&[Start], &[Tune]] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(script.capture("1", false), 1);
        let steps = script.steps();
        assert!(!steps.contains(&On));
        assert!(steps.ends_with(&[failures[0], Stop, Flush]));
    }
}

#[test]
fn rx_stopping_after_tune_before_bias_still_stops_and_flushes() {
    let script = Script {
        failures: &[Ready],
        ..Script::default()
    };
    assert_eq!(script.capture("1", false), 1);
    assert_eq!(
        script.steps(),
        [Open, Handler, Tune, Start, Worker, Ready, Stop, Flush]
    );
}

#[test]
fn successful_capture_only_powers_the_recording() {
    let script = Script::default();
    assert_eq!(script.capture("1", false), 0);
    assert_eq!(
        script.steps(),
        [
            Open, Handler, Tune, Start, Worker, Ready, On, Stream, Data, Off, Stop, Flush
        ]
    );
    let script = Script::default();
    assert_eq!(script.capture("0", false), 0);
    assert_eq!(
        script.steps(),
        [
            Open, Handler, Tune, Start, Worker, Ready, Stream, Data, Stop, Flush
        ]
    );
}

#[test]
fn unconfirmed_enable_still_requests_off() {
    let script = Script {
        failures: &[On],
        ..Script::default()
    };
    assert_eq!(script.capture("1", false), 1);
    assert!(script.steps().ends_with(&[On, Off, Stop, Flush]));
}

#[test]
fn interruption_during_setup_or_capture_cleans_up_only_owned_power() {
    for step in [Handler, Start, Tune, Ready, On, Stream] {
        let script = Script {
            interrupt_at: Some(step),
            ..Script::default()
        };
        assert_eq!(script.capture("1", false), 0);
        let steps = script.steps();
        assert!(!steps.contains(&Data));
        if matches!(step, On | Stream) {
            assert!(steps.contains(&On));
            assert!(steps.ends_with(&[Off, Stop, Flush]));
        } else {
            assert!(!steps.contains(&On) && !steps.contains(&Off));
        }
    }
}

#[test]
fn stream_write_flush_and_stop_failures_preserve_cleanup_and_fail_capture() {
    for failures in [&[Stream], &[Data], &[Flush], &[Stop]] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(script.capture("1", false), 1);
        assert!(script.steps().ends_with(&[Off, Stop, Flush]));
    }
}

#[test]
fn failed_off_is_retried_before_stop_and_never_reports_success() {
    let script = Script {
        failures: &[Off],
        ..Script::default()
    };
    assert_eq!(script.capture("1", false), 1);
    assert!(script.steps().ends_with(&[Off, Off, Stop, Flush]));
}

#[test]
fn two_failed_off_commands_get_a_final_attempt_after_stop() {
    for failures in [&[Off, Off][..], &[Off, Off, Stop], &[On, Off, Off]] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(script.capture("1", false), 1);
        assert!(script.steps().ends_with(&[Off, Off, Stop, Off, Flush]));
    }
}

#[test]
fn unwinding_with_unconfirmed_power_requests_off() {
    let script = Script::default();
    let result = std::panic::catch_unwind(|| {
        let _session = Session {
            radio: FakeRadio::new(&script),
            accepting: Arc::default(),
            bias_pending: true,
            ended: Arc::default(),
        };
        std::panic::resume_unwind(Box::new("capture interrupted"));
    });
    assert!(result.is_err());
    assert_eq!(script.steps(), [Off]);
}

#[test]
fn signal_during_cleanup_does_not_hide_a_disconnect() {
    let script = Script {
        failures: &[Stream],
        interrupt_at: Some(Off),
        ..Script::default()
    };
    assert_eq!(script.capture("1", false), 1);
    assert!(script.steps().ends_with(&[Off, Stop, Flush]));
}

#[test]
fn stdout_streams_only_settled_iq_and_finishes_power_cleanup() {
    use std::io::Read;

    let (mut reader, writer) = io::pipe().expect("pipe");
    let script = Script::default();
    let config = capture_config(&["-b", "1", "-n", "1"]);
    assert_eq!(config.path, "-");
    let status = record(
        FakeRadio::new(&script),
        &config,
        FIXTURE_RATE_HZ,
        |config| crate::open_output_with_stdout(config, || Ok(Destination::stream(writer))),
        || Ok(()),
        &script.interrupted,
    );
    assert_eq!(status, 0);
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).expect("stdout");
    assert_eq!(bytes, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
}

#[test]
fn closed_stdout_pipe_reaches_power_cleanup() {
    let (reader, writer) = io::pipe().expect("pipe");
    drop(reader);
    let script = Script::default();
    let config = capture_config(&["-b", "1", "-n", "1"]);
    let status = record(
        FakeRadio::new(&script),
        &config,
        FIXTURE_RATE_HZ,
        |config| crate::open_output_with_stdout(config, || Ok(Destination::stream(writer))),
        || Ok(()),
        &script.interrupted,
    );
    assert_eq!(status, 1);
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
}

// Isolate the process-wide signal handler and keep real USB out of the test.
#[cfg(target_os = "linux")]
#[test]
fn sigterm_during_capture_reports_failed_power_cleanup() {
    use std::process::Command;
    const CHILD: &str = "AIRSPY_RX_SIGNAL_TEST_CHILD";

    // Signal only once power is on and the first write begins.
    struct Interrupt;
    impl Write for Interrupt {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let status = Command::new("kill")
                .args(["-TERM", &std::process::id().to_string()])
                .status()?;
            assert!(status.success());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    if std::env::var_os(CHILD).is_none() {
        let mut command = Command::new("/proc/self/exe");
        command
            .args([
                "--exact",
                "capture::tests::sigterm_during_capture_reports_failed_power_cleanup",
                "--nocapture",
            ])
            .env(CHILD, "1");
        let output = command.output().expect("run isolated capture");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        for message in [
            "User cancel",
            "airspy_set_rf_bias(false) failed",
            "Bias power may still be enabled",
        ] {
            assert!(log.contains(message), "missing {message} in {log}");
        }
        // EPIPE on stderr must not panic or skip the retry.
        let (reader, writer) = io::pipe().expect("diagnostic pipe");
        drop(reader);
        let closed = command.stderr(writer).output().expect("closed stderr");
        assert!(closed.status.success(), "{closed:?}");
        return;
    }

    let script = Script {
        failures: &[Off, Off, Off],
        ..Script::default()
    };
    let status = record(
        FakeRadio::new(&script),
        &capture_config(&["-b", "1"]),
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::stream(Interrupt)),
        crate::install_signal_handler,
        &&crate::DO_EXIT,
    );
    assert_eq!(status, 1);
    assert!(script.steps().ends_with(&[On, Stream, Off, Off, Stop, Off]));
}
