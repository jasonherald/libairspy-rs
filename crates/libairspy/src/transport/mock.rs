//! Hardware-free scripted USB transport and independent C wire expectations.

use super::{BulkEndpoint, ReaderStartup, UsbTransport, run_bulk_pool};
use crate::error::{Error, Result};
use crate::stream::{StreamShared, TRANSFER_COUNT};
use nusb::transfer::{
    Buffer, Completion, ControlIn, ControlOut, ControlType, Direction, Recipient, TransferError,
};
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

/// Observe the actual nusb fields independently of the expected wire bytes.
/// USB SETUP bmRequestType has direction in bit 7, type in bits 6..5
/// and recipient in bits 4..0. nusb's packet encoder is private.
fn request_type(direction: Direction, kind: ControlType, recipient: Recipient) -> u8 {
    const TYPE_SHIFT: u8 = 5;
    direction as u8 | ((kind as u8) << TYPE_SHIFT) | recipient as u8
}

/// nusb reports success or an error for OUT transfers. Only synthetic
/// contract tests can return a short write or a nonzero count for an
/// empty receiver-mode command.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteCompletion {
    Full,
    SyntheticLength(usize),
}

type ReadReply = core::result::Result<Vec<u8>, TransferError>;
type WriteReply = core::result::Result<WriteCompletion, TransferError>;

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
    write_responses: Mutex<VecDeque<WriteReply>>,
    read_responses: Mutex<VecDeque<ReadReply>>,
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
        responses: Vec<ReadReply>,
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

    /// Queue OUT completions in order. Unscripted writes succeed in full.
    pub(crate) fn script_writes(&self, responses: Vec<WriteReply>) {
        *self.write_responses.lock().expect("mock lock") = responses.into();
    }

    /// Queue scripted responses for control READS (consumed FIFO).
    /// Unscripted reads fail with `Disconnected` so missing
    /// expectations surface loudly; `Ok` bytes fill the caller's
    /// buffer.
    pub(crate) fn script_reads(&self, responses: Vec<ReadReply>) {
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

    fn next_write_response(&self) -> Option<WriteReply> {
        self.write_responses.lock().expect("mock lock").pop_front()
    }

    fn next_read_response(&self) -> Option<ReadReply> {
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
    fn write_control(&self, request: ControlOut<'_>, timeout: Duration) -> Result<usize> {
        self.record_control(ControlCall {
            request_type: request_type(Direction::Out, request.control_type, request.recipient),
            request: request.request,
            value: request.value,
            index: request.index,
            data: request.data.to_vec(),
            timeout,
        });
        match self.next_write_response().transpose()? {
            None | Some(WriteCompletion::Full) => Ok(request.data.len()),
            Some(WriteCompletion::SyntheticLength(count)) => Ok(count),
        }
    }

    fn read_control(&self, request: ControlIn, timeout: Duration) -> Result<Vec<u8>> {
        self.record_control(ControlCall {
            request_type: request_type(Direction::In, request.control_type, request.recipient),
            request: request.request,
            value: request.value,
            index: request.index,
            data: vec![0; usize::from(request.length)],
            timeout,
        });
        // Unscripted reads fail so missing test expectations are visible.
        self.next_read_response()
            .unwrap_or(Err(TransferError::Disconnected))
            .map_err(Error::from)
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
    fn recording_uses_the_supplied_type_and_recipient() {
        // Synthetic non-Airspy requests detect a mock that substitutes
        // vendor/device defaults. They never reach a real interface.
        let usb = MockTransport::default();
        let timeout = Duration::from_millis(17);
        let write = ControlOut {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request: 1,
            value: 2,
            index: 3,
            data: &[4, 5],
        };
        let read = ControlIn {
            control_type: ControlType::Standard,
            recipient: Recipient::Endpoint,
            request: 6,
            value: 7,
            index: 8,
            length: 9,
        };
        assert_eq!(usb.write_control(write, timeout).expect("write"), 2);
        assert!(matches!(
            usb.read_control(read, timeout),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].request_type, 0x21); // OUT | CLASS | INTERFACE
        assert_eq!(calls[1].request_type, 0x82); // IN | STANDARD | ENDPOINT
        assert_eq!(calls[1].data.len(), 9);
        assert!(calls.iter().all(|call| call.timeout == timeout));
    }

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
