//! The USB transport seam: every wire operation the driver performs
//! goes through [`UsbTransport`], implemented by [`NusbTransport`]
//! (wrapping a claimed `nusb::Interface`) in production and by
//! `mock::MockTransport` in tests — giving the control surface and
//! streaming engine transport-boundary tests without hardware.
//!
//! ## Streaming model
//!
//! [`nusb::Endpoint`] lets the reader keep [`TRANSFER_COUNT`] bulk
//! transfers queued at once, matching `airspy.c`'s `transfer_count = 16`
//! asynchronous URB pool. The whole streaming loop therefore lives
//! behind the transport, in [`UsbTransport::run_bulk_stream`], so the
//! reader thread in `stream.rs` just calls it and the mock can drive a
//! scripted sequence through the same seam.
//!
//! nusb's blocking wait returns for a completion or at its timeout
//! only. While the stream runs, the reader polls the endpoint through
//! `stream::wake` instead, so that a stop ends its wait as well (#246).
//!
//! A stop reason on record ends the reader's loop. The reader then keeps
//! its transfers in flight until the stream's live flag is clear, so
//! that it cancels them after the owner's receiver OFF, as C does.
//!
//! [`nusb::Endpoint`]: https://docs.rs/nusb/0.2.10/nusb/struct.Endpoint.html

use core::borrow::Borrow;
use core::time::Duration;

use nusb::MaybeFuture as _;
use nusb::transfer::{Buffer, Bulk, Completion, ControlIn, ControlOut, In, TransferError};

use crate::error::Result;
use crate::stream::{
    EVENT_TIMEOUT, ReaderStartup, ReaderWait, RxRetryCause, RxStopReason, StreamShared,
    TRANSFER_COUNT,
};

/// Allow 64 retries without a full buffer (#72, #75). The 65th failure
/// stops RX. At 500 ms per wait, a silent endpoint times out after
/// roughly 32.5 s. Completed errors usually arrive much sooner.
pub(crate) const MAX_BULK_RETRIES: usize = 64;

/// Backoff before resubmitting after a non-fatal transfer error, so an
/// error storm doesn't busy-spin the CPU. Short enough that a genuine
/// isolated transient is imperceptible.
const TRANSFER_ERROR_BACKOFF: Duration = Duration::from_millis(2);

/// The USB operations `airspy.c` performs against an open device.
///
/// The control methods return the driver [`Result`] directly (the nusb
/// error types are mapped at the boundary); [`run_bulk_stream`] owns the
/// entire nusb transfer-pool loop.
///
/// [`run_bulk_stream`]: UsbTransport::run_bulk_stream
pub(crate) trait UsbTransport: Send + Sync + std::fmt::Debug {
    /// Submit the typed OUT request unchanged. A successful nusb transfer
    /// reports no count, so production returns the full payload length.
    fn write_control(&self, request: ControlOut<'_>, timeout: Duration) -> Result<usize>;

    /// Submit the typed IN request unchanged and return the received bytes.
    fn read_control(&self, request: ControlIn, timeout: Duration) -> Result<Vec<u8>>;

    /// `libusb_clear_halt` on the given endpoint (`airspy_set_samplerate`
    /// clears the bulk-IN halt before its request; C ignores the result).
    fn clear_halt(&self, endpoint: u8) -> Result<()>;

    /// Run the whole bulk-streaming loop until `!shared.running()`,
    /// keeping [`TRANSFER_COUNT`] transfers in flight and pushing each
    /// completed `buffer_size`-byte buffer into `shared.queue`. After the
    /// loop, cancel the transfers once `shared.streaming` is clear. Return
    /// an error only before reporting readiness. The caller handles rollback.
    fn run_bulk_stream(
        &self,
        endpoint: u8,
        shared: &StreamShared,
        buffer_size: usize,
        startup: &mut ReaderStartup,
    ) -> Result<()>;

    /// `libusb_release_interface` (the close half of `airspy_open_exit`).
    /// nusb releases a claimed interface when the `Interface` drops, so
    /// production needs no explicit call; the seam is kept for the mock.
    fn release_interface(&self, iface: u8) -> Result<()>;
}

/// The three operations on a claimed interface used by [`NusbTransport`].
/// Keep the raw nusb outcomes here so tests can exercise the adapter's
/// error and byte-count handling without USB access or dynamic dispatch.
trait InterfaceIo: Send + Sync {
    fn send(&self, request: ControlOut<'_>, timeout: Duration) -> ControlResult<()>;
    fn receive(&self, request: ControlIn, timeout: Duration) -> ControlResult<Vec<u8>>;
    fn bulk_in(&self, address: u8) -> Result<nusb::Endpoint<Bulk, In>>;
}

type ControlResult<T> = core::result::Result<T, TransferError>;

impl InterfaceIo for nusb::Interface {
    fn send(&self, request: ControlOut<'_>, timeout: Duration) -> ControlResult<()> {
        self.control_out(request, timeout).wait()
    }

    fn receive(&self, request: ControlIn, timeout: Duration) -> ControlResult<Vec<u8>> {
        self.control_in(request, timeout).wait()
    }

    fn bulk_in(&self, address: u8) -> Result<nusb::Endpoint<Bulk, In>> {
        Ok(self.endpoint::<Bulk, In>(address)?)
    }
}

/// Production transport over a claimed `nusb::Interface`.
///
/// `nusb::Interface` is `Send + Sync` and cheap to clone (an `Arc`
/// internally), but it is not `Debug`, so the impl below is hand-rolled.
pub(crate) struct NusbTransport<I = nusb::Interface> {
    interface: I,
}

impl NusbTransport {
    /// Wrap a claimed `nusb::Interface` in the production transport.
    pub(crate) fn new(interface: nusb::Interface) -> Self {
        Self { interface }
    }
}

impl<I> std::fmt::Debug for NusbTransport<I> {
    /// Stable, address-free debug output (the `nusb::Interface` Debug
    /// would print internal pointers).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NusbTransport").finish_non_exhaustive()
    }
}

impl<I: InterfaceIo> UsbTransport for NusbTransport<I> {
    fn write_control(&self, request: ControlOut<'_>, timeout: Duration) -> Result<usize> {
        self.interface.send(request, timeout)?;
        Ok(request.data.len())
    }

    fn read_control(&self, request: ControlIn, timeout: Duration) -> Result<Vec<u8>> {
        self.interface.receive(request, timeout).map_err(Into::into)
    }

    fn clear_halt(&self, endpoint: u8) -> Result<()> {
        // libusb_clear_halt does TWO things: the standard
        // CLEAR_FEATURE(ENDPOINT_HALT) control request AND a reset of the
        // host-side data toggle. nusb's Endpoint::clear_halt does both; a
        // bare control_out would send the request but leave the host
        // toggle out of sync, so after a halt reset following bulk traffic
        // the host/device toggles diverge and subsequent bulk transfers
        // fail (issue #75, finding #4). We claim the endpoint transiently
        // and drop it immediately — callers ensure the streaming reader is
        // NOT holding it: rate changes skip the clear while the reader
        // is active, including during cancellation and drain, and
        // `start_rx` clears between the receiver-mode OFF/RX commands,
        // before the reader thread is spawned.
        let mut ep = self.interface.bulk_in(endpoint)?;
        ep.clear_halt().wait()?;
        Ok(())
    }

    fn run_bulk_stream(
        &self,
        endpoint: u8,
        shared: &StreamShared,
        buffer_size: usize,
        startup: &mut ReaderStartup,
    ) -> Result<()> {
        let mut ep = self.interface.bulk_in(endpoint)?;
        run_bulk_pool(&mut ep, shared, buffer_size, startup)
    }

    fn release_interface(&self, _iface: u8) -> Result<()> {
        // nusb releases the claimed interface when the `Interface` (held
        // by this transport) drops. No explicit release call exists.
        Ok(())
    }
}

/// Shared lifecycle for the nusb endpoint and the scripted transfer pool.
/// A timeout leaves every submitted transfer in flight.
trait BulkEndpoint {
    /// The reader can inspect a completion but must return it intact.
    type Completed: Borrow<Completion>;

    fn submit_initial(&mut self, buffer_size: usize) -> Result<()>;
    fn pending(&self) -> usize;
    fn cancel_all(&mut self);
    /// Wait for a completion or for `timeout`, whatever the stream does.
    /// Startup uses this to look at what has completed, and cleanup to
    /// collect the cancelled transfers of a stream that has stopped.
    fn wait(&mut self, timeout: Duration) -> Option<Self::Completed>;
    /// As [`wait`](Self::wait), and also return `None` as soon as the
    /// stream stops (#246).
    fn wait_running(
        &mut self,
        reader: &ReaderWait<'_>,
        timeout: Duration,
    ) -> Option<Self::Completed>;
    fn resubmit(&mut self, completion: Self::Completed);
}

impl BulkEndpoint for nusb::Endpoint<Bulk, In> {
    type Completed = Completion;

    fn submit_initial(&mut self, buffer_size: usize) -> Result<()> {
        // nusb checks packet alignment by dividing by the descriptor's
        // packet size. Reject a malformed zero size before that operation.
        validate_bulk_size(buffer_size, self.max_packet_size())?;
        self.submit(self.allocate(buffer_size));
        Ok(())
    }

    fn pending(&self) -> usize {
        Self::pending(self)
    }

    fn cancel_all(&mut self) {
        Self::cancel_all(self);
    }

    fn wait(&mut self, timeout: Duration) -> Option<Completion> {
        self.wait_next_complete(timeout)
    }

    fn wait_running(&mut self, reader: &ReaderWait<'_>, timeout: Duration) -> Option<Completion> {
        // `wait_next_complete` returns for a completion or at its timeout
        // only. Polling with the reader's waker lets a stop end the wait.
        reader.until(timeout, |cx| self.poll_next_complete(cx))
    }

    fn resubmit(&mut self, completion: Completion) {
        self.submit(completion.buffer);
    }
}

fn validate_bulk_size(bytes: usize, packet: usize) -> Result<()> {
    if packet == 0 || bytes == 0 || !bytes.is_multiple_of(packet) {
        return Err(TransferError::InvalidArgument.into());
    }
    Ok(())
}

/// Retry state for one RX session, shared by the real and scripted readers.
#[derive(Default)]
struct ErrorRun {
    /// Retries across the session, for the end-of-stream log.
    total: u64,
    /// Consecutive waits without a full, successful transfer.
    consecutive: usize,
}

impl ErrorRun {
    /// Queue only complete buffers. Return false to stop the reader and
    /// cancel outstanding transfers. A full USB read always resets the
    /// budget, even if the consumer's queue is full.
    fn handle(
        &mut self,
        completion: Option<&Completion>,
        shared: &StreamShared,
        buffer_size: usize,
    ) -> bool {
        let Some(c) = completion else {
            return self.retry(shared, RxRetryCause::Timeout);
        };
        let cause = match c.status {
            Ok(()) if c.buffer.len() == buffer_size => {
                self.consecutive = 0;
                if let Some(mut buf) = shared.queue.try_acquire_free() {
                    buf.copy_from_slice(&c.buffer);
                    shared.queue.push_filled(buf);
                }
                return true;
            }
            // A halted endpoint can't be cleared with transfers in flight.
            // Resubmitting the same invalid request would also fail again.
            Err(
                err @ (TransferError::Disconnected
                | TransferError::Stall
                | TransferError::InvalidArgument),
            ) => {
                shared.reader_failed(RxStopReason::Transfer(err));
                tracing::warn!(?err, "unrecoverable bulk transfer error; stopping stream");
                return false;
            }
            Err(err) => RxRetryCause::Transfer(err),
            Ok(()) => RxRetryCause::ShortTransfer {
                expected: buffer_size,
                actual: c.buffer.len(),
            },
        };

        if !self.retry(shared, cause) {
            return false;
        }
        // A timeout already waited EVENT_TIMEOUT. Only completed failures
        // need a delay to avoid a tight resubmission loop.
        std::thread::sleep(TRANSFER_ERROR_BACKOFF);
        true
    }

    fn retry(&mut self, shared: &StreamShared, cause: RxRetryCause) -> bool {
        if self.consecutive >= MAX_BULK_RETRIES {
            shared.reader_failed(RxStopReason::RetryLimit(cause));
            tracing::warn!(
                ?cause,
                retries = self.consecutive,
                "no full bulk transfer within retry limit; stopping stream"
            );
            return false;
        }
        tracing::debug!(?cause, "retrying incomplete bulk transfer");
        self.consecutive += 1;
        self.total = self.total.saturating_add(1);
        true
    }
}

/// nusb 0.2 reports submission errors as ordered completions. Inspect
/// the already-completed prefix of the initial batch without waiting for
/// samples. Never poll a replacement transfer as part of startup.
fn prime_pool(ep: &mut impl BulkEndpoint, buffer_size: usize) -> Result<Vec<Completion>> {
    for _ in 0..TRANSFER_COUNT {
        ep.submit_initial(buffer_size)?;
    }
    let mut early = Vec::new();
    for _ in 0..TRANSFER_COUNT {
        let Some(completion) = ep.wait(Duration::ZERO) else {
            break;
        };
        let data = completion.borrow();
        data.status?;
        // nusb caches a single transfer object. Reuse it before the next
        // poll, retaining only a startup snapshot until the batch passes.
        let snapshot = Completion {
            buffer: Buffer::from(&data.buffer[..]),
            actual_len: data.actual_len,
            status: data.status,
        };
        ep.resubmit(completion);
        early.push(snapshot);
    }
    Ok(early)
}

/// The reader owns the endpoint through cancellation and draining. The
/// startup caller joins it before issuing rollback OFF or permitting reuse.
fn run_bulk_pool(
    ep: &mut impl BulkEndpoint,
    shared: &StreamShared,
    buffer_size: usize,
    startup: &mut ReaderStartup,
) -> Result<()> {
    // Keep the endpoint alive to cancel outstanding transfers on unwind.
    // Only use it for cleanup after a panic, never for new submissions.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let early = prime_pool(ep, buffer_size)?;
        startup.ready()?;
        read_transfers(ep, shared, buffer_size, early);
        Ok(())
    }));
    if result.is_err() {
        shared.reader_panicked();
    }

    ep.cancel_all();
    while ep.pending() > 0 {
        if ep.wait(EVENT_TIMEOUT).is_none() {
            shared.status.record_drain_timeout();
            break;
        }
    }
    match result {
        Ok(started) => started,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Process the primed pool until a stop request or a terminal failure,
/// then keep the other transfers in flight until the stream is released.
fn read_transfers(
    ep: &mut impl BulkEndpoint,
    shared: &StreamShared,
    buffer_size: usize,
    early: Vec<Completion>,
) {
    let reader = shared.reader_wait();
    take_completions(ep, shared, buffer_size, early, &reader);
    // The caller cancels the transfers next. After a stop that the owner
    // requested, that must follow receiver OFF, as it does in C.
    reader.until_released();
}

/// Queue each full transfer and put it back in flight while the stream runs.
fn take_completions(
    ep: &mut impl BulkEndpoint,
    shared: &StreamShared,
    buffer_size: usize,
    early: Vec<Completion>,
    reader: &ReaderWait<'_>,
) {
    let mut run = ErrorRun::default();
    // The USB buffers for these snapshots are already back in flight.
    for snapshot in early {
        if !shared.running() || !run.handle(Some(&snapshot), shared, buffer_size) {
            return;
        }
    }
    while shared.running() {
        let completion = ep.wait_running(reader, EVENT_TIMEOUT);
        let data = completion.as_ref().map(Borrow::borrow);
        if !shared.running() || !run.handle(data, shared, buffer_size) {
            break;
        }
        // A stop can arrive during the retry backoff. A wait timeout
        // leaves the transfer in flight, so polling again needs no submit.
        if let Some(c) = completion
            && shared.running()
        {
            ep.resubmit(c);
        }
    }
    if run.total > 0 {
        tracing::info!(retries = run.total, "bulk stream retries");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::stream::{BUFFER_SIZE, PACKED_BUFFER_SIZE};

    #[test]
    fn initial_transfers_require_whole_nonzero_packets() {
        for size in [BUFFER_SIZE, PACKED_BUFFER_SIZE] {
            validate_bulk_size(size, 512).expect("high speed");
        }
        for (size, packet) in [(BUFFER_SIZE, 0), (0, 512), (BUFFER_SIZE - 1, 512)] {
            assert!(matches!(
                validate_bulk_size(size, packet),
                Err(Error::Transfer(TransferError::InvalidArgument))
            ));
        }
    }
}

#[cfg(test)]
mod adapter_tests;

#[cfg(test)]
pub(crate) mod mock;

#[cfg(feature = "test-util")]
pub(crate) mod simulated;
