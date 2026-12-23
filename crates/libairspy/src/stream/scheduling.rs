//! Exercise the production RX workers with a timed mock endpoint.

use super::test_support::WAIT;
use super::{BUFFER_SIZE, Device, RAW_BUFFER_COUNT, RxStopReason, SampleType, Samples};
use crate::transport::mock::{BulkRead, MockTransport};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[path = "../../tests/support/rx_probe.rs"]
mod probe;
use probe::{FRAMES, IQ_HZ, PAUSE, PRESSURE, Probe, STEADY, TOTAL, Window};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "timed simulation for release builds, no hardware"]
    fn paced_rx() {
        assert_eq!(FRAMES as usize * 4, BUFFER_SIZE);
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Int16Iq).expect("IQ");
        let period = Duration::from_secs_f64(f64::from(FRAMES) / f64::from(IQ_HZ));
        // Leave room for dropped blocks. Fail explicitly on script exhaustion.
        let reads = (0..TOTAL * 2)
            .map(|i| BulkRead::Paced(period * i))
            .chain([BulkRead::Fail(crate::TransferError::Disconnected)])
            .collect();
        transport.script_bulk(reads);
        // Report timings without imposing a performance threshold on shared CI.
        let windows = probe::measure(&mut device).expect("paced RX");
        probe::write_report(std::io::stdout().lock(), "mock", None, windows).expect("report");
        let [_, pressure, _] = windows;
        assert!(pressure.dropped > 0, "pause did not produce a loss report");
    }

    #[test]
    fn paused_callback_reports_overflow_once_after_the_queued_blocks() {
        const LOST: usize = 3;
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Int16Iq).expect("IQ");
        let (notify, gates) = mpsc::channel();
        let block = BulkRead::Paced(Duration::ZERO);
        let mut reads = vec![block.clone(), BulkRead::Gated(notify.clone())];
        // The first gated read supplies the first of the eight ring slots.
        reads.extend(vec![block.clone(); RAW_BUFFER_COUNT - 1 + LOST]);
        reads.extend([BulkRead::Gated(notify), block, BulkRead::WaitForStop]);
        transport.script_bulk(reads);

        let (send, reports) = mpsc::channel();
        let (resume, pause) = mpsc::channel();
        let mut first = true;
        device
            .start_rx(move |transfer| {
                send.send(transfer.dropped_samples).expect("report");
                if first {
                    first = false;
                    pause.recv_timeout(WAIT).expect("resume callback");
                }
                true
            })
            .expect("start RX");

        // Only channel handshakes set the pace. Timeouts guard against hangs.
        let report = || reports.recv_timeout(WAIT).expect("IQ block");
        let gate = || gates.recv_timeout(WAIT).expect("reader gate");
        assert_eq!(report(), 0);
        gate().send(()).expect("fill ring");
        let after_overflow = gate();
        resume.send(()).expect("release consumer");
        for _ in 0..RAW_BUFFER_COUNT {
            assert_eq!(report(), 0);
        }
        after_overflow.send(()).expect("deliver loss report");
        assert_eq!(report(), LOST as u64 * u64::from(FRAMES));
        assert_eq!(report(), 0);
        device.stop_rx().expect("stop RX");
    }

    #[test]
    fn disconnect_cannot_produce_a_partial_measurement() {
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Int16Iq).expect("IQ");
        transport.script_bulk(vec![
            BulkRead::Paced(Duration::ZERO),
            BulkRead::FailAfterDelivery(crate::TransferError::Disconnected),
        ]);
        let error = probe::measure(&mut device).expect_err("disconnected");
        assert!(error.contains("Disconnected"), "{error}");
        assert!(!device.is_streaming());
    }

    #[test]
    fn boundaries_assign_each_interval_and_loss_report_once() {
        let mut probe = Probe::default();
        let start = Instant::now();
        let tick = Duration::from_millis(6);
        for block in 0..=TOTAL {
            let delay = if block > STEADY {
                PAUSE
            } else {
                Duration::ZERO
            };
            let drops = match block {
                0 => 1,
                STEADY => 2,
                n if n == STEADY + 1 => 4,
                n if n == STEADY + PRESSURE => 8,
                n if n == STEADY + PRESSURE + 1 => 16,
                TOTAL => 32,
                _ => 0,
            };
            probe.record(start + tick * block + delay, drops);
        }
        let [baseline, pressure, recovery] = probe.windows;
        assert_eq!(probe.blocks, TOTAL);
        assert_eq!(baseline.elapsed, tick * STEADY);
        assert_eq!(pressure.elapsed, tick * PRESSURE + PAUSE);
        assert_eq!(recovery.elapsed, tick * STEADY);
        assert_eq!(baseline.frames, STEADY * FRAMES);
        assert_eq!(pressure.frames, PRESSURE * FRAMES);
        assert_eq!(recovery.frames, STEADY * FRAMES);
        assert_eq!(
            [baseline.dropped, pressure.dropped, recovery.dropped],
            [3, 12, 48]
        );
    }

    #[test]
    fn measurement_output_keeps_firmware_and_all_three_intervals() {
        let window = Window {
            elapsed: Duration::from_secs(1),
            frames: IQ_HZ,
            dropped: 0,
        };
        let mut out = Vec::new();
        let pressure = Window {
            dropped: 42,
            ..window
        };
        probe::write_report(
            &mut out,
            "hardware",
            Some("AirSpy NOS"),
            [window, pressure, window],
        )
        .expect("report");
        let report = String::from_utf8(out).expect("UTF-8");
        let mut lines = report.lines();
        assert_eq!(lines.next(), Some("RX firmware \"AirSpy NOS\""));
        for (name, dropped) in [("baseline", 0), ("pressure", 42), ("recovery", 0)] {
            let line = lines.next().expect("measurement");
            assert!(line.starts_with(&format!("RX hardware {name} frames=10000000 ")));
            assert!(line.ends_with(&format!("MSPS=10.0000 dropped_frames={dropped}")));
        }
        assert!(lines.next().is_none());
    }

    #[test]
    fn sustained_requires_time_no_losses_and_more_than_ninety_percent() {
        let mut window = Window {
            frames: 9_000_000,
            elapsed: Duration::from_secs(1),
            dropped: 0,
        };
        assert!(!window.sustained());
        window.frames += 1;
        assert!(window.sustained());
        window.dropped = 1;
        assert!(!window.sustained());
        window.dropped = 0;
        window.elapsed = Duration::ZERO;
        assert!(!window.sustained());
    }
}
