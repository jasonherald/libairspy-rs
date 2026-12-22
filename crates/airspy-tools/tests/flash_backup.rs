//! Exercise the real CLI without reaching USB discovery. Both a zero
//! length and an existing file without --overwrite block the read.

use std::fs;
use std::path::Path;
use std::process::Command;

const BACKUP: &[u8] = b"previous backup";

fn invalid_read(path: &Path) -> Command {
    fs::write(path, BACKUP).expect("create previous backup");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_airspy_spiflash"));
    cmd.arg("-r").arg(path).args(["-l", "0"]);
    cmd
}

#[test]
fn invalid_backup_range_fails_in_the_read_path() {
    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup.bin");
    let output = invalid_read(&path).output().expect("run airspy_spiflash");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).expect("read error");
    assert!(
        error.contains("Flash backup failed: Requested transfer of zero bytes."),
        "{error}"
    );
    assert_eq!(fs::read(path).expect("read backup"), BACKUP);
}

#[cfg(unix)]
#[test]
fn read_path_exits_by_sigpipe_when_range_diagnostic_hits_a_closed_pipe() {
    use std::os::unix::process::ExitStatusExt;

    let dir = tempfile::tempdir().expect("backup directory");
    let path = dir.path().join("backup.bin");
    let (reader, writer) = std::io::pipe().expect("error pipe");
    drop(reader);
    let status = invalid_read(&path)
        .stderr(writer)
        .status()
        .expect("run airspy_spiflash");
    assert_eq!(status.signal(), Some(libc::SIGPIPE));
    assert_eq!(fs::read(path).expect("read backup"), BACKUP);
}
