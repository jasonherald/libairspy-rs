//! Start the real workers over a scripted USB transport, with bounded
//! waits so a stranded consumer fails the test instead of hanging it.
use std::sync::mpsc;

use super::*;
use crate::control::tests::mock_device;
use crate::transport::mock::{BulkRead, MockTransport, WriteCompletion::Full, wire};
use nusb::transfer::TransferError;

use super::test_support::{WAIT, bounded};

fn assert_rolled_back(transport: &MockTransport, device: &Device) {
    assert!(!device.is_streaming());
    assert!(device.stream_workers().is_none());
    let calls = transport.take_recorded();
    assert_eq!(
        calls
            .iter()
            .map(|call| (call.request, call.value))
            .collect::<Vec<_>>(),
        [
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
            (wire::CLEAR_HALT_MARKER, 0),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
        ]
    );
}

fn restart(transport: &MockTransport, device: &mut Device) {
    device.set_sample_type(SampleType::Raw).expect("raw");
    transport.script_bulk(vec![BulkRead::Fill(0x42), BulkRead::WaitForStop]);
    let (tx, rx) = mpsc::channel();
    device
        .start_rx(move |transfer| {
            let Samples::Raw(bytes) = transfer.samples else {
                unreachable!("RAW stream");
            };
            tx.send(bytes[0]).is_ok()
        })
        .expect("restart on the same handle");
    assert_eq!(rx.recv_timeout(WAIT), Ok(0x42));
    device.stop_rx().expect("stop");
}

#[test]
fn endpoint_open_failure_reaches_the_caller() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.fail_bulk_open(Error::Busy);
        let (callback, dropped) = mpsc::channel();
        assert!(matches!(
            device.start_rx(move |_| callback.send(()).is_ok()),
            Err(Error::Busy)
        ));
        assert_eq!(dropped.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(transport.submitted.load(Ordering::SeqCst), 0);
        assert_rolled_back(&transport, &device);
        restart(&transport, &mut device);
    });
}

#[test]
fn rejected_submission_cancels_only_accepted_buffers_before_returning() {
    bounded(|| {
        for accepted in [0, 7, 15] {
            let (transport, mut device) = mock_device();
            transport.reject_submission(accepted, Error::NoMem);
            assert!(matches!(device.start_rx(|_| true), Err(Error::NoMem)));
            assert_rolled_back(&transport, &device);
            assert_eq!(transport.submitted.load(Ordering::SeqCst), accepted);
            assert_eq!(transport.cancelled.load(Ordering::SeqCst), accepted);
            assert_eq!(transport.drained.load(Ordering::SeqCst), accepted);
            assert_eq!(transport.resubmissions.load(Ordering::SeqCst), 0);
            restart(&transport, &mut device);
        }
    });
}

#[test]
fn initial_submission_error_reaches_the_caller() {
    bounded(|| {
        for prior in [0, 1, 15] {
            let (transport, mut device) = mock_device();
            let mut initial = vec![BulkRead::Fill(0xab); prior];
            initial.push(BulkRead::Fail(TransferError::InvalidArgument));
            transport.script_initial(initial);
            let (callback, dropped) = mpsc::channel();
            assert!(matches!(
                device.start_rx(move |_| callback.send(()).is_ok()),
                Err(Error::Transfer(TransferError::InvalidArgument))
            ));
            assert_eq!(dropped.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            assert_rolled_back(&transport, &device);
            assert_eq!(transport.submitted.load(Ordering::SeqCst), 16);
            assert_eq!(transport.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
            assert_eq!(transport.resubmissions.load(Ordering::SeqCst), prior);
            restart(&transport, &mut device);
        }
    });
}

#[test]
fn failed_rollback_preserves_startup_error_and_blocks_flash_until_off() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_initial(vec![BulkRead::Fail(TransferError::Disconnected)]);
        transport.script_writes(vec![Ok(Full), Ok(Full), Err(TransferError::Fault)]);
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        assert_rolled_back(&transport, &device);
        assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
        assert_eq!(transport.take_recorded(), []);
        device.stop_rx().expect("retry OFF");
        device.spiflash_write(0, &[1]).expect("confirmed shutdown");
        restart(&transport, &mut device);
    });
}

#[test]
fn start_waits_for_initial_poll_but_needs_no_samples() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        let (paused, resume) = transport.pause_startup();
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let start = device.start_rx(|_| true);
            tx.send((device, start)).expect("owner");
        });
        paused.recv_timeout(WAIT).expect("reached readiness check");
        assert_eq!(transport.submitted.load(Ordering::SeqCst), 16);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        resume.send(()).expect("resume startup");
        let (mut device, result) = rx.recv_timeout(WAIT).expect("startup");
        thread.join().expect("caller");
        result.expect("ready without samples");
        assert!(device.is_streaming());
        device.stop_rx().expect("stop");
        assert_eq!(transport.drained.load(Ordering::SeqCst), 16);
    });
}

#[test]
fn early_completions_are_delivered_once_in_order_and_resubmitted() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("raw");
        transport.script_initial(vec![BulkRead::Fill(1), BulkRead::Fill(2)]);
        transport.script_bulk(vec![BulkRead::Fill(3), BulkRead::WaitForStop]);
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                tx.send(bytes[0]).is_ok()
            })
            .expect("start");
        for byte in 1..=3 {
            assert_eq!(rx.recv_timeout(WAIT), Ok(byte));
        }
        // The callback can observe the third block before the reader
        // resubmits it. Don't race that resubmission with our stop.
        let deadline = std::time::Instant::now() + WAIT;
        while transport.resubmissions.load(Ordering::SeqCst) < 3
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        device.stop_rx().expect("stop");
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(transport.resubmissions.load(Ordering::SeqCst), 3);
        assert_eq!(transport.drained.load(Ordering::SeqCst), 16);
    });
}

#[test]
fn pull_adapters_propagate_endpoint_and_submission_failures() {
    type Start = fn(&mut Device) -> Result<()>;
    let adapters: &[Start] = &[
        |device| device.rx_blocks().map(drop),
        #[cfg(feature = "tokio")]
        |device| device.rx_stream_tokio().map(drop),
        #[cfg(feature = "smol")]
        |device| device.rx_stream_smol().map(drop),
    ];
    for &start in adapters {
        bounded(move || {
            let (transport, mut device) = mock_device();
            transport.fail_bulk_open(Error::Busy);
            assert!(matches!(start(&mut device), Err(Error::Busy)));
            assert_rolled_back(&transport, &device);
            transport.script_initial(vec![BulkRead::Fail(TransferError::Stall)]);
            assert!(matches!(
                start(&mut device),
                Err(Error::Transfer(TransferError::Stall))
            ));
            assert!(!device.is_streaming());
            assert!(device.stream_workers().is_none());
            transport.script_bulk(vec![BulkRead::WaitForStop]);
            start(&mut device).expect("restart and drop");
            assert!(device.stream_workers().is_none());
        });
    }
}

#[test]
fn all_initial_transfers_can_complete_before_the_poll() {
    bounded(|| {
        let transport = MockTransport::default();
        let shared = StreamShared::new(SampleQueue::with_pool(16, 16, BUFFER_SIZE));
        shared.streaming.store(true, Ordering::SeqCst);
        let mut initial: Vec<_> = (0..16).map(BulkRead::Fill).collect();
        // Polling a replacement as part of startup would incorrectly fail it.
        initial.push(BulkRead::Fail(TransferError::InvalidArgument));
        transport.script_initial(initial);
        transport.script_bulk(vec![BulkRead::Fail(TransferError::Disconnected)]);
        let (ready, startup) = ReaderStartup::channel();
        run_reader(&transport, &shared, BUFFER_SIZE, ready);
        startup.try_recv().expect("startup").expect("ready");
        assert_eq!(transport.resubmissions.load(Ordering::SeqCst), 16);
        assert_eq!(transport.drained.load(Ordering::SeqCst), 15);
        let state = shared.queue.state.lock().expect("queue");
        assert_eq!(state.filled.len(), 16);
        for (byte, (buffer, dropped)) in (0..16).zip(&state.filled) {
            assert_eq!((buffer[0], *dropped), (byte, 0));
        }
    });
}

#[test]
fn stop_before_delivery_discards_early_samples_and_drains_the_pool() {
    bounded(|| {
        let transport = MockTransport::default();
        let shared = StreamShared::new(SampleQueue::for_streaming(false));
        shared.streaming.store(true, Ordering::SeqCst);
        // Model a stop winning the race between readiness and first delivery.
        shared.request_stop();
        let held = shared.observe_reader_hold();
        transport.script_initial(vec![BulkRead::Fill(1)]);
        let (ready, startup) = ReaderStartup::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| run_reader(&transport, &shared, BUFFER_SIZE, ready));
            // The reader keeps its transfers in flight until the owner has
            // sent receiver OFF, which `shutdown` stands for here.
            held.recv_timeout(WAIT).expect("reader holds its transfers");
            assert_eq!(transport.cancelled.load(Ordering::SeqCst), 0);
            shared.shutdown();
        });
        startup.try_recv().expect("startup").expect("ready");
        assert!(shared.queue.state.lock().expect("queue").filled.is_empty());
        assert_eq!(transport.bulk_calls.lock().expect("mock lock").len(), 0);
        assert_eq!(transport.resubmissions.load(Ordering::SeqCst), 1);
        assert_eq!(transport.drained.load(Ordering::SeqCst), TRANSFER_COUNT);
    });
}

#[test]
fn lost_startup_receiver_releases_the_entire_pool_without_reading() {
    bounded(|| {
        let transport = MockTransport::default();
        let shared = StreamShared::new(SampleQueue::for_streaming(false));
        shared.streaming.store(true, Ordering::SeqCst);
        let (ready, startup) = ReaderStartup::channel();
        drop(startup);
        run_reader(&transport, &shared, BUFFER_SIZE, ready);
        assert!(!shared.running());
        assert_eq!(transport.take_recorded().len(), 0);
        assert_eq!(transport.drained.load(Ordering::SeqCst), 16);
        assert_eq!(transport.bulk_calls.lock().expect("mock lock").len(), 0);
    });
}

#[test]
fn reader_unwind_during_priming_rolls_back_once() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_initial(vec![BulkRead::Unwind]);
        assert!(matches!(device.start_rx(|_| true), Err(Error::Thread)));
        assert!(device.rx_termination().is_none());
        assert_eq!(
            transport.cancelled.load(Ordering::SeqCst),
            TRANSFER_COUNT - 1
        );
        assert_eq!(transport.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert_rolled_back(&transport, &device);
        restart(&transport, &mut device);
    });
}

#[test]
fn reader_exit_before_notification_wakes_and_joins_the_consumer() {
    struct ExitReader;
    impl WorkerSpawner for ExitReader {
        fn spawn(
            &self,
            name: &str,
            run: impl FnOnce() + Send + 'static,
        ) -> std::io::Result<JoinHandle<()>> {
            if name == "airspy-reader" {
                return SystemThreads.spawn(name, move || drop(run));
            }
            SystemThreads.spawn(name, run)
        }
    }

    bounded(|| {
        let (transport, mut device) = mock_device();
        let (tx, rx) = mpsc::channel();
        assert!(matches!(
            device.start_rx_with(move |_| tx.send(()).is_ok(), &ExitReader),
            Err(Error::Thread)
        ));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_rolled_back(&transport, &device);
        restart(&transport, &mut device);
    });
}
