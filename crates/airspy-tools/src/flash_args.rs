//! The `airspy_spiflash` clap command, split from `flash_cli` so
//! that module keeps its tests at the file bottom.
//!
//! NOTE: Codacy's Lizard mis-lexes Rust char literals (`.short('a')`
//! reads as a lifetime plus a dangling quote), swallowing every
//! following function into one measurement — this file holds only
//! the builders so the confusion has nothing meaningful to swallow.
//! The real fix belongs upstream in Lizard.

/// `parse_u32` for flash addresses and lengths: [`crate::parse_u64`]
/// semantics with a checked narrowing. Deviation: C's `strtoul`
/// truncates on LP64, so `-a 0x100000000` became address 0 — with a
/// forced write, an erase and a firmware write at the wrong address;
/// out-of-range values reject here.
fn parse_flash_u32(s: &str) -> Result<u32, crate::ParseU64Error> {
    u32::try_from(crate::parse_u64(s)?).map_err(|_| crate::ParseU64Error)
}

// A selector must identify the exact board. C-style saturation and
// unsigned wraparound can silently turn bad input into another serial.
fn parse_flash_serial(input: &str) -> Result<u64, &'static str> {
    let (digits, radix) = match input.get(..2) {
        Some("0x" | "0X") => (&input[2..], 16),
        Some("0b" | "0B") => (&input[2..], 2),
        _ => (input, 10),
    };
    if digits.starts_with('+') {
        return Err("expected an unsigned board serial");
    }
    u64::from_str_radix(digits, radix)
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
            .value_parser(parse_flash_u32)
            .help("Starting address (default 0, only 0 allowed for writes)"),
        clap::Arg::new("length")
            .short('l')
            .long("length")
            .value_name("n")
            .value_parser(parse_flash_u32)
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
            .help("Allow -r to replace a regular file after the complete backup has been saved"),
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
