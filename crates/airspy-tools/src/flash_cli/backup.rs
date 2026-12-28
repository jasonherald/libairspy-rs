//! Flash backups are bounded to 1 MiB. Check that the destination can
//! take the backup before reading. Finish reading before creating a
//! temporary file that has a name, then publish it without opening
//! the destination.

use std::io::{self, Write};
use std::path::Path;

use tempfile::NamedTempFile;

use super::program::Flash;
use super::{FlashRangeError, open_flash_reader, transfer_chunks, validate_range};

/// Save the range requested by `airspy_spiflash -r`. An existing regular
/// file can only be replaced with an explicit `--overwrite`.
pub fn read_backup(matches: &clap::ArgMatches) -> io::Result<()> {
    read_from_args(matches, || open_flash_reader(matches), &mut io::stdout())
}

fn read_from_args<T: Flash>(
    matches: &clap::ArgMatches,
    open: impl FnOnce() -> io::Result<T>,
    progress: &mut impl Write,
) -> io::Result<()> {
    let path = Path::new(
        matches
            .get_one::<String>("read")
            .ok_or_else(|| io::Error::other("missing backup path"))?,
    );
    let address = matches.get_one::<u32>("address").copied().unwrap_or(0);
    let length = matches.get_one::<u32>("length").copied().unwrap_or(0);
    validate_range(address, length).map_err(|error| io::Error::other(match error {
        FlashRangeError::ZeroLength => "Requested transfer of zero bytes.".to_owned(),
        FlashRangeError::ExceedsFlash => format!(
            "Request exceeds size of flash memory.\naddress=0x{address:08X} size={length} Bytes."
        ),
    }))?;
    let mode = destination(path, matches.get_flag("overwrite"))
        .and_then(|mode| check_directory(path).map(|()| mode))
        .map_err(|e| io::Error::other(format!("cannot use {}: {e}", path.display())))?;
    let device = open()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot open Airspy for reading: {e}")))?;
    let data = read_pages(device, address, length, progress)?;
    stage_and_publish(path, mode, |file| write_backup(file, &data))
        .map_err(|e| io::Error::other(format!("cannot save {}: {e}", path.display())))
}

fn read_pages(
    mut device: impl Flash,
    address: u32,
    length: u32,
    progress: &mut impl Write,
) -> io::Result<Vec<u8>> {
    let mut data = vec![0; length as usize];
    let mut offset = 0;
    for (chunk_address, len) in transfer_chunks(address, length) {
        writeln!(progress, "Reading {len} bytes from 0x{chunk_address:06x}.")
            .map_err(|e| io::Error::new(e.kind(), format!("cannot display read progress: {e}")))?;
        let end = offset + usize::from(len);
        device
            .read(chunk_address, &mut data[offset..end])
            .map_err(|e| {
                io::Error::other(format!(
                    "airspy_spiflash_read() failed at 0x{chunk_address:06X}: {e}"
                ))
            })?;
        offset = end;
    }
    progress
        .flush()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot flush read progress: {e}")))?;
    Ok(data)
}

#[derive(Clone, Copy)]
enum Destination {
    New,
    Replace,
}

/// The directory that holds the destination, where the backup is staged.
fn directory_of(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Find out before the flash read whether the backup can be staged. A
/// directory that is missing or takes no new file used to be noticed
/// after the whole read (#247).
///
/// The check creates a file as staging does, and so meets what staging
/// would meet. The file has no name, so nothing is left behind if the
/// tool is stopped during the read that follows.
fn check_directory(path: &Path) -> io::Result<()> {
    let directory = directory_of(path);
    tempfile::tempfile_in(directory).map(drop).map_err(|e| {
        let reason = format!("cannot create a file in {}: {e}", directory.display());
        io::Error::new(e.kind(), reason)
    })
}

/// Whether the user is denied writing to the file that `--overwrite`
/// names. Publishing renames the staged file over it, which the
/// directory permits whatever the file's own permissions say. So a
/// file that its owner protected is refused here (#247).
///
/// Unix answers as `access(2)` does for the effective user. That
/// counts group rights and ACLs, and lets root replace any file.
#[cfg(unix)]
fn read_only(path: &Path, _: &std::fs::Metadata) -> io::Result<bool> {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    use rustix::io::Errno;
    #[cfg(not(target_os = "android"))]
    let flags = AtFlags::EACCESS;
    // Android's libc does not expose AT_EACCESS.
    #[cfg(target_os = "android")]
    let flags = AtFlags::empty();
    match accessat(CWD, path, Access::WRITE_OK, flags) {
        Ok(()) => Ok(false),
        Err(Errno::ACCESS | Errno::ROFS) => Ok(true),
        Err(other) => Err(other.into()),
    }
}

/// Elsewhere the read-only attribute of the file decides.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn read_only(_: &Path, entry: &std::fs::Metadata) -> io::Result<bool> {
    Ok(entry.permissions().readonly())
}

fn destination(path: &Path, overwrite: bool) -> io::Result<Destination> {
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a backup filename",
        ));
    }
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Destination::New),
        Err(e) => Err(e),
        Ok(meta) if !meta.is_file() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup destination must be a regular file",
        )),
        Ok(meta) if overwrite => {
            if read_only(path, &meta)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "backup is read-only, choose a new name or make the file writable",
                ));
            }
            Ok(Destination::Replace)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "backup already exists, choose a new name or use --overwrite",
        )),
    }
}

fn write_backup(file: &mut impl Write, data: &[u8]) -> io::Result<()> {
    file.write_all(data)?;
    file.flush()
}

fn stage_and_publish(
    path: &Path,
    mode: Destination,
    fill: impl FnOnce(&mut NamedTempFile) -> io::Result<()>,
) -> io::Result<()> {
    let mut staged = NamedTempFile::new_in(directory_of(path))?;
    fill(&mut staged)?;
    staged.as_file().sync_all()?;

    // Never remove the old file first. If the name was unused during
    // preflight, a concurrent creator wins even with --overwrite.
    let result = match mode {
        Destination::Replace if matches!(destination(path, true)?, Destination::Replace) => {
            staged.persist(path)
        }
        _ => staged.persist_noclobber(path),
    };
    result.map(|_| ()).map_err(|e| e.error)
}

#[cfg(test)]
mod tests;
