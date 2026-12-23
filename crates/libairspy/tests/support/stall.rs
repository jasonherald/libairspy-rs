use libairspy_rs::Device;
use std::time::Duration;

/// Fail a stalled hardware test independently of the reader's retry
/// limit, including when a worker is stuck inside a USB call.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Run a device-borrowing capture on a worker thread, failing the
/// test if it does not finish within [`STALL_TIMEOUT`]. The device
/// moves through the worker and back so a timed-out capture cannot
/// race a reopened handle.
pub(super) fn with_stall_guard<T: Send + 'static>(
    device: Device,
    capture: impl FnOnce(&mut Device) -> T + Send + 'static,
) -> (Device, T) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut device = device;
        // A panicking capture must surface as itself, not as a
        // 30-second "stalled" timeout: catch it and re-raise on the
        // test thread immediately.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture(&mut device)));
        // A dropped receiver (timed-out test) makes this send a no-op.
        let _ = tx.send(result.map(|value| (device, value)));
    });
    // On a true stall the worker stays blocked in the USB read and
    // keeps the exclusive handle — nothing outside the kernel can
    // cancel that read, so the honest behavior is a prompt, explicit
    // failure. Later opens in the same run may then fail too; with
    // hardware that wedged, replug the Airspy before rerunning.
    let outcome = rx.recv_timeout(STALL_TIMEOUT).expect(
        "device stalled: capture did not finish within STALL_TIMEOUT \
         (the worker thread still holds the USB handle; replug the \
         Airspy before rerunning)",
    );
    match outcome {
        Ok(pair) => pair,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}
