use super::*;
use crate::commands::SampleType;
use crate::control::tests::mock_device;
use crate::stream::test_support::{WAIT, bounded, wait_for_reader_exit};
use crate::stream::{BUFFER_SIZE, RAW_BUFFER_COUNT};
use crate::transport::MAX_BULK_RETRIES;
use crate::transport::mock::{BulkRead, MockTransport};
use std::time::Instant;

fn report(device: &Device) -> RxTermination {
    device.rx_termination().expect("recorded stop")
}

#[test]
fn callback_and_requested_stops_survive_cleanup_and_reset_on_start() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        assert!(device.rx_termination().is_none());
        transport.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
        device.start_rx(|_| false).expect("start");
        wait_for_reader_exit(&device);
        assert_eq!(report(&device).reason, RxStopReason::Callback);
        device.stop_rx().expect("join");
        assert_eq!(report(&device).reason, RxStopReason::Callback);

        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("restart");
        assert!(device.rx_termination().is_none());
        assert!(matches!(device.start_rx(|_| false), Err(Error::Busy)));
        assert!(device.rx_termination().is_none());
        device.stop_rx().expect("requested stop");
        let end = report(&device);
        assert_eq!(end.reason, RxStopReason::Requested);
        assert!(end.receiver_off_error.is_none());
        assert!(!end.drain_timed_out);
    });
}

#[test]
fn callback_unwind_is_distinct_from_returning_false_or_a_later_stop() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
        device
            .start_rx(|_| std::panic::resume_unwind(Box::new("test callback")))
            .expect("start");
        wait_for_reader_exit(&device);
        assert_eq!(report(&device).reason, RxStopReason::ConsumerPanicked);
        let _ = device.stop_rx();
        assert_eq!(report(&device).reason, RxStopReason::ConsumerPanicked);
    });
}

#[test]
fn usb_error_survives_automatic_reap_and_failed_restart() {
    bounded(|| {
        for err in [
            TransferError::Disconnected,
            TransferError::Stall,
            TransferError::InvalidArgument,
        ] {
            let (transport, mut device) = mock_device();
            transport.script_bulk(vec![BulkRead::Fail(err)]);
            device.start_rx(|_| true).expect("start");
            wait_for_reader_exit(&device);
            assert_eq!(report(&device).reason, RxStopReason::Transfer(err));
            transport.fail_bulk_open(Error::Busy);
            assert!(matches!(device.start_rx(|_| true), Err(Error::Busy)));
            assert_eq!(report(&device).reason, RxStopReason::Transfer(err));

            transport.script_bulk(vec![BulkRead::WaitForStop]);
            device.start_rx(|_| true).expect("restart");
            assert!(device.rx_termination().is_none());
            device.stop_rx().expect("stop");
            assert_eq!(report(&device).reason, RxStopReason::Requested);
        }
    });
}

#[test]
fn exhaustion_keeps_the_last_failure_in_a_mixed_run() {
    bounded(|| {
        for (last, cause) in [
            (BulkRead::Timeout, RxRetryCause::Timeout),
            (
                BulkRead::Short(7),
                RxRetryCause::ShortTransfer {
                    actual: 7,
                    expected: BUFFER_SIZE,
                },
            ),
            (
                BulkRead::Fail(TransferError::Fault),
                RxRetryCause::Transfer(TransferError::Fault),
            ),
        ] {
            let (transport, mut device) = mock_device();
            let mut script = vec![BulkRead::Timeout; MAX_BULK_RETRIES];
            script.push(last);
            transport.script_bulk(script);
            device.start_rx(|_| true).expect("start");
            wait_for_reader_exit(&device);
            device.stop_rx().expect("join");
            assert_eq!(report(&device).reason, RxStopReason::RetryLimit(cause));
        }
    });
}

#[test]
fn cleanup_failures_never_replace_the_transfer_error() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.timeout_on_drain.store(true, Ordering::SeqCst);
        transport.script_bulk(vec![BulkRead::Fail(TransferError::Stall)]);
        transport.script_writes(vec![Ok(vec![]), Ok(vec![]), Err(TransferError::Fault)]);
        device.start_rx(|_| true).expect("start");
        wait_for_reader_exit(&device);
        device.stop_rx().expect("retry OFF");
        let end = report(&device);
        assert_eq!(end.reason, RxStopReason::Transfer(TransferError::Stall));
        assert!(matches!(
            end.receiver_off_error,
            Some(Error::Transfer(TransferError::Fault))
        ));
        assert!(end.drain_timed_out);

        transport.timeout_on_drain.store(false, Ordering::SeqCst);
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("restart");
        assert!(device.rx_termination().is_none());
        device.stop_rx().expect("stop");
        let next = report(&device);
        assert!(next.receiver_off_error.is_none());
        assert!(!next.drain_timed_out);
    });
}

#[test]
fn preparation_keeps_failed_off_with_the_session_it_just_reaped() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::Fail(TransferError::Disconnected)]);
        device.start_rx(|_| true).expect("start");
        wait_for_reader_exit(&device);
        assert!(report(&device).receiver_off_error.is_none());

        // prepare_rx joins the previous workers before confirming OFF.
        transport.script_writes(vec![Err(TransferError::Stall)]);
        assert!(matches!(
            device.prepare_rx(),
            Err(Error::Transfer(TransferError::Stall))
        ));
        assert!(device.stream_workers().is_none());
        device.stop_rx().expect("retry OFF");
        let end = report(&device);
        assert_eq!(end.reason, DISCONNECT);
        assert!(matches!(
            end.receiver_off_error,
            Some(Error::Transfer(TransferError::Stall))
        ));
    });
}

#[test]
fn unrelated_off_and_failed_start_do_not_change_a_finished_report() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("start");
        device.stop_rx().expect("finish session");
        transport.script_writes(vec![Err(TransferError::Stall)]);
        assert!(device.stop_rx().is_err());
        assert!(report(&device).receiver_off_error.is_none());
        // Successful preflight, then both RX and its rollback fail.
        transport.script_writes(vec![
            Ok(vec![]),
            Err(TransferError::Fault),
            Err(TransferError::Stall),
        ]);
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::Transfer(TransferError::Fault))
        ));
        assert!(report(&device).receiver_off_error.is_none());
        assert_eq!(report(&device).reason, RxStopReason::Requested);
    });
}

#[test]
fn poisoned_receiver_lock_records_thread_error_without_issuing_off() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("start");
        transport.take_recorded();
        let shared = &device.stream_workers().expect("workers").shared;
        let unwind = std::panic::catch_unwind(|| {
            let _lock = shared.receiver_off.lock().expect("lock");
            std::panic::resume_unwind(Box::new("poison receiver lock"));
        });
        assert!(unwind.is_err());
        assert!(matches!(device.stop_rx(), Err(Error::Thread)));
        assert!(matches!(
            report(&device).receiver_off_error,
            Some(Error::Thread)
        ));
        assert_eq!(transport.take_recorded(), []);
    });
}

#[test]
fn explicit_off_failure_is_returned_and_remains_inspectable() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("start");
        transport.script_writes(vec![Err(TransferError::Disconnected)]);
        assert!(matches!(
            device.stop_rx(),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        device.stop_rx().expect("retry OFF");
        let end = report(&device);
        assert_eq!(end.reason, RxStopReason::Requested);
        assert!(matches!(
            end.receiver_off_error,
            Some(Error::Transfer(TransferError::Disconnected))
        ));
    });
}

#[test]
fn status_does_not_wait_for_automatic_off() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        let (tx, rx) = std::sync::mpsc::channel();
        transport.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
        device
            .start_rx(move |_| {
                tx.send(transport.pause_next_control())
                    .expect("announce OFF");
                false
            })
            .expect("start");
        let (entered, resume) = rx.recv_timeout(WAIT).expect("callback");
        entered.recv_timeout(WAIT).expect("automatic OFF");
        assert_eq!(report(&device).reason, RxStopReason::Callback);
        resume.send(()).expect("resume");
        device.stop_rx().expect("stop");
    });
}

const DISCONNECT: RxStopReason = RxStopReason::Transfer(TransferError::Disconnected);

fn fill_adapter(transport: &MockTransport, device: &mut Device) {
    device.set_sample_type(SampleType::Raw).expect("raw");
    let mut script = vec![BulkRead::Fill(1); RAW_BUFFER_COUNT];
    script.push(BulkRead::FailAfterDelivery(TransferError::Disconnected));
    transport.script_bulk(script);
}

// No receive until the disconnect has been observed. A terminal message
// sent through the full data channel would deadlock here.
fn wait_for_disconnect(mut read: impl FnMut() -> Option<RxTermination>) {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(end) = read() {
            assert_eq!(end.reason, DISCONNECT);
            return;
        }
        assert!(Instant::now() < deadline, "missing disconnect");
        std::thread::yield_now();
    }
}

#[test]
fn iterator_reports_disconnect_before_draining_and_after_eof() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        fill_adapter(&transport, &mut device);
        let mut blocks = device.rx_blocks().expect("iterator");
        wait_for_disconnect(|| blocks.rx_termination());
        assert_eq!(blocks.by_ref().count(), RAW_BUFFER_COUNT);
        assert_eq!(blocks.rx_termination().expect("EOF").reason, DISCONNECT);
        drop(blocks);
        assert_eq!(report(&device).reason, DISCONNECT);
    });
}

#[cfg(any(feature = "smol", feature = "tokio"))]
fn drain_stream(
    stream: &mut (impl futures_core::Stream<Item = crate::reader::OwnedTransfer> + Unpin),
) -> (usize, u64) {
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let deadline = Instant::now() + WAIT;
    let mut count = 0;
    let mut dropped = 0;
    loop {
        assert!(Instant::now() < deadline, "stream failed to close");
        match Pin::new(&mut *stream).poll_next(&mut cx) {
            Poll::Ready(Some(block)) => {
                count += 1;
                dropped += block.dropped_samples;
            }
            Poll::Ready(None) => break,
            Poll::Pending => std::thread::yield_now(),
        }
    }
    (count, dropped)
}

#[cfg(feature = "tokio")]
#[test]
fn tokio_reports_disconnect_before_draining_and_after_eof() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        fill_adapter(&transport, &mut device);
        let mut stream = device.rx_stream_tokio().expect("tokio");
        wait_for_disconnect(|| stream.rx_termination());
        assert_eq!(drain_stream(&mut stream), (RAW_BUFFER_COUNT, 0));
        assert_eq!(stream.rx_termination().expect("EOF").reason, DISCONNECT);
        drop(stream);
        assert_eq!(report(&device).reason, DISCONNECT);
    });
}

#[cfg(feature = "smol")]
#[test]
fn smol_reports_disconnect_before_draining_and_after_eof() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        fill_adapter(&transport, &mut device);
        let mut stream = device.rx_stream_smol().expect("smol");
        wait_for_disconnect(|| stream.rx_termination());
        assert_eq!(drain_stream(&mut stream), (RAW_BUFFER_COUNT, 0));
        assert_eq!(stream.rx_termination().expect("EOF").reason, DISCONNECT);
        drop(stream);
        assert_eq!(report(&device).reason, DISCONNECT);
    });
}

#[cfg(feature = "smol")]
#[test]
fn smol_zero_reported_loss_can_accompany_a_disconnect_and_off_failure() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![
            BulkRead::Fill(1),
            BulkRead::FailAfterDelivery(TransferError::Disconnected),
        ]);
        // Initial OFF and RX succeed. Fail the first OFF during teardown.
        transport.script_writes(vec![Ok(vec![]), Ok(vec![]), Err(TransferError::Fault)]);
        let mut stream = device.rx_stream_smol().expect("smol");
        assert_eq!(drain_stream(&mut stream), (1, 0));
        drop(stream);

        let end = report(&device);
        assert_eq!(end.reason, DISCONNECT);
        assert!(matches!(
            end.receiver_off_error,
            Some(Error::Transfer(TransferError::Fault))
        ));
    });
}

#[test]
fn disconnecting_a_blocked_sender_keeps_the_requested_stop() {
    bounded(|| {
        let (transport, mut device) = mock_device();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tx.send(()).expect("fill channel");
        let (entered, sending) = std::sync::mpsc::channel();
        transport.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
        device
            .start_rx(move |_| {
                entered.send(()).expect("at send");
                tx.send(()).is_ok()
            })
            .expect("start");
        sending
            .recv_timeout(WAIT)
            .expect("consumer reached full channel");
        // The send can only return false once stop_adapter drops rx.
        device.stop_adapter(rx);
        assert_eq!(report(&device).reason, RxStopReason::Requested);
    });
}

#[test]
fn dropping_an_adapter_reports_requested_and_keeps_off_errors() {
    type Run = fn(&mut Device) -> crate::Result<()>;
    let adapters: &[Run] = &[
        |device| device.rx_blocks().map(drop),
        #[cfg(feature = "tokio")]
        |device| device.rx_stream_tokio().map(drop),
        #[cfg(feature = "smol")]
        |device| device.rx_stream_smol().map(drop),
    ];
    for &run in adapters {
        bounded(move || {
            let (transport, mut device) = mock_device();
            transport.script_bulk(vec![BulkRead::WaitForStop]);
            transport.script_writes(vec![Ok(vec![]), Ok(vec![]), Err(TransferError::Fault)]);
            run(&mut device).expect("start and drop");
            let end = report(&device);
            assert_eq!(end.reason, RxStopReason::Requested);
            assert!(matches!(
                end.receiver_off_error,
                Some(Error::Transfer(TransferError::Fault))
            ));
        });
    }
}
