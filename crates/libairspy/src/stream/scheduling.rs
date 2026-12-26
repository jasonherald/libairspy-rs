//! Exercise the production RX workers with a timed mock endpoint.

use super::test_support::{UNPACKED_ADC_SAMPLES, WAIT, bounded};
use super::{BUFFER_SIZE, Device, RxStopReason, SampleType, Samples};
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

    fn saturation_script(notify: mpsc::Sender<mpsc::Sender<()>>) -> Vec<BulkRead> {
        // Keep these IDs independent of the implementation's queue size.
        let mut reads = vec![BulkRead::Fill(1), BulkRead::GatedFill(2, notify.clone())];
        reads.extend((3..=12).map(BulkRead::Fill));
        reads.extend([
            BulkRead::GatedFill(13, notify),
            BulkRead::Fill(14),
            BulkRead::WaitForStop,
        ]);
        reads
    }

    fn check_saturation(sample_type: SampleType, samples_per_block: u64) {
        let (transport, mut device) = crate::control::tests::mock_device();
        device.set_sample_type(sample_type).expect("sample type");
        let (notify, gates) = mpsc::channel();
        transport.script_bulk(saturation_script(notify));

        let (send, received) = mpsc::channel();
        let (resume, pause) = mpsc::channel();
        let mut first = true;
        device
            .start_rx(move |transfer| {
                // Only RAW preserves the wire ID through conversion.
                let id = match transfer.samples {
                    Samples::Raw(bytes) => Some(bytes[0]),
                    _ => None,
                };
                send.send((id, transfer.dropped_samples)).expect("block");
                if first {
                    first = false;
                    pause.recv_timeout(WAIT).expect("resume callback");
                }
                true
            })
            .expect("start RX");

        let expect_block = |id, lost: u64| {
            let number = (sample_type == SampleType::Raw).then_some(id);
            let block = received.recv_timeout(WAIT).expect("block");
            assert_eq!(block, (number, lost * samples_per_block), "block {id}");
        };
        let gate = || gates.recv_timeout(WAIT).expect("reader gate");
        expect_block(1, 0);
        gate().send(()).expect("fill ring");
        // The reader has processed 12 before the callback can return.
        let recovery = gate();
        resume.send(()).expect("drain queued blocks");
        for id in 2..=8 {
            expect_block(id, 0);
        }
        // If block 9 was discarded, see 13 in its place instead of timing out.
        recovery.send(()).expect("resume reader");
        expect_block(9, 0);
        expect_block(13, 3); // Blocks 10–12 were discarded.
        expect_block(14, 0);
        device.stop_rx().expect("stop RX");
        let end = device.rx_termination().expect("joined");
        assert_eq!(end.dropped_samples, Some(3 * samples_per_block));
    }

    #[test]
    fn callback_holds_block_one_while_two_through_nine_queue_in_order() {
        bounded(|| check_saturation(SampleType::Raw, UNPACKED_ADC_SAMPLES));
    }

    #[test]
    fn paused_callback_reports_overflow_once_after_the_queued_blocks() {
        bounded(|| check_saturation(SampleType::Int16Iq, u64::from(FRAMES)));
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
