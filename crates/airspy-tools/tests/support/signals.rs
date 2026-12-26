//! Signal dispositions for the Linux subprocess tests of the library and
//! of `airspy_rx`. The test runner's own dispositions never change.

use std::process::Command;

/// Start this test executable again. `ignored` names signals that the new
/// process inherits as ignored, the way `nohup` or a shell's `trap ''`
/// leaves them.
pub(super) fn rerun(ignored: &str) -> Command {
    if ignored.is_empty() {
        // Use the kernel's reference to this running image, independent of
        // argv, PATH or replacement of the original executable on disk.
        return Command::new("/proc/self/exe");
    }
    // A signal that a shell ignores stays ignored in the program it execs.
    // The unquoted `$1` splits into one condition per signal.
    let mut shell = Command::new("sh");
    shell.args(["-c", "trap '' $1 && shift && exec \"$@\"", "sh", ignored]);
    shell.arg(format!("/proc/{}/exe", std::process::id()));
    shell
}

/// One of the kernel's signal sets for this process, `SigIgn` or `SigCgt`.
pub(super) fn signal_set(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("process status");
    let set = status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .expect("signal set");
    u64::from_str_radix(set.trim(), 16).expect("hexadecimal signal set")
}

/// The bits that stand for `signals` in a kernel signal set.
pub(super) fn signal_bits(signals: &[libc::c_int]) -> u64 {
    signals.iter().map(|signal| 1 << (signal - 1)).sum()
}
