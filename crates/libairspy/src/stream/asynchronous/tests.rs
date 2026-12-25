//! A single polling thread drives the RX future and a separate task
//! that releases each paused USB operation. A blocking poll or destructor
//! cannot reach the release task and fails the bounded test.
use std::future::poll_fn;
use std::sync::mpsc;
use std::task::{Wake, Waker};
use std::time::Instant;

use super::*;
use crate::TransferError;
use crate::control::tests::mock_device;
use crate::reader::SampleBlock;
use crate::stream::test_support::{WAIT, bounded};
use crate::stream::{RxStopReason, TRANSFER_COUNT};
use crate::transport::mock::{BulkRead, MockTransport, wire};

struct Notify(mpsc::SyncSender<()>);

impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        let _ = self.0.try_send(());
    }
}

// Poll again only after a wake. A spin loop would hide lost notifications.
fn run<F: Future + Send>(task: F) -> F::Output {
    let (tx, wake) = mpsc::sync_channel(1);
    let waker = Waker::from(Arc::new(Notify(tx)));
    let mut task = std::pin::pin!(task);
    loop {
        if let Poll::Ready(output) = task.as_mut().poll(&mut Context::from_waker(&waker)) {
            return output;
        }
        wake.recv_timeout(WAIT).expect("future woke executor");
    }
}

fn pending<F: Future>(task: Pin<&mut F>) {
    assert!(
        task.poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

fn while_paused<F: Future + Send>(
    task: F,
    gate: (mpsc::Receiver<()>, mpsc::Sender<()>),
) -> F::Output {
    let mut task = std::pin::pin!(task);
    pending(task.as_mut());
    gate.0.recv_timeout(WAIT).expect("reached pause");
    pending(task.as_mut());
    run(async move { gate.1.send(()).expect("independent task ran") });
    run(task)
}

fn shutdown(device: &mut Device, usb: &MockTransport) {
    usb.script_bulk(vec![BulkRead::WaitForStop]);
    let stream = run(device.rx_stream_async()).expect("start");
    run(stream.shutdown()).expect("shutdown");
    assert_eq!(
        device.rx_termination().expect("report").reason,
        RxStopReason::Requested
    );
}

#[test]
fn executor_progress_during_startup_usb_off_and_join() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = while_paused(device.rx_stream_async(), usb.pause_startup()).expect("ready");
        assert!(stream.rx_termination().is_none());
        while_paused(stream.shutdown(), usb.pause_next_control()).expect("OFF");
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT);
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("restart");
        while_paused(stream.shutdown(), usb.pause_drain()).expect("joined");
        assert_eq!(usb.drained.load(Ordering::SeqCst), 2 * TRANSFER_COUNT);
        assert!(device.rx_off_confirmed);
    });
}

#[test]
fn cancelled_start_before_enable_leaves_rx_off() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        let (off, resume) = usb.pause_next_control();
        let mut start = Box::pin(device.rx_stream_async());
        pending(start.as_mut());
        off.recv_timeout(WAIT).expect("OFF");
        drop(start);
        let mut finish = Box::pin(device.finish_async_rx());
        pending(finish.as_mut());
        resume.send(()).expect("allow OFF");
        run(finish).expect("finished before RX");
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].request, wire::RECEIVER_MODE);
        assert_eq!(calls[0].value, wire::RECEIVER_MODE_OFF);
        assert!(device.rx_termination().is_none());
        shutdown(&mut device, &usb);
    });
}

#[test]
fn cancelled_start_cannot_overlap_a_new_endpoint_or_flash_write() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let (paused, resume) = usb.pause_startup();
        let (draining, release) = usb.pause_drain();
        let mut start = Box::pin(device.rx_stream_async());
        pending(start.as_mut());
        paused.recv_timeout(WAIT).expect("primed");
        drop(start);
        assert!(device.is_streaming(), "startup still owns the endpoint");
        assert!(matches!(
            device.set_sample_type(SampleType::Raw),
            Err(Error::Busy)
        ));
        assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
        assert!(matches!(device.set_packing(true), Err(Error::Busy)));
        // The reader can start draining as soon as Requested is visible,
        // before the owner has even submitted OFF. Observe both barriers
        // before attributing any later control requests to the restart.
        let (off, acknowledge) = usb.pause_next_control();
        resume.send(()).expect("cancel startup");
        off.recv_timeout(WAIT).expect("owner sent OFF");
        acknowledge.send(()).expect("acknowledge OFF");
        draining.recv_timeout(WAIT).expect("draining");
        assert!(device.reader_active());
        assert!(!device.is_streaming(), "delivery has stopped");
        assert!(matches!(
            device.set_sample_type(SampleType::Raw),
            Err(Error::Busy)
        ));
        assert!(matches!(device.set_packing(true), Err(Error::Busy)));
        usb.take_recorded();
        usb.script_reads(vec![Ok(vec![0])]);
        device.set_samplerate(0).expect("set rate without clear");
        assert_eq!(usb.take_recorded().len(), 1);
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let mut restart = Box::pin(device.rx_stream_async());
        pending(restart.as_mut());
        assert_eq!(usb.take_recorded(), []);
        assert_eq!(usb.submitted.load(Ordering::SeqCst), TRANSFER_COUNT);
        run(async move { release.send(()).expect("drain") });
        let stream = run(restart).expect("new stream");
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT);
        run(stream.shutdown()).expect("shutdown");
    });
}

#[test]
fn cancelled_shutdown_keeps_the_off_error_for_restart() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("start");
        usb.script_writes(vec![Err(TransferError::Fault)]);
        let (draining, release) = usb.pause_drain();
        let mut stop = Box::pin(stream.shutdown());
        pending(stop.as_mut());
        draining.recv_timeout(WAIT).expect("draining");
        drop(stop);
        let mut restart = Box::pin(device.rx_stream_async());
        pending(restart.as_mut());
        release.send(()).expect("drain");
        assert!(matches!(
            run(restart),
            Err(Error::Transfer(TransferError::Fault))
        ));
        assert!(matches!(
            device.rx_termination().expect("report").receiver_off_error,
            Some(Error::Transfer(TransferError::Fault))
        ));
        assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
        assert_eq!(usb.submitted.load(Ordering::SeqCst), TRANSFER_COUNT);
        shutdown(&mut device, &usb);
    });
}

#[test]
fn owner_releases_session_before_waking_shutdown() {
    struct CountAtWake(std::sync::Weak<Session>, mpsc::Sender<usize>);
    impl Wake for CountAtWake {
        fn wake(self: Arc<Self>) {
            let _ = self.1.send(self.0.strong_count());
        }
    }

    bounded(|| {
        for fail_off in [false, true] {
            let (usb, mut device) = mock_device();
            usb.script_bulk(vec![BulkRead::WaitForStop]);
            let stream = run(device.rx_stream_async()).expect("start");
            if fail_off {
                usb.script_writes(vec![Err(TransferError::Fault)]);
            }
            let (draining, resume) = usb.pause_drain();
            let session = &stream.device.async_rx.as_ref().expect("pending").session;
            let (tx, count) = mpsc::channel();
            let waker = Waker::from(Arc::new(CountAtWake(Arc::downgrade(session), tx)));
            let mut shutdown = Box::pin(stream.shutdown());
            assert!(
                shutdown
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            draining.recv_timeout(WAIT).expect("draining");
            resume.send(()).expect("finish");
            // Only the device's pending result can still hold the session.
            assert_eq!(count.recv_timeout(WAIT), Ok(1));
            assert_eq!(run(shutdown).is_err(), fail_off);
            drop(device);
            assert_eq!(Arc::strong_count(&usb), 1);
        }
    });
}

#[test]
fn explicit_stop_checks_fresh_off_even_after_successful_background_cleanup() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("start");
        usb.take_recorded();
        usb.script_writes(vec![Ok(vec![]), Err(TransferError::Disconnected)]);
        drop(stream);
        assert!(matches!(
            device.stop_rx(),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|c| c.request == wire::RECEIVER_MODE && c.value == wire::RECEIVER_MODE_OFF)
        );
        // The later, independent confirmation does not rewrite the report.
        assert!(
            device
                .rx_termination()
                .expect("report")
                .receiver_off_error
                .is_none()
        );
    });
}

#[test]
fn explicit_stop_retries_uncollected_off_failure_and_preserves_the_report() {
    bounded(|| {
        for fail_retry in [false, true] {
            let (usb, mut device) = mock_device();
            usb.script_bulk(vec![BulkRead::WaitForStop]);
            let stream = run(device.rx_stream_async()).expect("start");
            usb.take_recorded();
            let retry = if fail_retry {
                Err(TransferError::Disconnected)
            } else {
                Ok(vec![])
            };
            usb.script_writes(vec![Err(TransferError::Fault), retry]);
            drop(stream);
            let result = device.stop_rx();
            if fail_retry {
                assert!(matches!(
                    result,
                    Err(Error::Transfer(TransferError::Disconnected))
                ));
                assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
            } else {
                result.expect("retried OFF");
            }
            assert_eq!(device.rx_off_confirmed, !fail_retry);
            assert!(matches!(
                device.rx_termination().expect("report").receiver_off_error,
                Some(Error::Transfer(TransferError::Fault))
            ));
            let calls = usb.take_recorded();
            assert_eq!(calls.len(), 2);
            assert!(calls.iter().all(|c| c.request == wire::RECEIVER_MODE && c.value == wire::RECEIVER_MODE_OFF));
        }
    });
}

#[test]
fn device_drop_retries_failed_off_in_background_before_releasing_interface() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("start");
        usb.take_recorded();
        usb.script_writes(vec![Err(TransferError::Fault)]);
        drop(stream);
        let deadline = Instant::now() + WAIT;
        while device.async_rx.as_ref().expect("pending").done.is_empty() {
            assert!(Instant::now() < deadline, "no OFF result");
            std::thread::yield_now();
        }
        let (retry, resume) = usb.pause_next_control();
        drop(device);
        retry.recv_timeout(WAIT).expect("final OFF");
        assert!(usb.releases.lock().expect("release log").is_empty());
        resume.send(()).expect("allow release");
        while usb.releases.lock().expect("release log").is_empty() {
            assert!(Instant::now() < deadline, "interface never released");
            std::thread::yield_now();
        }
        assert_eq!(
            *usb.releases.lock().expect("release log"),
            [(USB_INTERFACE, 2)]
        );
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|c| c.request == wire::RECEIVER_MODE && c.value == wire::RECEIVER_MODE_OFF)
        );
    });
}

#[test]
fn implicit_drop_and_device_drop_defer_release_until_drain() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("start");
        let (draining, resume) = usb.pause_drain();
        drop(stream);
        draining.recv_timeout(WAIT).expect("draining");
        drop(device);
        assert!(usb.releases.lock().expect("release log").is_empty());
        run(async move { resume.send(()).expect("drain after drop") });
        let deadline = Instant::now() + WAIT;
        while usb.releases.lock().expect("release log").is_empty() {
            assert!(Instant::now() < deadline, "interface never released");
            std::thread::yield_now();
        }
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT);
        assert_eq!(usb.releases.lock().expect("release log").len(), 1);
    });
}

#[test]
fn delivers_owned_blocks_and_preserves_errors_across_failed_start() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        usb.script_bulk(vec![
            BulkRead::Fill(42),
            BulkRead::FailAfterDelivery(TransferError::Disconnected),
        ]);
        let mut stream = run(device.rx_stream_async()).expect("ready");
        let block = run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))).expect("block");
        assert!(matches!(block.samples, SampleBlock::Raw(bytes) if bytes[0] == 42));
        assert_eq!(block.sample_type, SampleType::Raw);
        assert_eq!(block.dropped_samples, 0);
        assert!(run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))).is_none());
        let reason = RxStopReason::Transfer(TransferError::Disconnected);
        assert_eq!(stream.rx_termination().expect("EOF").reason, reason);
        run(stream.shutdown()).expect("cleanup");
        usb.fail_bulk_open(Error::NoMem);
        assert!(matches!(run(device.rx_stream_async()), Err(Error::NoMem)));
        assert_eq!(
            device.rx_termination().expect("after failure").reason,
            reason
        );
        shutdown(&mut device, &usb);
    });
}

#[test]
fn shutdown_reports_off_failure_and_sync_stop_can_retry() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream = run(device.rx_stream_async()).expect("start");
        usb.script_writes(vec![Err(TransferError::Fault)]);
        assert!(matches!(
            run(stream.shutdown()),
            Err(Error::Transfer(TransferError::Fault))
        ));
        assert!(!device.rx_off_confirmed);
        device.stop_rx().expect("retry");
        assert!(device.rx_off_confirmed);
        assert!(
            device
                .rx_termination()
                .expect("report")
                .receiver_off_error
                .is_some()
        );
    });
}

#[test]
fn implicit_drop_allows_sync_reuse_and_rejects_live_callback() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        drop(run(device.rx_stream_async()).expect("start"));
        device.prepare_rx().expect("reap async workers");
        assert_eq!(usb.drained.load(Ordering::SeqCst), TRANSFER_COUNT);
        assert!(!device.is_streaming());
        device.set_sample_type(SampleType::Raw).expect("idle");
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("sync");
        assert!(matches!(run(device.rx_stream_async()), Err(Error::Busy)));
        assert!(device.is_streaming());
        device.stop_rx().expect("stop sync");
    });
}

#[test]
fn dropped_stream_unblocks_full_channel_and_retains_drain_timeout() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        device.set_sample_type(SampleType::Raw).expect("RAW");
        let (gate, waiting) = mpsc::channel();
        let mut reads = vec![BulkRead::Fill(1); RAW_BUFFER_COUNT];
        reads.extend([BulkRead::Gated(gate), BulkRead::WaitForStop]);
        usb.script_bulk(reads);
        usb.script_drain(vec![BulkRead::Timeout]);
        let stream = run(device.rx_stream_async()).expect("start");
        assert!(stream.device.is_streaming());
        let send = waiting.recv_timeout(WAIT).expect("ninth block");
        let deadline = Instant::now() + WAIT;
        while !stream.rx.is_full() {
            assert!(Instant::now() < deadline, "channel never filled");
            std::thread::yield_now();
        }
        send.send(()).expect("produce into full channel");
        while usb.resubmissions.load(Ordering::SeqCst) <= RAW_BUFFER_COUNT {
            assert!(Instant::now() < deadline, "ninth block never queued");
            std::thread::yield_now();
        }
        drop(stream);
        run(device.finish_async_rx()).expect("unblock sender");
        assert!(!device.is_streaming());
        let end = device.rx_termination().expect("report");
        assert_eq!(end.reason, RxStopReason::Requested);
        assert!(end.drain_timed_out);
        shutdown(&mut device, &usb);
    });
}

#[test]
fn no_usb_on_failed_probe_and_unknown_packing_is_retried_off_executor() {
    bounded(|| {
        let usb = Arc::new(MockTransport::default());
        let mut failed = Device::from_transport(usb.clone());
        usb.take_recorded();
        assert!(matches!(
            run(failed.rx_stream_async()),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        drop(failed);
        assert_eq!(usb.take_recorded(), []);

        let mut device = usb.open_with_packing(vec![Err(TransferError::Fault)]);
        assert!(device.packing_enabled.is_none());
        usb.script_reads(vec![Ok(vec![0])]);
        usb.script_bulk(vec![BulkRead::WaitForStop]);
        let stream =
            while_paused(device.rx_stream_async(), usb.pause_next_control()).expect("ready");
        drop(stream);
        device.stop_rx().expect("sync join");
        assert_eq!(device.packing_enabled, Some(false));
    });
}

#[test]
fn shutdown_reports_reader_panic_and_releases_endpoint() {
    bounded(|| {
        for explicit in [true, false] {
            let (usb, mut device) = mock_device();
            usb.script_bulk(vec![BulkRead::Unwind]);
            let mut stream = run(device.rx_stream_async()).expect("start");
            assert!(run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))).is_none());
            let result = if explicit {
                run(stream.shutdown())
            } else {
                drop(stream);
                device.stop_rx()
            };
            assert!(matches!(result, Err(Error::StreamingThread)));
            assert!(device.rx_termination().expect("report").worker_panicked);
            assert!(!device.rx_off_confirmed);
            shutdown(&mut device, &usb);
        }
    });
}
