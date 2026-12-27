//! The CLI layer of the `airspy_rx` binary, ported from
//! `airspy_rx.c`'s getopt loop, `usage()`, and the post-getopt
//! validation section of `main()` — split from the binary so the
//! whole argument surface is unit-testable.

use clap::Parser;
use jiff::Timestamp;
use libairspy_rs::commands::SampleType;
use libairspy_rs::device::{MAX_SAMPLERATE_INDEX, MIN_SAMPLERATE_BY_VALUE};

use crate::parse_u64;
use crate::rx::{
    BIAST_MAX, DEFAULT_FREQ_HZ, DEFAULT_LNA_GAIN, DEFAULT_MIXER_GAIN, DEFAULT_VGA_IF_GAIN,
    FREQ_HZ_MAX, FREQ_HZ_MIN, FREQ_ONE_MHZ, LINEARITY_GAIN_MAX, LNA_GAIN_MAX, MIXER_GAIN_MAX,
    SENSITIVITY_GAIN_MAX, VGA_GAIN_MAX, bytes_to_xfer, parse_freq_mhz, parse_u32,
};
use crate::wav::WavParams;

/// `AIRSPY_RX_VERSION` in `airspy_rx.c`.
pub const AIRSPY_RX_VERSION: &str = "1.0.5 23 April 2016";

mod diagnostics;
pub use diagnostics::diagnostic;

/// Best-effort RX diagnostics. Only capture and cleanup determine status.
#[macro_export]
macro_rules! rx_diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let mut message = Vec::new();
        let _ = writeln!(&mut message, $($arg)*);
        $crate::rx_cli::diagnostic(message);
    }};
}

// Reject impossible indices before opening the radio. A literal
// rate may match the device table even if it cannot be sent as kHz.
fn parse_sample_rate(input: &str) -> Result<u32, &'static str> {
    let value =
        parse_u32(input).map_err(|_| "expected an unsigned 32-bit index or output rate in Hz")?;
    if value > u32::from(MAX_SAMPLERATE_INDEX) && value < MIN_SAMPLERATE_BY_VALUE {
        return Err("expected a table index (0-63) or output Hz (at least 1000000)");
    }
    Ok(value)
}

fn frequency_help() -> String {
    format!(
        "Set frequency in MHz ({} <= f < {}, default {}). Omit units.\n\
         Use decimal (97.5), scientific (9.75e1) or hexadecimal (0x61.8 or 0xC3p-1).\n\
         Conversion uses double precision and truncates fractional Hz.\n\
         Binary rounding makes 32.000001 MHz tune to 32,000,000 Hz.",
        FREQ_HZ_MIN / FREQ_ONE_MHZ,
        FREQ_HZ_MAX / FREQ_ONE_MHZ,
        DEFAULT_FREQ_HZ / FREQ_ONE_MHZ
    )
}

fn capture_notice() -> String {
    format!(
        "Choose exactly one output with -r FILE, -r - (stdout) or -w (automatic WAV).\n\
         Use one preset (-g or -h) or any combination of manual gains (-l, -m, -v).\n\
         Manual defaults are -l {DEFAULT_LNA_GAIN} -m {DEFAULT_MIXER_GAIN} -v {DEFAULT_VGA_IF_GAIN}. \
         Do not combine a preset with manual gains.\n\n\
         The stop reason is reported on stderr. A clean stop at a limit or by signal returns 0.\n\
         Setup, RX, output or cleanup failures return 1.\n\
         Dropped frames are reported on stderr. Any reported loss sets exit status 1 after capture.\n\
         A sample write taking over one second also sets exit status 1.\n\
         {limits}\n\
         A stalled stderr reader may miss diagnostics.",
        limits = close_limits()
    )
}

/// Which outputs get one second to close, and which may take longer.
/// Only Unix tells a file on stdout from a pipe there.
fn close_limits() -> &'static str {
    if cfg!(unix) {
        "So does closing a pipe, FIFO, terminal or character device that takes as long, by name or as stdout.\n\
         A file or block device, by name or as stdout, and a WAV may take longer to close.\n\
         Once the tool says so, Ctrl-C ends the wait with status 1."
    } else {
        "So does closing a pipe, FIFO, device or stdout that takes as long.\n\
         A named file or WAV may take longer to close. Once the tool says so, Ctrl-C ends the wait\n\
         with status 1."
    }
}

/// The `airspy_rx` command line — one field per C getopt flag (the
/// doc comments double as `--help` text).
#[derive(Parser)]
#[command(
    name = "airspy_rx",
    about = "Receive Airspy samples into a file",
    after_help = capture_notice(),
    disable_help_flag = true
)]
pub struct Args {
    /// Record to a file (truncate once samples arrive) or stdout (-)
    #[arg(short = 'r', value_name = "filename")]
    pub receive_file: Option<String>,

    /// Write an automatically named WAV file with a UTC timestamp and
    /// _IQ.wav or _REAL.wav suffix. With -t 4, center and scale ADC samples
    /// to signed 16-bit PCM. For unsigned words use -t 4 -r FILE without -w
    #[arg(short = 'w')]
    pub receive_wav: bool,

    /// Open device with specified 64bits serial number
    #[arg(short = 's', value_name = "serial_number_64bits", value_parser = parse_u64)]
    pub serial_number: Option<u64>,

    /// Set packing for samples: 1=enabled(12bits packed), 0=disabled
    #[arg(short = 'p', value_name = "packing", value_parser = parse_u32)]
    pub packing: Option<u32>,

    /// Set frequency in MHz
    #[arg(short = 'f', value_name = "frequency_MHz", help = frequency_help())]
    pub freq_mhz: Option<String>,

    /// Set a table index (0-63) or output Hz (at least 1000000) for the selected type
    #[arg(short = 'a', value_name = "sample_rate", value_parser = parse_sample_rate)]
    pub sample_rate: Option<u32>,

    /// Set sample type: 0=`FLOAT32_IQ`, 1=`FLOAT32_REAL`, 2=`INT16_IQ`,
    /// 3=`INT16_REAL`, 4=`U16_REAL`, 5=RAW
    #[arg(short = 't', value_name = "sample_type", value_parser = parse_u32)]
    pub sample_type: Option<u32>,

    /// Bias tee power (1=during capture only, 0=off by default)
    #[arg(short = 'b', value_name = "biast", value_parser = parse_u32)]
    pub biast: Option<u32>,

    /// Set VGA/IF gain, 0-15
    #[arg(short = 'v', value_name = "vga_gain", value_parser = parse_u32)]
    pub vga_gain: Option<u32>,

    /// Set Mixer gain, 0-15
    #[arg(short = 'm', value_name = "mixer_gain", value_parser = parse_u32)]
    pub mixer_gain: Option<u32>,

    /// Set LNA gain, 0-14
    #[arg(short = 'l', value_name = "lna_gain", value_parser = parse_u32)]
    pub lna_gain: Option<u32>,

    /// Set linearity simplified gain, 0-21
    #[arg(short = 'g', value_name = "linearity_gain", value_parser = parse_u32)]
    pub linearity_gain: Option<u32>,

    /// Set sensitivity simplified gain, 0-21 (C's -h; use --help for
    /// this text)
    #[arg(short = 'h', value_name = "sensitivity_gain", value_parser = parse_u32)]
    pub sensitivity_gain: Option<u32>,

    /// Number of samples to transfer (default is unlimited). Use a
    /// multiple of 8 for packed RAW (-t 5 -p 1)
    #[arg(short = 'n', value_name = "num_samples", value_parser = parse_u64)]
    pub num_samples: Option<u64>,

    /// Verbose mode
    #[arg(short = 'd')]
    pub verbose: bool,

    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// The `usage()` text from `airspy_rx.c`, printed after argument
/// errors.
pub fn usage() {
    rx_diagnostic!("airspy_rx v{AIRSPY_RX_VERSION}");
    rx_diagnostic!("Usage:");
    rx_diagnostic!("-r <filename>: Record to a file (truncate once samples arrive) or stdout (-)");
    rx_diagnostic!("-w Write a WAV file with a UTC timestamp and _IQ.wav or _REAL.wav suffix");
    rx_diagnostic!(" IQ recordings keep the SDR# filename format");
    rx_diagnostic!(
        " -w -t 4 writes signed 16-bit PCM. For unsigned words use -t 4 -r <filename> without -w"
    );
    rx_diagnostic!("[-s serial_number_64bits]: Open device with specified 64bits serial number");
    rx_diagnostic!("[-p packing]: Set packing for samples, ");
    rx_diagnostic!(" 1=enabled(12bits packed), 0=disabled(default 16bits not packed)");
    rx_diagnostic!("[-f frequency_MHz]: {}", frequency_help());
    rx_diagnostic!("[-a sample_rate]: Set a table index (0-63) or output Hz (at least 1000000)");
    rx_diagnostic!("[-t sample_type]: Set sample type, ");
    rx_diagnostic!(
        " 0=FLOAT32_IQ, 1=FLOAT32_REAL, 2=INT16_IQ(default), 3=INT16_REAL, 4=U16_REAL, 5=RAW"
    );
    rx_diagnostic!("[-b biast]: Bias tee power, 1=during capture only, 0=off (default)");
    rx_diagnostic!(
        "[-v vga_gain]: Set VGA/IF gain, 0-{VGA_GAIN_MAX} (default {DEFAULT_VGA_IF_GAIN})"
    );
    rx_diagnostic!(
        "[-m mixer_gain]: Set Mixer gain, 0-{MIXER_GAIN_MAX} (default {DEFAULT_MIXER_GAIN})"
    );
    rx_diagnostic!("[-l lna_gain]: Set LNA gain, 0-{LNA_GAIN_MAX} (default {DEFAULT_LNA_GAIN})");
    rx_diagnostic!("[-g linearity_gain]: Set linearity simplified gain, 0-{LINEARITY_GAIN_MAX}");
    rx_diagnostic!(
        "[-h sensitivity_gain]: Set sensitivity simplified gain, 0-{SENSITIVITY_GAIN_MAX}"
    );
    rx_diagnostic!("[-n num_samples]: Number of samples to transfer (default is unlimited)");
    rx_diagnostic!(" Packed RAW (-t 5 -p 1) requires a multiple of 8 samples");
    rx_diagnostic!("[-d]: Verbose mode");
    rx_diagnostic!("{}", capture_notice());
}

/// The validated capture parameters, C's checked globals after the
/// argument section of `main()`.
// The bools mirror the C tool's independent flag globals.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct Config {
    /// Output path (`-` is stdout; generated for `-w`).
    pub path: String,
    /// `-w`: WAV output with the automatic filename.
    pub receive_wav: bool,
    /// `-s`: open by 64-bit serial number.
    pub serial_number: Option<u64>,
    /// The `-p` value (12-bit packed transfers).
    pub packing: bool,
    /// Whether `-p` was given (C's `call_set_packing`).
    pub call_set_packing: bool,
    /// The tune frequency in Hz (validated or default).
    pub freq_hz: u32,
    /// The raw `-a` value (index or literal Hz; 0 default).
    pub sample_rate_val: u32,
    /// The validated `-t` selection.
    pub sample_type: SampleType,
    /// WAV format fields derived from the sample type.
    pub wav_params: WavParams,
    /// The `-b` value (bias tee).
    pub biast: bool,
    /// `-v` (validated, defaulted).
    pub vga_gain: u32,
    /// `-m` (validated, defaulted).
    pub mixer_gain: u32,
    /// `-l` (validated, defaulted).
    pub lna_gain: u32,
    /// `-g` if given.
    pub linearity_gain: Option<u32>,
    /// `-h` if given.
    pub sensitivity_gain: Option<u32>,
    /// Whether `-n` was given.
    pub limit_num_samples: bool,
    /// The `-n` sample count.
    pub samples_to_xfer: u64,
    /// The validated `-n` limit in output bytes, before the WAV cap.
    pub bytes_to_xfer: u64,
    /// `-d`.
    pub verbose: bool,
}

impl Config {
    /// Format to request from the driver, keeping the user's `-t` for diagnostics.
    ///
    /// Deviation from `airspy_rx.c`: 16-bit WAV PCM is signed. For `-w -t 4`
    /// reuse the driver's `convert_samples_int16` path after unpacking. Both
    /// real formats have the same sample rate and two bytes per frame.
    pub fn stream_sample_type(&self) -> SampleType {
        if self.receive_wav && self.sample_type == SampleType::Uint16Real {
            SampleType::Int16Real
        } else {
            self.sample_type
        }
    }
}

/// The `-t` value → sample type mapping from the C switch (`None` is
/// the out-of-range marker checked later).
fn sample_type_from_u32(value: u32) -> Option<SampleType> {
    // The switch (sample_type_u32) cases 0..=5 in `airspy_rx.c`
    // `main()`'s -t handler; the guards tie each case to the enum
    // discriminant instead of repeating the literal.
    match value {
        v if v == SampleType::Float32Iq as u32 => Some(SampleType::Float32Iq),
        v if v == SampleType::Float32Real as u32 => Some(SampleType::Float32Real),
        v if v == SampleType::Int16Iq as u32 => Some(SampleType::Int16Iq),
        v if v == SampleType::Int16Real as u32 => Some(SampleType::Int16Real),
        v if v == SampleType::Uint16Real as u32 => Some(SampleType::Uint16Real),
        v if v == SampleType::Raw as u32 => Some(SampleType::Raw),
        _ => None,
    }
}

/// Check the destination in C's validation order. With `-w`, defer
/// automatic naming until the sample format has been validated.
fn explicit_capture_path(
    args: &Args,
    sample_type: Option<SampleType>,
) -> Result<Option<String>, String> {
    match (args.receive_wav, &args.receive_file) {
        (false, None) => {
            Err("error: you shall specify at least -r <with filename> or -w option".into())
        }
        (true, Some(_)) => {
            Err("argument error: cannot combine -w with -r (choose one output)".into())
        }
        (true, None) if sample_type == Some(SampleType::Raw) => {
            Err("The RAW sampling mode is not compatible with Wave files".into())
        }
        (true, None) => Ok(None),
        (false, Some(path)) => Ok(Some(path.clone())),
    }
}

/// Check the flags the user supplied. An explicit zero or default value
/// still requests manual gain and must never be discarded by a preset.
fn validate_gain_selection(args: &Args) -> Result<(), String> {
    let preset = match (args.linearity_gain, args.sensitivity_gain) {
        (Some(_), Some(_)) => {
            return Err(
                "argument error: linearity_gain and sensitivity_gain are both set (choose only one option)"
                    .into(),
            );
        }
        (Some(_), None) => "-g",
        (None, Some(_)) => "-h",
        (None, None) => return Ok(()),
    };
    for (flag, gain) in [
        ("-l", args.lna_gain),
        ("-m", args.mixer_gain),
        ("-v", args.vga_gain),
    ] {
        if gain.is_some() {
            return Err(format!(
                "argument error: cannot combine preset {preset} with manual gain {flag}"
            ));
        }
    }
    Ok(())
}

/// Check bias and gain ranges in C's order, then reject conflicting
/// gain modes. Return the defaulted values.
fn validate_ranges(args: &Args) -> Result<(u32, u32, u32, u32), String> {
    let biast_val = args.biast.unwrap_or(0);
    if biast_val > BIAST_MAX {
        return Err("argument error: biast_val out of range".into());
    }
    let vga_gain = args.vga_gain.unwrap_or(DEFAULT_VGA_IF_GAIN);
    if vga_gain > VGA_GAIN_MAX {
        return Err("argument error: vga_gain out of range".into());
    }
    let mixer_gain = args.mixer_gain.unwrap_or(DEFAULT_MIXER_GAIN);
    if mixer_gain > MIXER_GAIN_MAX {
        return Err("argument error: mixer_gain out of range".into());
    }
    let lna_gain = args.lna_gain.unwrap_or(DEFAULT_LNA_GAIN);
    if lna_gain > LNA_GAIN_MAX {
        return Err("argument error: lna_gain out of range".into());
    }
    if args.linearity_gain.unwrap_or(0) > LINEARITY_GAIN_MAX {
        return Err("argument error: linearity_gain out of range".into());
    }
    if args.sensitivity_gain.unwrap_or(0) > SENSITIVITY_GAIN_MAX {
        return Err("argument error: sensitivity_gain out of range".into());
    }
    validate_gain_selection(args)?;
    Ok((biast_val, vga_gain, mixer_gain, lna_gain))
}

/// Validate capture options before USB or file setup. Unlike the fixed
/// sample limit in `airspy_rx.c`, the `-n` limit depends on the validated
/// output format and packing. Only `-w` uses `timestamp` to name the recording.
///
/// Unlike C, reject `-w` with `-r` and presets with explicit manual gains.
/// C silently ignores the path or the individual gains in those cases.
///
/// C's `-b` case sets the *`serial_number`* flag instead of
/// a bias-T flag (a copy-paste bug that makes a bare `-b 1` open
/// serial number 0); here `-b` only controls the bias tee.
pub fn build_config(args: &Args, timestamp: Timestamp) -> Result<Config, String> {
    let sample_type = match args.sample_type {
        None => Some(SampleType::Int16Iq),
        Some(v) => sample_type_from_u32(v),
    };
    let freq_hz = args
        .freq_mhz
        .as_deref()
        .map_or(Ok(DEFAULT_FREQ_HZ), parse_freq_mhz)?;
    let explicit_path = explicit_capture_path(args, sample_type)?;
    if let Some(p) = args.packing
        && p > 1
    {
        return Err("argument error: packing out of range".into());
    }
    let Some(sample_type) = sample_type else {
        return Err("argument error: sample_type out of range".into());
    };
    let (biast_val, vga_gain, mixer_gain, lna_gain) = validate_ranges(args)?;
    let packing = args.packing == Some(1);
    let wav_params = WavParams::for_sample_type(sample_type);
    let path = explicit_path.unwrap_or_else(|| wav_params.filename(timestamp, freq_hz));
    let samples_to_xfer = args.num_samples.unwrap_or(0);
    let bytes = bytes_to_xfer(samples_to_xfer, sample_type, packing)?;

    Ok(Config {
        path,
        receive_wav: args.receive_wav,
        serial_number: args.serial_number,
        packing,
        call_set_packing: args.packing.is_some(),
        freq_hz,
        sample_rate_val: args.sample_rate.unwrap_or(0),
        sample_type,
        wav_params,
        biast: biast_val == 1,
        vga_gain,
        mixer_gain,
        lna_gain,
        linearity_gain: args.linearity_gain,
        sensitivity_gain: args.sensitivity_gain,
        limit_num_samples: args.num_samples.is_some(),
        samples_to_xfer,
        bytes_to_xfer: bytes,
        verbose: args.verbose,
    })
}

/// The `if (verbose)` argument dump in `airspy_rx.c` `main()`.
pub fn print_verbose(config: &Config) {
    rx_diagnostic!("airspy_rx v{AIRSPY_RX_VERSION}");
    if let Some(serial) = config.serial_number {
        rx_diagnostic!(
            "serial_number_64bits -s 0x{:08X}{:08X}",
            (serial >> 32) as u32,
            (serial & 0xFFFF_FFFF) as u32
        );
    }
    rx_diagnostic!("packing -p {}", u32::from(config.packing));
    rx_diagnostic!(
        "frequency_MHz -f {:.6}MHz ({}Hz)",
        f64::from(config.freq_hz) / f64::from(FREQ_ONE_MHZ),
        config.freq_hz
    );
    rx_diagnostic!("sample_type -t {}", config.sample_type as u8);
    rx_diagnostic!("biast -b {}", u32::from(config.biast));
    if config.linearity_gain.is_none() && config.sensitivity_gain.is_none() {
        rx_diagnostic!("vga_gain -v {}", config.vga_gain);
        rx_diagnostic!("mixer_gain -m {}", config.mixer_gain);
        rx_diagnostic!("lna_gain -l {}", config.lna_gain);
    } else {
        if let Some(g) = config.linearity_gain {
            rx_diagnostic!("linearity_gain -g {g}");
        }
        if let Some(g) = config.sensitivity_gain {
            rx_diagnostic!("sensitivity_gain -h {g}");
        }
    }
    if config.limit_num_samples {
        rx_diagnostic!(
            "num_samples -n {} ({}M)",
            config.samples_to_xfer,
            config.samples_to_xfer / u64::from(FREQ_ONE_MHZ)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("airspy_rx").chain(argv.iter().copied()))
            .expect("args parse")
    }

    #[test]
    fn oversized_options_cannot_alias_valid_settings() {
        for (flag, max) in [
            ("-b", BIAST_MAX),
            ("-p", 1),
            ("-t", SampleType::Raw as u32),
            ("-v", VGA_GAIN_MAX),
            ("-m", MIXER_GAIN_MAX),
            ("-l", LNA_GAIN_MAX),
            ("-g", LINEARITY_GAIN_MAX),
            ("-h", SENSITIVITY_GAIN_MAX),
            ("-a", u32::from(MAX_SAMPLERATE_INDEX)),
        ] {
            for value in 0..=max {
                let args = parse(&["-r", "-", flag, &value.to_string()]);
                build_config(&args, Timestamp::UNIX_EPOCH).expect("valid setting");
                let oversized = (u64::from(value) + (1_u64 << 32)).to_string();
                let result = Args::try_parse_from(["airspy_rx", "-r", "-", flag, &oversized]);
                assert!(result.is_err(), "accepted {flag} {oversized}");
            }
        }
    }

    #[test]
    fn serial_and_count_keep_their_full_width_without_wrapping() {
        for flag in ["-s", "-n"] {
            for input in [
                "+1",
                "0x-ffffffffffffffff",
                "0b+1",
                "0x0x01",
                "18446744073709551616",
                "0x10000000000000000",
            ] {
                let result = Args::try_parse_from(["airspy_rx", "-r", "-", flag, input]);
                assert!(result.is_err(), "accepted {flag} {input}");
            }
        }
        let args = parse(&["-r", "-", "-s", "0xFFFFFFFFFFFFFFFF", "-n", "4294967297"]);
        let config = build_config(&args, Timestamp::UNIX_EPOCH).expect("64-bit arguments");
        assert_eq!(config.serial_number, Some(u64::MAX));
        assert_eq!(config.samples_to_xfer, 4_294_967_297);
        let max = parse(&["-r", "-", "-n", "18446744073709551615"]);
        assert_eq!(max.num_samples, Some(u64::MAX));
        assert!(build_config(&max, Timestamp::UNIX_EPOCH).is_err());
    }

    #[test]
    fn sample_rate_cannot_wrap_to_a_different_request() {
        for input in [
            "64",
            "65535",
            "65536",
            "999999",
            "4294967296",
            "4295967296", // 2^32 plus a valid 1 MHz request
            "0x100000001",
            "0x-ffffffffffffffff",
            "18446744073709551616",
            "+1",
            "0b+1",
            "0x",
            "0b2",
            "0x0x1",
        ] {
            let parsed = Args::try_parse_from(["airspy_rx", "-w", "-a", input]);
            assert!(parsed.is_err(), "accepted {input}");
        }
    }

    #[test]
    fn sample_rate_keeps_indices_and_output_hz_for_device_validation() {
        for (input, expected) in [
            ("0", 0),
            ("0B1", 1),
            ("0x3F", 63),
            ("1000000", 1_000_000),
            ("1000001", 1_000_001),
            ("0XFFFFFFFF", u32::MAX),
        ] {
            assert_eq!(parse(&["-w", "-a", input]).sample_rate, Some(expected));
        }
    }

    #[test]
    fn frequency_help_matches_the_validated_limits_and_default() {
        let help = Args::try_parse_from(["airspy_rx", "--help"])
            .err()
            .expect("help")
            .to_string();
        for line in frequency_help().lines() {
            assert!(help.contains(line), "{help}");
        }
        assert!(help.contains("24 <= f < 1900, default 900"), "{help}");
        assert!(
            help.contains("double precision and truncates fractional Hz"),
            "{help}"
        );
        assert!(
            help.contains("32.000001 MHz tune to 32,000,000 Hz"),
            "{help}"
        );
        let error = build_config(&parse(&["-w", "-f", "1900"]), Timestamp::UNIX_EPOCH)
            .expect_err("exclusive upper bound");
        assert!(error.contains("24 <= frequency_MHz < 1900"), "{error}");
    }

    #[test]
    fn args_mirror_c_flags() {
        let args = parse(&[
            "-r", "out.bin", "-s", "0x1234", "-p", "1", "-f", "100.5", "-a", "1", "-t", "0", "-b",
            "1", "-v", "10", "-m", "9", "-l", "8", "-n", "5000", "-d",
        ]);
        assert_eq!(args.receive_file.as_deref(), Some("out.bin"));
        assert_eq!(args.serial_number, Some(0x1234));
        assert_eq!(args.packing, Some(1));
        assert_eq!(args.freq_mhz.as_deref(), Some("100.5"));
        assert_eq!(args.sample_rate, Some(1));
        assert_eq!(args.sample_type, Some(0));
        assert_eq!(args.biast, Some(1));
        assert_eq!(
            (args.vga_gain, args.mixer_gain, args.lna_gain),
            (Some(10), Some(9), Some(8))
        );
        assert_eq!(args.num_samples, Some(5000));
        assert!(args.verbose);
    }

    #[test]
    fn dash_h_is_sensitivity_gain_not_help() {
        // C's -h is the sensitivity gain; help moved to --help.
        let args = parse(&["-r", "f", "-h", "12"]);
        assert_eq!(args.sensitivity_gain, Some(12));
    }

    #[test]
    fn config_defaults_match_c_globals() {
        let config = build_config(&parse(&["-r", "f"]), Timestamp::UNIX_EPOCH).expect("config");
        assert_eq!(config.freq_hz, DEFAULT_FREQ_HZ);
        assert_eq!(config.sample_type, SampleType::Int16Iq);
        assert_eq!(config.sample_rate_val, 0);
        assert_eq!(
            (config.vga_gain, config.mixer_gain, config.lna_gain),
            (DEFAULT_VGA_IF_GAIN, DEFAULT_MIXER_GAIN, DEFAULT_LNA_GAIN)
        );
        assert!(!config.biast);
        assert!(!config.packing && !config.call_set_packing);
        assert!(!config.limit_num_samples);
    }

    #[test]
    fn validation_rejects_out_of_range_values_in_c_order() {
        let cases: &[(&[&str], &str)] = &[
            (&["-r", "f", "-f", "2000"], "frequency_MHz"),
            (&["-w", "-t", "5"], "RAW sampling mode"),
            (&["-w", "-t", "5", "-p", "2"], "RAW sampling mode"),
            (&["-w", "-t", "6", "-p", "2"], "packing out of range"),
            (&["-w", "-t", "6"], "sample_type out of range"),
            (&["-r", "f", "-p", "2"], "packing out of range"),
            (&["-r", "f", "-t", "6"], "sample_type out of range"),
            (&["-r", "f", "-b", "2"], "biast_val out of range"),
            (&["-r", "f", "-v", "16"], "vga_gain out of range"),
            (&["-r", "f", "-m", "16"], "mixer_gain out of range"),
            (&["-r", "f", "-l", "15"], "lna_gain out of range"),
            (&["-r", "f", "-g", "22"], "linearity_gain out of range"),
            (&["-r", "f", "-h", "22"], "sensitivity_gain out of range"),
        ];
        for (argv, expected) in cases {
            let err = build_config(&parse(argv), Timestamp::UNIX_EPOCH).expect_err(expected);
            assert!(err.contains(expected), "{argv:?}: {err}");
        }
    }

    #[test]
    fn biast_does_not_imply_serial_open() {
        // Deviation: C's -b case sets the serial_number flag (a
        // copy-paste bug), silently switching a bare `-b 1` run to
        // airspy_open_sn(0). Here -b only drives the bias tee.
        let config =
            build_config(&parse(&["-r", "f", "-b", "1"]), Timestamp::UNIX_EPOCH).expect("config");
        assert!(config.biast);
        assert_eq!(config.serial_number, None);
    }

    #[test]
    fn missing_output_and_competing_presets_keep_c_diagnostics() {
        let error = build_config(&parse(&[]), Timestamp::UNIX_EPOCH).expect_err("missing output");
        assert_eq!(
            error,
            "error: you shall specify at least -r <with filename> or -w option"
        );
        for presets in [["-g", "1", "-h", "1"], ["-h", "0", "-g", "0"]] {
            let options = [&["-r", "-"][..], &presets].concat();
            let error = build_config(&parse(&options), Timestamp::UNIX_EPOCH)
                .expect_err("competing presets");
            assert_eq!(
                error,
                "argument error: linearity_gain and sensitivity_gain are both set (choose only one option)"
            );
        }
    }

    #[test]
    fn help_explains_output_and_gain_choices_and_manual_defaults() {
        let help = Args::try_parse_from(["airspy_rx", "--help"])
            .err()
            .expect("help")
            .to_string();
        for text in [
            "exactly one output with -r FILE, -r - (stdout) or -w",
            "one preset (-g or -h) or any combination of manual gains (-l, -m, -v)",
            "Manual defaults are -l 1 -m 5 -v 5",
        ] {
            assert!(help.contains(text), "{help}");
        }
    }

    #[test]
    fn help_says_which_outputs_may_take_longer_than_a_second_to_close() {
        let help = Args::try_parse_from(["airspy_rx", "--help"])
            .err()
            .expect("help")
            .to_string();
        // Only Unix tells a file on stdout from a pipe there.
        let limits: [&str; 2] = if cfg!(unix) {
            [
                "closing a pipe, FIFO, terminal or character device that takes as long, by name or as stdout",
                "A file or block device, by name or as stdout, and a WAV may take longer to close",
            ]
        } else {
            [
                "closing a pipe, FIFO, device or stdout that takes as long",
                "A named file or WAV may take longer to close",
            ]
        };
        for text in limits {
            assert!(help.contains(text), "{help}");
        }
        assert!(
            help.contains("Once the tool says so, Ctrl-C ends the wait"),
            "{help}"
        );
    }

    #[test]
    fn wav_conflicts_with_a_named_file_or_stdout_in_either_order() {
        for path in ["samples.bin", "-"] {
            for options in [["-w", "-r", path], ["-r", path, "-w"]] {
                let error = build_config(&parse(&options), Timestamp::UNIX_EPOCH)
                    .expect_err("conflicting destinations");
                assert!(
                    error.contains("-r") && error.contains("-w"),
                    "{options:?}: {error}"
                );
            }
        }
    }

    #[test]
    fn presets_conflict_with_each_explicit_manual_gain_in_either_order() {
        // Zero and values equal to the defaults are explicit requests too.
        for preset in ["-g", "-h"] {
            for (manual, default) in [("-l", "1"), ("-m", "5"), ("-v", "5")] {
                for value in ["0", default, "9"] {
                    for options in [
                        ["-r", "-", preset, "0", manual, value],
                        ["-r", "-", manual, value, preset, "14"],
                    ] {
                        let error = build_config(&parse(&options), Timestamp::UNIX_EPOCH)
                            .expect_err("mixed gain modes");
                        assert!(
                            error.contains(preset) && error.contains(manual),
                            "{options:?}: {error}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn default_wav_keeps_the_iq_filename() {
        let instant = "2026-12-25T10:11:12Z".parse().expect("UTC instant");
        let config = build_config(&parse(&["-w", "-f", "100"]), instant).expect("config");
        assert!(config.receive_wav);
        assert_eq!(config.path, "AirSpy_20261225_101112Z_100000kHz_IQ.wav");
    }

    #[test]
    fn wav_names_use_the_utc_date_and_selected_channel_layout() {
        // The same instant falls on the previous and next local dates.
        for local in ["2026-12-24T23:11:12-11:00", "2026-12-26T00:11:12+14:00"] {
            let instant = local.parse().expect("offset timestamp");
            for (kind, suffix) in [
                ("0", "IQ"),
                ("1", "REAL"),
                ("2", "IQ"),
                ("3", "REAL"),
                ("4", "REAL"),
            ] {
                let args = parse(&["-w", "-f", "100", "-t", kind]);
                let config = build_config(&args, instant).expect("WAV config");
                assert_eq!(
                    config.path,
                    format!("AirSpy_20261225_101112Z_100000kHz_{suffix}.wav"),
                    "{local} -t {kind}"
                );
            }
        }
    }

    #[test]
    fn explicit_recordings_keep_their_paths_in_real_mode() {
        for path in ["-", "samples_IQ.wav"] {
            let args = parse(&["-r", path, "-t", "4"]);
            let config = build_config(&args, Timestamp::UNIX_EPOCH).expect("raw recording");
            assert_eq!(config.path, path);
        }
    }

    #[test]
    fn default_iq_budget_survives_the_first_bit_count_overflow() {
        let args = parse(&["-r", "-", "-n", "576460752303423488"]);
        let config =
            build_config(&args, Timestamp::UNIX_EPOCH).expect("2^59 IQ pairs fit in bytes");
        assert_eq!(config.bytes_to_xfer, 1_u64 << 61);
    }
}
