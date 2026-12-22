//! Output setup for `airspy_rx -r`. Open before installing the signal
//! handler or enabling bias, but wait for settled data to start recording.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use airspy_tools::rx::FD_BUFFER_SIZE;
use tempfile::NamedTempFile;

/// Bound the fallback walk for missing targets using Linux's
/// `MAXSYMLINKS` from `include/linux/namei.h`.
const MAX_CAPTURE_SYMLINKS: usize = 40;

enum Output {
    Existing(File),
    New(PathBuf),
    Streaming(BufWriter<File>),
    Failed,
}

pub(super) fn open(name: &str) -> io::Result<impl Write + Send + 'static> {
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

#[cfg(target_os = "linux")]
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
    // Check directory access before RX. Close and remove the probe now.
    // The recording itself requires neither rename nor hard-link support.
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    NamedTempFile::new_in(parent)?.close()?;
    Ok(Output::New(path))
}

fn create_recording(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never follow a link or overwrite an entry created during startup.
    options.write(true).create_new(true).open(path)
}

impl Output {
    fn streaming(file: File) -> Self {
        Self::Streaming(BufWriter::with_capacity(FD_BUFFER_SIZE, file))
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if let Self::Streaming(writer) = self {
            return writer.write(bytes);
        }
        // Only the first nonempty, post-settling write starts recording.
        // A failed transition must never let a retry skip these checks.
        let mut file = match std::mem::replace(self, Self::Failed) {
            Self::Existing(file) => {
                // Keep permissions, hard links and the original handle.
                // From here on, an I/O error can leave a partial recording.
                file.set_len(0)?;
                file
            }
            Self::New(path) => create_recording(&path)?,
            Self::Failed | Self::Streaming(_) => {
                return Err(io::Error::other("capture output failed"));
            }
        };
        file.write_all(bytes)?;
        *self = Self::streaming(file);
        Ok(bytes.len())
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
    fn link_loop_introduced_after_open_fails_before_recording() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("loop");
        std::os::unix::fs::symlink("loop", &path).expect("loop");
        assert!(super::prepare_new(path).is_err());
        assert_eq!(dir.path().read_dir().expect("files").count(), 1);
    }

    #[test]
    fn only_the_first_nonempty_write_truncates_the_open_handle() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        let link = dir.path().join("link");
        fs::write(&path, b"prior capture").expect("original");
        fs::hard_link(&path, &link).expect("link");
        let mut output = super::open(path.to_str().expect("fixture path")).expect("open");
        assert_eq!(output.write(&[]).expect("empty write"), 0);
        output.flush().expect("early flush");
        assert_eq!(fs::read(&link).expect("original"), b"prior capture");
        output.write_all(b"one").expect("first block");
        assert_eq!(fs::read(&link).expect("first block"), b"one");
        output.write_all(b"two").expect("second block");
        output.flush().expect("flush");
        assert_eq!(fs::read(&link).expect("recording"), b"onetwo");
    }

    #[test]
    fn first_write_creates_a_new_file_and_later_blocks_keep_the_handle() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        let mut output = super::open(path.to_str().expect("fixture path")).expect("open");
        output.flush().expect("early flush");
        assert_eq!(dir.path().read_dir().expect("files").count(), 0);
        output.write_all(b"first").expect("create");
        assert_eq!(fs::read(&path).expect("first block"), b"first");
        output.write_all(b"second").expect("continue");
        output.flush().expect("flush");
        assert_eq!(fs::read(&path).expect("recording"), b"firstsecond");
    }

    #[test]
    fn failed_creation_cannot_be_retried_over_another_file() {
        let dir = tempfile::tempdir().expect("capture directory");
        let path = dir.path().join("samples");
        let mut output = super::open(path.to_str().expect("fixture path")).expect("open");
        fs::write(&path, b"concurrent").expect("other recording");
        assert!(output.write_all(b"one").is_err());
        assert!(output.write_all(b"two").is_err());
        assert_eq!(fs::read(&path).expect("other recording"), b"concurrent");
    }
}
