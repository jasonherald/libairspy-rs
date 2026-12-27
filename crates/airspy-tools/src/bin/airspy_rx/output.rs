//! Output setup for `airspy_rx -r`. Open before installing the signal
//! handler or enabling bias. Truncate or create a regular file only once
//! RX delivers samples, ahead of the first sample recorded.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use airspy_tools::rx::FD_BUFFER_SIZE;

use super::{DeferredFile, Destination};

/// Bound the fallback walk for missing targets using Linux's
/// `MAXSYMLINKS` from `include/linux/namei.h`.
const MAX_CAPTURE_SYMLINKS: usize = 40;

enum Output {
    Existing(File),
    New(NewRecording),
    Streaming(BufWriter<File>),
    Failed,
}

struct NewRecording {
    #[cfg(unix)]
    directory: Option<File>,
    path: PathBuf,
}

/// Keep binary samples out of Rust's global line buffer and its exit
/// cleanup. Duplicate the open handle without changing shared file flags.
///
/// Fd 1 itself stays open, as in any program, and the kernel closes it
/// when the process ends. That is after the exit status is decided, and
/// after the writer closed the duplicate, so the filesystem was asked
/// for all it had cached while the tool still waited and reported.
/// Putting another file in the place of fd 1 before that would move
/// this last close into the wait, but would not let the tool leave a
/// mount that stopped answering. The kernel keeps a process while one
/// of its threads is inside a filesystem call that it does not abandon,
/// and FUSE waits for the answer to a flush that it has passed on.
#[cfg(any(unix, windows))]
pub(super) fn stdout() -> io::Result<Destination> {
    #[cfg(unix)]
    let handle = std::os::fd::AsFd::as_fd(&io::stdout()).try_clone_to_owned()?;
    #[cfg(windows)]
    let handle = std::os::windows::io::AsHandle::as_handle(&io::stdout()).try_clone_to_owned()?;
    let file = File::from(handle);
    let regular_file = is_regular_file(&file);
    Ok(connect(file, regular_file))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn stdout() -> io::Result<Destination> {
    Ok(connect(io::stdout(), false))
}

/// Nothing drains a regular file, so stdout in one is finished like a
/// named recording. A pipe, a terminal or a device keeps the limit of
/// a stream.
fn connect(stdout: impl Write + Send + 'static, regular_file: bool) -> Destination {
    let writer = BufWriter::with_capacity(FD_BUFFER_SIZE, stdout);
    if regular_file {
        Destination::redirected(writer)
    } else {
        Destination::stream(writer)
    }
}

/// Whether the shell redirected stdout to a regular file.
#[cfg(unix)]
fn is_regular_file(stdout: &File) -> bool {
    names_regular_file(stdout.metadata())
}

/// A handle that cannot be examined keeps the limit of a stream. Its
/// close is then never waited for without a limit.
#[cfg(unix)]
fn names_regular_file(examined: io::Result<std::fs::Metadata>) -> bool {
    examined.is_ok_and(|opened| opened.is_file())
}

/// On Windows stdout keeps the limit of a stream, whatever it is. The
/// standard library's file type there knows directories and links
/// only, so a pipe whose metadata can be read counts as a file. Telling
/// them apart takes `GetFileType`, an `unsafe` call. Closing the
/// duplicate does not wait on the file system there: Windows sends it
/// the cleanup request (`IRP_MJ_CLEANUP`) with the last handle to the
/// open file, and the handle that this one duplicates stays open.
#[cfg(windows)]
fn is_regular_file(_: &File) -> bool {
    false
}

/// Only a regular file has anything left to start once samples flow.
/// FIFOs and devices stream as opened.
pub(super) fn open(name: &str) -> io::Result<Destination> {
    Ok(match open_path(name)? {
        Output::Streaming(writer) => Destination::stream(writer),
        file => Destination::file(file),
    })
}

fn open_path(name: &str) -> io::Result<Output> {
    let path = Path::new(name);
    match open_existing(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => prepare_new(path.to_owned()),
        result => result,
    }
}

fn open_existing(path: &Path) -> io::Result<Output> {
    #[cfg(target_os = "linux")]
    let checked = check_destination(path, rustix::process::geteuid().as_raw())?;
    let file = File::options().write(true).open(path)?;
    let opened = file.metadata()?;
    #[cfg(target_os = "linux")]
    verify_opened(&checked, &opened)?;
    // Classify the open handle so FIFOs and character devices
    // (including symlinks to them) never receive a truncate request.
    if opened.is_file() {
        Ok(Output::Existing(file))
    } else {
        Ok(Output::streaming(file))
    }
}

// Opening without O_CREAT skips Linux's protected_regular and
// protected_fifos checks. Check before a FIFO can block on open.
#[cfg(target_os = "linux")]
fn check_destination(path: &Path, writer_uid: u32) -> io::Result<std::fs::Metadata> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let entry = path.metadata()?;
    if (entry.is_file() || entry.file_type().is_fifo()) && entry.uid() != writer_uid {
        let resolved = path.canonicalize()?;
        let directory = resolved
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .metadata()?;
        check_shared_owner(directory.mode(), directory.uid(), entry.uid())?;
    }
    Ok(entry)
}

#[cfg(unix)]
fn verify_opened(checked: &std::fs::Metadata, opened: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if checked.dev() != opened.dev()
        || checked.ino() != opened.ino()
        || checked.uid() != opened.uid()
    {
        return Err(io::Error::other("capture destination changed during open"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_shared_owner(mode: u32, directory_uid: u32, entry_uid: u32) -> io::Result<()> {
    if mode & libc::S_ISVTX != 0
        && mode & (libc::S_IWGRP | libc::S_IWOTH) != 0
        && directory_uid != entry_uid
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn prepare_new(mut path: PathBuf) -> io::Result<Output> {
    // Preserve a link to a missing target. The OS resolves links in the
    // parent directory. Bound our own walk if links change after open.
    let mut links = 0;
    while path.is_symlink() {
        if links == MAX_CAPTURE_SYMLINKS {
            return Err(io::Error::other("too many symbolic links in capture path"));
        }
        let target = path.read_link()?;
        path.pop();
        path.push(target);
        links += 1;
    }
    // Path::parent strips trailing separators and "/.". Reject a
    // directory-only name even when its parent is writable.
    if matches!(
        path.to_string_lossy()
            .rsplit(std::path::is_separator)
            .next(),
        Some("" | "." | "..")
    ) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Check directory access without creating a disposable file. A
    // recording directory may allow adding files but forbid removal.
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    #[cfg(unix)]
    let directory = open_directory(parent)?;
    #[cfg(unix)]
    check_directory(parent, directory.as_ref())?;
    #[cfg(not(unix))]
    check_directory(parent)?;
    Ok(Output::New(NewRecording {
        #[cfg(unix)]
        directory,
        path,
    }))
}

#[cfg(unix)]
fn check_directory(parent: &Path, directory: Option<&File>) -> io::Result<()> {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    #[cfg(not(target_vendor = "apple"))]
    let access = Access::WRITE_OK | Access::EXEC_OK;
    // Darwin's W_OK also requires permission to add subdirectories.
    // Use the extended _WRITE_OK and _EXECUTE_OK from <sys/unistd.h>
    // for just add-file and search. libc exposes only the POSIX bits.
    #[cfg(target_vendor = "apple")]
    let access = {
        const DARWIN_WRITE_OK: i32 = 1 << 10;
        const DARWIN_EXECUTE_OK: i32 = 1 << 11;
        Access::from_bits_retain(DARWIN_WRITE_OK | DARWIN_EXECUTE_OK)
    };
    #[cfg(not(target_os = "android"))]
    let flags = AtFlags::EACCESS;
    // Android's libc does not expose AT_EACCESS.
    #[cfg(target_os = "android")]
    let flags = AtFlags::empty();
    if let Some(handle) = directory {
        // Check write and search permission on the same directory we
        // will use for exclusive creation once samples flow.
        accessat(handle, ".", access, flags)?;
        verify_opened(&parent.metadata()?, &handle.metadata()?)?;
    } else {
        accessat(CWD, parent, access, flags)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_directory(parent: &Path) -> io::Result<()> {
    let metadata = parent.metadata()?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS};
        // Open the directory with the right to add a file. Neither
        // listing its contents nor deleting a child is required.
        File::options()
            .access_mode(FILE_ADD_FILE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)?;
    }
    #[cfg(not(windows))]
    if metadata.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(unix)]
fn open_directory(parent: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::Errno;
    const DIRECTORY: OFlags = OFlags::DIRECTORY.union(OFlags::CLOEXEC);
    // Prefer a path or search handle so a writable destination does
    // not also have to allow directory listings.
    let flags = DIRECTORY;
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "emscripten"))]
    let flags = flags | OFlags::PATH;
    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "aix",
        target_os = "solaris",
        target_os = "illumos",
    ))]
    let flags = flags | OFlags::from_bits_retain(libc::O_SEARCH.cast_unsigned());
    // An older kernel may lack a search flag exposed by the build SDK.
    let handle = match open(parent, flags, Mode::empty()) {
        Err(Errno::INVAL | Errno::NOTSUP) if flags != DIRECTORY => {
            open(parent, DIRECTORY, Mode::empty())
        }
        result => result,
    };
    match handle {
        Ok(handle) => Ok(Some(File::from(handle))),
        // If the handle would require listing permission, the caller
        // still checks write and search access by path before RX.
        Err(Errno::ACCESS) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

impl NewRecording {
    // Create only the final component relative to the directory checked
    // before RX. A rename during startup cannot redirect the samples.
    fn create(self) -> io::Result<File> {
        #[cfg(unix)]
        if let Some(directory) = self.directory {
            use rustix::fs::{Mode, OFlags, openat};
            // Match File::create and fopen("wb") in airspy_rx.c. The OS
            // applies the caller's umask and directory defaults.
            const FILE_MODE: Mode = Mode::from_raw_mode(0o666);
            let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            return Ok(File::from(openat(directory, name, flags, FILE_MODE)?));
        }
        File::options().write(true).create_new(true).open(self.path)
    }
}

impl Output {
    fn streaming(file: File) -> Self {
        Self::Streaming(BufWriter::with_capacity(FD_BUFFER_SIZE, file))
    }
}

impl DeferredFile for Output {
    /// A failed transition must never let a retry skip these checks.
    fn begin(&mut self) -> io::Result<()> {
        let file = match std::mem::replace(self, Self::Failed) {
            Self::Existing(file) => {
                // Keep permissions, hard links and the original handle.
                // From here on, an I/O error can leave a partial recording.
                file.set_len(0)?;
                file
            }
            Self::New(recording) => recording.create()?,
            Self::Failed | Self::Streaming(_) => {
                return Err(io::Error::other("capture output failed"));
            }
        };
        *self = Self::streaming(file);
        Ok(())
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Streaming(writer) => writer.write(bytes),
            // Only the start may truncate or create the file. A write
            // that did so would hold up the RX callback.
            _ => Err(io::Error::other("capture output has not started")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Streaming(writer) => writer.flush(),
            // Cleanup before the first sample must never start a recording.
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use crate::DeferredFile;

    #[test]
    fn nothing_but_the_start_truncates_the_open_handle() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        let link = dir.path().join("link");
        fs::write(&path, b"prior capture").expect("original");
        fs::hard_link(&path, &link).expect("link");
        let mut output = super::open_path(path.to_str().expect("fixture path")).expect("open");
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
        let mut output = super::open_path(path.to_str().expect("fixture path")).expect("open");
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
    fn a_failed_start_cannot_be_retried_over_another_file() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        let mut output = super::open_path(path.to_str().expect("fixture path")).expect("open");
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
    fn only_a_regular_file_on_stdout_is_closed_like_a_recording() {
        let dir = tempfile::tempdir().expect("capture directory");
        let file = fs::File::create(dir.path().join("samples")).expect("regular file");
        assert!(super::is_regular_file(&file));
        // A reader can stop draining a pipe, a terminal or a device.
        let (_reader, pipe) = std::io::pipe().expect("pipe");
        let pipe = fs::File::from(std::os::fd::OwnedFd::from(pipe));
        assert!(!super::is_regular_file(&pipe));
        let device = fs::File::options().write(true).open("/dev/null");
        assert!(!super::is_regular_file(&device.expect("character device")));
    }

    #[cfg(unix)]
    #[test]
    fn stdout_that_cannot_be_examined_keeps_the_limit_of_a_stream() {
        let stale = std::io::Error::from(rustix::io::Errno::STALE);
        assert!(!super::names_regular_file(Err(stale)));
    }

    #[cfg(windows)]
    #[test]
    fn stdout_on_windows_keeps_the_limit_of_a_stream_even_for_a_file() {
        let dir = tempfile::tempdir().expect("capture directory");
        let file = fs::File::create(dir.path().join("samples")).expect("regular file");
        assert!(!super::is_regular_file(&file));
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
        let result =
            super::open_path(path.to_str().expect("fixture path")).and_then(|mut output| {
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
        let mut output = super::open_path(path.to_str().expect("fixture path")).expect("open");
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
        let mut output = super::open_path(path.to_str().expect("fixture path")).expect("open");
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
}
