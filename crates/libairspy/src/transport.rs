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
//! [`nusb::Endpoint`]: https://docs.rs/nusb/0.2.10/nusb/struct.Endpoint.html

use core::borrow::Borrow;
use core::time::Duration;

use nusb::MaybeFuture as _;
use nusb::transfer::{
    Buffer, Bulk, Completion, ControlIn, ControlOut, ControlType, In, Recipient, TransferError,
};

use crate::error::Result;
use crate::stream::{
    EVENT_TIMEOUT, ReaderStartup, RxRetryCause, RxStopReason, StreamShared, TRANSFER_COUNT,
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
    /// `libusb_control_transfer`, host-to-device. Returns the number of
    /// bytes accepted by the device.
    fn write_control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        buf: &[u8],
        timeout: Duration,
    ) -> Result<usize>;

    /// `libusb_control_transfer`, device-to-host. Returns the number of
    /// bytes read into `buf`.
    fn read_control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<usize>;

    /// `libusb_clear_halt` on the given endpoint (`airspy_set_samplerate`
    /// clears the bulk-IN halt before its request; C ignores the result).
    fn clear_halt(&self, endpoint: u8) -> Result<()>;

    /// Run the whole bulk-streaming loop until `!shared.running()`,
    /// keeping [`TRANSFER_COUNT`] transfers in flight and pushing each
    /// completed `buffer_size`-byte buffer into `shared.queue`. Return an
    /// error only before reporting readiness. The caller handles rollback.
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

/// Production transport: a claimed `nusb::Interface`.
///
/// `nusb::Interface` is `Send + Sync` and cheap to clone (an `Arc`
/// internally), but it is not `Debug`, so the impl below is hand-rolled.
pub(crate) struct NusbTransport {
    interface: nusb::Interface,
}

impl NusbTransport {
    /// Wrap a claimed `nusb::Interface` in the production transport.
    pub(crate) fn new(interface: nusb::Interface) -> Self {
        Self { interface }
    }
}

impl std::fmt::Debug for NusbTransport {
    /// Stable, address-free debug output (the `nusb::Interface` Debug
    /// would print internal pointers).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NusbTransport").finish_non_exhaustive()
    }
}

impl UsbTransport for NusbTransport {
    /// `libusb_control_transfer`, host-to-device. Returns the number of
    /// bytes accepted by the device.
    fn write_control(
        &self,
        _request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        buf: &[u8],
        timeout: Duration,
    ) -> Result<usize> {
        // The driver only ever issues vendor requests to the device
        // recipient; direction is carried by control_out vs control_in,
        // so the `request_type` byte (0x40) is redundant here.
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    data: buf,
                },
                timeout,
            )
            .wait()?;
        // libusb/rusb report the byte count moved; a successful nusb
        // control_out transferred the whole payload.
        Ok(buf.len())
    }

    /// `libusb_control_transfer`, device-to-host. Returns the number of
    /// bytes read into `buf`.
    fn read_control(
        &self,
        _request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<usize> {
        let length = u16::try_from(buf.len()).unwrap_or(u16::MAX);
        let data = self
            .interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    length,
                },
                timeout,
            )
            .wait()?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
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
        let mut ep = self.interface.endpoint::<Bulk, In>(endpoint)?;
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
        let mut ep = self.interface.endpoint::<Bulk, In>(endpoint)?;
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
    fn wait(&mut self, timeout: Duration) -> Option<Self::Completed>;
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

/// Process the primed pool until a stop request or a terminal failure.
fn read_transfers(
    ep: &mut impl BulkEndpoint,
    shared: &StreamShared,
    buffer_size: usize,
    early: Vec<Completion>,
) {
    let mut run = ErrorRun::default();
    // The USB buffers for these snapshots are already back in flight.
    for snapshot in early {
        if !shared.running() || !run.handle(Some(&snapshot), shared, buffer_size) {
            return;
        }
    }
    while shared.running() {
        let completion = ep.wait(EVENT_TIMEOUT);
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
pub(crate) mod mock {
    use super::{BulkEndpoint, ReaderStartup, UsbTransport, run_bulk_pool};
    use crate::error::{Error, Result};
    use crate::stream::{StreamShared, TRANSFER_COUNT};
    use nusb::transfer::{Buffer, Completion, TransferError};
    use std::collections::VecDeque;
    use std::rc::{Rc, Weak};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    /// C-defined wire expectations for boundary tests — transcribed
    /// independently from the Rust enums (`commands.rs`) so a
    /// Rust-to-wire mismatch cannot hide. Sources: the
    /// `airspy_vendor_request` enum (`airspy_commands.h`), the
    /// `receiver_mode_t` enum, `LIBUSB_CTRL_TIMEOUT_MS` (airspy.c),
    /// and the vendor `bmRequestType` compositions.
    pub(crate) mod wire {
        use std::time::Duration;

        /// `AIRSPY_RECEIVER_MODE = 1` (`airspy_commands.h`).
        pub(crate) const RECEIVER_MODE: u8 = 1;
        /// `RECEIVER_MODE_OFF = 0` (`airspy_commands.h`).
        pub(crate) const RECEIVER_MODE_OFF: u16 = 0;
        /// `RECEIVER_MODE_RX = 1` (`airspy_commands.h`).
        pub(crate) const RECEIVER_MODE_RX: u16 = 1;
        /// `AIRSPY_SET_FREQ = 13` (`airspy_commands.h`).
        pub(crate) const SET_FREQ: u8 = 13;
        /// `AIRSPY_BOARD_ID_READ = 9` (`airspy_commands.h`).
        pub(crate) const BOARD_ID_READ: u8 = 9;
        /// `AIRSPY_VERSION_STRING_READ` (`airspy_commands.h`).
        pub(crate) const VERSION_STRING_READ: u8 = 10;
        /// `AIRSPY_BOARD_PARTID_SERIALNO_READ` (`airspy_commands.h`).
        pub(crate) const BOARD_PARTID_SERIALNO_READ: u8 = 11;
        /// `AIRSPY_GET_SAMPLERATES = 25` (`airspy_commands.h`).
        pub(crate) const GET_SAMPLERATES: u8 = 25;
        /// `AIRSPY_SET_SAMPLERATE = 12` (`airspy_commands.h`).
        pub(crate) const SET_SAMPLERATE: u8 = 12;
        /// `AIRSPY_SET_LNA_GAIN = 14` (`airspy_commands.h`).
        pub(crate) const SET_LNA_GAIN: u8 = 14;
        /// `AIRSPY_SET_MIXER_GAIN = 15` (`airspy_commands.h`).
        pub(crate) const SET_MIXER_GAIN: u8 = 15;
        /// `AIRSPY_SET_VGA_GAIN = 16` (`airspy_commands.h`).
        pub(crate) const SET_VGA_GAIN: u8 = 16;
        /// `AIRSPY_SET_LNA_AGC = 17` (`airspy_commands.h`).
        pub(crate) const SET_LNA_AGC: u8 = 17;
        /// `AIRSPY_SET_MIXER_AGC = 18` (`airspy_commands.h`).
        pub(crate) const SET_MIXER_AGC: u8 = 18;
        /// `AIRSPY_GPIO_WRITE = 21` (`airspy_commands.h`).
        pub(crate) const GPIO_WRITE: u8 = 21;
        /// `AIRSPY_SET_PACKING = 26` (`airspy_commands.h`).
        pub(crate) const SET_PACKING: u8 = 26;
        /// `AIRSPY_SI5351C_WRITE = 2` (`airspy_commands.h`).
        pub(crate) const SI5351C_WRITE: u8 = 2;
        /// `AIRSPY_SI5351C_READ = 3` (`airspy_commands.h`).
        pub(crate) const SI5351C_READ: u8 = 3;
        /// `AIRSPY_R820T_WRITE = 4` (`airspy_commands.h`).
        pub(crate) const R820T_WRITE: u8 = 4;
        /// `AIRSPY_R820T_READ = 5` (`airspy_commands.h`).
        pub(crate) const R820T_READ: u8 = 5;
        /// `AIRSPY_SPIFLASH_ERASE = 6` (`airspy_commands.h`).
        pub(crate) const SPIFLASH_ERASE: u8 = 6;
        /// `AIRSPY_SPIFLASH_WRITE = 7` (`airspy_commands.h`).
        pub(crate) const SPIFLASH_WRITE: u8 = 7;
        /// `AIRSPY_SPIFLASH_READ = 8` (`airspy_commands.h`).
        pub(crate) const SPIFLASH_READ: u8 = 8;
        /// `AIRSPY_GPIO_READ = 22` (`airspy_commands.h`).
        pub(crate) const GPIO_READ: u8 = 22;
        /// `AIRSPY_GPIODIR_WRITE = 23` (`airspy_commands.h`).
        pub(crate) const GPIODIR_WRITE: u8 = 23;
        /// `AIRSPY_GPIODIR_READ = 24` (`airspy_commands.h`).
        pub(crate) const GPIODIR_READ: u8 = 24;
        /// `AIRSPY_SPIFLASH_ERASE_SECTOR = 27` (`airspy_commands.h`).
        pub(crate) const SPIFLASH_ERASE_SECTOR: u8 = 27;
        /// OUT|VENDOR|DEVICE (airspy.c's host-to-device transfers).
        pub(crate) const VENDOR_OUT: u8 = 0x40;
        /// IN|VENDOR|DEVICE (airspy.c's device-to-host transfers).
        pub(crate) const VENDOR_IN: u8 = 0xC0;
        /// `LIBUSB_CTRL_TIMEOUT_MS = 500` (airspy.c).
        pub(crate) const CTRL_TIMEOUT: Duration = Duration::from_millis(500);
        /// R2 IQ table, also the fixed rc3 indices in `airspy_commands.h`.
        pub(crate) const R2_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];
        /// Test-only sentinel recorded by the mock's `clear_halt` so its
        /// ordering relative to the receiver-mode control calls is
        /// observable. Not a real vendor request (0xFE is unused by
        /// `airspy_commands.h`).
        pub(crate) const CLEAR_HALT_MARKER: u8 = 0xFE;
    }

    /// One recorded (simulated) bulk transfer's parameters.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct BulkCall {
        pub(crate) endpoint: u8,
        /// Position in the original submission batch, retained across retries.
        pub(crate) slot: usize,
        pub(crate) buf_len: usize,
        pub(crate) timeout: Duration,
    }

    /// One recorded control transfer.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct ControlCall {
        pub(crate) request_type: u8,
        pub(crate) request: u8,
        pub(crate) value: u16,
        pub(crate) index: u16,
        /// Payload written (OUT) or buffer length requested (IN).
        pub(crate) data: Vec<u8>,
        pub(crate) timeout: Duration,
    }

    /// A scripted response for one control transfer, consumed in
    /// order. `Ok` carries bytes to return: for IN requests they fill
    /// the caller's buffer; for OUT requests the value is the
    /// transferred-byte count. `Err` is mapped to [`Error::Transfer`].
    type Scripted = core::result::Result<Vec<u8>, TransferError>;

    /// One scripted bulk outcome delivered by the mock streaming loop.
    #[derive(Debug, Clone)]
    pub(crate) enum BulkRead {
        /// Deliver a complete buffer filled with this byte.
        Fill(u8),
        /// Complete at this offset from the first paced read in the stream.
        Paced(Duration),
        /// Wait for the test to release a full buffer filled with this byte.
        GatedFill(u8, mpsc::Sender<mpsc::Sender<()>>),
        /// Let the test register a waker before ending the stream.
        GatedDisconnect(mpsc::Sender<mpsc::Sender<()>>),
        /// A short transfer of this many bytes, including zero.
        Short(usize),
        /// A completed transfer with this error status.
        Fail(TransferError),
        /// Fail after the consumer has forwarded all preceding blocks.
        FailAfterDelivery(TransferError),
        /// One full wait interval elapsed with the transfer still pending.
        Timeout,
        /// Hold the pending transfer until the test explicitly stops RX.
        WaitForStop,
        /// Simulate unwinding inside the endpoint wait.
        Unwind,
    }

    #[derive(Debug)]
    struct Pause {
        entered: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    impl Pause {
        fn arm(slot: &Mutex<Option<Self>>) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered, started) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            *slot.lock().expect("mock lock") = Some(Self { entered, resume });
            (started, release)
        }

        fn wait(slot: &Mutex<Option<Self>>) {
            let pause = slot.lock().expect("mock lock").take();
            if let Some(pause) = pause {
                pause.entered.send(()).expect("test waiting");
                pause
                    .resume
                    .recv_timeout(Duration::from_secs(5))
                    .expect("resume");
            }
        }
    }

    /// Recording, scriptable [`UsbTransport`] for boundary tests.
    /// Read and write responses queue separately so a control write
    /// can never consume a response scripted for a read (or vice
    /// versa), keeping tests independent of unrelated call ordering.
    #[derive(Debug, Default)]
    pub(crate) struct MockTransport {
        pub(crate) calls: Mutex<Vec<ControlCall>>,
        /// Interface and number of undrained control calls at each release.
        /// Keep releases separate from the vendor request log.
        pub(crate) releases: Mutex<Vec<(u8, usize)>>,
        pause: Mutex<Option<Pause>>,
        pub(crate) bulk_calls: Mutex<Vec<BulkCall>>,
        write_responses: Mutex<VecDeque<Scripted>>,
        read_responses: Mutex<VecDeque<Scripted>>,
        bulk: Mutex<VecDeque<BulkRead>>,
        bulk_open_error: Mutex<Option<Error>>,
        initial: Mutex<VecDeque<BulkRead>>,
        reject_submission: Mutex<Option<(usize, Error)>>,
        startup_pause: Mutex<Option<Pause>>,
        drain_pause: Mutex<Option<Pause>>,
        wait_for_consumer: AtomicBool,
        callback_started: Mutex<Option<mpsc::Sender<()>>>,
        pub(crate) submitted: AtomicUsize,
        pub(crate) cancelled: AtomicUsize,
        pub(crate) drained: AtomicUsize,
        drain: Mutex<VecDeque<BulkRead>>,
        unexpected_read: AtomicBool,
        pub(crate) resubmissions: AtomicUsize,
    }

    impl MockTransport {
        /// Report a complete R2 table and confirm unpacked mode.
        pub(crate) fn open_device(self: &std::sync::Arc<Self>) -> crate::Device {
            self.open_with_packing(vec![Ok(vec![0])])
        }

        /// Let packing tests specify the responses after rate discovery.
        pub(crate) fn open_with_packing(
            self: &std::sync::Arc<Self>,
            responses: Vec<Scripted>,
        ) -> crate::Device {
            let mut reads = vec![
                Ok(2_u32.to_le_bytes().to_vec()),
                Ok(wire::R2_SAMPLERATES
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect()),
            ];
            reads.extend(responses);
            self.script_reads(reads);
            crate::Device::from_transport(self.clone())
        }

        /// Queue scripted responses for control WRITES (consumed
        /// FIFO). Unscripted writes succeed in full, so receiver-mode
        /// chatter needn't be scripted everywhere; `Ok` values are
        /// transferred-byte counts.
        pub(crate) fn script_writes(&self, responses: Vec<Scripted>) {
            *self.write_responses.lock().expect("mock lock") = responses.into();
        }

        /// Queue scripted responses for control READS (consumed FIFO).
        /// Unscripted reads fail with `Disconnected` so missing
        /// expectations surface loudly; `Ok` bytes fill the caller's
        /// buffer.
        pub(crate) fn script_reads(&self, responses: Vec<Scripted>) {
            *self.read_responses.lock().expect("mock lock") = responses.into();
        }

        pub(crate) fn fail_bulk_open(&self, error: Error) {
            *self.bulk_open_error.lock().expect("mock lock") = Some(error);
        }

        /// Simulate a backend rejecting a request before taking the buffer.
        pub(crate) fn reject_submission(&self, index: usize, error: Error) {
            *self.reject_submission.lock().expect("mock lock") = Some((index, error));
        }

        /// Completions already visible at the end of initial submission.
        pub(crate) fn script_initial(&self, reads: Vec<BulkRead>) {
            *self.initial.lock().expect("mock lock") = reads.into();
        }

        /// Completions that race the next cancellation. Remaining pending
        /// transfers return Cancelled once the script is exhausted.
        pub(crate) fn script_drain(&self, reads: Vec<BulkRead>) {
            *self.drain.lock().expect("mock lock") = reads.into();
        }

        /// Queue outcomes in order. End with a terminal event or
        /// `WaitForStop`. Reading past the script is a test failure.
        pub(crate) fn script_bulk(&self, reads: Vec<BulkRead>) {
            *self.bulk.lock().expect("mock lock") = reads.into();
        }

        /// Delay the next stream until the consumer is waiting for samples.
        pub(crate) fn script_bulk_after_consumer_wait(&self, reads: Vec<BulkRead>) {
            self.script_bulk(reads);
            self.wait_for_consumer.store(true, Ordering::SeqCst);
        }

        /// Observe callback admission in the next session. Each notification
        /// also proves that every previous send returned.
        pub(crate) fn observe_callbacks(&self) -> mpsc::Receiver<()> {
            let (started, calls) = mpsc::channel();
            *self.callback_started.lock().expect("mock lock") = Some(started);
            calls
        }

        /// Drain the recorded calls (e.g. to discard construction-time
        /// traffic before the assertion window).
        pub(crate) fn take_recorded(&self) -> Vec<ControlCall> {
            std::mem::take(&mut *self.calls.lock().expect("mock lock"))
        }

        /// Pause one control transfer after recording it. The test can
        /// inspect the log and attempt competing requests while it waits.
        pub(crate) fn pause_next_control(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            Pause::arm(&self.pause)
        }

        /// Hold the first nonblocking poll after all buffers were queued.
        pub(crate) fn pause_startup(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            Pause::arm(&self.startup_pause)
        }

        /// Hold the first cancelled completion while the reader still owns the endpoint.
        pub(crate) fn pause_drain(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            Pause::arm(&self.drain_pause)
        }

        fn record_control(&self, call: ControlCall) {
            self.calls.lock().expect("mock lock").push(call);
            Pause::wait(&self.pause);
        }

        fn next_write_response(&self) -> Option<Scripted> {
            self.write_responses.lock().expect("mock lock").pop_front()
        }

        fn next_read_response(&self) -> Option<Scripted> {
            self.read_responses.lock().expect("mock lock").pop_front()
        }
    }

    struct BufferSlot {
        index: usize,
        requested_len: usize,
    }

    /// Return buffers in submission order, as nusb does.
    struct ScriptedEndpoint<'a> {
        transport: &'a MockTransport,
        endpoint: u8,
        shared: &'a StreamShared,
        buffers: VecDeque<(BufferSlot, Rc<Completion>)>,
        // A weak reference reserves the identity even if the reader drops
        // the completion and the allocator reuses the buffer's address.
        completed: Option<(BufferSlot, Weak<Completion>)>,
        pacing_start: Option<std::time::Instant>,
        drain: Option<VecDeque<BulkRead>>,
    }

    impl<'a> ScriptedEndpoint<'a> {
        fn new(transport: &'a MockTransport, endpoint: u8, shared: &'a StreamShared) -> Self {
            Self {
                transport,
                endpoint,
                shared,
                buffers: VecDeque::new(),
                completed: None,
                pacing_start: None,
                drain: None,
            }
        }

        fn next_outcome(&mut self, timeout: Duration) -> Option<BulkRead> {
            if let Some(drain) = &mut self.drain {
                Pause::wait(&self.transport.drain_pause);
                return Some(
                    drain
                        .pop_front()
                        .unwrap_or(BulkRead::Fail(TransferError::Cancelled)),
                );
            }

            // nusb caches only one completed transfer for reuse.
            assert_eq!(self.pending(), TRANSFER_COUNT, "replenish before polling");
            if timeout.is_zero() {
                Pause::wait(&self.transport.startup_pause);
                self.transport
                    .initial
                    .lock()
                    .expect("mock lock")
                    .pop_front()
            } else {
                self.next_read(timeout)
            }
        }

        fn wait_until(&mut self, offset: Duration) {
            // Absolute deadlines avoid accumulating timer overshoot.
            let start = self
                .pacing_start
                .get_or_insert_with(std::time::Instant::now);
            std::thread::sleep(offset.saturating_sub(start.elapsed()));
        }

        fn wait_for_stop(&self, timeout: Duration) {
            while !timeout.is_zero() && self.shared.running() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn record_completion(&mut self, slot: BufferSlot, completion: &Rc<Completion>) {
            if self.drain.is_some() {
                self.transport.drained.fetch_add(1, Ordering::SeqCst);
            } else {
                assert!(
                    self.completed.is_none(),
                    "previous buffer was never returned"
                );
                self.completed = Some((slot, Rc::downgrade(completion)));
            }
        }

        fn next_read(&self, timeout: Duration) -> Option<BulkRead> {
            let Some(next) = self.transport.bulk.lock().expect("mock lock").pop_front() else {
                self.transport.unexpected_read.store(true, Ordering::SeqCst);
                self.shared.streaming.store(false, Ordering::SeqCst);
                return None;
            };
            let (slot, completion) = self.buffers.front().expect("pending transfer");
            self.transport
                .bulk_calls
                .lock()
                .expect("mock lock")
                .push(BulkCall {
                    endpoint: self.endpoint,
                    slot: slot.index,
                    buf_len: completion.buffer.requested_len(),
                    timeout,
                });
            Some(next)
        }
    }

    impl BulkEndpoint for ScriptedEndpoint<'_> {
        type Completed = Rc<Completion>;

        fn submit_initial(&mut self, buffer_size: usize) -> Result<()> {
            assert!(self.drain.is_none(), "submission after cancellation");
            let mut reject = self.transport.reject_submission.lock().expect("mock lock");
            if let Some((_, err)) = reject.take_if(|(index, _)| *index == self.pending()) {
                return Err(err);
            }
            let completion = Rc::new(Completion {
                buffer: Buffer::new(buffer_size),
                actual_len: 0,
                status: Ok(()),
            });
            let slot = BufferSlot {
                index: self.pending(),
                requested_len: buffer_size,
            };
            self.transport.submitted.fetch_add(1, Ordering::SeqCst);
            self.buffers.push_back((slot, completion));
            Ok(())
        }

        fn pending(&self) -> usize {
            self.buffers.len()
        }

        fn cancel_all(&mut self) {
            assert!(self.drain.is_none(), "cancelled twice");
            self.transport
                .cancelled
                .fetch_add(self.pending(), Ordering::SeqCst);
            // A timed-out drain must leave no scripted responses for a restart.
            self.drain = Some(std::mem::take(
                &mut *self.transport.drain.lock().expect("mock lock"),
            ));
        }

        fn wait(&mut self, timeout: Duration) -> Option<Self::Completed> {
            let next = self.next_outcome(timeout)?;
            let (slot, mut completion) = self.buffers.pop_front().expect("pending transfer");
            let data = Rc::get_mut(&mut completion).expect("endpoint owns the transfer");
            let buffer = &mut data.buffer;
            buffer.clear();
            data.status = match next {
                BulkRead::Fill(byte) => {
                    buffer.extend_fill(buffer.requested_len(), byte);
                    Ok(())
                }
                BulkRead::Paced(offset) => {
                    self.wait_until(offset);
                    buffer.extend_fill(buffer.requested_len(), 0);
                    Ok(())
                }
                BulkRead::GatedFill(byte, ready) => {
                    wait_for_release(&ready);
                    buffer.extend_fill(buffer.requested_len(), byte);
                    Ok(())
                }
                BulkRead::GatedDisconnect(ready) => {
                    wait_for_release(&ready);
                    Err(TransferError::Disconnected)
                }
                BulkRead::Short(n) => {
                    buffer.extend_fill(n, 0);
                    Ok(())
                }
                BulkRead::Fail(err) => Err(err),
                BulkRead::Unwind => std::panic::resume_unwind(Box::new("mock endpoint panic")),
                BulkRead::FailAfterDelivery(err) => {
                    self.shared.queue.wait_for_delivery();
                    Err(err)
                }
                BulkRead::Timeout => {
                    self.buffers.push_front((slot, completion));
                    return None;
                }
                BulkRead::WaitForStop => {
                    self.buffers.push_front((slot, completion));
                    self.wait_for_stop(timeout);
                    return None;
                }
            };
            data.actual_len = buffer.len();
            self.record_completion(slot, &completion);
            Some(completion)
        }

        fn resubmit(&mut self, completion: Self::Completed) {
            assert!(self.drain.is_none(), "resubmission after cancellation");
            let (slot, original) = self
                .completed
                .take()
                .expect("resubmission without completion");
            assert!(
                Weak::ptr_eq(&original, &Rc::downgrade(&completion)),
                "replaced completion in slot {}",
                slot.index
            );
            assert_eq!(completion.buffer.requested_len(), slot.requested_len);
            self.transport.resubmissions.fetch_add(1, Ordering::SeqCst);
            self.buffers.push_back((slot, completion));
        }
    }

    fn wait_for_release(ready: &mpsc::Sender<mpsc::Sender<()>>) {
        let (release, resume) = mpsc::channel();
        ready.send(release).expect("test waiting for reader");
        resume
            .recv_timeout(Duration::from_secs(5))
            .expect("release reader");
    }

    impl UsbTransport for MockTransport {
        fn write_control(
            &self,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            buf: &[u8],
            timeout: Duration,
        ) -> Result<usize> {
            self.record_control(ControlCall {
                request_type,
                request,
                value,
                index,
                data: buf.to_vec(),
                timeout,
            });
            match self.next_write_response() {
                None => Ok(buf.len()),
                Some(Ok(bytes)) => Ok(bytes.len()),
                Some(Err(e)) => Err(Error::from(e)),
            }
        }

        fn read_control(
            &self,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            buf: &mut [u8],
            timeout: Duration,
        ) -> Result<usize> {
            self.record_control(ControlCall {
                request_type,
                request,
                value,
                index,
                data: vec![0; buf.len()],
                timeout,
            });
            match self.next_read_response() {
                // Unscripted reads fail loudly: silently returning
                // zeroed data would hide missing test expectations.
                None => Err(Error::from(TransferError::Disconnected)),
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(e)) => Err(Error::from(e)),
            }
        }

        fn clear_halt(&self, endpoint: u8) -> Result<()> {
            // Record the call (as a sentinel ControlCall) so tests can
            // assert it lands between the receiver-mode OFF/RX commands.
            // Propagate a poisoned-lock error through the Result rather
            // than panicking (no expect/unwrap/panic in the crate).
            self.calls
                .lock()
                .map_err(|_| Error::Other)?
                .push(ControlCall {
                    request_type: 0,
                    request: wire::CLEAR_HALT_MARKER,
                    value: 0,
                    index: u16::from(endpoint),
                    data: Vec::new(),
                    timeout: Duration::ZERO,
                });
            Ok(())
        }

        /// Feed scripted waits into the same retry and delivery code as nusb.
        fn run_bulk_stream(
            &self,
            endpoint: u8,
            shared: &StreamShared,
            buffer_size: usize,
            startup: &mut ReaderStartup,
        ) -> Result<()> {
            if let Some(error) = self.bulk_open_error.lock().expect("mock lock").take() {
                return Err(error);
            }
            if let Some(started) = self.callback_started.lock().expect("mock lock").take() {
                shared.callback_started.set(started).expect("new session");
            }
            if self.wait_for_consumer.swap(false, Ordering::SeqCst) {
                shared.queue.wait_for_idle_consumer();
            }
            let mut ep = ScriptedEndpoint::new(self, endpoint, shared);
            run_bulk_pool(&mut ep, shared, buffer_size, startup)
        }

        fn release_interface(&self, iface: u8) -> Result<()> {
            if !std::thread::panicking() {
                let count = self.calls.lock().map_err(|_| Error::Other)?.len();
                self.releases
                    .lock()
                    .map_err(|_| Error::Other)?
                    .push((iface, count));
                assert!(
                    !self.unexpected_read.load(Ordering::SeqCst),
                    "unexpected bulk read after script exhaustion"
                );
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::stream::{BULK_ENDPOINT, SampleQueue};

        #[test]
        #[should_panic(expected = "replaced completion in slot 0")]
        fn rejects_replacement_even_at_the_same_buffer_address() {
            let transport = MockTransport::default();
            let shared = StreamShared::new(SampleQueue::with_pool(1, 1, 512));
            let mut ep = ScriptedEndpoint::new(&transport, BULK_ENDPOINT, &shared);
            for _ in 0..TRANSFER_COUNT {
                ep.submit_initial(512).expect("initial transfer");
            }
            transport.script_initial(vec![BulkRead::Fill(1)]);
            let original = ep.wait(Duration::ZERO).expect("completion");
            // Give the replacement the exact same storage and length without
            // depending on whether the system allocator recycles an address.
            let data = Rc::try_unwrap(original).expect("sole owner");
            ep.resubmit(Rc::new(data));
        }
    }
}
