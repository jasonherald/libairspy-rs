//! Port of `airspy_rx.c`: capture samples to a file (or stdout) with
//! sample-type, rate, frequency, gain, packing, bias-T, and
//! sample-count controls, plus SDR#-compatible WAV output. Console
//! output and the runtime sequence track the C tool so the two can be
//! diffed; deviations from upstream bugs are documented inline.

use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use airspy_tools::rx::{
    FD_BUFFER_SIZE, RateTracker, apply_byte_budget, extend_sample_bytes, frame_count,
};
use airspy_tools::rx_cli::{Args, Config, build_config, print_verbose, usage};
use airspy_tools::wav::{
    WAV_MAX_DATA_BYTES, format_wav_time, wav_header_finalized, wav_header_placeholder,
};
use clap::Parser;
use libairspy_rs::commands::SampleType;
use libairspy_rs::stream::Transfer;
use libairspy_rs::{Device, Error};

/// The `0.000001f` Hz→MSPS factor in the C tool's verbose
/// `sample_rate -a` print (`airspy_rx.c` `main()`).
const HZ_TO_MSPS: f64 = 0.000_001;

/// One second — the C main loop's `sleep(1)` cadence.
const LOOP_SLEEP: std::time::Duration = std::time::Duration::from_secs(1);

/// `do_exit` in `airspy_rx.c`, flipped by the signal handler.
static DO_EXIT: AtomicBool = AtomicBool::new(false);

/// `context() failed: name (code)` — the C error-print pattern.
fn print_error(context: &str, err: &Error) {
    eprintln!("{context} failed: {} ({})", err.name(), err.code());
}

/// The callback-side state shared with the main loop — C's globals
/// (`fd`, the rate bookkeeping, `bytes_to_xfer`).
struct RxShared {
    writer: Option<Box<dyn Write + Send>>,
    tracker: RateTracker,
    /// Remaining byte budget: the `-n` limit, the WAV data cap, or
    /// both (minimum).
    remaining: Option<u64>,
    /// Reused per-block byte buffer.
    buf: Vec<u8>,
    /// Set when an output write failed — the capture is truncated and
    /// the exit status must be nonzero.
    write_failed: bool,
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
    started: Instant,
    sample_type: SampleType,
    packing: bool,
    transfer: &Transfer<'_>,
) -> bool {
    let mut state = lock_shared(shared);
    let state = &mut *state;
    let frames = frame_count(&transfer.samples, sample_type, packing);
    state
        .tracker
        .on_block(frames, started.elapsed().as_secs_f64());

    state.buf.clear();
    extend_sample_bytes(&mut state.buf, &transfer.samples);
    let bytes_to_write = apply_byte_budget(&mut state.remaining, state.buf.len());

    let Some(writer) = state.writer.as_mut() else {
        return false;
    };
    if writer.write_all(&state.buf[..bytes_to_write]).is_err() {
        // Recorded so the exit status reflects the truncated capture
        // (C's write-error stop keeps returning EXIT_SUCCESS).
        state.write_failed = true;
        return false;
    }
    // C: stop once the byte budget is exhausted.
    state.remaining != Some(0)
}

fn main() {
    airspy_tools::reset_sigpipe();
    let status = run_cli(std::env::args_os(), run).unwrap_or_else(|err| err.exit());
    std::process::exit(status);
}

/// Finish parsing and validation before allowing any USB or output setup.
fn run_cli(
    argv: impl IntoIterator<Item = std::ffi::OsString>,
    capture: impl FnOnce(&Config) -> i32,
) -> Result<i32, clap::Error> {
    let options = Args::try_parse_from(argv)?;
    let date_time = format_wav_time(&jiff::ZonedDateTime::now());
    let config = match build_config(&options, &date_time) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            usage();
            return Ok(1);
        }
    };
    if config.receive_wav {
        eprintln!("Receive wav file: {}", config.path);
    }
    if config.verbose {
        print_verbose(&config);
    }
    Ok(capture(&config))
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
        .set_sample_type(config.sample_type)
        .map_err(|err| print_error("airspy_set_sample_type()", &err))?;
    let rate = match device.select_samplerate(config.sample_rate_val) {
        Ok(rate) => rate,
        Err(Error::InvalidParam) => {
            eprintln!(
                "argument error: unsupported sample rate {} for {:?}",
                config.sample_rate_val, config.sample_type
            );
            return Err(());
        }
        Err(err) => {
            // The bias GPIO is independent of rate discovery. Honor OFF
            // on a radio error even though capture setup ends here.
            eprintln!("airspy_set_samplerate() failed: {err}");
            if !config.biast
                && let Err(bias_err) = device.disable_bias()
            {
                print_error("airspy_set_rf_bias()", &bias_err);
            }
            return Err(());
        }
    };
    if config.verbose {
        eprintln!("{}", format_samplerate(config, rate));
    }
    Ok(rate)
}

/// The verbose `sample_rate -a` line from C `main()`.
fn format_samplerate(config: &Config, wav_sample_per_sec: u32) -> String {
    format!(
        "sample_rate -a {} ({:.6} MSPS {})",
        config.sample_rate_val,
        f64::from(wav_sample_per_sec) * HZ_TO_MSPS,
        if config.wav_params.channels == 1 {
            "Real"
        } else {
            "IQ"
        }
    )
}

/// The `airspy_board_partid_serialno_read` call and serial print
/// from C `main()`.
fn print_device_serial(device: &Device) -> Result<(), ()> {
    match device.partid_serialno() {
        Ok(partid_serialno) => {
            eprintln!(
                "Device Serial Number: 0x{:08X}{:08X}",
                partid_serialno.serial_no[2], partid_serialno.serial_no[3]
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
fn open_configured_device(config: &Config) -> Result<(Device, u32), ()> {
    let open_result = match config.serial_number {
        Some(serial) => (Device::open_serial(serial), "airspy_open_sn()"),
        None => (Device::open(), "airspy_open()"),
    };
    let mut device = match open_result {
        (Ok(device), _) => device,
        (Err(err), context) => {
            print_error(context, &err);
            return Err(());
        }
    };

    if let Some(notice) = samplerate_notice(device.samplerates_inferred()) {
        eprintln!("{notice}");
    }
    let wav_sample_per_sec = configure_samplerate(&mut device, config)?;
    print_device_serial(&device)?;

    configure_receiver(config, |step| step.apply(&mut device))?;
    Ok((device, wav_sample_per_sec))
}

/// Create the capture output (C's fopen + `setvbuf`; `-` is stdout).
fn open_output(config: &Config) -> Result<Box<dyn Write + Send>, ()> {
    if config.path == "-" {
        return Ok(Box::new(std::io::BufWriter::with_capacity(
            FD_BUFFER_SIZE,
            std::io::stdout(),
        )));
    }
    if let Ok(file) = std::fs::File::create(&config.path) {
        Ok(Box::new(std::io::BufWriter::with_capacity(
            FD_BUFFER_SIZE,
            file,
        )))
    } else {
        eprintln!("Failed to open file: {}", config.path);
        Err(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureStep {
    Bias(bool),
    Packing(bool),
    PrepareRx,
    Linearity(u8),
    Sensitivity(u8),
    Manual { lna: u8, mixer: u8, vga: u8 },
}

impl CaptureStep {
    fn apply(self, device: &mut Device) -> Result<(), ()> {
        let (context, result) = match self {
            Self::Bias(on) => ("airspy_set_rf_bias()", device.set_rf_bias(on)),
            Self::Packing(packed) => ("airspy_set_packing()", device.set_packing(packed)),
            Self::PrepareRx => {
                return device.prepare_rx().map(|_| ()).map_err(|err| {
                    eprintln!("Could not prepare receiver: {err}");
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
// mode. Honor bias-off before any packing, shutdown or gain failure.
// Only enable power after all three have succeeded.
#[allow(clippy::cast_possible_truncation)] // build_config validates all gain ranges.
fn configure_receiver(
    config: &Config,
    mut apply: impl FnMut(CaptureStep) -> Result<(), ()>,
) -> Result<(), ()> {
    if !config.biast {
        apply(CaptureStep::Bias(false))?;
    }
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
    apply(gain)?;
    if config.biast {
        apply(CaptureStep::Bias(true))?;
    }
    Ok(())
}

/// The 1 Hz status loop from C `main()`: print the smoothed rate,
/// and — exactly as C does — flip `do_exit` when the `-n` byte budget
/// empties (C then reports "User cancel, exiting...", the same as a
/// signal stop).
fn stream_loop(device: &Device, shared: &Mutex<RxShared>) {
    while device.is_streaming() && !DO_EXIT.load(Ordering::SeqCst) {
        let (average_rate, exhausted) = {
            let state = lock_shared(shared);
            (state.tracker.average_rate, state.remaining == Some(0))
        };
        eprintln!(
            "Streaming at {:>5} MSPS",
            format!("{:.3}", average_rate * 1e-6)
        );
        if exhausted {
            // C: do_exit = true when the -n budget empties (the WAV
            // size cap uses the same mechanism).
            DO_EXIT.store(true, Ordering::SeqCst);
        } else {
            std::thread::sleep(LOOP_SLEEP);
        }
    }
}

/// The exit summary from C `main()`: cancel/exit message, total time
/// from the first packet, and the windowed average speed.
#[allow(clippy::cast_precision_loss)]
fn print_summary(config: &Config, shared: &Mutex<RxShared>, started: Instant) {
    if DO_EXIT.load(Ordering::SeqCst) {
        eprintln!("\nUser cancel, exiting...");
    } else {
        eprintln!("\nExiting...");
    }

    let (total_time, global_average_rate, rate_samples) = {
        let state = lock_shared(shared);
        (
            started.elapsed().as_secs_f64() - state.tracker.t_start.unwrap_or(0.0),
            state.tracker.global_average_rate,
            state.tracker.rate_samples,
        )
    };
    eprintln!("Total time: {total_time:5.4} s");
    if rate_samples > 0 {
        eprintln!(
            "Average speed {:2.4} MSPS {}",
            global_average_rate * 1e-6 / rate_samples as f32,
            if config.wav_params.channels == 2 {
                "IQ"
            } else {
                "Real"
            }
        );
    }
}

/// C writes the placeholder header before streaming (fwrite,
/// unchecked there; a failure here cannot produce a valid capture).
fn write_wav_placeholder(config: &Config, shared: &Mutex<RxShared>) -> Result<(), ()> {
    let mut state = lock_shared(shared);
    if let Some(writer) = state.writer.as_mut()
        && writer.write_all(&wav_header_placeholder()).is_err()
    {
        eprintln!("Failed to open file: {}", config.path);
        return Err(());
    }
    Ok(())
}

/// C traps INT/ILL/FPE/SEGV/TERM/ABRT; the ctrlc termination feature
/// covers the catchable INT/TERM (plus HUP), so a SIGTERM still
/// finalizes the WAV header.
fn install_signal_handler() {
    let handler = ctrlc::set_handler(|| {
        eprintln!("Caught signal, exiting...");
        DO_EXIT.store(true, Ordering::SeqCst);
    });
    if handler.is_err() {
        eprintln!("Failed to install signal handler");
    }
}

/// Failure cleanup once the output (and possibly the stream) exists:
/// stop, drop the device, and finalize so a `-w` capture keeps a
/// valid header. Deviation: C exits from these paths leaving the
/// placeholder header unwritten.
fn abort_stream(
    mut device: Device,
    config: &Config,
    shared: &Mutex<RxShared>,
    wav_sample_per_sec: u32,
) -> i32 {
    if let Err(err) = device.stop_rx() {
        print_error("airspy_stop_rx()", &err);
    }
    drop(device);
    finalize_output(config, shared, wav_sample_per_sec);
    1
}

/// Open, configure, stream and report the result.
#[allow(clippy::cast_precision_loss)]
fn run(config: &Config) -> i32 {
    let Ok((mut device, wav_sample_per_sec)) = open_configured_device(config) else {
        return 1;
    };
    let Ok(writer) = open_output(config) else {
        return 1;
    };

    // The -n byte budget, additionally capped at the RIFF size limit
    // for WAV output so the finalized header stays representable
    // (deviation: C wraps its uint32_t sizes past 4 GiB).
    let limit = config.limit_num_samples.then_some(config.bytes_to_xfer);
    let remaining = if config.receive_wav {
        Some(limit.map_or(WAV_MAX_DATA_BYTES, |b| b.min(WAV_MAX_DATA_BYTES)))
    } else {
        limit
    };
    let shared = Arc::new(Mutex::new(RxShared {
        writer: Some(writer),
        tracker: RateTracker::new(wav_sample_per_sec as f32),
        remaining,
        buf: Vec::new(),
        write_failed: false,
    }));

    if config.receive_wav && write_wav_placeholder(config, &shared).is_err() {
        return 1;
    }
    install_signal_handler();

    let started = Instant::now();
    let callback_shared = Arc::clone(&shared);
    let (sample_type, packing) = (config.sample_type, config.packing);
    if let Err(err) = device.start_rx(move |transfer| {
        on_transfer(&callback_shared, started, sample_type, packing, &transfer)
    }) {
        print_error("airspy_start_rx()", &err);
        return abort_stream(device, config, &shared, wav_sample_per_sec);
    }

    // C sets the frequency after starting the stream. On failure C
    // exits leaving the WAV placeholder header unwritten (an unusable
    // file); deviation: stop the stream and finalize the output so
    // whatever was captured stays readable.
    if let Err(err) = device.set_freq(config.freq_hz) {
        print_error("airspy_set_freq()", &err);
        return abort_stream(device, config, &shared, wav_sample_per_sec);
    }

    eprintln!("Stop with Ctrl-C");
    std::thread::sleep(LOOP_SLEEP);
    stream_loop(&device, &shared);
    let exit_requested = DO_EXIT.load(Ordering::SeqCst);
    // C's is_streaming stays true after the callback stops the
    // stream, so its loop always leaves via the budget branch and a
    // completed -n capture prints "User cancel, exiting...". Our
    // flag reflects the real stream state, so mirror C's message
    // path explicitly when the byte budget drove the stop
    // (hardware-verified against the C tool).
    if lock_shared(&shared).remaining == Some(0) {
        DO_EXIT.store(true, Ordering::SeqCst);
    }
    print_summary(config, &shared, started);

    if let Err(err) = device.stop_rx() {
        print_error("airspy_stop_rx()", &err);
    }
    drop(device);

    let output_ok = finalize_output(config, &shared, wav_sample_per_sec);
    // Check after joining the consumer so the final write is accounted for.
    let remaining = lock_shared(&shared).remaining;
    let status = capture_status(output_ok, remaining, exit_requested);
    eprintln!("done");
    status
}

/// Normal stops are a signal, the `-n` limit or the WAV size cap.
/// An open-ended capture has no byte limit and should run until signalled.
fn capture_status(output_ok: bool, remaining: Option<u64>, exit_requested: bool) -> i32 {
    if !output_ok {
        return 1;
    }
    if !exit_requested && remaining != Some(0) {
        eprintln!("Capture incomplete: RX stopped unexpectedly");
        return 1;
    }
    0
}

/// The end-of-main file handling: flush and close the stream, then
/// for WAV captures rewrite the header with the real sizes (C's
/// `ftell` + rewind + `fwrite`).
fn finalize_output(config: &Config, shared: &Mutex<RxShared>, wav_sample_per_sec: u32) -> bool {
    let (writer, write_failed) = {
        let mut state = lock_shared(shared);
        (state.writer.take(), state.write_failed)
    };
    let mut ok = !write_failed;
    if write_failed {
        eprintln!("Failed to write file: {}", config.path);
    }
    if let Some(mut writer) = writer
        && writer.flush().is_err()
    {
        eprintln!("Failed to write file: {}", config.path);
        ok = false;
    }

    if config.receive_wav
        && let Err(message) = rewrite_wav_header(config, wav_sample_per_sec)
    {
        eprintln!("{message}");
        ok = false;
    }
    ok
}

/// Reopen the finished capture and overwrite the 44-byte header.
/// The streaming budget keeps `-w` files inside the RIFF limit, so
/// an unrepresentable size here (deviation: C wrapped its `uint32_t`
/// `ftell` position and wrote corrupt fields) can only mean outside
/// interference — refuse to finalize rather than truncate.
fn rewrite_wav_header(config: &Config, wav_sample_per_sec: u32) -> Result<(), String> {
    let fail = || format!("Failed to write file: {}", config.path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&config.path)
        .map_err(|_| fail())?;
    let len = file.metadata().map_err(|_| fail())?.len();
    let Ok(file_pos) = u32::try_from(len) else {
        return Err(format!(
            "{} exceeds the 4 GiB WAV size limit; header left unfinalized",
            config.path
        ));
    };
    let header = wav_header_finalized(file_pos, &config.wav_params, wav_sample_per_sec);
    file.seek(SeekFrom::Start(0)).map_err(|_| fail())?;
    file.write_all(&header).map_err(|_| fail())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Args, CaptureStep, Config, Error, RateDevice, SampleType, build_config, capture_status,
        configure_receiver, configure_samplerate, format_samplerate, rewrite_wav_header, run_cli,
        wav_header_placeholder,
    };
    use clap::Parser;

    #[test]
    fn invalid_unsigned_options_never_reach_capture_setup() {
        let mut starts = 0;
        let mut invoke = |flag: &str, input: &str| {
            let args = ["airspy_rx", "-r", "-", flag, input].map(Into::into);
            run_cli(args, |_| {
                starts += 1;
                0
            })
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

    fn capture_config(options: &[&str]) -> Config {
        let args = Args::try_parse_from(
            ["airspy_rx", "-r", "-"]
                .into_iter()
                .chain(options.iter().copied()),
        )
        .expect("parse");
        build_config(&args, "").expect("configuration")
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

    fn check_wav_rate(
        config: &mut Config,
        path: &std::path::Path,
        selected: u32,
        expected_hz: u32,
        frame_bytes: u32,
    ) {
        config.path = path.to_str().expect("fixture path").to_owned();
        std::fs::write(path, wav_header_placeholder()).expect("placeholder");
        rewrite_wav_header(config, selected).expect("finalize");
        let header = std::fs::read(path).expect("header");
        // t_FormatChunk.dwSamplesPerSec and dwAvgBytesPerSec.
        assert_eq!(header[24..28], expected_hz.to_le_bytes());
        assert_eq!(header[28..32], (expected_hz * frame_bytes).to_le_bytes());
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
        let directory = tempfile::tempdir().expect("output directory");
        let path = directory.path().join("capture.wav");
        // The same firmware entries yield different frame rates in IQ
        // and real modes. RAW uses the real rates and disallows WAV.
        let iq = [6_000_000_u32, 3_000_000];
        let real = [12_000_000_u32, 6_000_000];
        for (format, rates, label, frame_bytes) in [
            ("0", iq, "IQ", Some(8)),
            ("1", real, "Real", Some(4)),
            ("2", iq, "IQ", Some(4)),
            ("3", real, "Real", Some(2)),
            ("4", real, "Real", Some(2)),
            ("5", real, "Real", None),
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
                    let mut config = build_config(&args, "").expect("config");
                    let mut device = ScriptedRates {
                        reply: Some(Ok(hz)),
                        ..Default::default()
                    };
                    let selected = configure_samplerate(&mut device, &config).expect("set");
                    assert_eq!(device.format, Some(config.sample_type));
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
                        check_wav_rate(&mut config, &path, selected, hz, bytes);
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
        use CaptureStep::{Bias, Linearity, Manual, PrepareRx, Sensitivity};

        for (options, expected) in [
            (
                &[][..],
                [
                    Bias(false),
                    PrepareRx,
                    Manual {
                        lna: 1,
                        mixer: 5,
                        vga: 5,
                    },
                ],
            ),
            (
                &["-l", "9", "-m", "6", "-v", "10"][..],
                [
                    Bias(false),
                    PrepareRx,
                    Manual {
                        lna: 9,
                        mixer: 6,
                        vga: 10,
                    },
                ],
            ),
            (
                &["-b", "1", "-g", "14"][..],
                [PrepareRx, Linearity(14), Bias(true)],
            ),
            (&["-h", "11"][..], [Bias(false), PrepareRx, Sensitivity(11)]),
        ] {
            let mut settings = Vec::new();
            configure_receiver(&capture_config(options), |setting| {
                settings.push(setting);
                Ok(())
            })
            .expect("configure");
            assert_eq!(settings, expected);
        }
    }

    #[test]
    fn setup_failure_preserves_bias_off_and_prevents_bias_on() {
        use CaptureStep::{Bias, Linearity, Packing, PrepareRx};

        for options in [&[][..], &["-b", "0"], &["-b", "1"]] {
            let args = [options, &["-p", "1", "-g", "14"]].concat();
            let config = capture_config(&args);
            for failed in [Packing(true), PrepareRx, Linearity(14)] {
                let mut calls = Vec::new();
                let result = configure_receiver(&config, |step| {
                    calls.push(step);
                    if step == failed { Err(()) } else { Ok(()) }
                });
                assert!(result.is_err());
                assert_eq!(calls.last(), Some(&failed));
                assert!(!calls.contains(&Bias(true)));
                assert_eq!(calls.first() == Some(&Bias(false)), !config.biast);
            }
        }
    }

    #[test]
    fn default_packing_retry_follows_bias_off_and_precedes_bias_on() {
        use CaptureStep::{Bias, PrepareRx};

        for options in [&[][..], &["-b", "0"], &["-b", "1"]] {
            let config = capture_config(options);
            let mut calls = Vec::new();
            let result = configure_receiver(&config, |step| {
                calls.push(step);
                if step == PrepareRx { Err(()) } else { Ok(()) }
            });
            assert!(result.is_err());
            if config.biast {
                assert_eq!(calls, [PrepareRx]);
            } else {
                assert_eq!(calls, [Bias(false), PrepareRx]);
            }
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
            let (device, _) = open_configured_device(&config).expect("reopen");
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
        assert_eq!(capture_status(true, None, false), 1);
        assert_eq!(capture_status(true, Some(1), false), 1);
    }

    #[test]
    fn reaching_sample_count_or_wav_cap_is_successful() {
        assert_eq!(capture_status(true, Some(0), false), 0);
        assert_eq!(capture_status(true, Some(0), true), 0);
    }

    #[test]
    fn cancellation_allows_partial_capture_but_never_masks_output_failure() {
        assert_eq!(capture_status(true, None, true), 0);
        assert_eq!(capture_status(true, Some(8192), true), 0);
        assert_eq!(capture_status(false, Some(8192), true), 1);
        assert_eq!(capture_status(false, Some(0), false), 1);
    }
}
