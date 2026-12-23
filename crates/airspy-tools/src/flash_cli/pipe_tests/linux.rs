//! Each case runs in its own process. Only this test executable can
//! select a fake device. The actual tools have no test mode.

use std::io::{self, BufRead, Read, Write};
use std::process::{Command, Stdio};

use super::{assert_complete, run_writer};
use crate::flash_cli::fake::{FakeFlash, Fault, IMAGE_LEN, RECORD, Step};
use crate::flash_cli::program::{Target, protect_write};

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
            run_parent(&format!("{writer}-{stage}"));
        }
    }
}

fn run_parent(case: &str) {
    // Use the kernel's reference to this running image, independent of
    // argv, PATH or replacement of the original executable on disk.
    let mut command = Command::new("/proc/self/exe");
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
    assert!(ready && status.success(), "{case}: {status}");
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

fn interrupt_write(step: Step) {
    match step {
        Step::Erased(Target::Calibration) | Step::Programmed(0) => {
            close_output();
            interrupt("INT");
            interrupt("TERM");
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
        "handler" => ctrlc::set_handler(|| {}).expect("reserve the process-wide handler"),
        "repeat" => return test_reuse(target),
        _ => flash.on_step = Box::new(interrupt_write),
    }
    if stage == "mismatch" {
        flash.fault = Some(Fault::Corrupt(last_byte));
    }
    let result = run_writer(&mut flash, target, &mut io::stdout(), protect_write);
    match stage {
        "before" => {
            let error = result.expect_err("closed output");
            assert!(error.contains("cannot display"), "{error}");
            assert_eq!(flash.erases, 0);
            ctrlc::set_handler(|| {}).expect("failed plan must leave signal handlers alone");
        }
        "handler" => {
            let error = result.expect_err("second handler");
            assert!(error.contains("cannot protect"), "{error}");
            assert_eq!(flash.erases, 0);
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
