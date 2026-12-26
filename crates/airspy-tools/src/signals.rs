//! Signal handling shared by the capture tool and the flash writers.
//!
//! A new process inherits the disposition of every signal. One that its
//! parent ignored stays ignored, which is how `nohup` and a shell's
//! `trap ''` work. The flash writers keep every inherited ignore. The
//! capture tool keeps the one that `nohup` sets.

use std::io;

/// The signals that a terminal, a session or `kill` uses to interrupt a
/// command: Ctrl-C, `kill`, a hangup, Ctrl-\ and Ctrl-Z.
#[cfg(unix)]
const INTERRUPTIONS: [(libc::c_int, &str); 5] = [
    (libc::SIGINT, "SIGINT"),
    (libc::SIGTERM, "SIGTERM"),
    (libc::SIGHUP, "SIGHUP"),
    (libc::SIGQUIT, "SIGQUIT"),
    (libc::SIGTSTP, "SIGTSTP"),
];

/// Call `on_stop` each time a signal asks the command to stop.
///
/// SIGINT and SIGTERM always do, as in the C tool. That holds even where
/// they were inherited as ignored. A script's shell ignores SIGINT for
/// each background job, and Ctrl-C must still end a capture that the
/// script started. SIGHUP also asks, unless it was inherited as ignored.
/// That is how `nohup` tells a command to outlive its terminal. The C
/// tool installs no SIGHUP handler, so a hangup kills it.
///
/// `on_stop` runs on a helper thread and never inside a signal handler.
/// Windows has no dispositions to inherit. There, `on_stop` runs for
/// every console control event.
pub fn on_stop_request(on_stop: impl Fn() + Send + 'static) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut stops = vec![libc::SIGINT, libc::SIGTERM];
        if disposition(libc::SIGHUP)? != Disposition::Ignored {
            stops.push(libc::SIGHUP);
        }
        let mut signals = signal_hook::iterator::Signals::new(stops)?;
        // If the thread cannot start, these signals stay caught and do
        // nothing. The caller reports the error and exits.
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || signals.forever().for_each(|_| on_stop()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        ctrlc::set_handler(on_stop).map_err(io::Error::other)
    }
}

/// Ignore Ctrl-C, `kill`, a hangup, Ctrl-\ and Ctrl-Z from now until the
/// process exits. The kernel then discards these signals, so they cannot
/// interrupt a system call either.
///
/// A signal that was inherited as ignored already has this protection. A
/// handler is not ours to replace: finding one is an error, and then no
/// disposition changes.
///
/// Windows has a console handler instead, which absorbs every console
/// control event.
pub(crate) fn ignore_interruptions() -> Result<(), String> {
    #[cfg(unix)]
    {
        ignore_each(&INTERRUPTIONS)
    }
    #[cfg(not(unix))]
    {
        // The console handler is process-wide and can be set only once.
        static INSTALLED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        INSTALLED
            .get_or_init(|| ctrlc::try_set_handler(|| {}).map_err(|e| e.to_string()))
            .clone()
    }
}

/// Check every signal before changing any, so that a refusal changes
/// nothing.
#[cfg(unix)]
fn ignore_each(signals: &[(libc::c_int, &str)]) -> Result<(), String> {
    let mut unprotected = Vec::new();
    for &(signal, name) in signals {
        match disposition(signal).map_err(|e| format!("cannot query {name}: {e}"))? {
            Disposition::Ignored => {}
            Disposition::Default => unprotected.push((signal, name)),
            Disposition::Handled => return Err(format!("{name} already has a handler")),
        }
    }
    for (signal, name) in unprotected {
        ignore(signal).map_err(|e| format!("cannot ignore {name}: {e}"))?;
    }
    Ok(())
}

/// What the process does when a signal arrives.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disposition {
    Default,
    Ignored,
    Handled,
}

#[cfg(unix)]
fn disposition(signal: libc::c_int) -> io::Result<Disposition> {
    // SAFETY: A null `act` makes `sigaction` a query that changes nothing.
    // `current` is valid for the write of the present action. All-zero
    // bytes are a valid `sigaction`, so the bytes that a C library leaves
    // unwritten, such as the tail of musl's signal mask, are initialized.
    #[allow(unsafe_code)]
    let action = unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signal, std::ptr::null(), &raw mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        current.sa_sigaction
    };
    Ok(match action {
        libc::SIG_DFL => Disposition::Default,
        libc::SIG_IGN => Disposition::Ignored,
        _ => Disposition::Handled,
    })
}

#[cfg(unix)]
fn ignore(signal: libc::c_int) -> io::Result<()> {
    // SAFETY: Install only the system's ignore action, never a Rust
    // handler. The disposition is process-wide. The caller has checked
    // that no handler is being replaced.
    #[allow(unsafe_code)]
    let previous = unsafe { libc::signal(signal, libc::SIG_IGN) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Neither call can change a disposition, so both run in the test
    // runner itself. The subprocess tests of the flash writers and of
    // `airspy_rx` cover every path that does.

    #[test]
    fn a_number_that_names_no_signal_is_an_error() {
        let error = ignore_each(&[(0, "signal zero")]).expect_err("no such signal");
        assert!(error.starts_with("cannot query signal zero: "), "{error}");
    }

    // Linux answers a query about SIGKILL. macOS refuses even that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_signal_that_cannot_be_ignored_is_an_error() {
        assert_eq!(
            disposition(libc::SIGKILL).expect("query"),
            Disposition::Default
        );
        let error = ignore_each(&[(libc::SIGKILL, "SIGKILL")]).expect_err("always fatal");
        assert!(error.starts_with("cannot ignore SIGKILL: "), "{error}");
    }
}
