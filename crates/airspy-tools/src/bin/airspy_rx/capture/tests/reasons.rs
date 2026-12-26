//! Isolate real SIGTERM handling and assert the command's exit status
//! and stderr together. None of the child processes opens a USB device.

use std::io;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use libairspy_rs::{Error, RxRetryCause, RxStopReason, TransferError};

use super::super::{record_prepared, setup_capture};
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, Step, capture_config, command, interrupt,
    record,
};
use crate::{DO_EXIT, Destination, install_signal_handler, lock_shared};
use Step::{Data, Flush, Handler, Off, Stop, Stream, Tune};

const CHILD: &str = "AIRSPY_RX_REASON_TEST_CHILD";
const DISCONNECT: RxStopReason = RxStopReason::Transfer(TransferError::Disconnected);

fn signalled() -> i32 {
    let script = Script::default();
    let mut radio = FakeRadio::new(&script);
    radio.after_delivery = Some(interrupt);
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
    )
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
        "signal" => return signalled(),
        _ => return receiver_failure(case),
    };
    command::command(&Script {
        failures,
        ..Script::default()
    })
}

fn check(case: &str, status: i32, messages: &[&str]) {
    let result = Command::new("/proc/self/exe")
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
        case == "signal",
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
            "count" | "off" | "stop" | "automatic-off" | "drain" | "worker"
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
    check("signal", 0, &["User cancel, exiting..."]);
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
