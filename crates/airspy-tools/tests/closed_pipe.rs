//! Exercise SIGPIPE in a child so the test runner never changes its own
//! signal disposition. Only the test executable accepts a fake device.
#![cfg(target_os = "linux")]

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, ExitCode};

    use airspy_tools::gpio_cli::{GpioAction, GpioMode, GpioOp, dump_directions, replay_ops};
    use airspy_tools::output;
    use airspy_tools::reg_cli::{R820T_SPEC, RegAction, reg_command, run_reg_command};
    use libairspy_rs::Error;

    const CASE: &str = "AIRSPY_TEST_READ_PIPE";

    struct Radio;

    impl Drop for Radio {
        fn drop(&mut self) {
            eprintln!("released");
        }
    }

    fn gpio(pipe: &mut impl Write, fail_read: bool) -> io::Result<ExitCode> {
        use GpioOp::{Pin, Port, Read, Write};

        let ops = [Read, Port("0".into()), Pin("1".into()), Write("1".into())];
        replay_ops(
            &ops,
            GpioMode::Directions { force: true },
            |_| Ok(Some(Radio)),
            |_, action, pipe| match action {
                GpioAction::Read(scope) => dump_directions(
                    scope,
                    |_, _| {
                        eprintln!("read");
                        if fail_read { Err(Error::Busy) } else { Ok(1) }
                    },
                    |line| writeln!(pipe, "{line}"),
                ),
                GpioAction::Write(..) => {
                    eprintln!("write");
                    Ok(())
                }
            },
            pipe,
        )?
        .finish(usage)
    }

    fn registers(pipe: &mut impl Write) -> io::Result<ExitCode> {
        let args = reg_command("t", "test", "config", false)
            .try_get_matches_from(["t", "-r", "-n", "5", "-w", "1"])
            .expect("parse register command");
        run_reg_command(
            R820T_SPEC,
            &args,
            |_| Ok(Some(Radio)),
            |_, action, pipe| match action {
                RegAction::Read(register) => {
                    eprintln!("read");
                    writeln!(pipe, "{register}")?;
                    Ok(())
                }
                RegAction::Write(..) => {
                    eprintln!("write");
                    Ok(())
                }
                RegAction::Config => unreachable!(),
            },
            pipe,
        )?
        .finish(usage)
    }

    fn usage() -> io::Result<()> {
        writeln!(io::stderr(), "usage")
    }

    #[test]
    fn closed_pipe_stops_dump_and_releases_before_sigpipe() -> ExitCode {
        if let Ok(case) = std::env::var(CASE) {
            let (reader, mut pipe) = io::pipe().expect("output pipe");
            drop(reader);
            let result = match case.as_str() {
                "register" => registers(&mut pipe),
                _ => gpio(&mut pipe, case == "diagnostic"),
            };
            return output::finish(result);
        }

        for case in ["gpio", "diagnostic", "register"] {
            let child = Command::new("/proc/self/exe")
                .args([
                    "--exact",
                    "tests::closed_pipe_stops_dump_and_releases_before_sigpipe",
                    "--nocapture",
                ])
                .env(CASE, case)
                .output()
                .expect("start isolated test");
            let events = String::from_utf8(child.stderr).expect("read events");
            assert_eq!(
                child.status.signal(),
                Some(libc::SIGPIPE),
                "{case}: {events}"
            );
            // No second read, queued write, usage or extra USB diagnostic.
            assert_eq!(events, "read\nreleased\n", "{case}");
        }
        ExitCode::SUCCESS
    }
}
