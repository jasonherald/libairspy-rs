//! Each case runs in its own process. Only this test executable can
//! select a fake device. The actual tools have no test mode.

use std::io::{self, BufRead, Read, Write};
use std::process::{Command, Stdio};

use super::{assert_complete, run_writer};
use crate::flash_cli::fake::{FakeFlash, Fault, IMAGE_LEN, RECORD, Step};
use crate::flash_cli::program::{Target, protect_write};
use crate::test_signals::{rerun, signal_bits, signal_set};

const CASE: &str = "AIRSPY_TEST_FLASH_PIPE";
const CLOSE: &str = "close the test output pipe now";

pub(super) fn run_subprocess_cases() {
    if let Ok(case) = std::env::var(CASE) {
        run_child(&case);
        // The test harness itself would print to the closed stdout.
        std::process::exit(0);
    }
    for writer in ["firmware", "calibration"] {
        for stage in ["before", "handler", "repeat", "during", "mismatch"] {
            run_parent(&format!("{writer}-{stage}"), "");
        }
        // nohup, a background job of a script, and a wrapper's own traps.
        for ignored in ["HUP", "INT QUIT", "TERM", "TSTP"] {
            run_parent(&format!("{writer}-during"), ignored);
        }
    }
}

fn run_parent(case: &str, ignored: &str) {
    let mut command = rerun(ignored);
    command
        .args([
            "--exact",
            "flash_cli::pipe_tests::writers_handle_closed_pipes_and_interrupts",
            "--nocapture",
        ])
        .env(CASE, case)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = crate::test_io::spawn(&mut command).expect("start isolated flash test");
    // Drop the only reader before acknowledging the marker with EOF.
    // No scheduling assumptions or sleeps between writes.
    let output = child.stdout.take().expect("capture stdout");
    let ready = io::BufReader::new(output)
        .lines()
        .any(|line| line.expect("read marker") == CLOSE);
    drop(child.stdin.take());
    let status = child.wait().expect("wait for flash test");
    assert!(
        ready && status.success(),
        "{case} with {ignored:?} ignored: {status}"
    );
}

fn close_output() {
    let mut output = io::stdout();
    writeln!(output, "\n{CLOSE}").expect("signal reader");
    output.flush().expect("send marker");
    assert_eq!(io::stdin().read(&mut [0]).expect("wait for EOF"), 0);
    let error = writeln!(output, "probe").expect_err("parent closed the pipe");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

fn interrupt(signal: &str) {
    let status = Command::new("kill")
        .args(["-s", signal, &std::process::id().to_string()])
        .status()
        .expect("signal this child");
    assert!(status.success());
}

/// Every signal that the writers protect themselves from.
fn protected() -> u64 {
    signal_bits(&[
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGTSTP,
    ])
}

/// Which of those signals this process ignores, and which it catches.
/// The test run itself may have started with some of them ignored.
fn dispositions() -> (u64, u64) {
    let protected = protected();
    (
        signal_set("SigIgn") & protected,
        signal_set("SigCgt") & protected,
    )
}

fn interrupt_write(step: Step) {
    match step {
        Step::Erased(Target::Calibration) | Step::Programmed(0) => {
            close_output();
            // Check before sending. Unprotected, SIGTSTP would stop this
            // child for good and SIGQUIT would dump core.
            assert_eq!(dispositions(), (protected(), 0));
            for signal in ["INT", "TERM", "QUIT", "TSTP"] {
                interrupt(signal);
            }
        }
        Step::Verifying => interrupt("HUP"),
        _ => {}
    }
}

fn test_reuse(first: Target) {
    let second = match first {
        Target::Firmware => Target::Calibration,
        Target::Calibration => Target::Firmware,
    };
    for target in [first, second] {
        let mut flash = FakeFlash::new();
        run_writer(&mut flash, target, &mut io::stdout(), protect_write).expect("shared handler");
        assert_complete(&flash, target);
    }
    close_output();
}

fn run_child(case: &str) {
    let (writer, stage) = case.split_once('-').expect("writer and stage");
    let mut flash = FakeFlash::new();
    let (target, last_byte) = if writer == "firmware" {
        (Target::Firmware, IMAGE_LEN - 1)
    } else {
        (Target::Calibration, RECORD.end - 1)
    };
    match stage {
        "before" => close_output(),
        "handler" => {
            // Any handler will do. This one only sets a flag.
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            signal_hook::flag::register(libc::SIGINT, flag).expect("someone else's handler");
        }
        "repeat" => return test_reuse(target),
        _ => flash.on_step = Box::new(interrupt_write),
    }
    // A writer that stops before the erase must leave these as they are.
    let untouched = dispositions();
    if stage == "mismatch" {
        flash.fault = Some(Fault::Corrupt(last_byte));
    }
    let result = run_writer(&mut flash, target, &mut io::stdout(), protect_write);
    match stage {
        "before" => {
            let error = result.expect_err("closed output");
            assert!(error.contains("cannot display"), "{error}");
            assert_eq!(flash.erases, 0);
            assert_eq!(dispositions(), untouched, "a failed plan changed one");
        }
        "handler" => {
            let error = result.expect_err("someone else's handler");
            assert!(error.contains("cannot protect"), "{error}");
            assert!(error.contains("SIGINT already has a handler"), "{error}");
            assert_eq!(flash.erases, 0);
            // Not even the signals that have no handler.
            assert_eq!(dispositions(), untouched, "the refusal changed one");
            close_output();
        }
        "mismatch" => {
            let error = result.expect_err("bad byte");
            assert!(error.contains("verification mismatch"), "{error}");
            assert_complete(&flash, target);
        }
        _ => {
            result.expect("write and readback completed");
            assert_complete(&flash, target);
        }
    }
}
