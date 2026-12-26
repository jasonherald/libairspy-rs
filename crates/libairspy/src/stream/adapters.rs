//! Lifecycle tests through the public pull adapters on a scripted device.

use std::sync::atomic::Ordering;
use std::sync::mpsc;

use super::test_support::{UNPACKED_ADC_SAMPLES, WAIT, bounded};
use super::{BUFFER_SIZE, Device, RAW_BUFFER_COUNT, RxStopReason, SampleType, TRANSFER_COUNT};
use crate::TransferError;
use crate::control::tests::mock_device;
use crate::reader::{OwnedTransfer, SampleBlock};
use crate::transport::mock::{BulkRead, MockTransport};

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
