//! Exercise worker failure and reentrant teardown using real threads.
use std::sync::{Arc, Mutex, mpsc};

use super::test_support::{WAIT, bounded, wait_for_reader_exit};
use super::*;
use crate::TransferError;
use crate::control::tests::mock_device;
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
        usb.timeout_on_drain.store(true, Ordering::SeqCst);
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
        usb.timeout_on_drain.store(false, Ordering::SeqCst);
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
    let queue = &shared.queue;
    let (state, _) = queue
        .cv
        .wait_timeout_while(queue.state.lock().expect("queue"), WAIT, |s| !s.shutdown)
        .expect("shutdown");
    assert!(state.shutdown);
    drop(state);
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
