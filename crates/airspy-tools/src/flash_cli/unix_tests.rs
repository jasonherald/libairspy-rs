//! Each case runs in its own process. Only this test executable can
//! select a fake device. The actual tools have no test mode.

use std::io::{self, BufRead, Read, Write};
use std::process::{Command, Stdio};

use super::fake::{FakeFlash, Fault, Step, image};
use super::program::{Target, protect_write};
use super::{calibration, firmware};

const CASE: &str = "AIRSPY_TEST_FLASH_PIPE";
const CLOSE: &str = "close the test output pipe now";

#[test]
fn writers_handle_closed_pipes_and_interrupts() {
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

fn test_command() -> Command {
    // Linux can execute the running image directly even if its pathname
    // has been replaced since Cargo launched the test.
    #[cfg(target_os = "linux")]
    {
        Command::new("/proc/self/exe")
    }
    // Elsewhere use the absolute test path supplied by Cargo. Do not
    // search PATH or accept an arbitrary executable from the test case.
    #[cfg(not(target_os = "linux"))]
    {
        let path = std::path::PathBuf::from(std::env::args_os().next().expect("Cargo test path"));
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("test name");
        let hash = name
            .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "-"))
            .expect("test crate");
        assert!(path.is_absolute() && path.is_file());
        assert!(!hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        Command::new(path)
    }
}

fn run_parent(case: &str) {
    let mut child = test_command()
        .args([
            "--exact",
            "flash_cli::unix_tests::writers_handle_closed_pipes_and_interrupts",
            "--nocapture",
        ])
        .env(CASE, case)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start isolated flash test");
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
        Step::Reading(0 | 0x20000) => interrupt("HUP"),
        _ => {}
    }
}

fn run_writer(device: &mut FakeFlash, firmware: bool) -> Result<(), String> {
    let open = move |_| Ok((device, 42));
    let mut output = io::stdout();
    if firmware {
        firmware::update(
            0,
            513,
            image(513).as_slice(),
            None,
            open,
            &mut output,
            protect_write,
        )
    } else {
        let args = crate::calib_args::calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force"])
            .expect("calibration");
        calibration::write_from_args(&args, open, &mut output, protect_write)
    }
}

fn run_child(case: &str) {
    let (writer, stage) = case.split_once('-').expect("writer and stage");
    let mut flash = FakeFlash::new();
    let firmware = writer == "firmware";
    match stage {
        "before" => close_output(),
        "handler" => ctrlc::set_handler(|| {}).expect("reserve the process-wide handler"),
        "repeat" => {
            run_writer(&mut flash, firmware).expect("first write");
            let mut other = FakeFlash::new();
            run_writer(&mut other, !firmware).expect("reuse handler in second writer");
            assert_eq!(flash.erases, 1);
            assert_eq!(other.erases, 1);
            close_output();
            return;
        }
        _ => flash.on_step = interrupt_write,
    }
    if stage == "mismatch" {
        flash.fault = Some(Fault::Corrupt(if firmware { 512 } else { 0x2000b }));
    }
    let result = run_writer(&mut flash, firmware);
    if stage == "before" {
        assert!(
            result
                .expect_err("closed output")
                .contains("cannot display")
        );
        assert_eq!(flash.erases, 0);
        ctrlc::set_handler(|| {}).expect("failed plan must leave signal handlers alone");
        return;
    }
    if stage == "handler" {
        assert!(
            result
                .expect_err("second handler")
                .contains("cannot protect")
        );
        assert_eq!(flash.erases, 0);
        close_output();
        return;
    }
    if stage == "mismatch" {
        assert!(
            result
                .expect_err("bad byte")
                .contains("verification mismatch")
        );
    } else {
        result.expect("write and readback completed");
    }
    assert_eq!(flash.erases, 1);
    if firmware {
        assert_eq!(flash.writes, [(0, 256), (256, 256), (512, 1)]);
    } else {
        assert_eq!(flash.writes, [(0x20000, 12)]);
    }
    assert_eq!(flash.reads, flash.writes);
}
