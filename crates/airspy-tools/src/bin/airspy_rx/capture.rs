//! Ownership of RX and bias power in the capture tool. The library
//! leaves bias control entirely to the application.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::Thread;
use std::time::{Duration, Instant};

use airspy_tools::rx_diagnostic;
use libairspy_rs::stream::MAX_RX_BACKLOG_BLOCKS;
use libairspy_rs::{Device, Error, RxStopReason};

use super::{
    Config, Destination, LOOP_SLEEP, RATE_TO_MSPS, RateTracker, RxShared, Transfer,
    finalize_output, frame_unit, on_transfer, print_error, report_capture, writer::Writer,
};

#[path = "capture/end.rs"]
mod end;
use end::ReceiverStop;
pub(super) use end::StopReason;

/// Discard at least 1/100 s (10 ms) of output frames after setup. On the
/// R2 the first transfer can include ADC startup and tuner calibration.
/// Use the selected rate and delivered frames, independent of host timing.
const SETTLING_INTERVALS_PER_SECOND: u32 = 100;

/// Bias is enabled with RX running. Allow one additional transfer for
/// the firmware's 32 KiB ADC buffer (`airspy_m4/adchs.h`), smaller than
/// either a packed or unpacked host transfer.
const BIAS_DRAIN_BLOCKS: usize = MAX_RX_BACKLOG_BLOCKS + 1;

pub(super) trait Radio {
    /// A radio drops `callback` once it will not call it again, and
    /// has recorded by then why its stream ended, as `Device::start_rx`
    /// does. [`DeliveryEnd`] depends on both.
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error>;
    fn tune(&mut self, hz: u32) -> Result<(), Error>;
    fn bias(&mut self, enabled: bool) -> Result<(), Error>;
    fn streaming(&mut self) -> bool;
    fn stop(&mut self) -> ReceiverStop;
}

impl Radio for Device {
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        self.start_rx(callback)
    }

    fn tune(&mut self, hz: u32) -> Result<(), Error> {
        self.set_freq(hz)
    }

    fn bias(&mut self, enabled: bool) -> Result<(), Error> {
        self.set_rf_bias(enabled)
    }

    fn streaming(&mut self) -> bool {
        self.is_streaming()
    }

    fn stop(&mut self) -> ReceiverStop {
        let stop_error = self.stop_rx().err();
        // Read the report after the join, when cleanup flags are final.
        let Some(end) = self.rx_termination() else {
            return ReceiverStop {
                stop_error,
                ..ReceiverStop::default()
            };
        };
        ReceiverStop {
            reason: Some(end.reason),
            stop_error,
            off_error: end.receiver_off_error,
            worker_panicked: end.worker_panicked,
            drain_timed_out: end.drain_timed_out,
        }
    }
}

/// A handle to the stop flag that the RX callback can keep, such as a
/// `&'static AtomicBool` or an `Arc<AtomicBool>`.
pub(super) trait StopFlag: Deref<Target = AtomicBool> + Clone + Send + 'static {}

impl<T: Deref<Target = AtomicBool> + Clone + Send + 'static> StopFlag for T {}

/// Tells the capture's owner that the callback will not run again. The
/// RX callback owns one, and dropping it says so: the driver lets go of
/// the callback when its consumer thread ends, whatever ended RX.
///
/// The callback does not wake the owner itself when it returns `false`.
/// The driver records why a stream ended only after that return, and it
/// keeps the first cause. An owner woken from inside the callback could
/// stop RX before then. A capture that had reached its count would then
/// report a requested stop with no signal behind it, which counts as
/// incomplete.
///
/// Unlike `airspy_rx.c`, whose main loop looks at the stream once a
/// second and learns nothing in between. There a capture that has
/// reached its sample count goes on for the rest of that second: the
/// tool exits later and `Total time` counts the wait. This tool would
/// also keep bias power on for it (#240).
struct DeliveryEnd {
    ended: Arc<AtomicBool>,
    owner: Thread,
}

impl Drop for DeliveryEnd {
    fn drop(&mut self) {
        // The flag first: the woken owner reads it.
        self.ended.store(true, Ordering::SeqCst);
        self.owner.unpark();
    }
}

struct Session<R: Radio> {
    radio: R,
    accepting: Arc<AtomicBool>,
    bias_pending: bool,
    /// Set by [`DeliveryEnd`].
    ended: Arc<AtomicBool>,
}

enum SetupError {
    Command(&'static str, Error),
    Stopped,
}

impl<R: Radio> Session<R> {
    fn start(
        &mut self,
        config: &Config,
        shared: Arc<Mutex<RxShared>>,
        elapsed: impl Fn() -> Duration + Send + 'static,
        interrupted: &impl StopFlag,
    ) -> Result<(), SetupError> {
        // Unlike airspy_rx.c, tune in confirmed standby before start_rx
        // can queue any sample transfers. The firmware saves priv->freq and
        // restores it after tuner calibration (common/r820t.c, r820t_init).
        self.radio
            .tune(config.freq_hz)
            .map_err(|err| SetupError::Command("airspy_set_freq()", err))?;
        if interrupted.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.start_rx(config, shared, elapsed, interrupted)
            .map_err(|err| SetupError::Command("airspy_start_rx()", err))?;

        if interrupted.load(Ordering::SeqCst) {
            return Ok(());
        }
        if !self.radio.streaming() {
            return Err(SetupError::Stopped);
        }
        if config.biast && !interrupted.load(Ordering::SeqCst) {
            // A failed status stage does not prove that the GPIO stayed off.
            self.bias_pending = true;
            self.radio
                .bias(true)
                .map_err(|err| SetupError::Command("airspy_set_rf_bias(true)", err))?;
        }
        if !interrupted.load(Ordering::SeqCst) {
            self.accepting.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Start RX with the capture's callback. It passes blocks on once
    /// the session accepts them. When the radio lets go of it, its
    /// [`DeliveryEnd`] wakes the owner: the thread that calls this,
    /// which also runs `stream_loop`.
    fn start_rx(
        &mut self,
        config: &Config,
        shared: Arc<Mutex<RxShared>>,
        elapsed: impl Fn() -> Duration + Send + 'static,
        interrupted: &impl StopFlag,
    ) -> Result<(), Error> {
        let (sample_type, packing) = (config.stream_sample_type(), config.packing);
        let end = DeliveryEnd {
            ended: Arc::clone(&self.ended),
            owner: std::thread::current(),
        };
        let accepting = Arc::clone(&self.accepting);
        let stopping = interrupted.clone();
        let mut backlog = if config.biast { BIAS_DRAIN_BLOCKS } else { 0 };
        let mut started = false;
        self.radio.start(move |transfer| {
            // Owned for its `Drop` alone.
            let _ = &end;
            if !accepting.load(Ordering::Acquire) {
                return true;
            }
            // Even the last sample acquired before bias ON must clear
            // the pipeline before any frames count toward settling.
            if backlog > 0 {
                backlog -= 1;
                return true;
            }
            // After a stop request the owner closes the gate only
            // once it wakes. A block in flight until then must not
            // start the output.
            if !started && stopping.load(Ordering::SeqCst) {
                return true;
            }
            started = true;
            on_transfer(&shared, elapsed(), sample_type, packing, &transfer)
        })
    }

    fn stream_loop(
        &mut self,
        shared: &Mutex<RxShared>,
        interrupted: &AtomicBool,
        unit: &str,
        mut pause: impl FnMut(),
    ) {
        while !self.over(interrupted) && self.radio.streaming() {
            // Never print while we may own power.
            if !self.bias_pending
                && let Some(line) = progress(shared, unit)
            {
                rx_diagnostic!("{line}");
            }
            // The signal handler and the end of delivery wake the owner
            // before the second is over. Their flags are authoritative
            // even if a wake was consumed by I/O.
            if !self.over(interrupted) {
                pause();
            }
        }
    }

    /// Whether the owner has been told that the capture is over: by a
    /// stop request, or by the release of the callback. A wake can be
    /// used up by I/O before the owner waits, so the owner reads these
    /// flags and does not count on the wake.
    fn over(&self, interrupted: &AtomicBool) -> bool {
        interrupted.load(Ordering::SeqCst) || self.ended.load(Ordering::SeqCst)
    }

    fn shutdown(mut self) -> (Option<RxStopReason>, bool) {
        self.accepting.store(false, Ordering::Release);
        // Retry a failed OFF before stop_rx joins the driver callback.
        // Drop makes one final attempt after stop if both requests failed.
        // Complete all power commands before writing any diagnostics.
        let bias = self.disable_bias();
        let retry = self.disable_bias();
        let stop = self.radio.stop();
        drop(self);
        if let Err(err) = &bias {
            print_error("airspy_set_rf_bias(false)", err);
        }
        if let Err(err) = &retry {
            print_error("airspy_set_rf_bias(false) retry", err);
        }
        let receiver_ok = stop.report_cleanup();
        (stop.reason, bias.is_ok() && receiver_ok)
    }

    fn disable_bias(&mut self) -> Result<(), Error> {
        if self.bias_pending {
            self.radio.bias(false)?;
            self.bias_pending = false;
        }
        Ok(())
    }
}

impl<R: Radio> Drop for Session<R> {
    fn drop(&mut self) {
        // Retry an unconfirmed OFF after receiver shutdown. Also cover
        // unwinding while powered. Never panic on a broken diagnostic pipe.
        if let Err(err) = self.disable_bias() {
            rx_diagnostic!("Bias power may still be enabled: {err}");
        }
    }
}

/// The progress line of this look at the stream, if the callback is not
/// at work on the shared state. The lock is released before the line is
/// printed.
fn progress(shared: &Mutex<RxShared>, unit: &str) -> Option<String> {
    let state = shared.try_lock().ok()?;
    progress_line(&state, unit)
}

/// `Streaming at %5s MSPS` in the C main loop, with the driver's loss
/// total once there is one.
///
/// Unlike `airspy_rx.c`, there is no line until a rate has been
/// measured. C starts `average_rate` at the nominal rate and prints it
/// from the first second on, so its first line can show a number that
/// nothing measured. This port also printed that number before the
/// first sample, and for as long as a file took to be truncated or
/// created (#240).
fn progress_line(state: &RxShared, unit: &str) -> Option<String> {
    let rate = state.tracker.measured_rate()? * RATE_TO_MSPS;
    Some(match state.dropped_frames {
        0 => format!("Streaming at {rate:>5.3} MSPS"),
        dropped => format!("Streaming at {rate:>5.3} MSPS, dropped {dropped} {unit}"),
    })
}

#[allow(clippy::cast_precision_loss)]
fn prepare_output(config: &Config, destination: Destination, rate: u32) -> Result<RxShared, ()> {
    let limit = config.limit_num_samples.then_some(config.bytes_to_xfer);
    let remaining = if matches!(destination, Destination::Wav(_)) {
        let cap = config.wav_params.max_data_bytes();
        Some(limit.unwrap_or(cap).min(cap))
    } else {
        limit
    };
    let writer = Writer::start(destination).map_err(|err| {
        rx_diagnostic!("Failed to prepare output {}: {err}", config.path);
    })?;
    Ok(RxShared {
        writer: Some(writer),
        tracker: RateTracker::new(rate as f32),
        dropped_frames: 0,
        settling_frames: rate.div_ceil(SETTLING_INTERVALS_PER_SECOND),
        remaining,
        write_error: None,
    })
}

/// Check the resolved output Hz, which can differ from the requested index.
fn validate_output_rate(config: &Config, rate: u32) -> Result<(), String> {
    if config.receive_wav
        && let Err(reason) = config.wav_params.byte_rate(rate)
    {
        return Err(format!(
            "{reason} ({rate} Hz, {} bytes per frame). Select a lower sample rate.",
            config.wav_params.block_align()
        ));
    }
    Ok(())
}

fn setup_capture(
    config: &Config,
    rate: u32,
    open: impl FnOnce(&Config) -> Result<Destination, ()>,
    install_handler: impl FnOnce() -> std::io::Result<()>,
) -> Result<Arc<Mutex<RxShared>>, ()> {
    validate_output_rate(config, rate).map_err(|message| rx_diagnostic!("{message}"))?;

    // Opening a FIFO can block waiting for a reader. Leave the default
    // signal dispositions in place until output setup returns. Our handler
    // only sets a flag and cannot cancel a blocking open.
    let output = prepare_output(config, open(config)?, rate)?;
    let shared = Arc::new(Mutex::new(output));
    if let Err(err) = install_handler() {
        // Replace the WAV placeholder with a valid empty header.
        finalize_output(config, &shared, rate, None);
        rx_diagnostic!("Failed to install signal handler: {err}");
        return Err(());
    }
    rx_diagnostic!("Stop with Ctrl-C");
    Ok(shared)
}

pub(super) fn record(
    radio: impl Radio,
    config: &Config,
    rate: u32,
    open: impl FnOnce(&Config) -> Result<Destination, ()>,
    install_handler: impl FnOnce() -> std::io::Result<()>,
    interrupted: &impl StopFlag,
) -> i32 {
    let Ok(shared) = setup_capture(config, rate, open, install_handler) else {
        return 1;
    };
    let started = Instant::now();
    record_prepared(
        radio,
        config,
        rate,
        &shared,
        interrupted,
        move || started.elapsed(),
        // `sleep(1)` in the C main loop, which a wake cuts short.
        || std::thread::park_timeout(LOOP_SLEEP),
    )
}

fn record_prepared(
    radio: impl Radio,
    config: &Config,
    rate: u32,
    shared: &Arc<Mutex<RxShared>>,
    interrupted: &impl StopFlag,
    elapsed: impl Fn() -> Duration + Clone + Send + 'static,
    pause: impl FnMut(),
) -> i32 {
    let mut session = Session {
        radio,
        accepting: Arc::default(),
        bias_pending: false,
        ended: Arc::default(),
    };
    let setup = if interrupted.load(Ordering::SeqCst) {
        Ok(())
    } else {
        session.start(config, Arc::clone(shared), elapsed.clone(), interrupted)
    };
    if setup.is_ok() && !interrupted.load(Ordering::SeqCst) {
        session.stream_loop(shared, interrupted, frame_unit(config), pause);
    }

    // Freeze both the signal and elapsed time before shutdown. A late
    // signal or a slow flush must not change the reported stop.
    let signal = interrupted.load(Ordering::SeqCst);
    let duration = elapsed();
    let (receiver, cleanup_ok) = session.shutdown();
    let output_ok = finalize_output(config, shared, rate, Some(&**interrupted));
    if let Err(error) = setup {
        match error {
            SetupError::Command(name, err) => print_error(name, &err),
            SetupError::Stopped => rx_diagnostic!("RX stopped during setup"),
        }
        return 1;
    }
    let remaining = super::lock_shared(shared).remaining;
    let reason = StopReason::classify(config, receiver, remaining, signal, output_ok);
    let status = report_capture(config, shared, duration, reason, cleanup_ok);
    if status == 0 {
        rx_diagnostic!("done");
    }
    status
}

#[cfg(test)]
#[path = "capture/tests.rs"]
mod tests;
