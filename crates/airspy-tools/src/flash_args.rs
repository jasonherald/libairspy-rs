//! The `airspy_spiflash` clap command, split from `flash_cli` so
//! that module keeps its tests at the file bottom.
//!
//! NOTE: Codacy's Lizard mis-lexes Rust char literals (`.short('a')`
//! reads as a lifetime plus a dangling quote), swallowing every
//! following function into one measurement — this file holds only
//! the builders so the confusion has nothing meaningful to swallow.
//! The real fix belongs upstream in Lizard.

// A zero selector is a wildcard for ordinary opens. Flash operations
// require an exact serial whenever a selector is provided.
fn parse_flash_serial(input: &str) -> Result<u64, &'static str> {
    crate::parse_u64(input)
        .ok()
        .filter(|&n| n != 0)
        .ok_or("expected a nonzero 64-bit serial (use 0x for hexadecimal)")
}

/// Shared selector for the firmware and calibration tools.
pub(crate) fn flash_serial_arg() -> clap::Arg {
    crate::serial_arg()
        .long("serial")
        .value_parser(parse_flash_serial)
        .help("Nonzero board serial (0x for hex). Required for writes with multiple radios")
}

pub(crate) const WRITE_NOTICE: &str = "Once erase starts, Ctrl+C will not cancel programming or verification. \
     Keep power and USB connected and wait for exit status zero.";

/// The `airspy_spiflash` clap command — C's `getopt_long(argc, argv,
/// "a:l:r:w:s:", long_options, ...)`. The C table's `--reset` entry
/// is omitted: it has no `case 't'` and no optstring letter, so it
/// only ever reached C's `opt error` path. `--force` is the
/// write-confirmation deviation (a `-w` erases and rewrites the
/// firmware flash).
pub fn flash_command() -> clap::Command {
    clap::Command::new("airspy_spiflash")
        .about("Read Airspy SPI flash or replace the firmware in the first 64 KiB")
        .after_help(WRITE_NOTICE)
        .disable_help_flag(true)
        .group(
            clap::ArgGroup::new("operation")
                .args(["read", "write"])
                .required(true),
        )
        .args(range_args())
        .args(control_args())
}

/// The `-a`/`-l`/`-r`/`-w` transfer arguments from the C option table.
/// (Vec rather than an array: the `[T; N]` semicolon in a return
/// type confuses Lizard's function-boundary parsing.)
fn range_args() -> Vec<clap::Arg> {
    vec![
        clap::Arg::new("address")
            .short('a')
            .long("address")
            .value_name("n")
            .value_parser(crate::parse_u32)
            .help("Starting address (default 0, only 0 allowed for writes)"),
        clap::Arg::new("length")
            .short('l')
            .long("length")
            .value_name("n")
            .value_parser(crate::parse_u32)
            .conflicts_with("write")
            .help("Number of bytes to read (read only)"),
        clap::Arg::new("read")
            .short('r')
            .long("read")
            .value_name("filename")
            .help("Save flash to a new backup file (use --overwrite to replace an existing file)"),
        clap::Arg::new("write")
            .short('w')
            .long("write")
            .value_name("filename")
            .requires("force")
            .help("Write and verify a complete raw Airspy firmware image (up to 64 KiB, requires --force)"),
    ]
}

/// `-s`, `--help` and separate confirmation for file and flash replacement.
fn control_args() -> Vec<clap::Arg> {
    vec![
        flash_serial_arg(),
        clap::Arg::new("overwrite")
            .long("overwrite")
            .conflicts_with("write")
            .action(clap::ArgAction::SetTrue)
            .help("Allow -r to replace a regular file that you may write, after the complete backup has been saved"),
        clap::Arg::new("help")
            .long("help")
            .action(clap::ArgAction::Help)
            .help("Print help"),
        clap::Arg::new("force")
            .long("force")
            .conflicts_with("read")
            .action(clap::ArgAction::SetTrue)
            .help("Confirm erasing the entire first 64 KiB, including any bytes after the image"),
    ]
}
