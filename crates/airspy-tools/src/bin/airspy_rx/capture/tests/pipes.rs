//! Run the real signal handler and process exit with a connected pipe
//! that nobody drains. The parent enforces a deadline even on regression.

use std::fs;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl, fstat};
use rustix::io::{Errno, write};

use super::super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, Step, WAV_HEADER_LEN, interrupt, record,
};
use super::{WATCHDOG, capture_config};
use crate::{
    Config, DO_EXIT, Destination, install_signal_handler, open_output, wav_header_finalized,
};

const CHILD: &str = "AIRSPY_RX_STALL_TEST_CHILD";
const PIPE: &str = "AIRSPY_RX_STALL_TEST_PIPE";

fn fill(fd: impl AsFd) {
    // Only change flags on the dedicated test pipe created by our parent.
    let inode = fstat(&fd).expect("test pipe").st_ino;
    assert_eq!(std::env::var(PIPE).expect("parent pipe"), inode.to_string());
    let flags = fcntl_getfl(&fd).expect("flags");
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK).expect("nonblocking fill");
    for chunk in [&[0; 4096][..], &[0][..]] {
        loop {
            match write(&fd, chunk) {
                Ok(n) => assert_ne!(n, 0),
                Err(err) => {
                    assert_eq!(err, Errno::AGAIN);
                    break;
                }
            }
        }
    }
    fcntl_setfl(&fd, flags).expect("restore blocking writes");
}

fn stall_stderr_and_interrupt() {
    fill(io::stderr());
    interrupt();
}

// Signal from inside write, bypassing stdout's line buffering. This
// exercises a callback in flight as well as the separate final flush.
struct InterruptingWriter;

impl io::Write for InterruptingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        interrupt();
        Ok(write(io::stdout(), bytes)?)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_wav(config: &Config) {
    let wav = fs::read(&config.path).expect("finalized WAV");
    let (header, data) = wav.split_at(WAV_HEADER_LEN);
    let expected = wav_header_finalized(wav.len() as u64, &config.wav_params, FIXTURE_RATE_HZ);
    assert_eq!(header, expected.expect("valid header"));
    assert_eq!(data, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
}

fn check_shutdown(script: &Script, mode: &str) {
    use Step::{Off, On, Stop, Stream};
    let steps = script.steps();
    if mode == "progress" {
        assert!(steps.ends_with(&[Stream, Stop]));
    } else if mode == "off-error" {
        assert!(steps.ends_with(&[On, Stream, Off, Off, Stop, Off]));
    } else {
        assert!(steps.ends_with(&[On, Stream, Off, Stop]));
    }
    assert_eq!(script.releases.load(Ordering::SeqCst), 1);
}

fn child_config(mode: &str, directory: &std::path::Path) -> Config {
    let bias = if mode == "progress" { "0" } else { "1" };
    let count = if matches!(mode, "stdout" | "stdout-lock" | "stdout-file") {
        "1"
    } else {
        "2"
    };
    let mut config = capture_config(&["-b", bias, "-n", count]);
    if mode.starts_with("stdout") {
        if !matches!(mode, "stdout-lock" | "stdout-file") {
            fill(io::stdout());
        }
    } else {
        config.receive_wav = true;
        config.path = directory
            .join("recording.wav")
            .to_str()
            .expect("path")
            .to_owned();
    }
    config
}

fn child(mode: &str) -> i32 {
    let directory = tempfile::tempdir().expect("capture directory");
    let config = child_config(mode, directory.path());
    let mut script = Script::default();
    if mode == "off-error" {
        script.failures = &[Step::Off, Step::Off, Step::Off];
    }
    let mut radio = FakeRadio::new(&script);
    if config.receive_wav {
        radio.after_delivery = Some(stall_stderr_and_interrupt);
    }
    // The sample worker must not need the global stdout lock to flush.
    let _guard = (mode == "stdout-lock").then(|| io::stdout().lock());
    let status = record(
        radio,
        &config,
        FIXTURE_RATE_HZ,
        |config| {
            if mode == "stdout-write" {
                return Ok(Destination::stream(InterruptingWriter));
            }
            let output = open_output(config)?;
            // Only a regular file on stdout is finished like a recording.
            assert_eq!(
                matches!(output, Destination::Redirected(_)),
                mode == "stdout-file",
                "{mode}"
            );
            Ok(output)
        },
        install_signal_handler,
        &&DO_EXIT,
    );
    check_shutdown(&script, mode);
    if config.receive_wav {
        check_wav(&config);
    }
    status
}

fn wait_for_exit(child: &mut Child) {
    let started = Instant::now();
    while child.try_wait().expect("child status").is_none() {
        let timed_out = started.elapsed() > WATCHDOG;
        if timed_out {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(!timed_out, "capture waited for a stalled pipe");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_child(mode: &str, expected: i32) {
    let (mut reader, writer) = io::pipe().expect("output pipe");
    let mut command = Command::new("/proc/self/exe");
    command
        .args([
            "--exact",
            "capture::tests::stall::pipes::connected_pipes_cannot_hold_up_exit",
            "--nocapture",
        ])
        .env(CHILD, mode)
        .env(PIPE, fstat(&writer).expect("test pipe").st_ino.to_string());
    if mode.starts_with("stdout") {
        command.stdout(writer).stderr(Stdio::piped());
    } else {
        command.stderr(writer).stdout(Stdio::null());
    }
    let mut process = command.spawn().expect("start capture");
    drop(command);
    wait_for_exit(&mut process);
    let result = process.wait_with_output().expect("child output");
    let available = rustix::io::ioctl_fionread(&reader).expect("unread bytes");
    assert!(available > 0);
    let log = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(expected), "{mode}: {log}");
    if mode == "stdout-lock" {
        let mut bytes = vec![0; usize::try_from(available).expect("pipe capacity")];
        reader.read_exact(&mut bytes).expect("sample bytes");
        assert!(bytes.ends_with(SETTLED_IQ.map(i16::to_le_bytes).as_flattened()));
    } else if mode.starts_with("stdout") {
        assert!(log.contains("recording may be incomplete"), "{log}");
        if mode == "stdout-write" {
            assert!(log.contains("User cancel"), "{log}");
        }
    }
}

#[test]
fn connected_pipes_cannot_hold_up_exit() {
    if let Ok(mode) = std::env::var(CHILD) {
        std::process::exit(child(&mode));
    }
    // A single frame fits in BufWriter. Only the final flush stalls.
    run_child("stdout", 1);
    run_child("stdout-lock", 0);
    run_child("stdout-write", 1);
    run_child("progress", 0);
    run_child("stderr", 0);
    run_child("off-error", 1);
}

#[test]
fn a_regular_file_on_stdout_takes_every_sample() {
    if let Ok(mode) = std::env::var(CHILD) {
        std::process::exit(child(&mode));
    }
    let directory = tempfile::tempdir().expect("capture directory");
    let path = directory.path().join("capture.iq");
    // The shell opens `airspy_rx -r - > capture.iq` like this.
    let redirect = fs::File::create(&path).expect("redirect");
    let result = Command::new("/proc/self/exe")
        .args([
            "--exact",
            "capture::tests::stall::pipes::a_regular_file_on_stdout_takes_every_sample",
            "--nocapture",
        ])
        .env(CHILD, "stdout-file")
        .stdout(redirect)
        .stderr(Stdio::piped())
        .output()
        .expect("run capture");
    let log = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(0), "{log}");
    assert!(log.lines().any(|line| line == "done"), "{log}");
    // The test harness announces the test on stdout before it runs.
    let recorded = fs::read(&path).expect("recording");
    assert!(recorded.ends_with(SETTLED_IQ.map(i16::to_le_bytes).as_flattened()));
}
