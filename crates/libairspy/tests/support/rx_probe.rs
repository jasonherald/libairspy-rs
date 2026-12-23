//! One measurement protocol for the paced unit test and the USB integration test.

use super::{Device, RxStopReason, SampleType, Samples};
use std::io::{self, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(super) const IQ_HZ: u32 = 10_000_000;
// Unpacked Int16 IQ has two 16-bit components per frame.
pub(super) const FRAMES: u32 = 65_536;
pub(super) const PAUSE: Duration = Duration::from_millis(500);
pub(super) const STEADY: u32 = 256;
// Allow the eight queued blocks and the subsequent loss report to arrive
// before beginning the recovery measurement.
pub(super) const PRESSURE: u32 = 64;
pub(super) const TOTAL: u32 = STEADY * 2 + PRESSURE;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Window {
    pub elapsed: Duration,
    pub frames: u32,
    pub dropped: u64,
}

impl Window {
    fn rate_hz(self) -> f64 {
        f64::from(self.frames) / self.elapsed.as_secs_f64()
    }

    pub fn sustained(self) -> bool {
        !self.elapsed.is_zero() && self.dropped == 0 && self.rate_hz() > f64::from(IQ_HZ) * 0.9
    }
}

#[derive(Default)]
pub(super) struct Probe {
    previous: Option<Instant>,
    pub blocks: u32,
    pub windows: [Window; 3],
}

impl Probe {
    // The first callback establishes time zero. Keep its loss report,
    // but only count frames with a corresponding delivery interval.
    pub fn record(&mut self, now: Instant, dropped: u64) {
        let Some(previous) = self.previous.replace(now) else {
            self.windows[0].dropped = dropped;
            return;
        };
        let [baseline, pressure, recovery] = &mut self.windows;
        let window = if self.blocks < STEADY {
            baseline
        } else if self.blocks < STEADY + PRESSURE {
            pressure
        } else {
            recovery
        };
        window.elapsed += now.duration_since(previous);
        window.frames += FRAMES;
        window.dropped += dropped;
        self.blocks += 1;
    }
}

pub(super) fn measure(device: &mut Device) -> Result<[Window; 3], String> {
    let (send, receive) = mpsc::sync_channel(1);
    let mut probe = Probe::default();
    device
        .start_rx(move |transfer| {
            let now = Instant::now();
            assert_eq!(transfer.sample_type, SampleType::Int16Iq);
            assert!(
                matches!(transfer.samples, Samples::Int16(iq) if iq.len() == FRAMES as usize * 2)
            );
            probe.record(now, transfer.dropped_samples);
            if probe.blocks == STEADY {
                std::thread::sleep(PAUSE);
            }
            if probe.blocks == TOTAL {
                let _ = send.send(probe.windows);
                return false;
            }
            true
        })
        .map_err(|error| format!("start RX failed: {error}"))?;
    let result = receive.recv_timeout(Duration::from_secs(15));
    let stopped = device.stop_rx();
    let end = device.rx_termination().ok_or("missing RX termination")?;
    // The owner may request stop between the final send and callback return.
    if stopped.is_err()
        || !matches!(end.reason, RxStopReason::Requested | RxStopReason::Callback)
        || end.worker_panicked
        || end.drain_timed_out
        || end.receiver_off_error.is_some()
    {
        return Err(format!("stop {stopped:?}, termination {end:?}"));
    }
    let windows = result.map_err(|error| format!("incomplete measurement: {error}, {end:?}"))?;
    Ok(windows)
}

// The measurement is test output, available without a tracing subscriber.
pub(super) fn write_report(
    mut out: impl Write,
    source: &str,
    firmware: Option<&str>,
    windows: [Window; 3],
) -> io::Result<()> {
    if let Some(version) = firmware {
        writeln!(out, "RX firmware {version:?}")?;
    }
    for (name, window) in ["baseline", "pressure", "recovery"]
        .into_iter()
        .zip(windows)
    {
        writeln!(
            out,
            "RX {source} {name} frames={} seconds={:.6} MSPS={:.4} dropped_frames={}",
            window.frames,
            window.elapsed.as_secs_f64(),
            window.rate_hz() / 1e6,
            window.dropped
        )?;
    }
    Ok(())
}
