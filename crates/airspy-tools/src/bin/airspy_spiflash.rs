//! Read SPI flash or replace the firmware in sector zero.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::flash_args::flash_command;
use airspy_tools::flash_cli::{read_backup, write_firmware};

fn main() -> ExitCode {
    let matches = match flash_command().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => return airspy_tools::refusal::answer(error, &mut flash_command()),
    };
    run(
        &matches,
        read_backup,
        write_firmware,
        &mut std::io::stderr(),
    )
}

fn run(
    matches: &clap::ArgMatches,
    read: impl FnOnce(&clap::ArgMatches) -> io::Result<()>,
    write: impl FnOnce(&clap::ArgMatches) -> Result<(), String>,
    errors: &mut impl Write,
) -> ExitCode {
    if matches.contains_id("read") {
        return airspy_tools::output::finish(match read(matches) {
            Ok(()) => Ok(ExitCode::SUCCESS),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Err(error),
            Err(error) => {
                writeln!(errors, "Flash backup failed: {error}").map(|()| ExitCode::FAILURE)
            }
        });
    }
    match write(matches) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(errors, "Firmware update failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_result_controls_exit_status_without_entering_firmware_writer() {
        let matches = flash_command()
            .try_get_matches_from(["t", "-r", "dump", "-l", "1", "--overwrite"])
            .expect("parse read");
        let mut errors = Vec::new();
        let status = run(
            &matches,
            |args| {
                assert!(args.get_flag("overwrite"));
                Err(io::Error::other("disk full"))
            },
            |_| Ok(()),
            &mut errors,
        );
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(errors, b"Flash backup failed: disk full\n");
        assert_eq!(
            run(
                &matches,
                |_| Ok(()),
                |_| Err("unexpected write".into()),
                &mut errors
            ),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn denied_backup_reports_the_cause_without_trying_firmware() {
        let matches = flash_command()
            .try_get_matches_from(["t", "-s", "42", "-r", "backup", "-l", "1"])
            .expect("parse");
        let mut errors = Vec::new();
        let status = run(
            &matches,
            |args| {
                assert_eq!(args.get_one::<u64>("serial"), Some(&42));
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "access denied",
                ))
            },
            |_| unreachable!("backup attempted firmware write"),
            &mut errors,
        );
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(errors, b"Flash backup failed: access denied\n");
    }

    #[test]
    fn confirmed_write_propagates_the_firmware_result() {
        let matches = flash_command()
            .try_get_matches_from(["t", "-w", "fw.bin", "--force"])
            .expect("parse write");
        assert_eq!(
            run(
                &matches,
                |_| Err(io::Error::other("unexpected read")),
                |_| Ok(()),
                &mut Vec::new()
            ),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &matches,
                |_| Ok(()),
                |_| Err("rejected".into()),
                &mut std::io::Cursor::new([0_u8; 0])
            ),
            ExitCode::FAILURE
        );
    }
}
