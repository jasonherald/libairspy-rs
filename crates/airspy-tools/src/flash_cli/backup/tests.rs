use std::fs;

use super::*;
use crate::flash_args::flash_command;
use crate::flash_cli::fake::{FakeFlash, FakeHandle, Fault, IMAGE_LEN, IMAGE_TRANSFERS, PAGE};

const ORIGINAL: &[u8] = b"previous verified backup";
const NEW_DATA: &[u8] = b"complete replacement";
// MAX_LENGTH in airspy_spiflash.c, 8 Mbit SPI flash.
const FLASH_BYTES: u32 = 0x10_0000;
const LAST_BYTE: u32 = FLASH_BYTES - 1;

fn args(path: &Path, address: u32, length: usize, overwrite: bool) -> clap::ArgMatches {
    let mut command = vec![
        "t".to_owned(),
        "-r".to_owned(),
        path.to_str().expect("fixture path").to_owned(),
        "-a".to_owned(),
        address.to_string(),
        "-l".to_owned(),
        length.to_string(),
    ];
    if overwrite {
        command.push("--overwrite".to_owned());
    }
    flash_command()
        .try_get_matches_from(command)
        .expect("parse read")
}

/// The write bits of a Unix mode, for the owner, the group and others.
/// These belong to the fixtures. No C source defines them.
#[cfg(unix)]
const ANY_WRITE: u32 = 0o222;
/// The owner's write bit. `set_readonly(false)` would set all three.
#[cfg(unix)]
const OWNER_WRITE: u32 = 0o200;

/// Take away or give back the user's own right to write `path`.
fn set_read_only(path: &Path, read_only: bool) {
    let mut permissions = fs::metadata(path).expect("fixture").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode();
        permissions.set_mode(if read_only {
            mode & !ANY_WRITE
        } else {
            mode | OWNER_WRITE
        });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(read_only);
    fs::set_permissions(path, permissions).expect("change permissions");
}

/// Root writes any file and adds to any directory, whatever the mode.
fn permissions_bind_this_user() -> bool {
    #[cfg(unix)]
    return !rustix::process::geteuid().is_root();
    #[cfg(not(unix))]
    true
}

fn check_only_file(path: &Path, bytes: &[u8]) {
    let directory = path.parent().expect("fixture parent");
    assert_eq!(fs::read_dir(directory).expect("list backups").count(), 1);
    assert_eq!(fs::read(path).expect("read backup"), bytes);
}

#[test]
fn overwrite_and_firmware_confirmation_are_separate() {
    for options in [
        vec!["t", "-r", "backup", "-l", "1", "--force"],
        vec!["t", "-w", "fw", "--force", "--overwrite"],
        vec!["t", "-w", "fw", "--overwrite"],
    ] {
        assert!(
            flash_command().try_get_matches_from(&options).is_err(),
            "accepted {options:?}"
        );
    }
}

#[test]
fn invalid_ranges_and_existing_files_stop_before_open() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let mut opened = false;
    for (input, reason) in [
        (args(&path, 0, 0, true), "zero bytes"),
        (args(&path, LAST_BYTE, 2, true), "exceeds size"),
        (args(&path, 0, 1, false), "--overwrite"),
        (args(Path::new("."), 0, 1, true), "filename"),
        (args(dir.path(), 0, 1, true), "regular file"),
    ] {
        let error = read_from_args::<FakeHandle<'_>>(
            &input,
            || {
                opened = true;
                Err(io::Error::other(libairspy_rs::SelectionError::NoMatch))
            },
            &mut Vec::new(),
        )
        .expect_err("unsafe request");
        assert!(error.to_string().contains(reason), "{error}");
    }
    assert!(!opened);
    check_only_file(&path, ORIGINAL);
}

#[test]
fn losing_progress_after_one_page_aborts_before_publishing() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let input = args(&path, 0, IMAGE_LEN, true);
    let (reader, mut writer) = crate::test_io::pipe();
    let mut reader = Some(reader);
    let mut flash = FakeFlash::new();
    // The fake reports the first read through this hook. Close the pipe
    // after the first progress line and before the second one.
    flash.on_step = Box::new(move |_| drop(reader.take()));
    let error =
        read_from_args(&input, || Ok(flash.open()), &mut writer).expect_err("closed progress pipe");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(flash.reads, &IMAGE_TRANSFERS[..1]);
    assert_eq!(flash.releases, 1);
    check_only_file(&path, ORIGINAL);
}

#[test]
fn selection_and_progress_errors_leave_the_existing_backup_alone() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let input = args(&path, 0, IMAGE_LEN, true);
    let error = read_from_args::<FakeHandle<'_>>(
        &input,
        || Err(io::Error::other(libairspy_rs::SelectionError::NoMatch)),
        &mut io::sink(),
    )
    .expect_err("device unavailable");
    assert!(error.to_string().contains("cannot open Airspy"), "{error}");
    let mut flash = FakeFlash::new();
    let mut full = io::Cursor::new([0_u8; 0]);
    let error =
        read_from_args(&input, || Ok(flash.open()), &mut full).expect_err("progress unavailable");
    assert!(error.to_string().contains("progress"), "{error}");
    assert_eq!(flash.releases, 1);
    assert_eq!(flash.reads, []);
    let mut buffered = io::BufWriter::new(full);
    let error = read_from_args(&input, || Ok(flash.open()), &mut buffered)
        .expect_err("flush fails after the final read");
    assert!(error.to_string().contains("flush read progress"), "{error}");
    assert_eq!(flash.releases, 2);
    assert_eq!(flash.off_attempts, 0);
    assert_eq!(flash.reads, IMAGE_TRANSFERS);
    check_only_file(&path, ORIGINAL);
}

#[test]
fn first_and_last_read_failures_leave_old_and_new_paths_untouched() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    let unused = dir.path().join("new");
    fs::write(&path, ORIGINAL).expect("previous backup");
    for (fault, failed_at, calls) in [
        (Fault::Disconnect(0), 0, 1),
        (Fault::Disconnect(2 * PAGE), 2 * PAGE, 3),
        (Fault::ShortRead(2 * PAGE), 2 * PAGE, 3),
    ] {
        for dest in [&path, &unused] {
            let mut flash = FakeFlash::new();
            flash.fault = Some(fault);
            let input = args(dest, 0, IMAGE_LEN, true);
            let error = read_from_args(&input, || Ok(flash.open()), &mut Vec::new())
                .expect_err("failed USB read");
            assert!(
                error.to_string().contains(&format!("0x{failed_at:06X}")),
                "{error}"
            );
            assert_eq!(flash.reads, IMAGE_TRANSFERS[..calls]);
            assert_eq!(flash.releases, 1);
            assert_eq!(flash.erases, 0);
            assert_eq!(flash.writes, []);
            check_only_file(&path, ORIGINAL);
        }
    }
}

#[test]
fn full_backup_reads_every_page_before_creating_a_file() {
    const SIZE: usize = FLASH_BYTES as usize;
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("full.bin");
    let mut flash = FakeFlash::new();
    flash.memory.resize(SIZE, 0);
    for (index, page) in flash.memory.chunks_mut(PAGE as usize).enumerate() {
        page[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
    }
    let directory = dir.path().to_owned();
    flash.on_step = Box::new(move |_| {
        assert_eq!(
            fs::read_dir(&directory).expect("no staged files").count(),
            0
        );
    });
    read_from_args(
        &args(&path, 0, SIZE, false),
        || Ok(flash.open()),
        &mut io::sink(),
    )
    .expect("full backup");
    assert_eq!(flash.releases, 1);
    assert_eq!(flash.off_attempts, 0);
    assert_eq!(flash.reads.len(), SIZE / PAGE as usize);
    assert_eq!(
        flash.reads.last(),
        Some(&(FLASH_BYTES - PAGE, PAGE as usize))
    );
    check_only_file(&path, &flash.memory);
}

#[test]
fn nonzero_range_saves_exact_bytes_through_the_partial_final_page() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("range.bin");
    let mut flash = FakeFlash::new();
    let address = PAGE - 1;
    let start = address as usize;
    let mut expected = crate::flash_cli::fake::image(IMAGE_LEN);
    expected[IMAGE_LEN - 1] = 0x42;
    flash.memory[start..start + IMAGE_LEN].copy_from_slice(&expected);
    read_from_args(
        &args(&path, address, IMAGE_LEN, false),
        || Ok(flash.open()),
        &mut io::sink(),
    )
    .expect("save range");
    assert_eq!(
        flash.reads,
        IMAGE_TRANSFERS.map(|(offset, len)| (address + offset, len))
    );
    check_only_file(&path, &expected);
}

#[test]
fn explicit_replacement_saves_only_the_requested_range_including_the_last_byte() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let mut flash = FakeFlash::new();
    flash.memory.resize(FLASH_BYTES as usize, 0);
    flash.memory[LAST_BYTE as usize] = 42;
    let mut progress = Vec::new();
    read_from_args(
        &args(&path, LAST_BYTE, 1, true),
        || Ok(flash.open()),
        &mut progress,
    )
    .expect("explicit replacement");
    assert_eq!(progress, b"Reading 1 bytes from 0x0fffff.\n");
    assert_eq!(flash.reads, [(LAST_BYTE, 1)]);
    check_only_file(&path, &[42]);
}

#[test]
fn concurrent_creator_wins_even_if_overwrite_was_requested_for_an_unused_name() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    let other = path.clone();
    let mut flash = FakeFlash::new();
    flash.on_step = Box::new(move |_| fs::write(&other, ORIGINAL).expect("concurrent save"));
    let result = read_from_args(
        &args(&path, 0, IMAGE_LEN, true),
        || Ok(flash.open()),
        &mut Vec::new(),
    );
    assert!(result.is_err());
    assert_eq!(flash.reads, IMAGE_TRANSFERS);
    check_only_file(&path, ORIGINAL);
}

#[test]
fn a_missing_directory_stops_the_backup_before_any_flash_read() {
    let dir = tempfile::tempdir().expect("backup directory");
    let missing = dir.path().join("missing");
    let path = missing.join("backup");
    let mut flash = FakeFlash::new();
    for overwrite in [false, true] {
        let result = read_from_args(
            &args(&path, 0, 1, overwrite),
            || Ok(flash.open()),
            &mut Vec::new(),
        );
        let error = result.expect_err("nowhere to stage the backup").to_string();
        let expected = format!(
            "cannot use {}: cannot create a file in {}: ",
            path.display(),
            missing.display()
        );
        assert!(error.starts_with(&expected), "{error}");
    }
    assert_eq!(flash.releases, 0, "opened the radio");
    assert_eq!(flash.reads, []);
    assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 0);
}

// Windows lets a user add a file to a directory marked read-only.
#[cfg(unix)]
#[test]
fn a_directory_that_takes_no_file_stops_the_backup_before_any_flash_read() {
    if !permissions_bind_this_user() {
        return;
    }
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    let unused = dir.path().join("new");
    fs::write(&path, ORIGINAL).expect("previous backup");
    set_read_only(dir.path(), true);
    let mut flash = FakeFlash::new();
    let errors = [(&unused, false), (&path, true)].map(|(destination, overwrite)| {
        read_from_args(
            &args(destination, 0, 1, overwrite),
            || Ok(flash.open()),
            &mut Vec::new(),
        )
        .expect_err("nowhere to stage the backup")
        .to_string()
    });
    // The fixture cannot be removed from a directory left like this.
    set_read_only(dir.path(), false);
    for error in errors {
        assert!(error.contains(": cannot create a file in "), "{error}");
    }
    assert_eq!(flash.releases, 0, "opened the radio");
    assert_eq!(flash.reads, []);
    check_only_file(&path, ORIGINAL);
}

#[test]
fn overwrite_refuses_a_read_only_backup_before_any_flash_read() {
    if !permissions_bind_this_user() {
        return;
    }
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    set_read_only(&path, true);
    let mut flash = FakeFlash::new();
    let result = read_from_args(
        &args(&path, 0, 1, true),
        || Ok(flash.open()),
        &mut Vec::new(),
    );
    let protected = fs::metadata(&path).expect("backup").permissions();
    set_read_only(&path, false);
    assert_eq!(
        result.expect_err("protected backup").to_string(),
        format!(
            "cannot use {}: backup is read-only, choose a new name or make the file writable",
            path.display()
        )
    );
    assert!(protected.readonly(), "the refusal changed the permissions");
    assert_eq!(flash.releases, 0, "opened the radio");
    assert_eq!(flash.reads, []);
    check_only_file(&path, ORIGINAL);

    // Writable again, the same request replaces it.
    read_from_args(
        &args(&path, 0, 1, true),
        || Ok(flash.open()),
        &mut Vec::new(),
    )
    .expect("replacement");
    check_only_file(&path, &[0x55]);
}

#[test]
fn a_backup_that_turns_read_only_during_the_read_is_kept() {
    if !permissions_bind_this_user() {
        return;
    }
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let protect = path.clone();
    let mut flash = FakeFlash::new();
    flash.on_step = Box::new(move |_| set_read_only(&protect, true));
    let result = read_from_args(
        &args(&path, 0, IMAGE_LEN, true),
        || Ok(flash.open()),
        &mut Vec::new(),
    );
    set_read_only(&path, false);
    assert_eq!(
        result.expect_err("protected meanwhile").to_string(),
        format!(
            "cannot save {}: backup is read-only, choose a new name or make the file writable",
            path.display()
        )
    );
    assert_eq!(flash.reads, IMAGE_TRANSFERS);
    check_only_file(&path, ORIGINAL);
}

struct FailedSave<'a> {
    file: &'a mut NamedTempFile,
    remaining: usize,
}

impl Write for FailedSave<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::other("partial write"));
        }
        let n = self.file.write(&bytes[..bytes.len().min(self.remaining)])?;
        self.remaining -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("failed flush"))
    }
}

#[test]
fn partial_writes_and_failed_flushes_remove_staging_and_preserve_backup() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    for (remaining, reason) in [(3, "partial write"), (NEW_DATA.len(), "failed flush")] {
        let error = stage_and_publish(&path, Destination::Replace, |file| {
            assert_eq!(file.path().parent(), path.parent());
            let result = write_backup(&mut FailedSave { file, remaining }, NEW_DATA);
            assert_eq!(
                fs::read(file.path()).expect("staged bytes"),
                &NEW_DATA[..remaining]
            );
            assert_eq!(fs::read(&path).expect("old backup"), ORIGINAL);
            result
        })
        .expect_err("failed save");
        assert_eq!(error.to_string(), reason);
        check_only_file(&path, ORIGINAL);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_sync_drops_the_staged_file_before_replacement() {
    use std::os::fd::OwnedFd;

    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let (_reader, pipe) = io::pipe().expect("pipe");
    let error = stage_and_publish(&path, Destination::Replace, |file| {
        write_backup(file, NEW_DATA)?;
        // Force the actual sync_all call to fail. Linux cannot fsync a pipe.
        *file.as_file_mut() = fs::File::from(OwnedFd::from(pipe));
        Ok(())
    })
    .expect_err("failed sync");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    check_only_file(&path, ORIGINAL);
}

#[cfg(unix)]
#[test]
fn rename_failure_does_not_remove_old_backup() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let error = stage_and_publish(&path, Destination::Replace, |file| {
        write_backup(file, NEW_DATA)?;
        // Unix keeps the descriptor valid for sync_all after unlink.
        fs::remove_file(file.path())
    })
    .expect_err("staging name vanished before rename");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    check_only_file(&path, ORIGINAL);
}

#[cfg(unix)]
#[test]
fn replacement_refuses_links_including_dangling_or_late_links() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup");
    let target = dir.path().join("target");
    fs::write(&path, ORIGINAL).expect("previous backup");
    let result = stage_and_publish(&path, Destination::Replace, |file| {
        write_backup(file, NEW_DATA)?;
        fs::rename(&path, &target)?;
        std::os::unix::fs::symlink(&target, &path)
    });
    assert!(result.is_err());
    assert!(path.is_symlink());
    assert_eq!(fs::read(&target).expect("link target"), ORIGINAL);
    assert!(destination(&path, true).is_err());
    fs::remove_file(&target).expect("make link dangling");
    assert!(destination(&path, true).is_err());
    assert!(path.is_symlink());
}
