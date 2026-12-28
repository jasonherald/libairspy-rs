//! Smol `Stream` adapter — gated on `feature = "smol"`, mirroring
//! librtlsdr-rs's per-runtime bridge shape (`async-channel`'s
//! `Receiver` already implements `Stream`; `blocking` is not needed
//! because this engine owns its own threads).

use std::pin::Pin;
use std::task::{Context, Poll};

use async_channel::{Receiver, Sender};
use futures_core::Stream;

use crate::device::Device;
use crate::error::Result;
use crate::reader::OwnedTransfer;
use crate::stream::{RAW_BUFFER_COUNT, Transfer};

/// The consumer-side bridge — see the tokio twin; identical policy.
fn forward_smol(tx: &Sender<OwnedTransfer>, transfer: Transfer<'_>) -> bool {
    tx.send_blocking(OwnedTransfer::from(transfer)).is_ok()
}

/// Async sample stream for smol (and any runtime-agnostic) consumers;
/// created by [`Device::rx_stream_smol`]. Dropping it stops the
/// stream (`airspy_stop_rx` semantics).
#[derive(Debug)]
pub struct SmolTransferStream<'d> {
    device: &'d mut Device,
    /// `Option` so `Drop` can disconnect the channel BEFORE joining
    /// the workers (the PR #53 deadlock ordering); boxed-pinned
    /// because `async_channel::Receiver` is `!Unpin`.
    rx: Option<Pin<Box<Receiver<OwnedTransfer>>>>,
}

impl SmolTransferStream<'_> {
    /// Inspect [`Device::rx_termination`] even with buffered samples or
    /// after receiving `None`. Drop this stream before inspecting the
    /// final cleanup result on the device.
    #[must_use]
    pub fn rx_termination(&self) -> Option<crate::RxTermination> {
        self.device.rx_termination()
    }

    /// The device that this stream reads from, for retuning and for the
    /// gain, AGC, bias and sample rate setters between two polls. See
    /// [`BlockIter::device`](crate::reader::BlockIter::device) for what
    /// else the reference lends, what stays out of reach and the blocks
    /// that were already on their way (#236). Pass the stream as
    /// `impl Stream<Item = OwnedTransfer>` to code that should receive
    /// samples and nothing more.
    ///
    /// These setters are blocking calls. Each one holds its thread until
    /// the radio has answered its USB control requests: one for most of
    /// them, five for [`Device::set_manual_gain`] and for the linearity
    /// and sensitivity gains.
    #[must_use]
    pub fn device(&self) -> &Device {
        self.device
    }
}

impl Stream for SmolTransferStream<'_> {
    type Item = OwnedTransfer;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<OwnedTransfer>> {
        match self.rx.as_mut() {
            Some(rx) => rx.as_mut().poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}

impl Drop for SmolTransferStream<'_> {
    fn drop(&mut self) {
        self.device.stop_adapter(self.rx.take());
    }
}

impl Device {
    /// Start streaming and return a runtime-agnostic async `Stream`
    /// of owned sample blocks — the smol counterpart of
    /// [`Device::rx_blocks`], with identical backpressure and
    /// drop accounting. Construction synchronously checks endpoint setup
    /// and propagates [`Device::start_rx`] errors before the first poll.
    /// Use [`Device::rx_stream_async`] for asynchronous startup and shutdown.
    /// While the stream lives, [`SmolTransferStream::device`] reaches the
    /// device to retune it or to change its gain.
    ///
    /// Enable the `smol` feature and add `futures-core = "0.3"` to import
    /// the `Stream` trait. This example reads four blocks on a configured
    /// radio, then checks the entire run for overruns, including losses
    /// after the last delivery. A disconnect can still leave this count at zero.
    /// Startup and drop can block the calling thread.
    ///
    /// ```no_run
    /// use futures_core::Stream;
    /// use libairspy_rs::{Device, RxStopReason};
    /// use std::{future::poll_fn, pin::Pin};
    ///
    /// async fn reported_loss(device: &mut Device) -> Result<u64, Box<dyn std::error::Error>> {
    ///     const BLOCKS: usize = 4;
    ///     let mut blocks = device.rx_stream_smol()?;
    ///     let mut received = 0;
    ///     while received < BLOCKS {
    ///         let Some(_) = poll_fn(|cx| Pin::new(&mut blocks).poll_next(cx)).await else {
    ///             break;
    ///         };
    ///         received += 1;
    ///     }
    ///     drop(blocks);
    ///     let end = device.rx_termination().ok_or("missing RX report")?;
    ///     if received != BLOCKS
    ///         || end.reason != RxStopReason::Requested
    ///         || end.worker_panicked
    ///         || end.receiver_off_error.is_some()
    ///         || end.drain_timed_out
    ///     {
    ///         return Err(format!("RX failed after {received} of {BLOCKS} blocks: {end:?}").into());
    ///     }
    ///     end.dropped_samples.ok_or_else(|| "RX workers still running".into())
    /// }
    /// ```
    pub fn rx_stream_smol(&mut self) -> Result<SmolTransferStream<'_>> {
        let (tx, rx) = async_channel::bounded(RAW_BUFFER_COUNT);
        self.start_rx(move |transfer| forward_smol(&tx, transfer))?;
        Ok(SmolTransferStream {
            device: self,
            rx: Some(Box::pin(rx)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::SampleType;
    use crate::conversion::Samples;
    use crate::reader::SampleBlock;
    use crate::stream::Transfer;

    fn raw_transfer(bytes: &'static [u8]) -> Transfer<'static> {
        Transfer {
            samples: Samples::Raw(bytes),
            sample_type: SampleType::Raw,
            dropped_samples: 9,
        }
    }

    #[test]
    fn forwards_blocks_while_receiver_lives() {
        let (tx, rx) = async_channel::bounded(2);
        assert!(forward_smol(&tx, raw_transfer(&[4, 5])));
        let got = rx.recv_blocking().expect("delivered");
        assert_eq!(got.dropped_samples, 9);
        assert!(matches!(got.samples, SampleBlock::Raw(ref b) if b.as_slice() == [4, 5]));
    }

    #[test]
    fn stops_when_receiver_dropped() {
        let (tx, rx) = async_channel::bounded::<crate::reader::OwnedTransfer>(1);
        drop(rx);
        assert!(!forward_smol(&tx, raw_transfer(&[6])));
    }
}
