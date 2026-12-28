//! When the driver lets go of the callback. An application can give the
//! closure a value whose `Drop` tells another thread that no more
//! samples will come, as `airspy_rx` does to end a capture at once.
//!
//! The cause of the stream's end is recorded by then, and the first
//! cause stays. A callback that told the other thread itself, before it
//! returned `false`, would race that thread's `stop_rx` for it.

use std::sync::mpsc;

use super::teardown::wait_for_shutdown;
use super::test_support::{WAIT, bounded};
use super::*;
use crate::TransferError;
use crate::control::tests::mock_device;
use crate::transport::mock::BulkRead;

/// Sends when the closure that owns it is dropped.
struct Released(mpsc::Sender<()>);

impl Drop for Released {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[test]
fn the_callback_is_dropped_when_delivery_ends_without_a_stop() {
    bounded(|| {
        let unplugged = TransferError::Disconnected;
        for (script, keep_going, reason) in [
            // The callback ends the stream itself.
            (
                vec![BulkRead::Fill(1), BulkRead::WaitForStop],
                false,
                RxStopReason::Callback,
            ),
            // The stream fails while the callback asks for more.
            (
                vec![BulkRead::Fill(1), BulkRead::FailAfterDelivery(unplugged)],
                true,
                RxStopReason::Transfer(unplugged),
            ),
        ] {
            let (usb, mut device) = mock_device();
            usb.script_bulk(script);
            let (dropped, released) = mpsc::channel();
            let guard = Released(dropped);
            device
                .start_rx(move |_| {
                    let _held = &guard;
                    keep_going
                })
                .expect("start");
            // Nobody has called stop_rx.
            released
                .recv_timeout(WAIT)
                .expect("the driver kept the callback after delivery ended");
            // The stream has reported its end by then.
            assert!(!device.is_streaming());
            let end = device.rx_termination().expect("report");
            assert_eq!(end.reason, reason);
            // A stop that follows does not replace the cause.
            device.stop_rx().expect("stop");
            let end = device.rx_termination().expect("report");
            assert_eq!(end.reason, reason);
        }
    });
}

#[test]
fn a_stop_during_the_last_callback_is_the_cause_of_the_end() {
    bounded(|| {
        let (usb, mut device) = mock_device();
        usb.script_bulk(vec![BulkRead::Fill(1), BulkRead::WaitForStop]);
        let (entered, blocked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        device
            .start_rx(move |_| {
                entered.send(()).expect("entered");
                resume.recv_timeout(WAIT).expect("release callback");
                false
            })
            .expect("start");
        blocked.recv_timeout(WAIT).expect("callback in progress");
        let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
        let owner = std::thread::spawn(move || {
            let result = device.stop_rx();
            (device, result)
        });
        wait_for_shutdown(&shared);
        release.send(()).expect("release callback");
        let (device, result) = owner.join().expect("owner");
        result.expect("stop");
        // The callback ended the stream as well, but the stop came first.
        let end = device.rx_termination().expect("report");
        assert_eq!(end.reason, RxStopReason::Requested);
    });
}
