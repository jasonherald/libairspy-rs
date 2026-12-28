//! When the driver lets go of the callback. An application can give the
//! closure a value whose `Drop` tells another thread that no more
//! samples will come, as `airspy_rx` does to end a capture at once.

use std::sync::mpsc;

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
            device.stop_rx().expect("stop");
        }
    });
}
