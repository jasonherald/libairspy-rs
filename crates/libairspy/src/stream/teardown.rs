//! Exercise worker failure and reentrant teardown using real threads.
use std::sync::{Arc, Mutex, mpsc};

use super::test_support::{WAIT, bounded, wait_for_reader_exit};
use super::*;
use crate::TransferError;
use crate::control::tests::mock_device;
use crate::transport::MAX_BULK_RETRIES;
use crate::transport::mock::{BulkRead, MockTransport, wire};

fn restart(usb: &MockTransport, device: &mut Device) {
    usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
    let (tx, rx) = mpsc::channel();
    device
        .start_rx(move |_| tx.send(()).is_ok())
        .expect("restart");
    rx.recv_timeout(WAIT).expect("samples after restart");
    device.stop_rx().expect("clean shutdown");
}

#[test]
fn disconnect_cuts_off_queued_callbacks_before_drain() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("raw");
        let (gate, next) = mpsc::channel();
        let (draining, drain) = usb.pause_drain();
        usb.script_bulk(vec![
            BulkRead::Fill(1),
            BulkRead::GatedFill(0, gate),
            BulkRead::Fill(2),
            BulkRead::Fail(TransferError::Disconnected),
        ]);
        let (called, calls) = mpsc::channel();
        let (finish, resume) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                called.send(bytes[0]).expect("record callback");
                resume.recv_timeout(WAIT).is_ok()
            })
            .expect("start");
        assert_eq!(calls.recv_timeout(WAIT), Ok(1));
        next.recv_timeout(WAIT)
            .expect("next read")
            .send(())
            .expect("queue more");
        draining.recv_timeout(WAIT).expect("cancelled transfers");
        let end = device.rx_termination().expect("failure during drain");
        let running = device.is_streaming();
        let queue = &device.stream_workers().expect("workers").shared.queue;
        assert_eq!(queue.state.lock().expect("queue").filled.len(), 2);
        // The first callback can finish normally. Neither queued block may
        // enter the callback, even though it returned true.
        finish.send(()).expect("finish callback");
        drop(finish);
        let next_call = calls.recv_timeout(WAIT);
        drain.send(()).expect("release drain");
        device.stop_rx().expect("join");
        assert_eq!(next_call, Err(mpsc::RecvTimeoutError::Disconnected));
        assert!(!running);
        assert_eq!(
            end.reason,
            RxStopReason::Transfer(TransferError::Disconnected)
        );
        assert_eq!(device.rx_termination().expect("joined").reason, end.reason);
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
    });
}

#[test]
fn terminal_errors_wake_an_idle_consumer_before_drain() {
    bounded(|| {
        for err in [
            Some(TransferError::Stall),
            Some(TransferError::InvalidArgument),
            None,
        ] {
            let (usb, mut device) = mock_device();
            let (script, reason, pending) = match err {
                Some(err) => (
                    vec![BulkRead::Fail(err)],
                    RxStopReason::Transfer(err),
                    TRANSFER_COUNT - 1,
                ),
                None => (
                    vec![BulkRead::Timeout; MAX_BULK_RETRIES + 1],
                    RxStopReason::RetryLimit(RxRetryCause::Timeout),
                    TRANSFER_COUNT,
                ),
            };
            usb.script_bulk_after_consumer_wait(script);
            let (draining, drain) = usb.pause_drain();
            let (tx, rx) = mpsc::channel();
            device
                .start_rx(move |_| tx.send(()).is_ok())
                .expect("start");
            draining.recv_timeout(WAIT).expect("cancelled transfers");
            assert_eq!(device.rx_termination().expect("stop").reason, reason);
            assert!(!device.is_streaming(), "{reason:?}");
            assert_eq!(
                rx.recv_timeout(WAIT),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), pending);
            assert_eq!(usb.drained.load(Ordering::SeqCst), 0);
            drain.send(()).expect("release drain");
            wait_for_reader_exit(&device);
            assert_eq!(usb.drained.load(Ordering::SeqCst), pending);
            device.stop_rx().expect("join");
            assert_eq!(device.rx_termination().expect("joined").reason, reason);
        }
    });
}

fn assert_controls_during_drain(usb: &MockTransport, device: &Device) {
    // A rate request is legal even during RX, but it must not claim
    // the endpoint to clear its halt while the reader still owns it.
    usb.script_reads(vec![Ok(vec![0])]);
    device.set_samplerate(0).expect("rate");
    assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
    let calls = usb.take_recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request, wire::SET_SAMPLERATE);
}

fn assert_restart_sequence(usb: &MockTransport) {
    let calls: Vec<_> = usb
        .take_recorded()
        .iter()
        .map(|c| (c.request, c.value))
        .collect();
    assert_eq!(
        calls,
        [
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF), // automatic
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF), // confirm
            (wire::CLEAR_HALT_MARKER, 0),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
        ]
    );
}

#[test]
fn restart_waits_for_drain_before_reusing_the_endpoint() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        let (draining, drain) = usb.pause_drain();
        usb.script_bulk(vec![BulkRead::Fail(TransferError::Stall)]);
        device.start_rx(|_| true).expect("start");
        draining.recv_timeout(WAIT).expect("cancelled transfers");
        assert!(!device.is_streaming());
        usb.take_recorded();
        assert_controls_during_drain(&usb, &device);

        // reap_finished_workers retains the previous report across join.
        // Its extra reference tells us the restart reached the old workers.
        let status = Arc::clone(device.rx_status.as_ref().expect("previous report"));
        let before = Arc::strong_count(&status);
        usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
        let (sample, received) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            device
                .start_rx(move |_| sample.send(()).is_ok())
                .expect("restart");
            device
        });
        let deadline = std::time::Instant::now() + WAIT;
        while Arc::strong_count(&status) == before && !owner.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "restart never reached join"
            );
            std::thread::yield_now();
        }
        assert!(!owner.is_finished());
        assert_eq!(usb.take_recorded(), []);
        assert_eq!(usb.submitted.load(Ordering::SeqCst), TRANSFER_COUNT);
        drain.send(()).expect("release drain");
        let mut device = owner.join().expect("restart");
        received.recv_timeout(WAIT).expect("samples after restart");
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert!(device.rx_termination().is_none());
        device.stop_rx().expect("stop new stream");
        assert_eq!(
            device.rx_termination().expect("new stop").reason,
            RxStopReason::Requested
        );
        assert_restart_sequence(&usb);
    });
}

#[test]
fn partial_drain_discards_late_data_and_restart_uses_a_fresh_pool() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Fail(TransferError::Stall)]);
        usb.script_drain(vec![
            BulkRead::Fill(0x55),
            BulkRead::Fail(TransferError::Cancelled),
            BulkRead::Timeout,
            // Fail if the reader waits again or this script leaks into the restart.
            BulkRead::Unwind,
        ]);
        let (callback, calls) = mpsc::channel();
        device
            .start_rx(move |_| callback.send(()).is_ok())
            .expect("start");
        wait_for_reader_exit(&device);
        let end = device.rx_termination().expect("stall");
        assert_eq!(end.reason, RxStopReason::Transfer(TransferError::Stall));
        assert!(end.drain_timed_out);
        assert_eq!(
            calls.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let queue = &device.stream_workers().expect("workers").shared.queue;
        assert!(queue.state.lock().expect("queue").filled.is_empty());
        assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert_eq!(usb.drained.load(Ordering::SeqCst), 2);
        assert_eq!(usb.resubmissions.load(Ordering::SeqCst), 0);

        // Restart directly. All new requests stay pending until stop_rx.
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("restart");
        assert!(device.rx_termination().is_none());
        device.stop_rx().expect("stop");
        assert!(!device.rx_termination().expect("new stop").drain_timed_out);
        assert_eq!(usb.submitted.load(Ordering::SeqCst), 2 * TRANSFER_COUNT);
        assert_eq!(usb.drained.load(Ordering::SeqCst), 2 + TRANSFER_COUNT);
    });
}

#[test]
fn reader_panic_wakes_consumer_and_switches_off() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Unwind]);
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |_| tx.send(()).is_ok())
            .expect("start");
        wait_for_reader_exit(&device);
        assert_eq!(
            rx.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let calls = usb.take_recorded();
        let last = calls.last().expect("automatic OFF");
        assert_eq!(
            (last.request, last.value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
        assert!(matches!(device.stop_rx(), Err(Error::StreamingThread)));
        let end = device.rx_termination().expect("reader report");
        assert_eq!(end.reason, RxStopReason::ReaderPanicked);
        assert!(end.worker_panicked);
        // The wait took one buffer before unwinding.
        assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert!(!end.drain_timed_out);
        assert!(device.stream_workers().is_none());
        restart(&usb, &mut device);
    });
}

#[test]
fn reader_panic_preserves_drain_timeout() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_drain(vec![BulkRead::Timeout]);
        usb.script_bulk(vec![BulkRead::Unwind]);
        device.start_rx(|_| true).expect("start");
        wait_for_reader_exit(&device);
        assert!(matches!(device.stop_rx(), Err(Error::StreamingThread)));
        let end = device.rx_termination().expect("reader report");
        assert_eq!(end.reason, RxStopReason::ReaderPanicked);
        assert!(end.worker_panicked);
        assert!(end.drain_timed_out);
        assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert_eq!(usb.drained.load(Ordering::SeqCst), 0);
        restart(&usb, &mut device);
    });
}

#[test]
fn callback_panic_fails_stop_and_allows_recovery() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
        device
            .start_rx(|_| std::panic::resume_unwind(Box::new("test callback")))
            .expect("start");
        wait_for_reader_exit(&device);
        assert!(matches!(device.stop_rx(), Err(Error::StreamingThread)));
        let end = device.rx_termination().expect("callback report");
        assert_eq!(end.reason, RxStopReason::ConsumerPanicked);
        assert!(end.worker_panicked);
        assert!(device.stream_workers().is_none());
        assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
        restart(&usb, &mut device);
    });
}

#[test]
fn reader_unwind_ends_iterator_and_preserves_failure_after_drop() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Unwind]);
        let mut blocks = device.rx_blocks().expect("iterator");
        assert!(blocks.next().is_none());
        let end = blocks.rx_termination().expect("reader report");
        assert_eq!(end.reason, RxStopReason::ReaderPanicked);
        assert!(end.worker_panicked);
        drop(blocks);
        assert!(device.rx_termination().expect("after drop").worker_panicked);
        assert!(device.stream_workers().is_none());
        restart(&usb, &mut device);
    });
}

#[test]
fn restart_surfaces_previous_worker_failure_once() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Unwind]);
        device.start_rx(|_| true).expect("start");
        wait_for_reader_exit(&device);
        usb.take_recorded();
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::StreamingThread)
        ));
        assert!(device.stream_workers().is_none());
        assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
        assert_eq!(usb.take_recorded().len(), 0);
        restart(&usb, &mut device);
    });
}

#[test]
fn callback_stop_and_restart_never_join_the_caller() {
    bounded(|| {
        let (usb, device) = mock_device();
        usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
        let owner = Arc::new(Mutex::new(device));
        let callback = Arc::clone(&owner);
        let (tx, rx) = mpsc::channel();
        owner
            .lock()
            .expect("start lock")
            .start_rx(move |_| {
                let mut device = callback.lock().expect("callback lock");
                assert!(matches!(device.stop_rx(), Err(Error::Busy)));
                assert!(!device.is_streaming());
                assert!(matches!(device.prepare_rx(), Err(Error::Busy)));
                assert!(matches!(device.start_rx(|_| true), Err(Error::Busy)));
                assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
                assert!(device.stream_workers().is_some());
                tx.send(()).expect("callback finished");
                true
            })
            .expect("start");
        rx.recv_timeout(WAIT).expect("callback cancellation");
        let mut device = owner.lock().expect("owner lock");
        wait_for_reader_exit(&device);
        assert_eq!(
            device.rx_termination().expect("end").reason,
            RxStopReason::Requested
        );
        device.stop_rx().expect("join externally");
        restart(&usb, &mut device);
    });
}

#[test]
fn dropping_device_from_callback_leaves_off_to_reader() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
        let (give, take) = mpsc::channel::<Device>();
        let (done, dropped) = mpsc::channel();
        device
            .start_rx(move |_| {
                drop(take.recv_timeout(WAIT).expect("device"));
                done.send(()).expect("dropped");
                true
            })
            .expect("start");
        let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
        usb.take_recorded();
        let (off, resume) = usb.pause_next_control();
        give.send(device).expect("transfer ownership");
        dropped.recv_timeout(WAIT).expect("drop without joining");
        off.recv_timeout(WAIT).expect("reader OFF");
        assert!(!shared.running());
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].request, calls[0].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
        resume.send(()).expect("finish OFF");
        let deadline = std::time::Instant::now() + WAIT;
        while Arc::strong_count(&shared) > 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(Arc::strong_count(&shared), 1);
    });
}

pub(super) fn wait_for_shutdown(shared: &StreamShared) {
    let queue = &shared.queue;
    let (state, _) = queue
        .cv
        .wait_timeout_while(queue.state.lock().expect("queue"), WAIT, |s| !s.shutdown)
        .expect("shutdown");
    assert!(state.shutdown);
}

#[test]
fn completion_after_shutdown_is_neither_queued_nor_resubmitted() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        let (gate, waiting) = mpsc::channel();
        usb.script_bulk(vec![BulkRead::GatedFill(0, gate)]);
        let (callback, calls) = mpsc::channel();
        device
            .start_rx(move |_| callback.send(()).is_ok())
            .expect("start");
        let release = waiting.recv_timeout(WAIT).expect("reader in wait");
        let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
        let owner = std::thread::spawn(move || {
            device.stop_rx().expect("stop");
            device
        });

        // The owner has shut down the queue and cannot join the reader
        // until the already pending transfer completes.
        wait_for_shutdown(&shared);
        assert!(!owner.is_finished());
        release.send(()).expect("complete pending transfer");
        let mut device = owner.join().expect("owner");
        assert_eq!(calls.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(shared.queue.state.lock().expect("queue").filled.is_empty());
        assert_eq!(
            device.rx_termination().expect("stop reason").reason,
            RxStopReason::Requested
        );
        assert_eq!(usb.resubmissions.load(Ordering::SeqCst), 0);
        assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        restart(&usb, &mut device);
    });
}

// Stop from the owner while the callback is inside its delivery gate.
fn stop_with_blocked_callback(fail: bool) -> (Result<()>, RxTermination) {
    let (usb, mut device) = mock_device();
    usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
    let (entered, blocked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    device
        .start_rx(move |_| {
            entered.send(()).expect("entered");
            resume.recv_timeout(WAIT).expect("release callback");
            if fail {
                std::panic::resume_unwind(Box::new("late callback panic"));
            }
            true
        })
        .expect("start");
    blocked.recv_timeout(WAIT).expect("callback in progress");
    let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
    if fail {
        usb.script_writes(vec![Err(TransferError::Fault)]);
    }
    let owner = std::thread::spawn(move || {
        let result = device.stop_rx();
        (device, result)
    });
    wait_for_shutdown(&shared);
    assert!(!owner.is_finished());
    release.send(()).expect("release callback");
    let (mut device, result) = owner.join().expect("external stop");
    assert!(device.stream_workers().is_none());
    assert_eq!(Arc::strong_count(&shared), 1);
    let end = device.rx_termination().expect("stop");
    assert_eq!(end.reason, RxStopReason::Requested);

    restart(&usb, &mut device);
    (result, end)
}

#[test]
fn external_stop_waits_for_blocked_callback() {
    bounded(|| {
        let (result, end) = stop_with_blocked_callback(false);
        result.expect("successful stop");
        assert!(!end.worker_panicked);
        assert!(end.receiver_off_error.is_none());
    });
}

#[test]
fn external_stop_preserves_late_callback_panic_and_off_failure() {
    bounded(|| {
        let (result, end) = stop_with_blocked_callback(true);
        assert!(matches!(result, Err(Error::StreamingThread)));
        assert!(end.worker_panicked);
        assert!(matches!(
            end.receiver_off_error,
            Some(Error::Transfer(TransferError::Fault))
        ));
    });
}
