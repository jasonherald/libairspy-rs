//! End-of-stream reporting is independent of sample delivery. A full
//! channel must never block the reader from publishing a terminal error.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Device, Error, TransferError};

/// Why a successfully started RX stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RxStopReason {
    /// The application called [`Device::stop_rx`] or dropped a pull adapter.
    Requested,
    /// The callback passed to [`Device::start_rx`] returned `false`.
    Callback,
    /// Sample conversion or the callback unwound on the consumer thread.
    ConsumerPanicked,
    /// The USB reader unwound after announcing readiness.
    ReaderPanicked,
    /// A bulk transfer failed with an unrecoverable USB error.
    Transfer(TransferError),
    /// The reader used all consecutive retries. Carries the final failure.
    RetryLimit(RxRetryCause),
}

/// The last event in a run of unsuccessful reads. Different events can
/// contribute to the same retry limit. A full transfer resets the limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RxRetryCause {
    /// The wait expired with a USB transfer still pending.
    Timeout,
    /// A transfer completed without a full block.
    ShortTransfer {
        /// Expected bytes for the active packing mode.
        expected: usize,
        /// Number of bytes received.
        actual: usize,
    },
    /// The final transfer returned a retryable error.
    Transfer(TransferError),
}

/// Snapshot of why RX ended and any cleanup problems observed so far.
/// The reason is stable. Cleanup can finish later, even after an iterator
/// or stream yields `None`. Inspect again after [`Device::stop_rx`] or
/// adapter shutdown for the final report. For `rx_stream_async()`, await
/// `shutdown()` or, after cancellation, `Device::finish_async_rx()`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RxTermination {
    /// First stop cause recorded by the reader, consumer or caller.
    pub reason: RxStopReason,
    /// A worker panicked, possibly after a different stop cause won the race.
    /// Check again after teardown for panics discovered while joining.
    pub worker_panicked: bool,
    /// First failure switching the receiver off during stream teardown,
    /// including confirmation by [`Device::prepare_rx`] when it joins the
    /// previous stream. Later idle commands are independent.
    /// A successful retry leaves this diagnostic intact. Use the result
    /// of [`Device::stop_rx`] to confirm shutdown before maintenance.
    pub receiver_off_error: Option<Error>,
    /// Waiting for a cancelled USB transfer timed out during cleanup.
    pub drain_timed_out: bool,
    /// Samples lost to a full RX ring or exhausted buffer pool over this
    /// entire run. `None` until the workers join. After shutdown, `Some(0)`
    /// means the driver observed no such overrun. Saturates at `u64::MAX`.
    ///
    /// Counts I/Q pairs for IQ formats and ADC samples for real and RAW,
    /// including packed input. This includes all
    /// [callback deltas](super::Transfer::dropped_samples) plus losses
    /// with no later delivery. Do not add the deltas again.
    /// Short USB transfers, USB errors, queued samples skipped on shutdown
    /// and samples discarded by the application are outside this count.
    pub dropped_samples: Option<u64>,
}

/// Only this small record survives the workers. Keeping the sample queue
/// alive on the device would retain the entire buffer pool between runs.
#[derive(Default)]
pub(crate) struct RxStatus {
    reason: OnceLock<RxStopReason>,
    worker_panicked: AtomicBool,
    receiver_off_error: OnceLock<Error>,
    drain_timed_out: AtomicBool,
    dropped_samples: OnceLock<u64>,
}

impl RxStatus {
    pub(super) fn stopped(&self) -> bool {
        self.reason.get().is_some()
    }

    pub(super) fn record(&self, reason: RxStopReason) {
        let _ = self.reason.set(reason);
    }

    pub(super) fn record_panic(&self, reason: RxStopReason) {
        self.worker_panicked.store(true, Ordering::Release);
        self.record(reason);
    }

    pub(super) fn record_off_error(&self, err: &Error) {
        self.receiver_off_error.get_or_init(|| err.clone());
    }

    pub(crate) fn record_drain_timeout(&self) {
        self.drain_timed_out.store(true, Ordering::Release);
    }

    pub(super) fn finish_loss_count(&self, total: u64) {
        let _ = self.dropped_samples.set(total);
    }

    fn snapshot(&self) -> Option<RxTermination> {
        Some(RxTermination {
            reason: *self.reason.get()?,
            worker_panicked: self.worker_panicked.load(Ordering::Acquire),
            receiver_off_error: self.receiver_off_error.get().cloned(),
            drain_timed_out: self.drain_timed_out.load(Ordering::Acquire),
            dropped_samples: self.dropped_samples.get().copied(),
        })
    }
}

impl Device {
    /// Inspect the most recently started RX stream without waiting for
    /// samples, a worker join or a USB command.
    ///
    /// Returns `None` before the first successful start and while that
    /// stream has no recorded stop cause. The first cause wins if stops
    /// race. Cleanup and buffered delivery can still be in progress.
    /// After [`Device::stop_rx`] joins the workers, read the report again for
    /// [`RxTermination::dropped_samples`]. The report survives repeated stops
    /// and failed starts. A successful new start replaces it.
    ///
    /// ```no_run
    /// use libairspy_rs::{Device, RxStopReason, TransferError};
    ///
    /// fn disconnected(device: &Device) -> bool {
    ///     matches!(
    ///         device.rx_termination().map(|end| end.reason),
    ///         Some(RxStopReason::Transfer(TransferError::Disconnected))
    ///     )
    /// }
    /// ```
    #[must_use]
    pub fn rx_termination(&self) -> Option<RxTermination> {
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if let Some(status) = self.async_rx.as_deref().and_then(super::PendingRx::status) {
            return status.snapshot();
        }
        self.rx_status.as_ref()?.snapshot()
    }
}

#[cfg(test)]
mod tests;
