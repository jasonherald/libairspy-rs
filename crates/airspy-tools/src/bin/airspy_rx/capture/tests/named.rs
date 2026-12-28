//! Use the real output setup and finalization with scripted RX events.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::{prepare_output, record_prepared, setup_capture};
use super::Step::{Handler, Off, On, Ready, Start, Stop, Stream, Tune, Worker};
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, block, capture_config, finalize, record, tick,
};
use crate::{SampleType, on_transfer};

const ORIGINAL: &[u8] = b"existing capture";

fn capture(script: &Script, path: &Path, count: &str, after_open: impl FnOnce()) -> i32 {
    capture_checked(script, path, count, after_open, || {})
}

/// The same steps as `record`, with a radio that follows the output.
fn capture_checked(
    script: &Script,
    path: &Path,
    count: &str,
    after_open: impl FnOnce(),
    before_settled: impl FnOnce() + 'static,
) -> i32 {
    let mut config = capture_config(&["-n", count, "-b", "1"]);
    config.path = path.to_str().expect("fixture path").to_owned();
    let Ok(shared) = setup_capture(&config, FIXTURE_RATE_HZ, crate::open_output, || {
        after_open();
        script.install_handler()
    }) else {
        return 1;
    };
    let mut radio = FakeRadio::new(script);
    radio.output = Some(Arc::clone(&shared));
    radio.before_settled = Some(Box::new(before_settled));
    let started = Instant::now();
    record_prepared(
        radio,
        &config,
        FIXTURE_RATE_HZ,
        &shared,
        &script.interrupted,
        move || started.elapsed(),
        tick,
    )
}

#[test]
fn failures_before_recording_leave_the_requested_path_untouched() {
    for failures in [
        &[Tune],
        &[Start],
        &[Worker],
        &[Ready],
        &[On],
        &[Stream],
        &[Handler],
    ] {
        for existing in [true, false] {
            let dir = tempfile::tempdir().expect("capture directory");
            let path = dir.path().join("samples");
            if existing {
                fs::write(&path, ORIGINAL).expect("original");
            }
            let script = Script {
                failures,
                ..Script::default()
            };
            assert_eq!(capture(&script, &path, "1", || {}), 1);
            let steps = script.steps();
            assert!(steps.contains(&failures[0]));
            if failures == &[Tune] {
                // A failed tune must never even install the callback.
                assert_eq!(steps, [Handler, Tune, Stop]);
            } else if steps.contains(&On) {
                assert!(steps.ends_with(&[Off, Stop]));
            } else if steps.contains(&Start) {
                assert!(steps.ends_with(&[Stop]));
            }
            if existing {
                assert_eq!(fs::read(&path).expect("original"), ORIGINAL, "{steps:?}");
            }
            assert_eq!(
                dir.path().read_dir().expect("files").count(),
                usize::from(existing),
                "{steps:?}"
            );
        }
    }
}

#[test]
fn the_file_is_ready_before_the_first_recorded_block_arrives() {
    for existing in [true, false] {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        if existing {
            fs::write(&path, ORIGINAL).expect("original");
        }
        let started = path.clone();
        // Truncating or creating within the first write would hold up the
        // callback for as long as replacing a large recording takes.
        let check = move || assert_eq!(fs::read(&started).expect("started file"), b"");
        assert_eq!(
            capture_checked(&Script::default(), &path, "1", || {}, check),
            0
        );
        assert_eq!(
            fs::read(&path).expect("IQ"),
            SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
        );
    }
}

#[test]
fn an_empty_capture_never_starts_the_file() {
    for existing in [true, false] {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        if existing {
            fs::write(&path, ORIGINAL).expect("original");
        }
        assert_eq!(capture(&Script::default(), &path, "0", || {}), 0);
        if existing {
            assert_eq!(fs::read(&path).expect("original"), ORIGINAL);
        }
        assert_eq!(
            dir.path().read_dir().expect("files").count(),
            usize::from(existing)
        );
    }
}

#[test]
fn cancelling_before_samples_does_not_publish_an_empty_file() {
    let dir = tempfile::tempdir().expect("capture directory");
    let script = Script {
        interrupt_at: Some(Stream),
        ..Script::default()
    };
    assert_eq!(capture(&script, &dir.path().join("samples"), "1", || {}), 0);
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
    assert_eq!(dir.path().read_dir().expect("files").count(), 0);
}

#[test]
fn a_block_in_flight_after_the_stop_request_never_starts_the_file() {
    for existing in [true, false] {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        if existing {
            fs::write(&path, ORIGINAL).expect("original");
        }
        let script = Script {
            interrupt_at: Some(Stream),
            ..Script::default()
        };
        let mut config = capture_config(&["-n", "1", "-b", "1"]);
        config.path = path.to_str().expect("fixture path").to_owned();
        // The owner has not closed the gate yet when these blocks arrive.
        let mut radio = FakeRadio::new(&script);
        radio.in_flight = true;
        let status = record(
            radio,
            &config,
            FIXTURE_RATE_HZ,
            crate::open_output,
            || script.install_handler(),
            &script.interrupted,
        );
        assert_eq!(status, 0);
        assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
        if existing {
            assert_eq!(fs::read(&path).expect("original"), ORIGINAL);
        }
        assert_eq!(
            dir.path().read_dir().expect("files").count(),
            usize::from(existing)
        );
    }
}

#[test]
fn settled_data_replaces_old_bytes_and_survives_incomplete_rx_and_stop_errors() {
    for (failures, count, status) in [
        (&[][..], "1", 0),
        (&[], "2", 1),
        (&[], super::FIRST_IQ_BIT_OVERFLOW, 1),
        (&[Stop], "1", 1),
    ] {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        fs::write(&path, ORIGINAL).expect("original");
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(capture(&script, &path, count, || {}), status);
        assert!(script.steps().ends_with(&[Off, Stop]));
        assert_eq!(
            fs::read(&path).expect("IQ"),
            SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
        );
    }
}

#[test]
fn new_recording_contains_only_settled_samples() {
    let dir = tempfile::tempdir().expect("capture directory");
    check_new_recording(dir.path());
}

fn check_new_recording(directory: &Path) {
    let path = directory.join("samples");
    assert_eq!(
        capture(&Script::default(), &path, "1", || assert!(!path.exists())),
        0
    );
    assert_eq!(
        fs::read(&path).expect("IQ"),
        SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn fresh_capture_never_needs_to_remove_a_file() {
    use landlock::{AccessFs, Ruleset, RulesetAttr, RulesetStatus};
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};

    // Space for an inotify_event and even a maximum-length filename.
    const EVENT_BUFFER_BYTES: usize = 512;

    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    // Also catch short-lived probes on kernels without Landlock.
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).expect("inotify");
    inotify::add_watch(&watch, dir.path(), WatchFlags::CREATE | WatchFlags::DELETE)
        .expect("watch capture directory");

    // Restriction is permanent for the calling thread. Leave the test
    // harness and directory cleanup on the unrestricted parent.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let status = Ruleset::default()
                .handle_access(AccessFs::RemoveFile)
                .expect("handle file removal")
                .create()
                .expect("create ruleset")
                .restrict_self()
                .expect("restrict capture thread");
            for failures in [&[Tune], &[Start], &[On]] {
                let script = Script {
                    failures,
                    ..Script::default()
                };
                assert_eq!(capture(&script, &path, "1", || {}), 1);
                assert!(script.steps().contains(&failures[0]));
                assert!(!path.try_exists().expect("no output on failure"));
            }

            let script = Script::default();
            assert_eq!(capture(&script, &path, "1", || assert!(!path.exists())), 0);
            assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
            assert_eq!(
                fs::read(&path).expect("IQ"),
                SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
            );
            if status.ruleset == RulesetStatus::FullyEnforced {
                let err = fs::remove_file(&path).expect_err("removal must be denied");
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            }
        });
    });

    let mut buffer = [std::mem::MaybeUninit::uninit(); EVENT_BUFFER_BYTES];
    let mut events = inotify::Reader::new(watch, &mut buffer);
    let created = events.next().expect("one recording");
    assert_eq!(created.events(), ReadFlags::CREATE);
    assert_eq!(created.file_name(), Some(c"samples"));
    assert_eq!(
        events.next().expect_err("no other entries"),
        rustix::io::Errno::AGAIN
    );
}

#[test]
fn concurrent_creation_fails_capture_and_cleans_up_power() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let script = Script::default();
    assert_eq!(
        capture(&script, &path, "1", || fs::write(&path, ORIGINAL)
            .expect("other writer")),
        1
    );
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
    assert_eq!(fs::read(&path).expect("other writer"), ORIGINAL);
    assert_eq!(dir.path().read_dir().expect("files").count(), 1);
}

#[test]
fn a_start_that_fails_as_rx_ends_still_fails_the_capture() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let mut config = capture_config(&["-n", "1"]);
    config.path = path.to_str().expect("fixture path").to_owned();
    let output = crate::open_output(&config).expect("open");
    let state = prepare_output(&config, output, FIXTURE_RATE_HZ).expect("setup");
    let shared = Mutex::new(state);
    fs::write(&path, ORIGINAL).expect("other writer");
    // The only block asks the worker for the file. RX then ends, so no
    // later callback can pick up the refusal.
    assert!(on_transfer(
        &shared,
        Duration::ZERO,
        SampleType::Int16Iq,
        false,
        &block(&SETTLED_IQ, 0),
    ));
    assert!(!finalize(&config, &shared, FIXTURE_RATE_HZ));
    assert_eq!(fs::read(&path).expect("other writer"), ORIGINAL);
}

#[test]
fn invalid_destination_fails_before_tuning_or_power() {
    let dir = tempfile::tempdir().expect("capture directory");
    let file = dir.path().join("file");
    fs::write(&file, ORIGINAL).expect("original");
    for path in [
        dir.path().to_owned(),
        dir.path().join("missing/samples"),
        dir.path().join("missing/"),
        dir.path().join("missing/."),
        file.join("samples"),
    ] {
        let script = Script::default();
        assert_eq!(capture(&script, &path, "1", || {}), 1);
        assert_eq!(script.steps(), []);
    }
    assert_eq!(fs::read(&file).expect("original"), ORIGINAL);
}

#[cfg(unix)]
#[test]
fn unwritable_directory_fails_before_tuning_or_power() {
    use std::os::unix::fs::PermissionsExt;
    const READ_SEARCH: u32 = 0o500;
    const OWNER_FULL_ACCESS: u32 = 0o700;

    // Root can bypass mode bits.
    if !rustix::process::geteuid().is_root() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(READ_SEARCH))
            .expect("remove write permission");
        let script = Script::default();
        let status = capture(&script, &path, "1", || {});
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(OWNER_FULL_ACCESS))
            .expect("restore write permission");
        assert_eq!(status, 1);
        assert_eq!(script.steps(), []);
        assert_eq!(dir.path().read_dir().expect("entries").count(), 0);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn fresh_capture_does_not_require_adding_subdirectories() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = tempfile::tempdir().expect("capture directory");
    let acl = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone deny add_subdirectory"])
        .arg(dir.path())
        .output()
        .expect("run chmod");
    assert!(acl.status.success(), "{acl:?}");
    let err = fs::create_dir(dir.path().join("child")).expect_err("subdirectories must be denied");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    check_new_recording(dir.path());
}

#[cfg(windows)]
#[test]
fn denied_add_file_fails_before_tuning_or_power() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    // Deny FILE_ADD_FILE to Everyone on this directory alone. Listing
    // and removing the temporary directory remain permitted.
    let acl = std::process::Command::new("icacls.exe")
        .arg(dir.path())
        .args(["/deny", "*S-1-1-0:(WD)"])
        .output()
        .expect("run icacls");
    assert!(acl.status.success(), "{acl:?}");
    let err = fs::File::create_new(&path).expect_err("creation must be denied");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    let script = Script::default();
    assert_eq!(capture(&script, &path, "1", || {}), 1);
    assert_eq!(script.steps(), []);
    assert_eq!(dir.path().read_dir().expect("entries").count(), 0);
    dir.close().expect("remove capture directory");
}

#[cfg(target_os = "linux")]
#[test]
fn named_fifo_streams_settled_samples_without_replacing_the_pipe() {
    // A concurrent process launch can temporarily inherit the writer
    // before exec, delaying EOF on our nonblocking reader. Run alone so
    // a missing EOF still exposes a leaked capture handle immediately.
    const CHILD: &str = "AIRSPY_RX_FIFO_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        check_fifo_capture();
        return;
    }
    let result = std::process::Command::new("/proc/self/exe")
        .args([
            "--exact",
            "capture::tests::named::named_fifo_streams_settled_samples_without_replacing_the_pipe",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("run isolated FIFO capture");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{log}");
    assert!(
        log.lines().any(|line| line == "done"),
        "capture did not run: {log}"
    );
}

#[cfg(target_os = "linux")]
fn check_fifo_capture() {
    use std::io::Read;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::process::Command;

    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("stream");
    let status = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
    assert!(status.success());
    // Keep a reader present for the blocking writer open. A missing
    // sample must fail the test immediately instead of hanging CI.
    let mut reader = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .expect("FIFO reader");
    let script = Script::default();
    let status = capture(&script, &path, "1", || {
        // With no writer, read would report EOF. WouldBlock proves
        // setup has opened the FIFO before handler installation and RX.
        let error = reader.read(&mut [0]).expect_err("writer open without data");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    });
    assert_eq!(status, 0);
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).expect("FIFO capture");
    assert_eq!(bytes, SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
    assert!(path.symlink_metadata().expect("FIFO").file_type().is_fifo());
}

#[cfg(target_os = "linux")]
#[test]
fn device_streams_skip_truncation_and_report_flush_errors() {
    let dir = tempfile::tempdir().expect("capture directory");
    for (device, expected) in [("/dev/null", 0), ("/dev/full", 1)] {
        let path = dir.path().join(format!("device-{expected}"));
        std::os::unix::fs::symlink(device, &path).expect("device link");
        let script = Script::default();
        assert_eq!(capture(&script, &path, "1", || {}), expected);
        assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
        assert!(path.is_symlink());
    }
}

/// Runs only when `AIRSPY_RX_TEST_BLOCK_DEVICE` names a block device
/// that may be overwritten, such as a loop device. Opening one takes
/// root or its group, so an ordinary run has none to write to.
#[cfg(target_os = "linux")]
#[test]
fn a_named_block_device_takes_a_capture_and_stays_a_device() {
    use std::io::Read;
    use std::os::unix::fs::FileTypeExt;

    let Some(device) = std::env::var_os("AIRSPY_RX_TEST_BLOCK_DEVICE") else {
        return;
    };
    let path = Path::new(&device);
    let is_device = || {
        let node = path.metadata().expect("device node");
        node.file_type().is_block_device()
    };
    assert!(is_device(), "{} is no block device", path.display());
    let script = Script::default();
    assert_eq!(capture(&script, path, "1", || {}), 0);
    assert!(script.steps().ends_with(&[On, Stream, Off, Stop]));
    // Nothing replaced the node, and the samples are at its start.
    assert!(is_device());
    let mut written = [0; 4];
    let mut reader = fs::File::open(path).expect("device");
    reader.read_exact(&mut written).expect("samples");
    assert_eq!(written, *SETTLED_IQ.map(i16::to_le_bytes).as_flattened());
}

#[cfg(unix)]
#[test]
fn missing_link_target_is_created_only_after_setup_and_without_clobbering() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("capture directory");
    let link = dir.path().join("capture");
    let data = dir.path().join("data");
    fs::create_dir(&data).expect("data directory");
    let target = data.join("samples");
    symlink("data/next", &link).expect("relative link");
    symlink(&target, data.join("next")).expect("absolute link");

    let failed = Script {
        failures: &[Worker],
        ..Script::default()
    };
    assert_eq!(capture(&failed, &link, "1", || {}), 1);
    assert!(failed.steps().ends_with(&[Worker, Stop]));
    assert!(!target.exists());

    let race = Script::default();
    assert_eq!(
        capture(&race, &link, "1", || fs::write(&target, ORIGINAL)
            .expect("other writer")),
        1
    );
    assert!(race.steps().ends_with(&[Off, Stop]));
    assert_eq!(fs::read(&target).expect("other recording"), ORIGINAL);
    fs::remove_file(&target).expect("clear target");

    assert_eq!(capture(&Script::default(), &link, "1", || {}), 0);
    assert_eq!(
        fs::read(&target).expect("samples"),
        SETTLED_IQ.map(i16::to_le_bytes).as_flattened()
    );
    assert_eq!(
        link.read_link().expect("relative link"),
        Path::new("data/next")
    );
    assert_eq!(
        data.join("next").read_link().expect("absolute link"),
        target
    );
}
