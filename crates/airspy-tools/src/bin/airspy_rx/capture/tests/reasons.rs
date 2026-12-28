//! Isolate real signal handling and assert the command's exit status
//! and stderr together. None of the child processes opens a USB device.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use libairspy_rs::{Error, RxRetryCause, RxStopReason, TransferError};

use super::super::{record_prepared, setup_capture};
use super::stall::{SlowClose, announced};
use super::unstored::unstored_capture;
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, Step, WATCHDOG, capture_config, command,
    interrupt, record, stop_with, tick,
};
use crate::test_signals::{rerun, signal_bits, signal_set};
use crate::{DO_EXIT, Destination, install_signal_handler, lock_shared};
use Step::{Data, Flush, Handler, Off, Stop, Stream, Tune};
use rustix::process::{Signal, getpid, kill_process};

const CHILD: &str = "AIRSPY_RX_REASON_TEST_CHILD";
const DISCONNECT: RxStopReason = RxStopReason::Transfer(TransferError::Disconnected);

/// The cases in which a signal stops the capture.
const CANCELLED: &[&str] = &[
    "sigterm",
    "sigint",
    "sighup",
    "closing",
    "stuck",
    "closing-stdout",
    "stuck-stdout",
];

fn signalled(signal: fn()) -> i32 {
    let script = Script::default();
    let mut radio = FakeRadio::new(&script);
    radio.after_delivery = Some(signal);
    let status = record(
        radio,
        &capture_config(&["-b", "1"]),
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::stream(script.clone())),
        install_signal_handler,
        &&DO_EXIT,
    );
    assert!(script.steps().ends_with(&[Data, Off, Stop, Flush]));
    status
}

/// The terminal of a `nohup airspy_rx` goes away while it records.
fn hangup_under_nohup() -> i32 {
    let hangup = signal_bits(&[libc::SIGHUP]);
    assert_eq!(signal_set("SigIgn") & hangup, hangup, "run under nohup");
    let script = Script::default();
    let mut radio = FakeRadio::new(&script);
    radio.after_delivery = Some(|| kill_process(getpid(), Signal::HUP).expect("SIGHUP"));
    let status = record(
        radio,
        &capture_config(&["-n", "1", "-b", "1"]),
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::stream(script.clone())),
        install_signal_handler,
        &&DO_EXIT,
    );
    // The capture's own handlers left the inherited disposition alone.
    assert_eq!(signal_set("SigIgn") & hangup, hangup);
    let stops = signal_bits(&[libc::SIGINT, libc::SIGTERM]);
    assert_eq!(signal_set("SigCgt") & (stops | hangup), stops);
    assert!(!DO_EXIT.load(Ordering::SeqCst), "SIGHUP requested a stop");
    assert!(script.steps().ends_with(&[Data, Off, Stop, Flush]));
    status
}

fn wav_limit() -> i32 {
    let script = Script::default();
    let config = capture_config(&["-w", "-b", "1"]);
    let shared = setup_capture(
        &config,
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::wav(io::Cursor::new(Vec::new()))),
        || script.install_handler(),
    )
    .expect("WAV setup");
    // Skip to the last whole frame without writing a 4 GiB fixture.
    lock_shared(&shared).remaining = Some(size_of_val(&SETTLED_IQ) as u64);
    let ticks = Arc::new(AtomicU64::new(0));
    let observer = script.clone();
    record_prepared(
        FakeRadio::new(&script),
        &config,
        FIXTURE_RATE_HZ,
        &shared,
        &script.interrupted,
        move || {
            assert!(!observer.steps().contains(&Off), "timed cleanup as capture");
            Duration::from_millis(ticks.fetch_add(250, Ordering::Relaxed))
        },
        tick,
    )
}

/// Record to a regular file that takes as long to close as `close` runs.
/// Ctrl-C ends the capture, before the tool has said anything about the
/// file. On `stdout` the shell redirected `-r -` to that file.
fn slow_file(stdout: bool, close: impl FnOnce() + Send + 'static) -> i32 {
    let script = Script::default();
    let mut config = capture_config(&[]);
    let file = SlowClose::new(close);
    let output = if stdout {
        assert_eq!(config.path, "-");
        Destination::storage(file)
    } else {
        config.path = "recording.iq".into();
        Destination::file(file)
    };
    let shared = setup_capture(
        &config,
        FIXTURE_RATE_HZ,
        |_| Ok(output),
        install_signal_handler,
    )
    .expect("file setup");
    let mut radio = FakeRadio::new(&script);
    radio.output = Some(Arc::clone(&shared));
    radio.after_delivery = Some(|| stop_with(Signal::INT));
    let started = Instant::now();
    record_prepared(
        radio,
        &config,
        FIXTURE_RATE_HZ,
        &shared,
        &&DO_EXIT,
        move || started.elapsed(),
        tick,
    )
}

/// The file closes once the tool has said that it is waiting.
fn slow_close(stdout: bool) -> i32 {
    slow_file(stdout, || {
        announced(&DO_EXIT);
    })
}

/// The file never closes. Told that the tool is waiting, the user asks
/// again.
fn stuck_close(stdout: bool) -> i32 {
    slow_file(stdout, || {
        if announced(&DO_EXIT) {
            kill_process(getpid(), Signal::INT).expect("SIGINT");
        }
        std::thread::sleep(WATCHDOG);
    })
}

/// Every sample is written. The filesystem then reports that it did not
/// store them.
fn unstored(case: &str) -> i32 {
    let mut config = capture_config(&["-n", "1"]);
    let (status, _) = match case {
        "unstored-stdout" => unstored_capture(&config, Destination::storage),
        "unstored-wav" => {
            config = capture_config(&["-w", "-n", "1"]);
            config.path = "recording.wav".into();
            unstored_capture(&config, Destination::wav)
        }
        _ => {
            config.path = "recording.iq".into();
            unstored_capture(&config, Destination::file)
        }
    };
    status
}

fn receiver_failure(case: &str) -> i32 {
    let mut script = Script::default();
    if case == "race" {
        script.interrupt_at = Some(Data);
    }
    if case == "disconnect" {
        script.failures = &[Stream, Stop];
    }
    let mut radio = FakeRadio::new(&script);
    match case {
        "disconnect" | "race" => radio.end.reason = Some(DISCONNECT),
        "retry" => radio.end.reason = Some(RxStopReason::RetryLimit(RxRetryCause::Timeout)),
        "automatic-off" => radio.end.off_error = Some(Error::Other),
        "drain" => radio.end.drain_timed_out = true,
        "worker" => radio.end.worker_panicked = true,
        _ => unreachable!("unknown test case"),
    }
    record(
        radio,
        &capture_config(&["-n", "1", "-b", "1"]),
        FIXTURE_RATE_HZ,
        |_| Ok(Destination::stream(script.clone())),
        || script.install_handler(),
        &script.interrupted,
    )
}

fn run(case: &str) -> i32 {
    let failures: &'static [Step] = match case {
        "count" => &[],
        "handler" => &[Handler],
        "tune" => &[Tune],
        "off" => &[Off],
        "stop" => &[Stop],
        "early" => &[Stream],
        "write" => &[Data],
        "flush" => &[Flush],
        "wav" => return wav_limit(),
        "sigterm" => return signalled(interrupt),
        "sigint" => return signalled(|| stop_with(Signal::INT)),
        "sighup" => return signalled(|| stop_with(Signal::HUP)),
        "nohup" => return hangup_under_nohup(),
        "closing" => return slow_close(false),
        "stuck" => return stuck_close(false),
        "closing-stdout" => return slow_close(true),
        "stuck-stdout" => return stuck_close(true),
        "unstored" | "unstored-stdout" | "unstored-wav" => return unstored(case),
        _ => return receiver_failure(case),
    };
    command::command(&Script {
        failures,
        ..Script::default()
    })
}

fn check(case: &str, status: i32, messages: &[&str]) {
    check_inheriting("", case, status, messages);
}

/// Run `case` in a child that inherits the `ignored` signals as ignored.
fn check_inheriting(ignored: &str, case: &str, status: i32, messages: &[&str]) {
    let result = rerun(ignored)
        .args([
            "--exact",
            "capture::tests::reasons::capture_exit_status_and_messages",
            "--nocapture",
        ])
        .env(CHILD, case)
        .output()
        .expect("run isolated capture");
    let log = String::from_utf8(result.stderr).expect("diagnostics");
    assert_eq!(result.status.code(), Some(status), "{case}: {log}");
    for message in messages {
        assert!(
            log.contains(message),
            "{case}: missing {message:?} in {log}"
        );
    }
    assert_eq!(
        log.contains("User cancel"),
        CANCELLED.contains(&case),
        "{case}: {log}"
    );
    assert_eq!(
        log.contains("WAV size limit reached"),
        case == "wav",
        "{case}: {log}"
    );
    assert_eq!(
        log.contains("Sample count reached"),
        matches!(
            case,
            "count" | "nohup" | "off" | "stop" | "automatic-off" | "drain" | "worker"
        ),
        "{case}: {log}"
    );
    assert_eq!(
        log.lines().any(|line| line == "done"),
        status == 0,
        "{case}: {log}"
    );
    assert_eq!(
        log.contains("Stop with Ctrl-C"),
        case != "handler",
        "{case}: {log}"
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains("exiting..."));
}

#[test]
fn capture_exit_status_and_messages() {
    if let Ok(case) = std::env::var(CHILD) {
        std::process::exit(run(&case));
    }
    check("count", 0, &["Sample count reached"]);
    check(
        "wav",
        0,
        &["WAV size limit reached", "Total time: 0.2500 s"],
    );
    for case in ["sigterm", "sigint"] {
        check(case, 0, &["User cancel, exiting..."]);
    }
    // A child cannot get a default SIGHUP back if this test run itself
    // started under nohup(1), which starts a command with SIGHUP ignored.
    let hangup = signal_bits(&[libc::SIGHUP]);
    if signal_set("SigIgn") & hangup == 0 {
        check("sighup", 0, &["User cancel, exiting..."]);
    }
    check_inheriting("HUP", "nohup", 0, &["Sample count reached"]);
    // A script's shell ignores SIGINT and SIGQUIT for each background
    // job. Ctrl-C and kill must still end the capture, as in the C tool.
    check_inheriting("INT QUIT", "sigint", 0, &["User cancel, exiting..."]);
    check_inheriting("TERM", "sigterm", 0, &["User cancel, exiting..."]);
    check(
        "handler",
        1,
        &["Failed to install signal handler: handler unavailable"],
    );
    check("tune", 1, &["airspy_set_freq() failed"]);
    check(
        "disconnect",
        1,
        &["Airspy disconnected", "airspy_stop_rx() failed"],
    );
    // A transfer error wins even with a signal and an exhausted budget.
    check("race", 1, &["Airspy disconnected"]);
    check("retry", 1, &["RX retry limit reached"]);
    check("early", 1, &["RX stopped unexpectedly"]);
    check("off", 1, &["airspy_set_rf_bias(false) failed"]);
    check("automatic-off", 1, &["Receiver OFF failed"]);
    check("drain", 1, &["Timed out draining USB transfers"]);
    check("worker", 1, &["RX worker panicked"]);
    check("stop", 1, &["airspy_stop_rx() failed"]);
    for case in ["write", "flush"] {
        check(case, 1, &["Failed to write file", "Capture output failed"]);
    }
}

#[test]
fn a_recording_that_the_filesystem_did_not_store_fails_and_names_the_file() {
    for (case, name) in [
        ("unstored", "recording.iq"),
        ("unstored-stdout", "-"),
        ("unstored-wav", "recording.wav"),
    ] {
        let failure = format!("Failed to sync file: {name}: disk quota exceeded");
        check(case, 1, &[&failure, "Capture output failed"]);
    }
}

#[test]
fn a_file_that_is_slow_to_close_holds_the_exit_until_asked_to_stop() {
    const NOTICE: &str = "Still waiting for recording.iq to close";
    // The request that ended the capture changes nothing for the file.
    check("closing", 0, &[NOTICE, "User cancel, exiting..."]);
    check(
        "stuck",
        1,
        &[
            NOTICE,
            "Failed to write file: recording.iq: stopped waiting for the file to close",
            "User cancel requested, capture output failed",
        ],
    );
}

#[test]
fn a_file_on_stdout_that_is_slow_to_close_holds_the_exit_until_asked_to_stop() {
    // `-r - > FILE` has no name for the file. The notice says stdout.
    const NOTICE: &str = "Still waiting for stdout to close";
    check("closing-stdout", 0, &[NOTICE, "User cancel, exiting..."]);
    check(
        "stuck-stdout",
        1,
        &[
            NOTICE,
            "Failed to write file: -: stopped waiting for the file to close",
            "User cancel requested, capture output failed",
        ],
    );
}
