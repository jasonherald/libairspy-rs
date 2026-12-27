//! Output setup for `airspy_rx -r`. Open before installing the signal
//! handler or enabling bias. Truncate or create a regular file only once
//! RX delivers samples, ahead of the first sample recorded.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use airspy_tools::rx::FD_BUFFER_SIZE;

use super::{DeferredFile, Destination, Durable};

/// Bound the fallback walk for missing targets using Linux's
/// `MAXSYMLINKS` from `include/linux/namei.h`.
const MAX_CAPTURE_SYMLINKS: usize = 40;

/// What an open handle is, by what finishing it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Nothing drains a regular file. Its close can take as long as
    /// the filesystem needs, and the sync says what was not stored.
    File,
    /// Nothing drains a block device either. Writes go to the page
    /// cache as for a file, and Linux writes that cache to the device
    /// when its last open handle closes (`blkdev_put_whole` in
    /// `block/bdev.c`, through `sync_blockdev`), without reporting an
    /// error. So it is finished like a file: synced, and waited for.
    /// `airspy_rx.c` leaves both to `fclose` and ignores its result.
    BlockDevice,
    /// A pipe, a FIFO, a terminal, a character device or a socket. A
    /// reader drains it, and one that stops must not hold the tool.
    Stream,
}

impl Kind {
    fn of(opened: &std::fs::Metadata) -> Self {
        if opened.is_file() {
            Self::File
        } else if is_block_device(opened) {
            Self::BlockDevice
        } else {
            Self::Stream
        }
    }
}

#[cfg(unix)]
fn is_block_device(opened: &std::fs::Metadata) -> bool {
    std::os::unix::fs::FileTypeExt::is_block_device(&opened.file_type())
}

/// The standard library's file type names a block device on Unix only.
#[cfg(not(unix))]
fn is_block_device(_: &std::fs::Metadata) -> bool {
    false
}

/// A named destination as opened. Only a regular file has anything
/// left to start once samples flow. FIFOs and devices take samples as
/// opened.
enum Named {
    Stream(BufWriter<File>),
    Device(BufWriter<File>),
    Recording(Output),
}

impl Named {
    fn opened(file: File, kind: Kind) -> Self {
        match kind {
            Kind::File => Self::Recording(Output::Existing(file)),
            Kind::BlockDevice => Self::Device(buffered(file)),
            Kind::Stream => Self::Stream(buffered(file)),
        }
    }
}

impl From<Named> for Destination {
    fn from(named: Named) -> Self {
        match named {
            Named::Stream(writer) => Self::stream(writer),
            Named::Device(writer) => Self::storage(writer),
            Named::Recording(file) => Self::file(file),
        }
    }
}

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
    #[cfg(unix)]
    let kind = stdout_kind(&file)?;
    #[cfg(windows)]
    let kind = stdout_kind(&file);
    Ok(connect(file, kind))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn stdout() -> io::Result<Destination> {
    let writer = BufWriter::with_capacity(FD_BUFFER_SIZE, io::stdout());
    Ok(Destination::stream(writer))
}

/// Nothing drains a regular file or a block device, so stdout on one
/// is finished like a named recording. A pipe, a terminal or a
/// character device keeps the limit of a stream.
#[cfg(any(unix, windows))]
fn connect(stdout: File, kind: Kind) -> Destination {
    let writer = buffered(stdout);
    match kind {
        Kind::File | Kind::BlockDevice => Destination::storage(writer),
        Kind::Stream => Destination::stream(writer),
    }
}

/// What the shell connected stdout to.
#[cfg(unix)]
fn stdout_kind(stdout: &File) -> io::Result<Kind> {
    examined(stdout.metadata())
}

/// A handle that cannot be examined fails the setup, as a named
/// destination does in [`open_existing`]. Taken for a pipe, a file
/// would get the limit of a stream and no sync, and the capture could
/// still report success.
#[cfg(unix)]
fn examined(opened: io::Result<std::fs::Metadata>) -> io::Result<Kind> {
    Ok(Kind::of(&opened?))
}

/// On Windows stdout keeps the limit of a stream, whatever it is. The
/// standard library's file type there knows directories and links
/// only, so a pipe whose metadata can be read counts as a file. Telling
/// them apart takes `GetFileType`, an `unsafe` call. Closing the
/// duplicate does not wait on the file system there: Windows sends it
/// the cleanup request (`IRP_MJ_CLEANUP`) with the last handle to the
/// open file, and the handle that this one duplicates stays open.
#[cfg(windows)]
fn stdout_kind(_: &File) -> Kind {
    Kind::Stream
}

pub(super) fn open(name: &str) -> io::Result<Destination> {
    open_path(name).map(Destination::from)
}

fn open_path(name: &str) -> io::Result<Named> {
    let path = Path::new(name);
    match open_existing(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            prepare_new(path.to_owned()).map(Named::Recording)
        }
        result => result,
    }
}

fn open_existing(path: &Path) -> io::Result<Named> {
    #[cfg(target_os = "linux")]
    let checked = check_destination(path, rustix::process::geteuid().as_raw())?;
    let file = File::options().write(true).open(path)?;
    let opened = file.metadata()?;
    #[cfg(target_os = "linux")]
    verify_opened(&checked, &opened)?;
    // Classify the open handle so FIFOs and devices (including
    // symlinks to them) never receive a truncate request.
    Ok(Named::opened(file, Kind::of(&opened)))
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

fn buffered(file: File) -> BufWriter<File> {
    BufWriter::with_capacity(FD_BUFFER_SIZE, file)
}

impl Output {
    fn streaming(file: File) -> Self {
        Self::Streaming(buffered(file))
    }
}

/// Have the filesystem store what was written to `file`, and report
/// what it could not store.
///
/// `sync_all` is `fsync`. On Apple systems the standard library asks
/// for `F_FULLFSYNC` instead, which also empties the drive's cache.
#[cfg(unix)]
fn sync_file(file: &File) -> io::Result<()> {
    settle_sync(file.sync_all(), || Ok(rustix::fs::fsync(file)?))
}

/// On Windows `sync_all` is `FlushFileBuffers`.
#[cfg(not(unix))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// What `sync_all` answered on this system. It asks for `F_FULLFSYNC`,
/// which a volume may not have, on Apple systems only. The standard
/// library chooses it by the same condition, in `File::fsync` of
/// `library/std/src/sys/fs/unix.rs`.
#[cfg(unix)]
fn settle_sync(first: io::Result<()>, plain: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    or_plain_sync(cfg!(target_vendor = "apple"), first, plain)
}

/// SMB and `WebDAV` mounts and some external drives have no
/// `F_FULLFSYNC` and answer it with `ENOTSUP` or `ENOTTY` (Go issue
/// 64215, JDK-8232861). A recording there must not fail for that, so
/// it gets the `fsync` that such a volume does have, as Go's
/// `File.Sync` does.
///
/// Every other answer stands, and so does every answer where the
/// first request was `fsync` itself: a second sync could return
/// success after the first one took the error.
#[cfg(unix)]
fn or_plain_sync(
    full_sync: bool,
    first: io::Result<()>,
    plain: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use rustix::io::Errno;
    match first {
        Err(refused)
            if full_sync
                && matches!(
                    Errno::from_io_error(&refused),
                    Some(Errno::NOTSUP | Errno::NOTTY)
                ) =>
        {
            plain()
        }
        answer => answer,
    }
}

impl Durable for File {
    fn sync(&mut self) -> io::Result<()> {
        sync_file(self)
    }
}

// The worker flushes the buffer first and reports that on its own.
impl<W: Write + Durable> Durable for BufWriter<W> {
    fn sync(&mut self) -> io::Result<()> {
        self.get_mut().sync()
    }
}

impl Durable for Output {
    fn sync(&mut self) -> io::Result<()> {
        match self {
            Self::Streaming(file) => file.sync(),
            // Nothing was written before the start, or after a failed one.
            Self::Existing(_) | Self::New(_) | Self::Failed => Ok(()),
        }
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
#[path = "output/tests.rs"]
mod tests;
