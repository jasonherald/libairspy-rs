//! The `airspy_calibrate` clap command, in its own module so
//! Codacy's Lizard (which mis-lexes Rust char literals such as
//! `.short('r')`) has nothing meaningful to swallow after it.

/// The `airspy_calibrate` clap command — C's `getopt(argc, argv,
/// "rw:")`. Adds the same serial selector and confirmation gate
/// as the firmware tool. Parse the correction strictly because
/// C's `atoi` silently turned garbage into 0 before writing to flash.
pub fn calib_command() -> clap::Command {
    clap::Command::new("airspy_calibrate")
        .about("Read or write the Airspy calibration record")
        .after_help(crate::flash_args::WRITE_NOTICE)
        .disable_help_flag(true)
        .group(
            clap::ArgGroup::new("operation")
                .args(["read", "write"])
                .required(true),
        )
        .arg(crate::flash_args::flash_serial_arg())
        .arg(
            clap::Arg::new("help")
                .long("help")
                .action(clap::ArgAction::Help)
                .help("Print help"),
        )
        .arg(
            clap::Arg::new("read")
                .short('r')
                .action(clap::ArgAction::SetTrue)
                .help("Read and display calibration data"),
        )
        .arg(
            clap::Arg::new("write")
                .short('w')
                .requires("force")
                .value_name("calibration in ppb")
                // getopt takes a negative optarg (-w -1500) natively.
                .allow_negative_numbers(true)
                .value_parser(clap::value_parser!(i32))
                .help("Write and verify calibration in ppb (requires --force)"),
        )
        .arg(
            clap::Arg::new("force")
                .long("force")
                .action(clap::ArgAction::SetTrue)
                .help("confirm calibration writes (-w) — they erase the calibration sector"),
        )
}
