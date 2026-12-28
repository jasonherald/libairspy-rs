//! Borrowing, executor-independent RX. One owner thread runs the blocking
//! portions of a session. The device keeps the completion receiver across
//! cancellation so a later start cannot race the previous endpoint.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::task::{Context, Poll};

use async_channel::{Receiver, Sender, bounded};
use futures_core::Stream;

use super::{
    RAW_BUFFER_COUNT, RxStatus, RxTermination, StreamWorkers, SystemThreads, set_receiver_mode,
};
use crate::commands::{ReceiverMode, SampleType};
use crate::device::USB_INTERFACE;
use crate::reader::OwnedTransfer;
use crate::transport::UsbTransport;
use crate::{Device, Error, Result};

/// Shared until both the device and the RX owner have finished with the
/// interface. Only dropping the device during a session delegates release.
struct Session {
    handle: Arc<dyn UsbTransport>,
    status: OnceLock<Arc<RxStatus>>,
    release: AtomicBool,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.release.load(Ordering::Acquire) {
            let _ = self.handle.release_interface(USB_INTERFACE);
        }
    }
}

/// Lives on Device, including while a start or shutdown future is cancelled.
pub(crate) struct PendingRx {
    session: Arc<Session>,
    stop: Sender<()>,
    done: Receiver<Result<()>>,
    final_off: mpsc::Sender<Arc<Session>>,
}

impl PendingRx {
    pub(super) fn status(&self) -> Option<&Arc<RxStatus>> {
        self.session.status.get()
    }

    pub(super) fn running(&self) -> bool {
        // Setup can still enable RX before it publishes a status. Once
        // started, use the same delivery cutoff as the synchronous reader.
        self.status().map_or_else(
            || self.done.is_empty() && !self.done.is_closed(),
            |status| !status.stopped(),
        )
    }

    pub(crate) fn close_device(self) {
        self.session.release.store(true, Ordering::Release);
        self.stop.close();
        // Only an uncollected failure needs the transport back for a retry.
        let _ = self.final_off.send(self.session);
    }
}

struct Owner {
    session: Arc<Session>,
    sample_type: SampleType,
    packing: Option<bool>,
    off_confirmed: bool,
    stop: Receiver<()>,
}

impl Owner {
    fn start(&mut self, tx: Sender<OwnedTransfer>) -> Result<Option<StreamWorkers>> {
        let handle = &self.session.handle;
        if !self.off_confirmed {
            set_receiver_mode(handle.as_ref(), ReceiverMode::Off)?;
        }
        if self.packing.is_none() && !self.stop.is_closed() {
            Device::restore_unpacked(handle.as_ref())?;
        }
        if self.stop.is_closed() {
            return Ok(None);
        }
        Device::start_prepared(
            handle,
            self.sample_type,
            self.packing.unwrap_or(false),
            // The callback borrows scratch storage. The application may
            // keep an owned block across later callbacks or after shutdown.
            move |block| tx.send_blocking(OwnedTransfer::from(block)).is_ok(),
            &SystemThreads,
            &mut self.off_confirmed,
        )
        .map(Some)
    }

    fn run(
        &mut self,
        tx: Sender<OwnedTransfer>,
        rx: &Receiver<OwnedTransfer>,
        ready: &Sender<()>,
    ) -> Result<()> {
        let Some(workers) = self.start(tx)? else {
            return Ok(());
        };
        let _ = self.session.status.set(Arc::clone(&workers.shared.status));
        if ready.try_send(()).is_ok() {
            let _ = self.stop.recv_blocking();
        }
        // Keep a receiver alive through startup, even if the caller cancels.
        // Mark Requested before waking a sender blocked on a full channel.
        workers.shared.request_stop();
        rx.close();
        workers.stop(self.session.handle.as_ref())
    }

    fn spawn(
        mut self,
        samples: Receiver<OwnedTransfer>,
        tx: Sender<OwnedTransfer>,
        started: Sender<()>,
        finish: Sender<Result<()>>,
        close: mpsc::Receiver<Arc<Session>>,
    ) -> Result<()> {
        std::thread::Builder::new()
            .name("airspy-rx-owner".into())
            .spawn(move || {
                let result = self.run(tx, &samples, &started);
                // Release startup waiters and buffered blocks before waiting
                // for the owner of a failed session to decide on recovery.
                drop(started);
                drop(samples);
                // A woken caller may immediately drop Device and reopen the
                // radio. Keep no transport reference across that wakeup.
                let retry = result.is_err().then_some(close);
                drop(self);
                let _ = finish.try_send(result);
                if let Some(session) = retry.and_then(|close| close.recv().ok()) {
                    // Device was dropped without collecting the failure.
                    // Make its final best-effort OFF here, before release.
                    let _ = set_receiver_mode(session.handle.as_ref(), ReceiverMode::Off);
                }
            })
            .map_err(|_| Error::Thread)?;
        Ok(())
    }
}

/// A stream borrowing its device exclusively until shutdown or drop.
/// Created by [`Device::rx_stream_async`] with either Tokio or smol enabled.
/// [`Self::device`] reaches the device meanwhile, to retune it or to
/// change its gain.
///
/// As with [`Device::rx_blocks`], the consumer allocates and copies one
/// sample vector per delivered block. This lets callers retain samples
/// after the callback's scratch buffer is reused. Use [`Device::start_rx`]
/// to process borrowed samples without this copy.
///
/// [`Self::shutdown`] waits asynchronously for USB cleanup and reports errors.
/// Drop requests the same cleanup in the background. A subsequent async start
/// waits for it before using the endpoint.
#[derive(Debug)]
pub struct AsyncTransferStream<'d> {
    device: &'d mut Device,
    rx: Pin<Box<Receiver<OwnedTransfer>>>,
}

impl Stream for AsyncTransferStream<'_> {
    type Item = OwnedTransfer;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<OwnedTransfer>> {
        self.rx.as_mut().poll_next(cx)
    }
}

impl AsyncTransferStream<'_> {
    /// Inspect [`Device::rx_termination`] without waiting for cleanup.
    #[must_use]
    pub fn rx_termination(&self) -> Option<RxTermination> {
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
    ///
    /// ```no_run
    /// use futures_core::Stream;
    /// use libairspy_rs::Device;
    /// use std::{future::poll_fn, pin::Pin};
    ///
    /// /// Measure one block on each channel in turn, after `settle` blocks
    /// /// that may still hold samples of the channel before.
    /// async fn hop(
    ///     device: &mut Device,
    ///     channels: &[u32],
    ///     settle: usize,
    /// ) -> Result<(), Box<dyn std::error::Error>> {
    ///     let mut stream = device.rx_stream_async().await?;
    ///     for &freq_hz in channels {
    ///         stream.device().set_freq(freq_hz)?;
    ///         for nth in 0..=settle {
    ///             let Some(block) = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await else {
    ///                 // RX ended early. Report why, and not a complete scan.
    ///                 let end = stream.rx_termination();
    ///                 let cleanup = stream.shutdown().await;
    ///                 return Err(format!("RX ended at {freq_hz} Hz: {end:?}, {cleanup:?}").into());
    ///             };
    ///             if nth == settle {
    ///                 // Measure `block.samples` here.
    ///             }
    ///         }
    ///     }
    ///     stream.shutdown().await?;
    ///     Ok(())
    /// }
    /// ```
    #[must_use]
    pub fn device(&self) -> &Device {
        self.device
    }

    /// Stop RX and wait for receiver OFF and both worker joins. As with
    /// [`Device::stop_rx`], inspect [`Device::rx_termination`] afterwards
    /// for the stream's stop reason and any drain timeout.
    pub async fn shutdown(self) -> Result<()> {
        self.device.finish_async_rx().await
    }
}

impl Drop for AsyncTransferStream<'_> {
    fn drop(&mut self) {
        if let Some(pending) = &self.device.async_rx {
            pending.stop.close();
        }
    }
}

impl Device {
    /// Start a borrowed stream without doing USB I/O or joining threads on
    /// the executor. Available with either the `tokio` or `smol` feature.
    /// Readiness and backpressure follow [`Device::start_rx`] and [`Device::rx_blocks`].
    /// One additional thread handles setup and shutdown for this session.
    ///
    /// Cancelling startup or dropping the stream requests cleanup. Call
    /// [`Self::finish_async_rx`] to observe its result. A new async start
    /// also awaits previous cleanup and propagates any error before starting.
    /// Stop a synchronous callback session with [`Self::stop_rx`] before
    /// switching to this API, even if its last callback has returned.
    ///
    /// ```no_run
    /// use futures_core::Stream;
    /// use libairspy_rs::{Device, Result, RxTermination, reader::OwnedTransfer};
    /// use std::{future::poll_fn, pin::Pin};
    ///
    /// async fn first_block(device: &mut Device)
    ///     -> Result<(Option<OwnedTransfer>, Option<RxTermination>)> {
    ///     let mut stream = device.rx_stream_async().await?;
    ///     let block = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await;
    ///     stream.shutdown().await?;
    ///     Ok((block, device.rx_termination()))
    /// }
    /// ```
    pub async fn rx_stream_async(&mut self) -> Result<AsyncTransferStream<'_>> {
        self.iq_samplerates()?;
        if self.stream_workers().is_some() {
            return Err(Error::Busy);
        }
        self.finish_async_rx().await?;
        let (tx, rx) = bounded(RAW_BUFFER_COUNT);
        let (started, ready) = bounded(1);
        let (finish, done) = bounded(1);
        let (stop, request) = bounded(1);
        let session = Arc::new(Session {
            handle: self.usb_handle_arc(),
            status: OnceLock::new(),
            release: AtomicBool::new(false),
        });
        let owner = Owner {
            session: Arc::clone(&session),
            sample_type: self.sample_type(),
            packing: self.packing_enabled,
            off_confirmed: self.rx_off_confirmed,
            stop: request,
        };
        let (final_off, close) = mpsc::channel();
        owner.spawn(rx.clone(), tx, started, finish, close)?;
        self.rx_off_confirmed = false;
        self.async_rx = Some(Box::new(PendingRx {
            session,
            stop,
            done,
            final_off,
        }));
        // Install the cancellation guard before the first startup await.
        let stream = AsyncTransferStream {
            device: self,
            rx: Box::pin(rx),
        };
        if ready.recv().await.is_err() {
            stream.shutdown().await?;
            return Err(Error::Thread);
        }
        stream.device.packing_enabled.get_or_insert(false);
        Ok(stream)
    }

    /// Await cleanup after dropping an [`AsyncTransferStream`] or cancelling
    /// startup or shutdown. Does nothing for synchronous streams. Cancelling
    /// this wait leaves the result on the device for the next caller.
    pub async fn finish_async_rx(&mut self) -> Result<()> {
        let Some(pending) = &self.async_rx else {
            return Ok(());
        };
        pending.stop.close();
        let result = pending
            .done
            .recv()
            .await
            .map_err(|_| Error::Thread)
            .flatten();
        self.complete_async_rx(result)
    }

    pub(super) fn finish_async_rx_blocking(&mut self) -> Result<()> {
        let pending = self.async_rx.as_ref().ok_or(Error::Thread)?;
        pending.stop.close();
        let result = pending
            .done
            .recv_blocking()
            .map_err(|_| Error::Thread)
            .flatten();
        self.complete_async_rx(result)
    }

    fn complete_async_rx(&mut self, result: Result<()>) -> Result<()> {
        if let Some(pending) = self.async_rx.take()
            && let Some(status) = pending.status()
        {
            self.rx_status = Some(Arc::clone(status));
        }
        self.rx_off_confirmed = result.is_ok();
        result
    }
}

#[cfg(test)]
mod tests;
