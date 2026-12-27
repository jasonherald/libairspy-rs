use std::fs;
use std::io::Write;

use crate::{DeferredFile, Destination, Durable};

/// A regular file's destination, as `open_path` prepares it.
fn recording(path: &std::path::Path) -> std::io::Result<super::Output> {
    match super::open_path(path.to_str().expect("fixture path"))? {
        super::Named::Recording(output) => Ok(output),
        _ => Err(std::io::Error::other("not a regular file")),
    }
}

#[test]
fn nothing_but_the_start_truncates_the_open_handle() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let link = dir.path().join("link");
    fs::write(&path, b"prior capture").expect("original");
    fs::hard_link(&path, &link).expect("link");
    let mut output = recording(&path).expect("open");
    assert_eq!(output.write(&[]).expect("empty write"), 0);
    output.flush().expect("early flush");
    // A write must never pay for the truncation, or skip it.
    assert!(output.write_all(b"one").is_err());
    assert_eq!(fs::read(&link).expect("original"), b"prior capture");
    output.begin().expect("start");
    assert_eq!(fs::read(&link).expect("truncated"), b"");
    output.write_all(b"one").expect("first block");
    output.flush().expect("first flush");
    output.write_all(b"two").expect("second block");
    output.flush().expect("flush");
    assert_eq!(fs::read(&link).expect("recording"), b"onetwo");
}

#[test]
fn nothing_but_the_start_creates_a_new_file() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let mut output = recording(&path).expect("open");
    output.flush().expect("early flush");
    assert!(output.write_all(b"first").is_err());
    assert_eq!(dir.path().read_dir().expect("files").count(), 0);
    output.begin().expect("start");
    assert_eq!(fs::read(&path).expect("created"), b"");
    output.write_all(b"first").expect("first block");
    output.flush().expect("first flush");
    output.write_all(b"second").expect("second block");
    output.flush().expect("flush");
    assert_eq!(fs::read(&path).expect("recording"), b"firstsecond");
}

#[test]
fn a_recording_on_disk_syncs_once_it_has_started() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let mut output = recording(&path).expect("open");
    // Nothing was written, and a sync must not create the file.
    output.sync().expect("nothing to sync");
    assert_eq!(dir.path().read_dir().expect("files").count(), 0);
    output.begin().expect("start");
    output.write_all(b"samples").expect("block");
    output.flush().expect("flush");
    output.sync().expect("stored");
    assert_eq!(fs::read(&path).expect("recording"), b"samples");
}

/// Linux has no `fsync` for `/dev/null` and answers `EINVAL`. That
/// shows whether a sync reached the open file.
#[cfg(target_os = "linux")]
fn refuses_sync(file: &mut dyn Durable) -> bool {
    file.sync()
        .is_err_and(|refused| refused.raw_os_error() == Some(libc::EINVAL))
}

#[cfg(target_os = "linux")]
#[test]
fn every_regular_file_reports_what_its_open_file_answers_to_a_sync() {
    let open = || fs::File::options().write(true).open("/dev/null");
    // An automatic WAV file, a file on stdout and a named recording.
    assert!(refuses_sync(&mut open().expect("WAV")));
    let stdout = std::io::BufWriter::new(open().expect("stdout"));
    assert!(refuses_sync(&mut { stdout }));
    let mut started = super::Output::streaming(open().expect("recording"));
    assert!(refuses_sync(&mut started));
    // Before the start there is no recording to answer for.
    let mut waiting = super::Output::Existing(open().expect("earlier recording"));
    assert!(!refuses_sync(&mut waiting));
    waiting.sync().expect("nothing to sync");
}

/// What `F_FULLFSYNC` answers on a volume that cannot do it.
#[cfg(unix)]
const NO_FULL_SYNC: [rustix::io::Errno; 2] = [rustix::io::Errno::NOTSUP, rustix::io::Errno::NOTTY];

#[cfg(unix)]
#[test]
fn a_volume_without_a_full_sync_gets_a_plain_one() {
    for refused in NO_FULL_SYNC {
        let mut plain = 0;
        let stored = super::or_plain_sync(true, Err(refused.into()), || {
            plain += 1;
            Ok(())
        });
        assert!(stored.is_ok(), "{refused:?}");
        assert_eq!(plain, 1, "{refused:?}");
        // The plain sync then answers for the recording.
        let lost = super::or_plain_sync(true, Err(refused.into()), || {
            Err(rustix::io::Errno::IO.into())
        });
        assert_eq!(lost.expect_err("lost").raw_os_error(), Some(libc::EIO));
    }
}

#[cfg(unix)]
#[test]
fn any_other_answer_to_a_full_sync_stands() {
    // A second sync could return success after the first took the error.
    let asked = std::cell::Cell::new(0);
    let plain = || {
        asked.set(asked.get() + 1);
        Ok(())
    };
    assert!(super::or_plain_sync(true, Ok(()), plain).is_ok());
    let lost = super::or_plain_sync(true, Err(rustix::io::Errno::IO.into()), plain);
    assert_eq!(lost.expect_err("lost").raw_os_error(), Some(libc::EIO));
    assert_eq!(asked.get(), 0);
}

#[cfg(unix)]
#[test]
fn a_plain_sync_is_never_asked_a_second_time() {
    // Where the first request was `fsync` itself, its answer stands,
    // also the two that a missing full sync gives.
    let asked = std::cell::Cell::new(0);
    let plain = || {
        asked.set(asked.get() + 1);
        Ok(())
    };
    assert!(super::or_plain_sync(false, Ok(()), plain).is_ok());
    for refused in NO_FULL_SYNC.into_iter().chain([rustix::io::Errno::IO]) {
        let lost = super::or_plain_sync(false, Err(refused.into()), plain);
        assert_eq!(
            lost.expect_err("lost").raw_os_error(),
            Some(refused.raw_os_error())
        );
    }
    assert_eq!(asked.get(), 0);
}

/// What this system makes of a sync that answered `ENOTSUP`, and how
/// often it asked for the plain one.
#[cfg(unix)]
fn settled_without_support() -> (std::io::Result<()>, u32) {
    let mut asked = 0;
    let settled = super::settle_sync(Err(rustix::io::Errno::NOTSUP.into()), || {
        asked += 1;
        Ok(())
    });
    (settled, asked)
}

/// The standard library asks for `F_FULLFSYNC` on Apple systems only.
#[cfg(target_os = "linux")]
#[test]
fn a_sync_on_linux_is_the_plain_one_and_its_answer_stands() {
    let (settled, asked) = settled_without_support();
    assert_eq!(
        settled.expect_err("unsupported").raw_os_error(),
        Some(libc::ENOTSUP)
    );
    assert_eq!(asked, 0);
}

#[cfg(target_os = "macos")]
#[test]
fn a_sync_on_macos_is_the_full_one_and_falls_back() {
    let (settled, asked) = settled_without_support();
    assert!(settled.is_ok());
    assert_eq!(asked, 1);
}

#[test]
fn a_failed_start_cannot_be_retried_over_another_file() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    let mut output = recording(&path).expect("open");
    fs::write(&path, b"concurrent").expect("other recording");
    assert_eq!(
        output.begin().expect_err("collision").kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(output.begin().is_err());
    assert!(output.write_all(b"one").is_err());
    assert_eq!(fs::read(&path).expect("other recording"), b"concurrent");
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_a_checked_link_target_cannot_redirect_the_write() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let dir = tempfile::tempdir().expect("capture directory");
    let target = dir.path().join("samples");
    let link = dir.path().join("link");
    fs::write(&target, b"original").expect("original");
    symlink(&target, &link).expect("link");
    // Exercise the foreign owner check without privileges or chown.
    let other_uid = target.metadata().expect("metadata").uid().wrapping_add(1);
    let checked = super::check_destination(&link, other_uid).expect("private directory");
    fs::rename(&target, dir.path().join("saved")).expect("move original");
    fs::write(&target, b"other").expect("replacement");
    let opened = fs::File::open(&link)
        .expect("open")
        .metadata()
        .expect("metadata");
    assert!(super::verify_opened(&checked, &opened).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn sticky_shared_directories_reject_another_users_entry() {
    for mode in [0o1777, 0o1770] {
        let error = super::check_shared_owner(mode, 0, 1001).expect_err("foreign file");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(super::check_shared_owner(mode, 1001, 1001).is_ok());
    }
    assert!(super::check_shared_owner(0o0777, 0, 1001).is_ok());
    assert!(super::check_shared_owner(0o1755, 0, 1001).is_ok());
}

#[cfg(unix)]
#[test]
fn an_open_handle_is_told_apart_by_what_finishing_it_takes() {
    use super::Kind;
    let dir = tempfile::tempdir().expect("capture directory");
    let file = fs::File::create(dir.path().join("samples")).expect("regular file");
    assert_eq!(super::stdout_kind(&file).expect("file"), Kind::File);
    // A reader can stop draining a pipe, a terminal or a character device.
    let (_reader, pipe) = std::io::pipe().expect("pipe");
    let pipe = fs::File::from(std::os::fd::OwnedFd::from(pipe));
    assert_eq!(super::stdout_kind(&pipe).expect("pipe"), Kind::Stream);
    let device = fs::File::options().write(true).open("/dev/null");
    let device = device.expect("character device");
    assert_eq!(super::stdout_kind(&device).expect("device"), Kind::Stream);
}

/// The node of some block device. Reading its type needs no access to
/// the device. A container may have none.
#[cfg(target_os = "linux")]
fn block_device() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let listed = fs::read_dir("/sys/class/block").ok()?;
    listed
        .filter_map(|entry| Some(std::path::Path::new("/dev").join(entry.ok()?.file_name())))
        .find(|node| {
            node.metadata()
                .is_ok_and(|found| found.file_type().is_block_device())
        })
}

#[cfg(target_os = "linux")]
#[test]
fn a_block_device_is_told_apart_from_a_stream() {
    let Some(node) = block_device() else {
        return;
    };
    let found = node.metadata().expect("device node");
    assert_eq!(
        super::Kind::of(&found),
        super::Kind::BlockDevice,
        "{node:?}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn stdout_on_a_file_or_a_block_device_is_closed_like_a_recording() {
    use super::Kind;
    let dir = tempfile::tempdir().expect("capture directory");
    let handle = || fs::File::create(dir.path().join("samples")).expect("handle");
    // The handle stands in for what `kind` says it is open on.
    let finished = |kind| matches!(super::connect(handle(), kind), Destination::Storage(_));
    assert!(finished(Kind::File));
    assert!(finished(Kind::BlockDevice));
    assert!(!finished(Kind::Stream));
}

#[test]
fn a_named_block_device_is_closed_like_a_recording() {
    use super::{Kind, Named};
    let dir = tempfile::tempdir().expect("capture directory");
    let handle = || fs::File::create(dir.path().join("samples")).expect("handle");
    // The handle stands in for what `kind` says it is open on.
    let opened = |kind| Destination::from(Named::opened(handle(), kind));
    assert!(matches!(opened(Kind::BlockDevice), Destination::Storage(_)));
    // A reader drains a FIFO or a character device.
    assert!(matches!(opened(Kind::Stream), Destination::Stream(_)));
    // Only a regular file is started once samples flow.
    assert!(matches!(opened(Kind::File), Destination::File(_)));
}

#[cfg(unix)]
#[test]
fn stdout_that_cannot_be_examined_fails_the_setup() {
    // Taken for a pipe, a file would be closed without the sync.
    let stale = std::io::Error::from(rustix::io::Errno::STALE);
    let refused = super::examined(Err(stale)).expect_err("not examined");
    assert_eq!(refused.raw_os_error(), Some(libc::ESTALE));
}

#[cfg(windows)]
#[test]
fn stdout_on_windows_keeps_the_limit_of_a_stream_even_for_a_file() {
    let dir = tempfile::tempdir().expect("capture directory");
    let file = fs::File::create(dir.path().join("samples")).expect("regular file");
    assert_eq!(super::stdout_kind(&file), super::Kind::Stream);
}

#[cfg(unix)]
#[test]
fn link_loop_introduced_after_open_fails_before_recording() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("loop");
    std::os::unix::fs::symlink("loop", &path).expect("loop");
    assert!(super::prepare_new(path).is_err());
    assert_eq!(dir.path().read_dir().expect("files").count(), 1);
}

#[cfg(unix)]
#[test]
fn path_only_creation_also_protects_a_competing_file() {
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    super::check_directory(dir.path(), None).expect("check access without a directory handle");
    let new = || super::NewRecording {
        directory: None,
        path: path.clone(),
    };
    new().create().expect("exclusive create");
    fs::write(&path, b"first").expect("first writer");
    assert_eq!(
        new().create().expect_err("collision").kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&path).expect("original"), b"first");
}

#[cfg(unix)]
#[test]
fn writable_searchable_directory_does_not_need_listing_access() {
    use std::os::unix::fs::PermissionsExt;
    const OWNER_WRITE_SEARCH: u32 = 0o300;
    const OWNER_FULL_ACCESS: u32 = 0o700;
    let dir = tempfile::tempdir().expect("capture directory");
    let path = dir.path().join("samples");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(OWNER_WRITE_SEARCH))
        .expect("write and search");
    let result = recording(&path).and_then(|mut output| {
        output.begin()?;
        output.write_all(b"data")?;
        output.flush()
    });
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(OWNER_FULL_ACCESS))
        .expect("restore listing");
    result.expect("capture without listing");
    assert_eq!(fs::read(path).expect("capture"), b"data");
}

#[cfg(unix)]
#[test]
fn new_file_uses_the_same_permissions_as_an_ordinary_recording() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("capture directory");
    let ordinary = dir.path().join("ordinary");
    let path = dir.path().join("samples");
    fs::File::create(&ordinary).expect("ordinary file");
    let mut output = recording(&path).expect("open");
    output.begin().expect("create");
    assert_eq!(
        path.metadata().expect("samples").permissions().mode(),
        ordinary.metadata().expect("ordinary").permissions().mode()
    );
}

#[cfg(unix)]
#[test]
fn rotating_the_directory_before_samples_cannot_redirect_a_recording() {
    let dir = tempfile::tempdir().expect("capture directory");
    let active = dir.path().join("active");
    let saved = dir.path().join("saved");
    let path = active.join("samples");
    fs::create_dir(&active).expect("original directory");
    let mut output = recording(&path).expect("open");
    fs::rename(&active, &saved).expect("rotate directory");
    fs::create_dir(&active).expect("replacement directory");
    output.begin().expect("create");
    output.write_all(b"data").expect("samples");
    output.flush().expect("flush");
    assert!(!path.exists());
    assert_eq!(
        fs::read(saved.join("samples")).expect("original directory"),
        b"data"
    );
}
