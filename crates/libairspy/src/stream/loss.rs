//! Driver losses that can outlive the last delivered block.

use super::test_support::{WAIT, wait_for_reader_exit};
use super::{Device, RxStopReason, SampleType};
use crate::TransferError;
use crate::transport::mock::{BulkRead, MockTransport};
use std::sync::mpsc;

struct Burst {
    deltas: mpsc::Receiver<u64>,
    resume: mpsc::Sender<()>,
    gates: mpsc::Receiver<mpsc::Sender<()>>,
}

impl Burst {
    /// Hold block 1 while the reader queues blocks 2–9 and drops 10–12.
    /// USB retries during the overrun must not increase either count.
    fn start(usb: &MockTransport, device: &mut Device, recovery: bool) -> Self {
        let (gate, gates) = mpsc::channel();
        let mut reads = vec![BulkRead::Fill(1), BulkRead::GatedFill(2, gate.clone())];
        reads.extend((3..=12).map(BulkRead::Fill));
        reads.extend([BulkRead::Short(10), BulkRead::Fail(TransferError::Fault)]);
        if recovery {
            reads.extend([
                BulkRead::GatedFill(13, gate.clone()),
                BulkRead::Fill(14),
                BulkRead::Fill(15),
            ]);
        }
        reads.push(BulkRead::GatedDisconnect(gate));
        usb.script_bulk(reads);
        let (tx, deltas) = mpsc::channel();
        let (resume, pause) = mpsc::channel();
        device
            .start_rx(move |block| {
                tx.send(block.dropped_samples).expect("delta");
                pause.recv_timeout(WAIT).expect("resume callback");
                true
            })
            .expect("start");
        assert_eq!(deltas.recv_timeout(WAIT), Ok(0));
        gates
            .recv_timeout(WAIT)
            .expect("second block")
            .send(())
            .expect("burst");
        Self {
            deltas,
            resume,
            gates,
        }
    }

    fn next_gate(&self) -> mpsc::Sender<()> {
        self.gates
            .recv_timeout(WAIT)
            .expect("reader advanced while callback paused")
    }

    fn finish(self, device: &mut Device) {
        self.next_gate().send(()).expect("disconnect");
        wait_for_reader_exit(device);
        let end = device.rx_termination().expect("reader stopped");
        assert_eq!(
            end.reason,
            RxStopReason::Transfer(TransferError::Disconnected)
        );
        assert_eq!(end.dropped_samples, None);
        // A new selection after automatic stop cannot change this run's units.
        device
            .set_sample_type(SampleType::Raw)
            .expect("next format");
        self.resume.send(()).expect("release callback");
        device.stop_rx().expect("join");
        assert_eq!(
            self.deltas.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        );
    }
}

fn total(device: &Device) -> Option<u64> {
    device
        .rx_termination()
        .expect("stop report")
        .dropped_samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::control::tests::mock_device;
    use crate::stream::SampleQueue;
    use crate::stream::test_support::{
        PACKED_ADC_SAMPLES, PACKED_IQ_PAIRS, UNPACKED_ADC_SAMPLES, UNPACKED_IQ_PAIRS, bounded,
    };

    #[test]
    fn disconnect_with_pending_loss_uses_the_stream_format() {
        for (format, unpacked, packed) in [
            (SampleType::Int16Iq, UNPACKED_IQ_PAIRS, PACKED_IQ_PAIRS),
            (SampleType::Float32Iq, UNPACKED_IQ_PAIRS, PACKED_IQ_PAIRS),
            (
                SampleType::Int16Real,
                UNPACKED_ADC_SAMPLES,
                PACKED_ADC_SAMPLES,
            ),
            (
                SampleType::Uint16Real,
                UNPACKED_ADC_SAMPLES,
                PACKED_ADC_SAMPLES,
            ),
            (
                SampleType::Float32Real,
                UNPACKED_ADC_SAMPLES,
                PACKED_ADC_SAMPLES,
            ),
            (SampleType::Raw, UNPACKED_ADC_SAMPLES, PACKED_ADC_SAMPLES),
        ] {
            for (packing, frames) in [(false, unpacked), (true, packed)] {
                bounded(move || {
                    let (usb, mut device) = mock_device();
                    device.set_sample_type(format).expect("format");
                    usb.script_reads(vec![Ok(vec![0])]);
                    device.set_packing(packing).expect("packing");
                    Burst::start(&usb, &mut device, false).finish(&mut device);
                    assert_eq!(
                        total(&device),
                        Some(3 * frames),
                        "{format:?}, packed={packing}"
                    );
                });
            }
        }
    }

    #[test]
    fn queued_loss_and_pending_loss_survive_a_failed_restart() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Int16Iq).expect("IQ");
            let burst = Burst::start(&usb, &mut device, true);
            let recovery = burst.next_gate();
            burst.resume.send(()).expect("release block 1");
            assert_eq!(burst.deltas.recv_timeout(WAIT), Ok(0)); // Hold block 2.
            // Block 13 takes the one free slot, carrying three losses. Blocks
            // 14 and 15 overflow again. No callback can receive either delta.
            recovery.send(()).expect("queue recovery");
            burst.finish(&mut device);
            let expected = Some(5 * UNPACKED_IQ_PAIRS);
            assert_eq!(total(&device), expected);

            usb.fail_bulk_open(Error::Busy);
            assert!(matches!(device.start_rx(|_| true), Err(Error::Busy)));
            assert_eq!(total(&device), expected);
            usb.script_bulk(vec![BulkRead::WaitForStop]);
            device.start_rx(|_| true).expect("restart");
            assert!(device.rx_termination().is_none());
            device.stop_rx().expect("clean stop");
            assert_eq!(total(&device), Some(0));
        });
    }

    #[test]
    fn requested_stop_preserves_the_total_even_if_off_fails() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let burst = Burst::start(&usb, &mut device, false);
            let reader = burst.next_gate();
            let (off, release) = usb.pause_next_control();
            usb.script_writes(vec![Err(TransferError::Stall)]);
            let helper = std::thread::spawn(move || {
                off.recv_timeout(WAIT).expect("owner requested stop");
                reader.send(()).expect("resume reader");
                burst.resume.send(()).expect("resume callback");
                release.send(()).expect("attempt OFF");
            });
            assert!(matches!(
                device.stop_rx(),
                Err(Error::Transfer(TransferError::Stall))
            ));
            helper.join().expect("release workers");
            assert_eq!(
                device.rx_termination().expect("stop").reason,
                RxStopReason::Requested
            );
            assert_eq!(total(&device), Some(3 * UNPACKED_ADC_SAMPLES));
            device.stop_rx().expect("retry OFF");
            assert_eq!(total(&device), Some(3 * UNPACKED_ADC_SAMPLES));
        });
    }

    #[test]
    #[cfg(any(feature = "smol", feature = "tokio"))]
    fn async_shutdown_counts_overruns_while_delivery_is_blocked() {
        use crate::stream::test_support::run;
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let calls = usb.observe_callbacks();
            let (gate, waiting) = mpsc::channel();
            let (draining, release) = usb.pause_drain();
            let mut reads: Vec<_> = (1..=8).map(BulkRead::Fill).collect();
            reads.push(BulkRead::GatedFill(9, gate.clone()));
            reads.push(BulkRead::GatedFill(10, gate));
            reads.extend((11..=20).map(BulkRead::Fill));
            reads.push(BulkRead::Fail(TransferError::Disconnected));
            usb.script_bulk(reads);
            let stream = run(device.rx_stream_async()).expect("start");
            for _ in 1..=8 {
                calls.recv_timeout(WAIT).expect("fill async channel");
            }
            let advance = || {
                waiting
                    .recv_timeout(WAIT)
                    .expect("gate")
                    .send(())
                    .expect("resume");
            };
            advance();
            calls.recv_timeout(WAIT).expect("send blocked on block 9");
            // Blocks 10–17 now fill the ring. Only 18–20 count as overruns.
            advance();
            draining.recv_timeout(WAIT).expect("disconnect");
            assert_eq!(
                stream.rx_termination().expect("stopping").dropped_samples,
                None
            );
            release.send(()).expect("drain");
            run(stream.shutdown()).expect("join");
            assert_eq!(total(&device), Some(3 * UNPACKED_ADC_SAMPLES));
        });
    }

    #[test]
    fn both_drop_paths_count_past_delta_saturation_and_never_wrap() {
        let q = SampleQueue::with_pool(1, 2, 4);
        q.push_filled(q.try_acquire_free().expect("fill"));
        {
            let mut state = q.state.lock().expect("queue");
            state.dropped = u32::MAX;
            state.total_dropped_blocks = u64::from(u32::MAX);
        }
        let spare = q.try_acquire_free().expect("spare");
        assert!(q.try_acquire_free().is_none()); // Pool exhausted.
        q.push_filled(spare); // Ring full.
        assert_eq!(q.dropped_samples(2), (u64::from(u32::MAX) + 2) * 2);
        let mut state = q.state.lock().expect("queue");
        assert_eq!(state.dropped, u32::MAX);
        state.total_dropped_blocks = u64::MAX;
        state.record_drop();
        drop(state);
        assert_eq!(q.dropped_samples(2), u64::MAX);
    }
}
