//! Lifecycle tests through the public pull adapters on a scripted device.

use std::sync::atomic::Ordering;
use std::sync::mpsc;

use super::test_support::{UNPACKED_ADC_SAMPLES, WAIT, bounded};
use super::{BUFFER_SIZE, Device, RAW_BUFFER_COUNT, RxStopReason, SampleType, TRANSFER_COUNT};
use crate::TransferError;
use crate::control::tests::mock_device;
use crate::reader::{BlockIter, OwnedTransfer, SampleBlock};
use crate::transport::mock::{BulkRead, MockTransport, wire};

const DISCONNECT: RxStopReason = RxStopReason::Transfer(TransferError::Disconnected);

type Blocks<'a> = Box<dyn Iterator<Item = OwnedTransfer> + 'a>;
type Open = fn(&mut Device) -> Blocks<'_>;

fn check_block(block: OwnedTransfer, byte: u8, lost_blocks: u64) {
    assert_eq!(block.sample_type, SampleType::Raw);
    // Unpacked RAW carries one ADC sample per two bytes.
    assert_eq!(
        block.dropped_samples,
        lost_blocks * (BUFFER_SIZE / 2) as u64
    );
    assert!(
        matches!(block.samples, SampleBlock::Raw(bytes)
            if bytes.len() == BUFFER_SIZE && bytes.iter().all(|&value| value == byte)),
        "expected {BUFFER_SIZE} RAW bytes of {byte:#x}"
    );
}

fn check_cleanup(device: &Device, reason: RxStopReason) {
    assert!(device.stream_workers().is_none());
    assert!(!device.is_streaming());
    assert!(device.rx_off_confirmed);
    let end = device.rx_termination().expect("termination");
    assert_eq!(end.reason, reason);
    assert!(!end.worker_panicked);
    assert!(end.receiver_off_error.is_none());
    assert!(!end.drain_timed_out);
}

fn restart(open: Open, device: &mut Device, usb: &MockTransport) {
    usb.script_bulk(vec![
        BulkRead::Fill(0xab),
        BulkRead::FailAfterDelivery(TransferError::Disconnected),
    ]);
    let mut blocks = open(device);
    check_block(blocks.next().expect("fresh block"), 0xab, 0);
    assert!(blocks.next().is_none());
    drop(blocks);
    check_cleanup(device, DISCONNECT);
    assert_eq!(usb.submitted.load(Ordering::SeqCst), 2 * TRANSFER_COUNT);
}

fn release(gates: &mpsc::Receiver<mpsc::Sender<()>>) {
    gates
        .recv_timeout(WAIT)
        .expect("reader gate")
        .send(())
        .expect("resume reader");
}

/// No receiving until the consumer has entered the callback beyond the
/// channel capacity. Every earlier callback must have finished its send.
/// Joining before disconnecting the receiver would now deadlock.
fn stalled_sender<'a>(
    open: Open,
    device: &'a mut Device,
    usb: &MockTransport,
    tail: Vec<BulkRead>,
) -> Blocks<'a> {
    let calls = usb.observe_callbacks();
    let (gate, waiting) = mpsc::channel();
    let mut reads = vec![BulkRead::Fill(1); RAW_BUFFER_COUNT];
    reads.push(BulkRead::GatedFill(0, gate));
    reads.extend(tail);
    usb.script_bulk(reads);
    let blocks = open(device);
    for _ in 0..RAW_BUFFER_COUNT {
        calls.recv_timeout(WAIT).expect("fill channel");
    }
    release(&waiting);
    calls.recv_timeout(WAIT).expect("send into full channel");
    blocks
}

fn check_drain(usb: &MockTransport, pending: usize) {
    assert_eq!(usb.cancelled.load(Ordering::SeqCst), pending);
    assert_eq!(usb.drained.load(Ordering::SeqCst), pending);
}

fn check_drop(open: Open) {
    bounded(move || {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        usb.script_bulk_after_consumer_wait(vec![BulkRead::WaitForStop]);
        drop(open(&mut device));
        check_cleanup(&device, RxStopReason::Requested);
        check_drain(&usb, TRANSFER_COUNT);
        restart(open, &mut device, &usb);
    });

    bounded(move || {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        drop(stalled_sender(
            open,
            &mut device,
            &usb,
            vec![BulkRead::WaitForStop],
        ));
        check_cleanup(&device, RxStopReason::Requested);
        // Drop can win the race to stop after the reader queues the
        // last block but before it resubmits that transfer.
        let completed = RAW_BUFFER_COUNT + 1;
        let resubmitted = usb.resubmissions.load(Ordering::SeqCst);
        assert!((completed - 1..=completed).contains(&resubmitted));
        check_drain(&usb, TRANSFER_COUNT + resubmitted - completed);
        restart(open, &mut device, &usb);
    });

    bounded(move || {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        let (disconnect, waiting) = mpsc::channel();
        let (draining, resume) = usb.pause_drain();
        let blocks = stalled_sender(
            open,
            &mut device,
            &usb,
            vec![BulkRead::GatedDisconnect(disconnect)],
        );
        release(&waiting);
        draining.recv_timeout(WAIT).expect("disconnect recorded");
        resume.send(()).expect("allow drain");
        drop(blocks);
        check_cleanup(&device, DISCONNECT);
        check_drain(&usb, TRANSFER_COUNT - 1);
        restart(open, &mut device, &usb);
    });
}

fn check_backpressure(open: Open) {
    bounded(move || {
        const LOST: usize = 2;
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        let (gate, waiting) = mpsc::channel();
        // While the channel is full, queue one gated block and fill the rest
        // of the ring. The next two reads must be discarded.
        let mut tail = vec![BulkRead::GatedFill(0, gate.clone())];
        tail.extend(vec![BulkRead::Fill(2); RAW_BUFFER_COUNT - 1]);
        tail.extend(vec![BulkRead::Fill(3); LOST]);
        tail.extend([
            BulkRead::GatedFill(0, gate),
            BulkRead::Fill(4),
            BulkRead::FailAfterDelivery(TransferError::Disconnected),
        ]);
        let mut blocks = stalled_sender(open, &mut device, &usb, tail);
        release(&waiting);
        let resume = waiting.recv_timeout(WAIT).expect("overflow completed");
        for _ in 0..RAW_BUFFER_COUNT {
            check_block(blocks.next().expect("channel"), 1, 0);
        }
        check_block(blocks.next().expect("stalled send"), 0, 0);
        check_block(blocks.next().expect("ring head"), 0, 0);
        for _ in 1..RAW_BUFFER_COUNT {
            check_block(blocks.next().expect("ring"), 2, 0);
        }
        resume.send(()).expect("resume after overflow");
        check_block(blocks.next().expect("loss report"), 0, LOST as u64);
        check_block(blocks.next().expect("next block"), 4, 0);
        assert!(blocks.next().is_none());
        drop(blocks);
        check_cleanup(&device, DISCONNECT);
        let end = device.rx_termination().expect("joined");
        assert_eq!(
            end.dropped_samples,
            Some(LOST as u64 * UNPACKED_ADC_SAMPLES)
        );
        restart(open, &mut device, &usb);
    });
}

/// What the retune test asks of a pull adapter.
trait Pull {
    fn radio(&self) -> &Device;
    fn pull(&mut self) -> Option<OwnedTransfer>;
}

impl Pull for BlockIter<'_> {
    fn radio(&self) -> &Device {
        self.device()
    }

    fn pull(&mut self) -> Option<OwnedTransfer> {
        self.next()
    }
}

/// 101 MHz in the four little-endian bytes of `set_freq_params_t`
/// (airspy.c): 101,000,000 is `0x0605_2340`.
const RETUNE_HZ: u32 = 101_000_000;
const RETUNE_PAYLOAD: [u8; 4] = [0x40, 0x23, 0x05, 0x06];

/// One block, then a block that the reader holds back until the test
/// has retuned, then a stream that stays open.
fn script_retune(usb: &MockTransport) -> mpsc::Receiver<mpsc::Sender<()>> {
    let (gate, waiting) = mpsc::channel();
    usb.script_bulk(vec![
        BulkRead::Fill(1),
        BulkRead::GatedFill(2, gate),
        BulkRead::WaitForStop,
    ]);
    waiting
}

/// Retune through the adapter while the reader waits on a transfer. The
/// radio must get that one request, and the stream must go on.
fn check_retune<A: Pull>(
    usb: &MockTransport,
    waiting: &mpsc::Receiver<mpsc::Sender<()>>,
    mut adapter: A,
) -> A {
    check_block(adapter.pull().expect("block before the retune"), 1, 0);
    let resume = waiting.recv_timeout(WAIT).expect("reader waits");
    usb.take_recorded();
    adapter.radio().set_freq(RETUNE_HZ).expect("retune");
    let calls = usb.take_recorded();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].request_type, wire::VENDOR_OUT);
    assert_eq!(calls[0].request, wire::SET_FREQ);
    assert_eq!(calls[0].data, RETUNE_PAYLOAD);
    assert!(adapter.radio().is_streaming());
    resume.send(()).expect("resume the reader");
    check_block(adapter.pull().expect("block after the retune"), 2, 0);
    adapter
}

#[test]
fn iterator_lends_the_device_for_a_retune_between_blocks() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        let waiting = script_retune(&usb);
        let blocks = device.rx_blocks().expect("iterator");
        drop(check_retune(&usb, &waiting, blocks));
        check_cleanup(&device, RxStopReason::Requested);
    });
}

#[test]
fn iterator_drop_and_restart() {
    check_drop(|device| Box::new(device.rx_blocks().expect("iterator")));
}

#[test]
fn iterator_backpressure_and_eof() {
    check_backpressure(|device| Box::new(device.rx_blocks().expect("iterator")));
}

#[cfg(any(feature = "smol", feature = "tokio"))]
mod streams {
    use super::*;
    use crate::stream::test_support::{run, stream_blocks};
    use futures_core::Stream;
    use std::future::poll_fn;
    use std::pin::Pin;

    fn check_wakeups(
        mut stream: impl Stream<Item = OwnedTransfer> + Unpin + Send,
        waiting: &mpsc::Receiver<mpsc::Sender<()>>,
    ) {
        // Use a fresh waker for each event. Only release the reader after
        // poll_next has registered it on an empty channel.
        let mut next = || {
            let mut resume = Some(waiting.recv_timeout(WAIT).expect("reader waiting"));
            run(poll_fn(|cx| {
                let result = Pin::new(&mut stream).poll_next(cx);
                if let Some(release) = resume.take() {
                    assert!(result.is_pending());
                    release.send(()).expect("resume after Pending");
                }
                result
            }))
        };
        check_block(next().expect("woken for data"), 0, 0);
        assert!(next().is_none(), "woken for EOF");
    }

    fn wakeups(
        check: impl FnOnce(&mut Device, &mpsc::Receiver<mpsc::Sender<()>>) + Send + 'static,
    ) {
        bounded(move || {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let (gate, waiting) = mpsc::channel();
            usb.script_bulk(vec![
                BulkRead::GatedFill(0, gate.clone()),
                BulkRead::GatedDisconnect(gate),
            ]);
            check(&mut device, &waiting);
            check_cleanup(&device, DISCONNECT);
        });
    }

    fn poll_block(
        stream: &mut (impl Stream<Item = OwnedTransfer> + Unpin + Send),
    ) -> Option<OwnedTransfer> {
        run(poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)))
    }

    impl Pull for crate::stream::AsyncTransferStream<'_> {
        fn radio(&self) -> &Device {
            self.device()
        }

        fn pull(&mut self) -> Option<OwnedTransfer> {
            poll_block(self)
        }
    }

    #[cfg(feature = "tokio")]
    impl Pull for crate::stream_tokio::TokioTransferStream<'_> {
        fn radio(&self) -> &Device {
            self.device()
        }

        fn pull(&mut self) -> Option<OwnedTransfer> {
            poll_block(self)
        }
    }

    #[cfg(feature = "smol")]
    impl Pull for crate::stream_smol::SmolTransferStream<'_> {
        fn radio(&self) -> &Device {
            self.device()
        }

        fn pull(&mut self) -> Option<OwnedTransfer> {
            poll_block(self)
        }
    }

    #[test]
    fn async_stream_lends_the_device_for_a_retune_between_blocks() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let waiting = script_retune(&usb);
            let stream = run(device.rx_stream_async()).expect("stream");
            let stream = check_retune(&usb, &waiting, stream);
            run(stream.shutdown()).expect("shutdown");
            check_cleanup(&device, RxStopReason::Requested);
        });
    }

    /// The loop of the example on `AsyncTransferStream::device`, copied
    /// so that the test runs what the documentation shows.
    async fn hop(
        device: &mut Device,
        channels: &[u32],
        settle: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut stream = device.rx_stream_async().await?;
        for &freq_hz in channels {
            stream.device().set_freq(freq_hz)?;
            for nth in 0..=settle {
                let Some(block) = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await else {
                    // RX ended early. Report why, and not a complete scan.
                    let end = stream.rx_termination();
                    let cleanup = stream.shutdown().await;
                    return Err(format!("RX ended at {freq_hz} Hz: {end:?}, {cleanup:?}").into());
                };
                // The example measures the block for which `nth == settle`.
                drop(block);
                let _ = nth;
            }
        }
        stream.shutdown().await?;
        Ok(())
    }

    #[test]
    fn documented_async_scan_reports_a_stream_that_ends_early() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            // A discarded and a measured block for the first channel, a
            // discarded block for the second, and then the end.
            usb.script_bulk(vec![
                BulkRead::Fill(1),
                BulkRead::Fill(2),
                BulkRead::Fill(3),
                BulkRead::FailAfterDelivery(TransferError::Disconnected),
            ]);
            let error = run(hop(&mut device, &[100_000_000, RETUNE_HZ], 1))
                .expect_err("a scan without its blocks")
                .to_string();
            assert!(error.contains("101000000 Hz"), "{error}");
            assert!(error.contains("Disconnected"), "{error}");
            assert!(error.ends_with("Ok(())"), "{error}");
            check_cleanup(&device, DISCONNECT);
        });
    }

    #[test]
    fn documented_async_scan_completes_and_shuts_down() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            usb.script_bulk(vec![
                BulkRead::Fill(1),
                BulkRead::Fill(2),
                BulkRead::Fill(3),
                BulkRead::Fill(4),
                BulkRead::WaitForStop,
            ]);
            run(hop(&mut device, &[100_000_000, RETUNE_HZ], 1)).expect("complete scan");
            check_cleanup(&device, RxStopReason::Requested);
        });
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_lends_the_device_for_a_retune_between_blocks() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let waiting = script_retune(&usb);
            let stream = device.rx_stream_tokio().expect("tokio");
            drop(check_retune(&usb, &waiting, stream));
            check_cleanup(&device, RxStopReason::Requested);
        });
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_lends_the_device_for_a_retune_between_blocks() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            device.set_sample_type(SampleType::Raw).expect("RAW");
            let waiting = script_retune(&usb);
            let stream = device.rx_stream_smol().expect("smol");
            drop(check_retune(&usb, &waiting, stream));
            check_cleanup(&device, RxStopReason::Requested);
        });
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_wakes_for_data_and_disconnect() {
        wakeups(|device, waiting| check_wakeups(device.rx_stream_tokio().expect("tokio"), waiting));
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_wakes_for_data_and_disconnect() {
        wakeups(|device, waiting| check_wakeups(device.rx_stream_smol().expect("smol"), waiting));
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_drop_and_restart() {
        check_drop(|device| Box::new(stream_blocks(device.rx_stream_tokio().expect("tokio"))));
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_drop_and_restart() {
        check_drop(|device| Box::new(stream_blocks(device.rx_stream_smol().expect("smol"))));
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_backpressure_and_eof() {
        check_backpressure(|device| {
            Box::new(stream_blocks(device.rx_stream_tokio().expect("tokio")))
        });
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_backpressure_and_eof() {
        check_backpressure(|device| {
            Box::new(stream_blocks(device.rx_stream_smol().expect("smol")))
        });
    }
}
