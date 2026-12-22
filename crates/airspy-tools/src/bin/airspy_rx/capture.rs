//! Ownership of RX and bias power in the capture tool. The library
//! leaves bias control entirely to the application.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use airspy_tools::rx_diagnostic;
use libairspy_rs::stream::MAX_RX_BACKLOG_BLOCKS;
use libairspy_rs::{Device, Error};

use super::{
    Config, Destination, LOOP_SLEEP, RATE_TO_MSPS, RateTracker, RxShared, Transfer, capture_status,
    finalize_output, lock_shared, on_transfer, print_error, print_summary, wav_header_placeholder,
};

/// Discard at least 1/100 s (10 ms) of output frames after setup. On the
/// R2 the first transfer can include ADC startup and tuner calibration.
/// Use the selected rate and delivered frames, independent of host timing.
const SETTLING_INTERVALS_PER_SECOND: u32 = 100;

/// Bias is enabled with RX running. Allow one additional transfer for
/// the firmware's 32 KiB ADC buffer (`airspy_m4/adchs.h`), smaller than
/// either a packed or unpacked host transfer.
const BIAS_DRAIN_BLOCKS: usize = MAX_RX_BACKLOG_BLOCKS + 1;

pub(super) trait Radio {
    fn start(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<(), Error>;
    fn tune(&mut self, hz: u32) -> Result<(), Error>;
    fn bias(&mut self, enabled: bool) -> Result<(), Error>;
    fn streaming(&mut self) -> bool;
    fn stop(&mut self) -> Result<(), Error>;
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

    fn stop(&mut self) -> Result<(), Error> {
        self.stop_rx()
    }
}

struct Session<R: Radio> {
    radio: R,
    accepting: Arc<AtomicBool>,
    bias_pending: bool,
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
        started: Instant,
        interrupted: &AtomicBool,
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

        let (sample_type, packing) = (config.stream_sample_type(), config.packing);
        let accepting = Arc::clone(&self.accepting);
        let mut backlog = if config.biast { BIAS_DRAIN_BLOCKS } else { 0 };
        self.radio
            .start(move |transfer| {
                if !accepting.load(Ordering::Acquire) {
                    return true;
                }
                // Even the last sample acquired before bias ON must clear
                // the pipeline before any frames count toward settling.
                if backlog > 0 {
                    backlog -= 1;
                    return true;
                }
                on_transfer(&shared, started, sample_type, packing, &transfer)
            })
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

    fn stream_loop(&mut self, shared: &Mutex<RxShared>, interrupted: &AtomicBool) {
        while !interrupted.load(Ordering::SeqCst) && self.radio.streaming() {
            // A full stderr can block indefinitely. Never print while we
            // may own power, or wait on a callback holding the writer lock.
            if !self.bias_pending
                && let Ok(state) = shared.try_lock()
            {
                let rate = state.tracker.average_rate * RATE_TO_MSPS;
                drop(state);
                rx_diagnostic!("Streaming at {rate:>5.3} MSPS");
            }
            std::thread::sleep(LOOP_SLEEP);
        }
    }

    fn shutdown(mut self) -> bool {
        self.accepting.store(false, Ordering::Release);
        // Retry a failed OFF before stop_rx can block joining a writer.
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
        if let Err(err) = &stop {
            print_error("airspy_stop_rx()", err);
        }
        bias.is_ok() && stop.is_ok()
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

#[allow(clippy::cast_precision_loss)]
fn prepare_output(
    config: &Config,
    mut destination: Destination,
    rate: u32,
) -> Result<RxShared, ()> {
    let limit = config.limit_num_samples.then_some(config.bytes_to_xfer);
    let remaining = if let Destination::Wav(buffer) = &mut destination {
        // No samples are buffered yet. Write directly so an unsuccessful
        // placeholder is never retried by BufWriter on drop.
        let file = buffer.get_mut();
        file.write_all(&wav_header_placeholder())
            .and_then(|()| file.flush())
            .map_err(|err| {
                rx_diagnostic!("Failed to write WAV header to {}: {err}", config.path);
            })?;
        let cap = config.wav_params.max_data_bytes();
        Some(limit.unwrap_or(cap).min(cap))
    } else {
        limit
    };
    Ok(RxShared {
        destination: Some(destination),
        tracker: RateTracker::new(rate as f32),
        settling_frames: rate.div_ceil(SETTLING_INTERVALS_PER_SECOND),
        remaining,
        buf: Vec::new(),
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
    install_handler: impl FnOnce() -> Result<(), ()>,
) -> Result<Arc<Mutex<RxShared>>, ()> {
    validate_output_rate(config, rate).map_err(|message| rx_diagnostic!("{message}"))?;

    // Opening a FIFO can block waiting for a reader. Leave the default
    // signal dispositions in place until output setup returns. Our handler
    // only sets a flag and cannot cancel a blocking open.
    let output = prepare_output(config, open(config)?, rate)?;
    let shared = Arc::new(Mutex::new(output));
    rx_diagnostic!("Stop with Ctrl-C");
    if install_handler().is_err() {
        // Replace the WAV placeholder with a valid empty header.
        finalize_output(config, &shared, rate);
        return Err(());
    }
    Ok(shared)
}

pub(super) fn record(
    radio: impl Radio,
    config: &Config,
    rate: u32,
    open: impl FnOnce(&Config) -> Result<Destination, ()>,
    install_handler: impl FnOnce() -> Result<(), ()>,
    interrupted: &AtomicBool,
) -> i32 {
    let Ok(shared) = setup_capture(config, rate, open, install_handler) else {
        return 1;
    };
    let mut session = Session {
        radio,
        accepting: Arc::default(),
        bias_pending: false,
    };
    let started = Instant::now();
    let setup = if interrupted.load(Ordering::SeqCst) {
        Ok(())
    } else {
        session.start(config, Arc::clone(&shared), started, interrupted)
    };
    if setup.is_ok() && !interrupted.load(Ordering::SeqCst) {
        session.stream_loop(&shared, interrupted);
    }

    // A signal during teardown must not hide an unexpected stream end.
    let cancelled = interrupted.load(Ordering::SeqCst);
    let stopped = session.shutdown();
    let output_ok = finalize_output(config, &shared, rate);
    if let Err(error) = setup {
        match error {
            SetupError::Command(name, err) => print_error(name, &err),
            SetupError::Stopped => rx_diagnostic!("RX stopped during setup"),
        }
        return 1;
    }
    let remaining = lock_shared(&shared).remaining;
    let ok = stopped && output_ok;
    // C prints "User cancel" on budget exhaustion too. Preserve the text
    // without treating a completed budget as a signal for the exit status.
    let show_cancel = cancelled || (ok && remaining == Some(0));
    print_summary(config, &shared, started, show_cancel);
    let status = capture_status(ok, remaining, cancelled);
    rx_diagnostic!("done");
    status
}

#[cfg(test)]
#[path = "capture/tests.rs"]
mod tests;
