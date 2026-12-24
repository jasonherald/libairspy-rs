//! Fallible output for inventory, GPIO, register and flash read commands.
//! Keep Rust's ignored SIGPIPE while a device may still need cleanup.

use std::io::{self, Write};
use std::process::ExitCode;

use libairspy_rs::Error;

/// Distinguish a failed device request from a failed output stream.
/// Only device failures should produce the tool's USB diagnostics.
#[derive(Debug)]
pub enum OperationError {
    /// A device operation failed.
    Device(Error),
    /// Progress, data or diagnostics could not be written.
    Output(io::Error),
}

impl From<Error> for OperationError {
    fn from(error: Error) -> Self {
        Self::Device(error)
    }
}

impl From<io::Error> for OperationError {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

/// Report a USB failure on the original tool's diagnostic stream.
pub fn device_error(mut out: impl Write, context: &str, error: &Error) -> io::Result<()> {
    if matches!(error, Error::AmbiguousSerial { .. } | Error::Usb(_)) {
        // Keep the reason for a rejected serial or a failed USB operation.
        return writeln!(out, "{context} failed: {error}");
    }
    writeln!(out, "{context} failed: {} ({})", error.name(), error.code())
}

/// Keep the device error unless writing its diagnostic also failed.
pub fn device_result<T>(
    out: impl Write,
    context: &str,
    result: libairspy_rs::Result<T>,
) -> Result<T, OperationError> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            device_error(out, context, &error)?;
            Err(error.into())
        }
    }
}

/// Finish a command **after** its device handles have dropped. A broken
/// Unix pipe terminates the command by SIGPIPE, just as in the C tools.
/// Firmware and calibration writers and RX use their own exit policies.
pub fn finish(result: io::Result<ExitCode>) -> ExitCode {
    match result {
        Ok(status) => status,
        #[cfg(unix)]
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => broken_pipe(),
        Err(error) => {
            let _ = writeln!(io::stderr(), "Output failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
fn broken_pipe() -> ExitCode {
    use rustix::process::{Signal, getpid, kill_process};

    // Shells report a fatal signal as this offset plus the signal number.
    const SHELL_SIGNAL_OFFSET: libc::c_int = 128;

    // SAFETY: Install only the system default, never a Rust handler.
    // This changes the process-wide disposition at terminal exit, after
    // cleanup. No device access or further output follows this point.
    #[allow(unsafe_code)]
    let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    if previous != libc::SIG_ERR {
        let _ = kill_process(getpid(), Signal::PIPE);
    }
    // A blocked signal may not be delivered. Preserve the shell status.
    ExitCode::from(u8::try_from(SHELL_SIGNAL_OFFSET + libc::SIGPIPE).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn usb_diagnostic_includes_the_underlying_cause() {
        use nusb::MaybeFuture as _;

        // nusb has no public error constructor. A write-only pipe cannot
        // supply descriptors, so this fails without accessing a USB device.
        let (reader, writer) = crate::test_io::pipe();
        drop(reader);
        let cause = nusb::Device::from_fd(writer.into())
            .wait()
            .expect_err("a pipe cannot be a USB device");
        let expected = format!("airspy_open() failed: AIRSPY_ERROR_LIBUSB (-1000): {cause}\n");
        let mut out = Vec::new();
        device_error(&mut out, "airspy_open()", &Error::Usb(cause)).expect("write diagnostic");
        assert_eq!(out, expected.as_bytes());
    }

    #[test]
    fn only_a_failed_diagnostic_replaces_the_device_error() {
        let mut out = Vec::new();
        assert_eq!(device_result(&mut out, "read()", Ok(42)).expect("read"), 42);
        assert_eq!(out, []);
        let read = || Err::<(), _>(Error::NotFound);
        assert!(matches!(
            device_result(&mut out, "read()", read()),
            Err(OperationError::Device(Error::NotFound))
        ));
        assert_eq!(out, b"read() failed: AIRSPY_ERROR_NOT_FOUND (-5)\n");
        let (reader, writer) = crate::test_io::pipe();
        drop(reader);
        assert!(
            matches!(device_result(writer, "read()", read()), Err(OperationError::Output(err)) if err.kind() == io::ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn ordinary_output_failure_returns_failure() {
        assert_eq!(
            finish(Err(io::ErrorKind::WriteZero.into())),
            ExitCode::FAILURE
        );
    }
}
