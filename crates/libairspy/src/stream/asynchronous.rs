//! Borrowing, executor-independent RX. One owner thread runs the blocking
//! portions of a session. The device keeps the completion receiver across
//! cancellation so a later start cannot race the previous endpoint.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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
}

impl PendingRx {
    pub(super) fn status(&self) -> Option<&Arc<RxStatus>> {
        self.session.status.get()
    }

    pub(crate) fn close_device(self) {
        self.session.release.store(true, Ordering::Release);
        self.stop.close();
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
            move |block| tx.send_blocking(OwnedTransfer::from(block)).is_ok(),
            &SystemThreads,
            &mut self.off_confirmed,
        )
        .map(Some)
    }

    fn run(
        mut self,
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
}

/// A stream borrowing its device exclusively until shutdown or drop.
/// Created by [`Device::rx_stream_async`] with either Tokio or smol enabled.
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
        let samples = rx.clone();
        std::thread::Builder::new()
            .name("airspy-rx-owner".into())
            .spawn(move || {
                let result = owner.run(tx, &samples, &started);
                let _ = finish.try_send(result);
            })
            .map_err(|_| Error::Thread)?;
        self.rx_off_confirmed = false;
        self.async_rx = Some(Box::new(PendingRx {
            session,
            stop,
            done,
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
