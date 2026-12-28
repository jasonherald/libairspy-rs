//! Port of `airspy_rx.c`: capture samples to a file (or stdout) with
//! sample-type, rate, frequency, gain, packing, bias-T, and
//! sample-count controls, plus SDR#-compatible WAV output. The stop
//! summary intentionally differs from C. Its main loop can set `do_exit`
//! at the sample limit and print "User cancel". Here the summary names
//! the limit and reserves cancellation for a signal.

use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use airspy_tools::refusal;
use airspy_tools::rx::{
    FD_BUFFER_SIZE, RateTracker, apply_byte_budget, extend_sample_bytes, frame_count,
};
use airspy_tools::rx_cli::{Args, Config, build_config, diagnostic, print_verbose, usage};
use airspy_tools::rx_diagnostic;
#[cfg(test)]
use airspy_tools::wav::wav_header_placeholder;
use airspy_tools::wav::{WavParams, wav_header_finalized};
use clap::Parser;
use libairspy_rs::commands::SampleType;
use libairspy_rs::stream::Transfer;
use libairspy_rs::{Device, Error};

#[path = "airspy_rx/capture.rs"]
mod capture;
use capture::StopReason;
#[path = "airspy_rx/output.rs"]
mod output;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/support/signals.rs"]
mod test_signals;
#[path = "airspy_rx/writer.rs"]
mod writer;

/// The `0.000001f` Hz→MSPS factor in the C tool's verbose
/// `sample_rate -a` print (`airspy_rx.c` `main()`).
const HZ_TO_MSPS: f64 = 0.000_001;

/// The same factor at single precision for the streaming and summary
/// rate displays in `airspy_rx.c` `main()`.
const RATE_TO_MSPS: f32 = 0.000_001;

/// One second — the C main loop's `sleep(1)` cadence.
const LOOP_SLEEP: std::time::Duration = std::time::Duration::from_secs(1);

/// `do_exit` in `airspy_rx.c`, flipped by the signal handler.
static DO_EXIT: AtomicBool = AtomicBool::new(false);

/// `context() failed: name (code)` — the C error-print pattern.
fn print_error(context: &str, err: &Error) {
    let mut message = Vec::new();
    let _ = airspy_tools::output::device_error(&mut message, context, err);
    diagnostic(message);
}

/// The callback-side state shared with the main loop — C's globals
/// (`fd`, the rate bookkeeping, `bytes_to_xfer`).
struct RxShared {
    writer: Option<writer::Writer>,
    tracker: RateTracker,
    /// A capture can span many full-width u64 driver loss reports.
    dropped_frames: u128,
    /// Minimum number of output frames still to discard at startup.
    settling_frames: u32,
    /// Remaining byte budget: the `-n` limit, the WAV data cap, or
    /// both (minimum).
    remaining: Option<u64>,
    /// Report output errors only after bias and RX shutdown.
    write_error: Option<std::io::Error>,
}

impl RxShared {
    /// Start a regular file on the output worker, or check on it. An
    /// empty capture (-n 0) leaves the destination untouched.
    /// Neither call waits.
    fn start_output(&mut self) -> io::Result<()> {
        match &mut self.writer {
            Some(writer) if self.remaining != Some(0) => writer.poll_begin(),
            _ => Ok(()),
        }
    }

    /// Whether the next settled block can be written.
    fn output_ready(&self) -> bool {
        self.remaining == Some(0) || self.writer.as_ref().is_none_or(writer::Writer::begun)
    }
}

/// Lock the shared state, recovering from a poisoned mutex (a panic
/// on the consumer thread already stops the stream).
fn lock_shared(shared: &Mutex<RxShared>) -> MutexGuard<'_, RxShared> {
    match shared.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// `rx_callback` in `airspy_rx.c`: track the rate, honor the `-n` byte
/// budget, and write the block; returning `false` is C's `-1` stop.
fn on_transfer(
    shared: &Mutex<RxShared>,
    elapsed: Duration,
    sample_type: SampleType,
    packing: bool,
    transfer: &Transfer<'_>,
) -> bool {
    let frames = frame_count(&transfer.samples, sample_type, packing);
    let mut state = lock_shared(shared);
    // Samples are flowing, so a regular file can now be truncated or
    // created. That runs on the output worker and is never awaited here:
    // replacing a large recording outlasts the driver's queue.
    if let Err(err) = state.start_output() {
        state.write_error = Some(err);
        return false;
    }
    // Consume whole blocks, including the one spanning the cutoff. A
    // delayed callback can carry samples acquired well before it ran.
    // Keep discarding until the file is ready. Loss reported before
    // then precedes the recording.
    if state.settling_frames != 0 || !state.output_ready() {
        state.settling_frames = state.settling_frames.saturating_sub(frames);
        return true;
    }
    state.tracker.on_block(frames, elapsed.as_secs_f64());

    let Some(mut writer) = state.writer.take() else {
        return false;
    };
    drop(state);
    writer.buffer.clear();
    extend_sample_bytes(&mut writer.buffer, &transfer.samples);
    let mut state = lock_shared(shared);
    let bytes_to_write = apply_byte_budget(&mut state.remaining, writer.buffer.len());
    // Loss precedes this block. Count the whole report even when the
    // budget takes only a prefix, but ignore an empty capture (-n 0).
    if bytes_to_write != 0 {
        state.dropped_frames += u128::from(transfer.dropped_samples);
    }

    writer.buffer.truncate(bytes_to_write);
    drop(state);
    let reply = writer.write_block();
    let mut state = lock_shared(shared);
    let result = reply.and_then(|(writer, result)| {
        state.writer = Some(writer);
        result
    });
    if let Err(err) = result {
        state.write_error = Some(err);
        return false;
    }
    // C: stop once the byte budget is exhausted.
    state.remaining != Some(0)
}

fn main() {
    // Keep Rust's ignored SIGPIPE. A closed pipe must reach bias cleanup.
    let args = Args::try_parse().unwrap_or_else(|error| {
        if !refusal::is_refusal(&error) {
            // Help: on stdout, status 0.
            error.exit()
        }
        // As for an argument that this tool refuses itself in
        // `run_cli`: the line, the usage and status 1.
        diagnostic(refusal::message(error).into_bytes());
        usage();
        std::process::exit(1);
    });
    std::process::exit(run_cli(&args, |config| {
        run(
            config,
            airspy_tools::open_device,
            open_output,
            install_signal_handler,
            &&DO_EXIT,
        )
    }));
}

/// Validate the parsed arguments before allowing any USB or output setup.
fn run_cli(args: &Args, capture: impl FnOnce(&Config) -> i32) -> i32 {
    let config = match build_config(args, jiff::Timestamp::now()) {
        Ok(config) => config,
        Err(message) => {
            rx_diagnostic!("{message}");
            usage();
            return 1;
        }
    };
    if config.receive_wav {
        rx_diagnostic!("Receive wav file: {}", config.path);
    }
    if config.verbose {
        print_verbose(&config);
    }
    capture(&config)
}

/// The rate table depends on the format selected on this receiver.
trait RateDevice {
    fn set_sample_type(&mut self, format: SampleType) -> Result<(), Error>;
    fn select_samplerate(&mut self, request: u32) -> Result<u32, Error>;
    fn disable_bias(&mut self) -> Result<(), Error>;
}

impl RateDevice for Device {
    fn set_sample_type(&mut self, format: SampleType) -> Result<(), Error> {
        Device::set_sample_type(self, format)
    }

    fn select_samplerate(&mut self, request: u32) -> Result<u32, Error> {
        Device::select_samplerate(self, request)
    }

    fn disable_bias(&mut self) -> Result<(), Error> {
        self.set_rf_bias(false)
    }
}

/// Select the type first. Only the driver's successful result supplies
/// the WAV and display rate, including for index requests.
fn configure_samplerate(device: &mut impl RateDevice, config: &Config) -> Result<u32, ()> {
    device
        .set_sample_type(config.stream_sample_type())
        .map_err(|err| print_error("airspy_set_sample_type()", &err))?;
    let rate = match device.select_samplerate(config.sample_rate_val) {
        Ok(rate) => rate,
        Err(Error::InvalidParam) => {
            rx_diagnostic!(
                "argument error: unsupported sample rate {} for {:?}",
                config.sample_rate_val,
                config.sample_type
            );
            return Err(());
        }
        Err(err) => {
            // The bias GPIO is independent of rate discovery. Honor OFF
            // on a radio error even though capture setup ends here.
            rx_diagnostic!("airspy_set_samplerate() failed: {err}");
            if !config.biast
                && let Err(bias_err) = device.disable_bias()
            {
                print_error("airspy_set_rf_bias()", &bias_err);
            }
            return Err(());
        }
    };
    if config.verbose {
        rx_diagnostic!("{}", format_samplerate(config, rate));
    }
    Ok(rate)
}

/// The verbose `sample_rate -a` line from C `main()`.
fn format_samplerate(config: &Config, wav_sample_per_sec: u32) -> String {
    format!(
        "sample_rate -a {} ({:.6} MSPS {})",
        config.sample_rate_val,
        f64::from(wav_sample_per_sec) * HZ_TO_MSPS,
        if config.wav_params.channels() == 1 {
            "Real"
        } else {
            "IQ"
        }
    )
}

// Setup must finish before the capture session can open its output.
trait ReceiverSetup: RateDevice {
    fn inferred_rates(&self) -> bool;
    fn identity(&self) -> libairspy_rs::Result<libairspy_rs::PartIdSerial>;
    fn configure(&mut self, step: CaptureStep) -> Result<(), ()>;
}

impl ReceiverSetup for Device {
    fn inferred_rates(&self) -> bool {
        self.samplerates_inferred()
    }

    fn identity(&self) -> libairspy_rs::Result<libairspy_rs::PartIdSerial> {
        self.partid_serialno()
    }

    fn configure(&mut self, step: CaptureStep) -> Result<(), ()> {
        step.apply(self)
    }
}

/// The `airspy_board_partid_serialno_read` call and serial print
/// from C `main()`.
fn print_device_serial(device: &impl ReceiverSetup) -> Result<(), ()> {
    match device.identity() {
        Ok(partid_serialno) => {
            rx_diagnostic!(
                "Device Serial Number: 0x{:08X}{:08X}",
                partid_serialno.serial_no[2],
                partid_serialno.serial_no[3]
            );
            Ok(())
        }
        Err(err) => {
            print_error("airspy_board_partid_serialno_read()", &err);
            Err(())
        }
    }
}

/// This warning applies even without verbose output.
fn samplerate_notice(inferred: bool) -> Option<&'static str> {
    inferred.then_some("Using sample rates inferred from AirSpy NOS v1.0.0-rc3")
}

/// Confirm packing, receiver shutdown and gains before enabling bias
/// power or opening a capture file. RX startup reuses the confirmed mode.
fn open_configured_device<D: ReceiverSetup>(
    config: &Config,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
) -> Result<(D, u32), ()> {
    let mut device = match open(config.serial_number) {
        Ok(device) => device,
        Err(err) => {
            let context = if config.serial_number.is_some() {
                "airspy_open_sn()"
            } else {
                "airspy_open()"
            };
            print_error(context, &err);
            return Err(());
        }
    };

    if let Some(notice) = samplerate_notice(device.inferred_rates()) {
        rx_diagnostic!("{notice}");
    }
    let wav_sample_per_sec = configure_samplerate(&mut device, config)?;
    print_device_serial(&device)?;

    configure_receiver(config, |step| device.configure(step))?;
    Ok((device, wav_sample_per_sec))
}

/// A regular file or a block device that can say whether what was
/// written to it was stored.
trait Durable {
    /// Called on the output worker once, after the last write and before
    /// the file is dropped.
    fn sync(&mut self) -> io::Result<()>;
}

// Only WAV needs a seekable file. Stdout, FIFOs and devices remain streams.
trait WavFile: Write + Seek + Send + Durable {}
impl<T: Write + Seek + Send + Durable> WavFile for T {}

// A file on stdout and a block device take samples as they were opened.
trait Storage: Write + Send + Durable {}
impl<T: Write + Send + Durable> Storage for T {}

// A failed tune or RX startup must leave an earlier recording alone.
// A regular file is opened during setup and started once samples flow.
trait DeferredFile: Write + Send + Durable {
    /// Truncate the existing file or create the new one. Called on the
    /// output worker, at most once and before any sample is written.
    fn begin(&mut self) -> io::Result<()>;
}

enum Destination {
    /// A pipe, a FIFO, a terminal or a character device. A reader
    /// drains it.
    Stream(Box<dyn Write + Send>),
    /// A regular file that the shell redirected stdout to, or a block
    /// device, named or on stdout. The shell truncated or created the
    /// file and a device has no length to cut, so nothing is left to
    /// start. Nothing drains either, so both are closed like a named
    /// recording.
    Storage(Box<dyn Storage>),
    File(Box<dyn DeferredFile>),
    Wav(BufWriter<Box<dyn WavFile>>),
}

impl Destination {
    fn stream(writer: impl Write + Send + 'static) -> Self {
        Self::Stream(Box::new(writer))
    }

    fn storage(file: impl Storage + 'static) -> Self {
        Self::Storage(Box::new(file))
    }

    fn file(file: impl DeferredFile + 'static) -> Self {
        Self::File(Box::new(file))
    }

    fn wav(file: impl WavFile + 'static) -> Self {
        Self::Wav(BufWriter::with_capacity(FD_BUFFER_SIZE, Box::new(file)))
    }

    fn writer(&mut self) -> &mut dyn Write {
        match self {
            Self::Stream(writer) => writer.as_mut(),
            Self::Storage(file) => file.as_mut(),
            Self::File(file) => file.as_mut(),
            Self::Wav(writer) => writer,
        }
    }

    fn begin(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) => file.begin(),
            Self::Stream(_) | Self::Storage(_) | Self::Wav(_) => Ok(()),
        }
    }
}

/// Prepare the capture destination. WAV gets a header during setup.
fn open_output(config: &Config) -> Result<Destination, ()> {
    open_output_with_stdout(config, output::stdout)
}

fn open_output_with_stdout(
    config: &Config,
    stdout: impl FnOnce() -> io::Result<Destination>,
) -> Result<Destination, ()> {
    let report = |err| rx_diagnostic!("Failed to open file: {}: {err}", config.path);
    if config.receive_wav {
        // Unlike fopen("wb") in airspy_rx.c, claim the generated name
        // atomically. A second capture in the same second can collide.
        return std::fs::File::create_new(&config.path)
            .map(Destination::wav)
            .map_err(|err| {
                rx_diagnostic!("Failed to create WAV file: {}: {err}", config.path);
            });
    }
    if config.path == "-" {
        return stdout().map_err(report);
    }
    output::open(&config.path).map_err(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureStep {
    BiasOff,
    Packing(bool),
    PrepareRx,
    Linearity(u8),
    Sensitivity(u8),
    Manual { lna: u8, mixer: u8, vga: u8 },
}

impl CaptureStep {
    fn apply(self, device: &mut Device) -> Result<(), ()> {
        let (context, result) = match self {
            Self::BiasOff => ("airspy_set_rf_bias(false)", device.set_rf_bias(false)),
            Self::Packing(packed) => ("airspy_set_packing()", device.set_packing(packed)),
            Self::PrepareRx => {
                return device.prepare_rx().map(|_| ()).map_err(|err| {
                    rx_diagnostic!("Could not prepare receiver: {err}");
                });
            }
            Self::Linearity(gain) => (
                "airspy_set_linearity_gain()",
                device.set_linearity_gain(gain),
            ),
            Self::Sensitivity(gain) => (
                "airspy_set_sensitivity_gain()",
                device.set_sensitivity_gain(gain),
            ),
            Self::Manual { lna, mixer, vga } => {
                ("set_manual_gain()", device.set_manual_gain(lna, mixer, vga))
            }
        };
        result.map_err(|err| print_error(context, &err))
    }
}

// An R2 can retain both AGCs from the last session (#73). Select manual
// mode even for default gains. Bias power is independent of receiver
// mode. Clear any retained bias before packing, shutdown or gain setup,
// even if this capture will later request power.
// Bias ON belongs to the capture session, after startup and tuning.
#[allow(clippy::cast_possible_truncation)] // build_config validates all gain ranges.
fn configure_receiver(
    config: &Config,
    mut apply: impl FnMut(CaptureStep) -> Result<(), ()>,
) -> Result<(), ()> {
    apply(CaptureStep::BiasOff)?;
    if config.call_set_packing {
        apply(CaptureStep::Packing(config.packing))?;
    }
    apply(CaptureStep::PrepareRx)?;
    let gain = if let Some(gain) = config.linearity_gain {
        CaptureStep::Linearity(gain as u8)
    } else if let Some(gain) = config.sensitivity_gain {
        CaptureStep::Sensitivity(gain as u8)
    } else {
        CaptureStep::Manual {
            lna: config.lna_gain as u8,
            mixer: config.mixer_gain as u8,
            vga: config.vga_gain as u8,
        }
    };
    apply(gain)
}

/// The driver already counts frames in these units, even for packed RAW.
fn frame_unit(config: &Config) -> &'static str {
    if config.wav_params.channels() == 2 {
        "I/Q pairs"
    } else {
        "ADC samples"
    }
}

/// Report the final counts after RX shutdown and output finalization.
#[allow(clippy::cast_precision_loss)]
fn report_capture(
    config: &Config,
    shared: &Mutex<RxShared>,
    elapsed: Duration,
    reason: StopReason,
    cleanup_ok: bool,
) -> i32 {
    let (total_time, global_average_rate, rate_samples, dropped) = {
        let state = lock_shared(shared);
        (
            state
                .tracker
                .t_start
                .map_or(0.0, |start| (elapsed.as_secs_f64() - start).max(0.0)),
            state.tracker.global_average_rate,
            state.tracker.rate_samples,
            state.dropped_frames,
        )
    };
    rx_diagnostic!("\n{}", reason.message());
    rx_diagnostic!("Total time: {total_time:5.4} s");
    rx_diagnostic!("Dropped frames ({}): {dropped}", frame_unit(config));
    if dropped != 0 {
        rx_diagnostic!("Warning: the driver dropped samples during capture");
    }
    if rate_samples > 0 {
        rx_diagnostic!(
            "Average speed {:2.4} MSPS {}",
            global_average_rate * RATE_TO_MSPS / rate_samples as f32,
            if config.wav_params.channels() == 2 {
                "IQ"
            } else {
                "Real"
            }
        );
    }
    reason.status(cleanup_ok, dropped)
}

/// The handler only signals the owner. It must not block on diagnostics
/// or run USB commands.
fn install_signal_handler() -> io::Result<()> {
    let owner = std::thread::current();
    airspy_tools::signals::on_stop_request(move || {
        DO_EXIT.store(true, Ordering::SeqCst);
        owner.unpark();
    })
}

fn run<D: ReceiverSetup + capture::Radio>(
    config: &Config,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
    output: impl FnOnce(&Config) -> Result<Destination, ()>,
    handler: impl FnOnce() -> io::Result<()>,
    interrupted: &impl capture::StopFlag,
) -> i32 {
    let Ok((device, rate)) = open_configured_device(config, open) else {
        return 1;
    };
    capture::record(device, config, rate, output, handler, interrupted)
}

/// Flush after RX shutdown and finish WAV on the original open file.
///
/// `stop` is the capture's stop flag, once a handler is there to set it.
/// A regular file may then take as long to close as its filesystem needs,
/// under the rules of `writer::wait_for_file`.
fn finalize_output(
    config: &Config,
    shared: &Mutex<RxShared>,
    wav_sample_per_sec: u32,
    stop: Option<&AtomicBool>,
) -> bool {
    let (writer, write_error) = {
        let mut state = lock_shared(shared);
        (state.writer.take(), state.write_error.take())
    };
    let mut ok = write_error.is_none();
    if let Some(err) = write_error {
        rx_diagnostic!("Failed to write file: {}: {err}", config.path);
    }
    let Some(writer) = writer else {
        return false;
    };
    let announce = || {
        // `-r -` names no file. The shell chose it with a redirect.
        let name = if config.path == "-" {
            "stdout"
        } else {
            &config.path
        };
        rx_diagnostic!(
            "Still waiting for {name} to close. \
             Ctrl-C ends the wait and can leave the recording incomplete."
        );
    };
    let result = match writer.finish(config.wav_params, wav_sample_per_sec, stop, announce) {
        Ok(result) => result,
        Err(err) => {
            rx_diagnostic!("Failed to write file: {}: {err}", config.path);
            return false;
        }
    };
    if let Some(err) = result.flush {
        rx_diagnostic!("Failed to write file: {}: {err}", config.path);
        ok = false;
    }
    if let Some(err) = result.header {
        rx_diagnostic!("Cannot finalize {}: {err}", config.path);
        ok = false;
    }
    // Every write was accepted. The filesystem did not store them all.
    if let Some(err) = result.sync {
        rx_diagnostic!("Failed to sync file: {}: {err}", config.path);
        ok = false;
    }
    ok
}

/// A failed write can leave fewer bytes on disk than the callback
/// deducted from its budget. Validate the actual length before writing.
fn rewrite_wav_header(
    file: &mut dyn WavFile,
    params: WavParams,
    wav_sample_per_sec: u32,
) -> io::Result<()> {
    let len = file.seek(SeekFrom::End(0))?;
    let header = wav_header_finalized(len, &params, wav_sample_per_sec)
        .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
    file.rewind()?;
    file.write_all(&header)?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::{
        Args, CaptureStep, Config, Error, RateDevice, SampleType, StopReason, build_config,
        configure_receiver, configure_samplerate, format_samplerate, rewrite_wav_header, run_cli,
        wav_header_placeholder,
    };
    use clap::Parser;

    #[test]
    fn invalid_unsigned_options_never_reach_capture_setup() {
        let mut starts = 0;
        let mut capture = |_: &Config| {
            starts += 1;
            0
        };
        let mut invoke = |flag: &str, input: &str| {
            Args::try_parse_from(["airspy_rx", "-r", "-", flag, input])
                .map(|args| run_cli(&args, &mut capture))
        };
        for flag in ["-b", "-p", "-t", "-v", "-m", "-l", "-g", "-h", "-a"] {
            let err = invoke(flag, "4294967297").expect_err("32-bit overflow");
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        }
        for flag in ["-s", "-n"] {
            assert!(invoke(flag, "0x-ffffffffffffffff").is_err());
            assert!(invoke(flag, "18446744073709551616").is_err());
        }
        assert_eq!(invoke("-b", "2").expect("range error"), 1);
        assert_eq!(
            invoke("-n", "18446744073709551615").expect("limit error"),
            1
        );
        assert_eq!(invoke("-b", "0b1").expect("valid bias request"), 0);
        assert_eq!(starts, 1);
    }

    #[test]
    fn only_valid_frequencies_reach_capture_setup() {
        for (input, expected_hz) in [
            ("97.5garbage", None),
            ("97e+", None),
            ("0x61p", None),
            ("NaN", None),
            ("23.9999999", None),
            ("1900", None),
            ("24", Some(24_000_000)),
            ("9.75e1", Some(97_500_000)),
            ("0xC3p-1", Some(97_500_000)),
            ("1899.9999999", Some(1_899_999_999)),
        ] {
            let args = Args::try_parse_from(["airspy_rx", "-r", "-", "-f", input]).expect("args");
            let mut started_with = None;
            let status = run_cli(&args, |config| {
                started_with = Some(config.freq_hz);
                0
            });
            assert_eq!(started_with, expected_hz, "{input}");
            assert_eq!(status, i32::from(expected_hz.is_none()), "{input}");
        }
    }

    #[test]
    fn only_compatible_output_and_gain_modes_reach_capture_setup() {
        for (options, valid) in [
            (&["-w", "-r", "-"][..], false),
            (&["-r", "samples.bin", "-w"], false),
            (&["-w", "-g", "14", "-h", "11"], false),
            (&["-w", "-g", "14", "-l", "1"], false),
            (&["-r", "-", "-v", "0", "-h", "0"], false),
            (&["-w", "-g", "14"], true),
            (&["-r", "-", "-v", "0"], true),
            (&["-r", "samples.bin", "-h", "0"], true),
        ] {
            let args =
                Args::try_parse_from(std::iter::once("airspy_rx").chain(options.iter().copied()))
                    .expect("valid option syntax");
            let mut started = false;
            let status = run_cli(&args, |_| {
                started = true;
                0
            });
            assert_eq!(started, valid, "{options:?}");
            assert_eq!(status, i32::from(!valid), "{options:?}");
        }
    }

    #[test]
    fn capture_setup_checks_the_full_byte_count_even_in_wav_mode() {
        // 2^62 default IQ pairs would require 2^64 bytes.
        let max = u64::MAX / 4;
        for output in [&["-r", "capture.bin"][..], &["-w"]] {
            for (count, expected_bytes) in [(max, Some(max * 4)), (max + 1, None)] {
                let args = Args::try_parse_from(
                    ["airspy_rx", "-n", &count.to_string()]
                        .into_iter()
                        .chain(output.iter().copied()),
                )
                .expect("valid sample count syntax");
                let mut started_with = None;
                let status = run_cli(&args, |config| {
                    started_with = Some(config.bytes_to_xfer);
                    0
                });
                assert_eq!(status, i32::from(expected_bytes.is_none()));
                assert_eq!(started_with, expected_bytes);
            }
        }
    }

    pub(super) fn capture_config(options: &[&str]) -> Config {
        let mut args =
            Args::try_parse_from(std::iter::once("airspy_rx").chain(options.iter().copied()))
                .expect("parse");
        // Default only test fixtures with no requested output to stdout.
        if !args.receive_wav && args.receive_file.is_none() {
            args.receive_file = Some("-".into());
        }
        build_config(&args, jiff::Timestamp::UNIX_EPOCH).expect("configuration")
    }

    #[derive(Default)]
    struct ScriptedRates {
        format: Option<SampleType>,
        request: Option<u32>,
        fail_type: bool,
        reply: Option<Result<u32, Error>>,
        bias_off_requests: usize,
    }

    impl RateDevice for ScriptedRates {
        fn set_sample_type(&mut self, format: SampleType) -> Result<(), Error> {
            if self.fail_type {
                return Err(Error::Busy);
            }
            self.format = Some(format);
            Ok(())
        }

        fn select_samplerate(&mut self, request: u32) -> Result<u32, Error> {
            self.format
                .expect("set sample type before selecting a rate");
            assert_eq!(self.request.replace(request), None);
            self.reply.take().expect("expected a rate selection")
        }

        fn disable_bias(&mut self) -> Result<(), Error> {
            self.bias_off_requests += 1;
            Ok(())
        }
    }

    pub(super) fn scripted_selection(config: &Config, rate: u32) -> (SampleType, u32) {
        let mut device = ScriptedRates {
            reply: Some(Ok(rate)),
            ..Default::default()
        };
        let selected = configure_samplerate(&mut device, config).expect("select rate");
        assert_eq!(device.request, Some(config.sample_rate_val));
        assert_eq!(selected, rate);
        (device.format.expect("configured stream format"), selected)
    }

    // Like the signal test, use Linux's reference to the running executable
    // so a replacement at the original pathname cannot be run by the test.
    #[cfg(target_os = "linux")]
    #[test]
    fn wav_diagnostics_keep_the_requested_unsigned_type() {
        // Capture the real stderr stream in a child with a scripted receiver.
        const CHILD: &str = "AIRSPY_RX_WAV_DIAGNOSTICS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("/proc/self/exe")
                .args([
                    "--exact",
                    "tests::wav_diagnostics_keep_the_requested_unsigned_type",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .expect("run diagnostic test");
            let log = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{log}");
            assert!(
                log.lines()
                    .any(|line| line.starts_with("Receive wav file: AirSpy_")
                        && line.ends_with("Z_900000kHz_REAL.wav")),
                "{log}"
            );
            for expected in [
                "sample_type -t 4",
                "argument error: unsupported sample rate 1 for Uint16Real",
            ] {
                assert!(log.lines().any(|line| line == expected), "{log}");
            }
            return;
        }

        let args = Args::try_parse_from(["airspy_rx", "-d", "-w", "-t", "4", "-a", "1"])
            .expect("unsigned WAV request");
        let mut device = ScriptedRates {
            reply: Some(Err(Error::InvalidParam)),
            ..Default::default()
        };
        let status = run_cli(&args, |config| {
            i32::from(configure_samplerate(&mut device, config).is_err())
        });
        assert_eq!(status, 1);
        assert_eq!(device.format, Some(SampleType::Int16Real));
    }

    fn check_wav_rate(config: &Config, selected: u32, expected_hz: u32, frame_bytes: u32) {
        let mut file = std::io::Cursor::new(wav_header_placeholder());
        rewrite_wav_header(&mut file, config.wav_params, selected).expect("finalize");
        assert_wav_rates(file.get_ref(), expected_hz, frame_bytes);
    }

    pub(super) fn assert_wav_rates(header: &[u8], expected_hz: u32, frame_bytes: u32) {
        // Offsets in airspy_rx.c's t_wav_file_hdr.fmt_chunk, independent
        // of the Rust writer's offsets for these two little-endian fields.
        const SAMPLES_PER_SEC: std::ops::Range<usize> = 24..28;
        const AVG_BYTES_PER_SEC: std::ops::Range<usize> = 28..32;
        assert_eq!(header[SAMPLES_PER_SEC], expected_hz.to_le_bytes());
        assert_eq!(
            header[AVG_BYTES_PER_SEC],
            (expected_hz * frame_bytes).to_le_bytes()
        );
    }

    #[test]
    fn only_inferred_rates_trigger_a_capture_notice() {
        assert_eq!(super::samplerate_notice(false), None);
        assert_eq!(
            super::samplerate_notice(true),
            Some("Using sample rates inferred from AirSpy NOS v1.0.0-rc3")
        );
    }

    #[test]
    fn overlapping_rates_agree_in_setup_display_and_final_wav() {
        // The same firmware entries yield different frame rates in IQ
        // and real modes. RAW uses the real rates and disallows WAV.
        let iq = [6_000_000_u32, 3_000_000];
        let real = [12_000_000_u32, 6_000_000];
        for (format, stream, rates, label, frame_bytes) in [
            ("0", SampleType::Float32Iq, iq, "IQ", Some(8)),
            ("1", SampleType::Float32Real, real, "Real", Some(4)),
            ("2", SampleType::Int16Iq, iq, "IQ", Some(4)),
            ("3", SampleType::Int16Real, real, "Real", Some(2)),
            ("4", SampleType::Int16Real, real, "Real", Some(2)),
            ("5", SampleType::Raw, real, "Real", None),
        ] {
            let output: &[&str] = if frame_bytes.is_some() {
                &["-w"]
            } else {
                &["-r", "-"]
            };
            for (index, hz) in (0_u32..).zip(rates) {
                for request in [index, hz] {
                    let value = request.to_string();
                    let options = ["airspy_rx", "-d", "-t", format, "-a", &value];
                    let args =
                        Args::try_parse_from(options.into_iter().chain(output.iter().copied()))
                            .expect("parse");
                    let config = build_config(&args, jiff::Timestamp::UNIX_EPOCH).expect("config");
                    let mut device = ScriptedRates {
                        reply: Some(Ok(hz)),
                        ..Default::default()
                    };
                    let selected = configure_samplerate(&mut device, &config).expect("set");
                    assert_eq!((config.sample_type as u8).to_string(), format);
                    assert_eq!(device.format, Some(stream));
                    assert_eq!(device.request, Some(request));
                    assert_eq!(selected, hz);
                    assert_eq!(
                        format_samplerate(&config, selected),
                        format!(
                            "sample_rate -a {request} ({}.000000 MSPS {label})",
                            hz / 1_000_000
                        )
                    );
                    assert_eq!(config.receive_wav, frame_bytes.is_some());
                    if let Some(bytes) = frame_bytes {
                        check_wav_rate(&config, selected, hz, bytes);
                    }
                }
            }
        }
    }

    #[test]
    fn failed_selection_does_not_supply_a_capture_rate() {
        let config = capture_config(&["-t", "3", "-a", "1"]);
        let mut busy = ScriptedRates {
            fail_type: true,
            ..Default::default()
        };
        assert!(configure_samplerate(&mut busy, &config).is_err());
        assert_eq!(busy.request, None);

        for rate in ["2", "1000001", "65536000"] {
            let mut invalid = ScriptedRates {
                reply: Some(Err(Error::InvalidParam)),
                ..Default::default()
            };
            let bad = capture_config(&["-t", "3", "-a", rate]);
            assert!(configure_samplerate(&mut invalid, &bad).is_err());
            assert_eq!(invalid.request, Some(bad.sample_rate_val));
            assert_eq!(invalid.bias_off_requests, 0);
        }

        let mut rejected = ScriptedRates {
            reply: Some(Err(Error::Other)),
            ..Default::default()
        };
        assert!(configure_samplerate(&mut rejected, &config).is_err());
        assert_eq!(rejected.request, Some(1));
        assert_eq!(rejected.bias_off_requests, 1);
    }

    #[test]
    fn incomplete_rates_still_honor_bias_off_on_the_selected_radio() {
        for (options, expected) in [(&[][..], 1), (&["-b", "0"], 1), (&["-b", "1"], 0)] {
            let mut radio = ScriptedRates {
                reply: Some(Err(Error::TransferLengthMismatch {
                    expected: 8,
                    actual: 4,
                })),
                ..Default::default()
            };
            assert!(configure_samplerate(&mut radio, &capture_config(options)).is_err());
            assert_eq!(radio.request, Some(0));
            assert_eq!(radio.bias_off_requests, expected);
        }
    }

    #[test]
    fn tuner_selects_manual_defaults_explicit_gains_and_presets() {
        use CaptureStep::{BiasOff, Linearity, Manual, PrepareRx, Sensitivity};

        for (options, expected) in [
            (
                &[][..],
                Manual {
                    lna: 1,
                    mixer: 5,
                    vga: 5,
                },
            ),
            (
                &["-m", "0"],
                Manual {
                    lna: 1,
                    mixer: 0,
                    vga: 5,
                },
            ),
            (
                &["-l", "9", "-v", "10"],
                Manual {
                    lna: 9,
                    mixer: 5,
                    vga: 10,
                },
            ),
            (
                &["-l", "9", "-m", "6", "-v", "10"],
                Manual {
                    lna: 9,
                    mixer: 6,
                    vga: 10,
                },
            ),
            (&["-b", "1", "-g", "14"], Linearity(14)),
            (&["-h", "11"], Sensitivity(11)),
            (&["-g", "0"], Linearity(0)),
            (&["-h", "0"], Sensitivity(0)),
        ] {
            let mut settings = Vec::new();
            configure_receiver(&capture_config(options), |setting| {
                settings.push(setting);
                Ok(())
            })
            .expect("configure");
            assert_eq!(settings, [BiasOff, PrepareRx, expected], "{options:?}");
        }
    }

    #[test]
    fn setup_failure_preserves_bias_off_and_prevents_bias_on() {
        use CaptureStep::{BiasOff, Linearity, Packing, PrepareRx};

        for options in [&[][..], &["-b", "0"], &["-b", "1"]] {
            let args = [options, &["-p", "1", "-g", "14"]].concat();
            let config = capture_config(&args);
            for failed in [BiasOff, Packing(true), PrepareRx, Linearity(14)] {
                let mut calls = Vec::new();
                let result = configure_receiver(&config, |step| {
                    calls.push(step);
                    if step == failed { Err(()) } else { Ok(()) }
                });
                assert!(result.is_err());
                assert_eq!(calls.last(), Some(&failed));
                assert_eq!(calls.first(), Some(&BiasOff));
            }
        }
    }

    #[test]
    fn default_packing_retry_follows_bias_off_and_precedes_bias_on() {
        use CaptureStep::{BiasOff, PrepareRx};

        for options in [&[][..], &["-b", "0"], &["-b", "1"]] {
            let config = capture_config(options);
            let mut calls = Vec::new();
            let result = configure_receiver(&config, |step| {
                calls.push(step);
                if step == PrepareRx { Err(()) } else { Ok(()) }
            });
            assert!(result.is_err());
            assert_eq!(calls, [BiasOff, PrepareRx]);
        }
    }

    /// In standby the R2 firmware reads the R820T register cache. This
    /// checks the next capture's settings without depending on an antenna.
    /// See `airspyone_firmware` rc10-6, `common/r820t.c`, `r820t_set_*_agc`.
    #[test]
    #[ignore = "requires an Airspy R2 with standby register readback"]
    fn manual_capture_after_agc_restores_both_gain_stages() {
        use super::{Device, open_configured_device};

        const LNA: u8 = 0x05;
        const MIXER: u8 = 0x07;
        const VGA: u8 = 0x0c;
        const GAIN: u8 = 0x0f;
        // Bit 4 selects manual gain for the LNA and AGC for the mixer.
        const MODE: u8 = 0x10;
        let serial = *libairspy_rs::list_devices()
            .expect("list")
            .first()
            .expect("Airspy");
        for (options, expected) in [
            (&["-l", "9", "-m", "6", "-v", "10"][..], [MODE | 9, 6, 10]),
            (&[][..], [MODE | 1, 5, 5]),
        ] {
            let mut device = Device::open_serial(serial).expect("open");
            device.stop_rx().expect("standby");
            device.set_lna_agc(true).expect("enable LNA AGC");
            device.set_mixer_agc(true).expect("enable mixer AGC");
            drop(device);

            let mut config = capture_config(options);
            config.serial_number = Some(serial);
            let (device, _) =
                open_configured_device(&config, airspy_tools::open_device).expect("reopen");
            let actual = [
                device.r820t_read(LNA).expect("LNA") & (MODE | GAIN),
                device.r820t_read(MIXER).expect("mixer") & (MODE | GAIN),
                device.r820t_read(VGA).expect("VGA") & GAIN,
            ];
            device.set_linearity_gain(14).expect("restore manual mode");
            assert_eq!(actual, expected, "manual gains after AGC with {options:?}");
        }
    }

    #[test]
    fn unexpected_stop_fails_continuous_and_unfinished_captures() {
        for remaining in [None, Some(1), Some(0)] {
            let end = StopReason::classify(&capture_config(&[]), None, remaining, false, true);
            assert_eq!(end, StopReason::Unexpected(None));
            assert_eq!(end.status(true, 0), 1);
        }
    }

    #[test]
    fn reaching_sample_count_or_wav_cap_is_successful() {
        let mut config = capture_config(&["-w", "-n", "1"]);
        let cap = config.wav_params.max_data_bytes();
        for (bytes, expected) in [
            (cap, StopReason::SampleLimit),
            (cap + 4, StopReason::WavLimit),
        ] {
            config.bytes_to_xfer = bytes;
            for signal in [false, true] {
                let end = StopReason::classify(
                    &config,
                    Some(libairspy_rs::RxStopReason::Callback),
                    Some(0),
                    signal,
                    true,
                );
                assert_eq!(end, expected);
                assert_eq!(end.status(true, 0), 0);
            }
        }
    }

    #[test]
    fn loss_fails_even_a_completed_or_cancelled_capture() {
        for end in [
            StopReason::SampleLimit,
            StopReason::WavLimit,
            StopReason::Cancelled,
        ] {
            assert_eq!(end.status(true, 1), 1);
            assert_eq!(end.status(false, 0), 1);
        }
    }

    #[test]
    fn cancellation_allows_partial_capture_but_never_masks_output_failure() {
        let config = capture_config(&[]);
        for remaining in [None, Some(8192), Some(0)] {
            let clean = StopReason::classify(&config, None, remaining, true, true);
            assert_eq!(clean, StopReason::Cancelled);
            assert_eq!(clean.status(true, 0), 0);
            let failed = StopReason::classify(&config, None, remaining, true, false);
            assert_eq!(failed, StopReason::OutputFailed { signal: true });
            assert_eq!(failed.status(true, 0), 1);
        }
    }
}
