//! Account for the driver's first stop cause independently of failures
//! discovered later while joining workers, switching off or closing output.

use airspy_tools::rx_diagnostic;
use libairspy_rs::{Error, RxStopReason, TransferError};

use super::{Config, print_error};

/// Capture both `stop_rx`'s result and the final stream report. A successful
/// stop can follow a disconnect or a failed automatic receiver OFF.
#[derive(Default)]
pub(crate) struct ReceiverStop {
    pub(super) reason: Option<RxStopReason>,
    pub(super) stop_error: Option<Error>,
    pub(super) off_error: Option<Error>,
    pub(super) worker_panicked: bool,
    pub(super) drain_timed_out: bool,
}

impl ReceiverStop {
    pub(super) fn report_cleanup(&self) -> bool {
        if let Some(err) = &self.stop_error {
            print_error("airspy_stop_rx()", err);
        }
        if let Some(err) = &self.off_error {
            rx_diagnostic!("Receiver OFF failed during RX shutdown: {err}");
        }
        if self.worker_panicked {
            rx_diagnostic!("RX worker panicked");
        }
        if self.drain_timed_out {
            rx_diagnostic!("Timed out draining USB transfers during RX shutdown");
        }
        self.stop_error.is_none()
            && self.off_error.is_none()
            && !self.worker_panicked
            && !self.drain_timed_out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    SampleLimit,
    WavLimit,
    Cancelled,
    OutputFailed { signal: bool },
    Unexpected(Option<RxStopReason>),
}

impl StopReason {
    pub(crate) fn classify(
        config: &Config,
        receiver: Option<RxStopReason>,
        remaining: Option<u64>,
        signal: bool,
        output_ok: bool,
    ) -> Self {
        // A reader failure can race a signal or the last callback. The
        // driver's first stop cause survives a successful stop_rx.
        match receiver {
            Some(RxStopReason::Callback | RxStopReason::Requested) | None => {}
            _ => return Self::Unexpected(receiver),
        }
        if !output_ok {
            return Self::OutputFailed { signal };
        }
        match receiver {
            // The byte budget alone cannot establish completion: -n 0
            // starts at zero and a failed final write also consumes it.
            Some(RxStopReason::Callback) if remaining == Some(0) => {
                if config.receive_wav
                    && (!config.limit_num_samples
                        || config.bytes_to_xfer > config.wav_params.max_data_bytes())
                {
                    Self::WavLimit
                } else {
                    Self::SampleLimit
                }
            }
            // A signal can arrive before RX starts, leaving no report.
            Some(RxStopReason::Requested) | None if signal => Self::Cancelled,
            _ => Self::Unexpected(receiver),
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::SampleLimit => "Sample count reached, exiting...",
            Self::WavLimit => "WAV size limit reached, exiting...",
            Self::Cancelled => "User cancel, exiting...",
            Self::OutputFailed { signal: true } => "User cancel requested, capture output failed",
            Self::OutputFailed { signal: false } => "Capture output failed",
            Self::Unexpected(Some(RxStopReason::Transfer(TransferError::Disconnected))) => {
                "Capture incomplete: Airspy disconnected"
            }
            Self::Unexpected(Some(RxStopReason::RetryLimit(_))) => {
                "Capture incomplete: RX retry limit reached"
            }
            Self::Unexpected(_) => "Capture incomplete: RX stopped unexpectedly",
        }
    }

    pub(crate) fn status(self, cleanup_ok: bool, dropped: u128) -> i32 {
        let expected = matches!(self, Self::SampleLimit | Self::WavLimit | Self::Cancelled);
        i32::from(!expected || !cleanup_ok || dropped != 0)
    }
}
