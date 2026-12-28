//! The transport behind [`crate::test_util::SimulatedRadio`].
//!
//! Control requests are answered from defaults that a test can replace.
//! Bulk transfers go through the same pool loop as a real endpoint, so
//! the reader, its retries, cancellation and draining are the driver's
//! own.

use core::time::Duration;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use nusb::transfer::{Buffer, Completion, ControlIn, ControlOut, TransferError};

use super::{BulkEndpoint, UsbTransport, run_bulk_pool};
use crate::commands::Command;
use crate::error::{Error, Result};
use crate::stream::{ReaderStartup, ReaderWait, SampleQueue, StreamShared};
use crate::test_util::VendorRequest;

/// How often a waiting transfer looks at the stream again. This wait is
/// on the script's condition variable. The driver's wake for a stop
/// unparks the reader's thread and the consumer frees room in the queue
/// without a signal, so neither ends it. A real radio fails its transfers
/// about as quickly after receiver OFF.
const POLL: Duration = Duration::from_millis(2);

/// Every vendor request, indexed by its code (`airspy_vendor_request`
/// in `airspy_commands.h`).
const COMMANDS: [Command; 28] = [
    Command::Invalid,
    Command::ReceiverMode,
    Command::Si5351cWrite,
    Command::Si5351cRead,
    Command::R820tWrite,
    Command::R820tRead,
    Command::SpiflashErase,
    Command::SpiflashWrite,
    Command::SpiflashRead,
    Command::BoardIdRead,
    Command::VersionStringRead,
    Command::BoardPartIdSerialNoRead,
    Command::SetSamplerate,
    Command::SetFreq,
    Command::SetLnaGain,
    Command::SetMixerGain,
    Command::SetVgaGain,
    Command::SetLnaAgc,
    Command::SetMixerAgc,
    Command::MsVendorCmd,
    Command::SetRfBias,
    Command::GpioWrite,
    Command::GpioRead,
    Command::GpiodirWrite,
    Command::GpiodirRead,
    Command::GetSamplerates,
    Command::SetPacking,
    Command::SpiflashEraseSector,
];

/// The driver sends only known codes. Anything else is `Invalid`.
fn command(code: u8) -> Command {
    COMMANDS
        .get(usize::from(code))
        .copied()
        .unwrap_or(Command::Invalid)
}

/// What the radio is, fixed when it is built.
#[derive(Debug, Clone)]
pub(crate) struct Identity {
    pub(crate) serial: u64,
    pub(crate) samplerates: Vec<u32>,
    pub(crate) version: String,
}

impl Identity {
    /// The reply to `AIRSPY_BOARD_PARTID_SERIALNO_READ`: two part ID
    /// words and four serial words. The firmware builds the USB serial
    /// from serial words 2 and 3 (`airspy_m0.c`).
    fn part_id_and_serial(&self) -> Vec<u8> {
        let serial = self.serial.to_le_bytes();
        let (low, high) = serial.split_at(size_of::<u32>());
        let mut raw = vec![0; 4 * size_of::<u32>()];
        raw.extend_from_slice(high);
        raw.extend_from_slice(low);
        raw
    }

    /// The reply to `AIRSPY_GET_SAMPLERATES`: the count for index 0 and
    /// that many rates otherwise, as little-endian words.
    fn samplerates(&self, index: u16) -> Vec<u8> {
        if index == 0 {
            let count = u32::try_from(self.samplerates.len()).unwrap_or(u32::MAX);
            return count.to_le_bytes().to_vec();
        }
        self.samplerates
            .iter()
            .take(usize::from(index))
            .flat_map(|rate| rate.to_le_bytes())
            .collect()
    }

    fn reply(&self, command: Command, request: &ControlIn) -> Vec<u8> {
        match command {
            Command::GetSamplerates => self.samplerates(request.index),
            Command::VersionStringRead => self.version.clone().into_bytes(),
            Command::BoardPartIdSerialNoRead => self.part_id_and_serial(),
            // A status byte, board ID 0, a register or flash contents.
            _ => vec![0; usize::from(request.length)],
        }
    }
}

#[derive(Debug, Default)]
struct Control {
    log: Vec<VendorRequest>,
    /// Each entry fails one later request of its command.
    faults: Vec<(Command, TransferError)>,
    /// Replies that replace the defaults.
    replies: Vec<(Command, Vec<u8>)>,
}

impl Control {
    /// Record the request, then fail it if a fault waits for its command.
    fn receive(&mut self, request: VendorRequest) -> Result<()> {
        let command = request.command;
        self.log.push(request);
        let waiting = self
            .faults
            .iter()
            .position(|(failing, _)| *failing == command);
        match waiting {
            Some(position) => Err(Error::Transfer(self.faults.remove(position).1)),
            None => Ok(()),
        }
    }

    fn reply(&self, command: Command) -> Option<Vec<u8>> {
        let (_, reply) = self
            .replies
            .iter()
            .find(|(replied, _)| *replied == command)?;
        Some(reply.clone())
    }
}

/// One outcome of a bulk transfer, in the order the test queued it.
#[derive(Debug, Clone, Copy)]
enum Scripted {
    /// A complete block filled with this byte.
    Block { fill: u8, pacing: Pacing },
    /// A transfer that completes with this status.
    Fault(TransferError),
}

/// When the radio sends a scripted block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pacing {
    /// Once the driver can queue it. Nothing is lost.
    Lossless,
    /// At once, as a radio does at its sample rate. The driver drops
    /// the block if the consumer is behind.
    FreeRunning,
}

impl Scripted {
    /// Whether a transfer may complete with this outcome now. Waiting
    /// makes a script give the same result however fast the consumer is.
    fn is_due(self, queue: &SampleQueue) -> bool {
        match self {
            Self::Block {
                pacing: Pacing::Lossless,
                ..
            } => queue.has_room(),
            Self::Block {
                pacing: Pacing::FreeRunning,
                ..
            } => true,
            // A fault that ends the stream discards undelivered blocks,
            // so it waits for the callback to return for each of them.
            Self::Fault(_) => queue.is_idle(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SimulatedTransport {
    identity: Identity,
    control: Mutex<Control>,
    stream: Mutex<VecDeque<Scripted>>,
    /// Wakes a waiting reader when the test queues an outcome.
    queued: Condvar,
    /// A reader holds the bulk endpoint.
    receiving: AtomicBool,
}

/// The radio's one bulk endpoint, held until the reader leaves, also by
/// unwinding. One script cannot pace two streams: each outcome waits for
/// the queue of the stream that takes it.
struct EndpointClaim<'a>(&'a AtomicBool);

impl<'a> EndpointClaim<'a> {
    fn take(receiving: &'a AtomicBool) -> Option<Self> {
        receiving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(receiving))
    }
}

impl Drop for EndpointClaim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A panic in a test must not hide the state from its assertions.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SimulatedTransport {
    pub(crate) fn new(identity: Identity) -> Self {
        Self {
            identity,
            control: Mutex::default(),
            stream: Mutex::default(),
            queued: Condvar::new(),
            receiving: AtomicBool::new(false),
        }
    }

    pub(crate) fn serial(&self) -> u64 {
        self.identity.serial
    }

    pub(crate) fn requests(&self) -> Vec<VendorRequest> {
        lock(&self.control).log.clone()
    }

    pub(crate) fn take_requests(&self) -> Vec<VendorRequest> {
        std::mem::take(&mut lock(&self.control).log)
    }

    pub(crate) fn fail_next(&self, command: Command, error: TransferError) {
        lock(&self.control).faults.push((command, error));
    }

    pub(crate) fn set_reply(&self, command: Command, reply: Vec<u8>) {
        let mut control = lock(&self.control);
        control.replies.retain(|(replied, _)| *replied != command);
        control.replies.push((command, reply));
    }

    pub(crate) fn queue_blocks(&self, count: usize, fill: u8, pacing: Pacing) {
        self.queue(std::iter::repeat_n(Scripted::Block { fill, pacing }, count));
    }

    pub(crate) fn fail_stream(&self, error: TransferError) {
        self.queue([Scripted::Fault(error)]);
    }

    pub(crate) fn queued_blocks(&self) -> usize {
        lock(&self.stream)
            .iter()
            .filter(|outcome| matches!(outcome, Scripted::Block { .. }))
            .count()
    }

    fn queue(&self, outcomes: impl IntoIterator<Item = Scripted>) {
        lock(&self.stream).extend(outcomes);
        self.queued.notify_all();
    }

    /// Hold the transfer until the next scripted outcome is due. `None`
    /// means that the stream is stopping. The driver never sees this wait
    /// expire, so an idle script does not use up its retry limit.
    fn next_outcome(&self, shared: &StreamShared) -> Option<Scripted> {
        let mut stream = lock(&self.stream);
        loop {
            if !shared.running() {
                return None;
            }
            if stream
                .front()
                .is_some_and(|next| next.is_due(&shared.queue))
            {
                return stream.pop_front();
            }
            (stream, _) = self
                .queued
                .wait_timeout(stream, POLL)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl UsbTransport for SimulatedTransport {
    fn write_control(&self, request: ControlOut<'_>, _timeout: Duration) -> Result<usize> {
        lock(&self.control).receive(VendorRequest::write(
            command(request.request),
            request.value,
            request.index,
            request.data,
        ))?;
        Ok(request.data.len())
    }

    fn read_control(&self, request: ControlIn, _timeout: Duration) -> Result<Vec<u8>> {
        let command = command(request.request);
        let mut control = lock(&self.control);
        control.receive(VendorRequest::read(
            command,
            request.value,
            request.index,
            request.length,
        ))?;
        let mut reply = control
            .reply(command)
            .unwrap_or_else(|| self.identity.reply(command, &request));
        // A USB device cannot send more than wLength in the data stage.
        reply.truncate(usize::from(request.length));
        Ok(reply)
    }

    fn clear_halt(&self, _endpoint: u8) -> Result<()> {
        Ok(())
    }

    fn run_bulk_stream(
        &self,
        _endpoint: u8,
        shared: &StreamShared,
        buffer_size: usize,
        startup: &mut ReaderStartup,
    ) -> Result<()> {
        let Some(_claim) = EndpointClaim::take(&self.receiving) else {
            return Err(Error::Busy);
        };
        let mut endpoint = SimulatedEndpoint {
            radio: self,
            shared,
            in_flight: VecDeque::new(),
            cancelled: false,
        };
        run_bulk_pool(&mut endpoint, shared, buffer_size, startup)
    }

    fn release_interface(&self, _iface: u8) -> Result<()> {
        Ok(())
    }
}

/// The bulk IN endpoint of one stream. Transfers complete in submission
/// order, as they do in nusb.
struct SimulatedEndpoint<'a> {
    radio: &'a SimulatedTransport,
    shared: &'a StreamShared,
    in_flight: VecDeque<Buffer>,
    cancelled: bool,
}

impl SimulatedEndpoint<'_> {
    /// Complete the oldest transfer, with a full block if `fill` is set.
    fn complete(
        &mut self,
        status: core::result::Result<(), TransferError>,
        fill: Option<u8>,
    ) -> Option<Completion> {
        let mut buffer = self.in_flight.pop_front()?;
        buffer.clear();
        if let Some(byte) = fill {
            buffer.extend_fill(buffer.requested_len(), byte);
        }
        Some(Completion {
            actual_len: buffer.len(),
            buffer,
            status,
        })
    }
}

impl BulkEndpoint for SimulatedEndpoint<'_> {
    type Completed = Completion;

    fn submit_initial(&mut self, buffer_size: usize) -> Result<()> {
        self.in_flight.push_back(Buffer::new(buffer_size));
        Ok(())
    }

    fn pending(&self) -> usize {
        self.in_flight.len()
    }

    fn cancel_all(&mut self) {
        self.cancelled = true;
    }

    fn wait(&mut self, timeout: Duration) -> Option<Completion> {
        if self.cancelled {
            return self.complete(Err(TransferError::Cancelled), None);
        }
        // The poll at startup asks what has completed already: nothing.
        if timeout.is_zero() {
            return None;
        }
        match self.radio.next_outcome(self.shared)? {
            Scripted::Block { fill, .. } => self.complete(Ok(()), Some(fill)),
            Scripted::Fault(error) => self.complete(Err(error), None),
        }
    }

    fn wait_running(&mut self, _reader: &ReaderWait<'_>, timeout: Duration) -> Option<Completion> {
        // The wait above already looks at the stream every `POLL`.
        self.wait(timeout)
    }

    fn resubmit(&mut self, completion: Completion) {
        self.in_flight.push_back(completion.buffer);
    }
}

#[cfg(test)]
mod tests {
    use nusb::transfer::{ControlType, Recipient};

    use super::*;

    #[test]
    fn every_command_sits_at_its_own_code() {
        for (code, listed) in COMMANDS.into_iter().enumerate() {
            assert_eq!(listed as usize, code);
            assert_eq!(command(listed as u8), listed);
        }
        assert_eq!(COMMANDS.len(), usize::from(crate::commands::CMD_MAX) + 1);
        assert_eq!(command(crate::commands::CMD_MAX + 1), Command::Invalid);
        assert_eq!(command(u8::MAX), Command::Invalid);
    }

    fn read(radio: &SimulatedTransport, command: Command, length: u16) -> Vec<u8> {
        let request = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: command as u8,
            value: 0,
            index: 0,
            length,
        };
        radio.read_control(request, Duration::ZERO).expect("reply")
    }

    #[test]
    fn a_reply_is_never_longer_than_the_host_asked_for() {
        let radio = SimulatedTransport::new(Identity {
            serial: 1,
            samplerates: vec![10_000_000],
            version: "AirSpy NOS test".to_owned(),
        });
        // A USB device cannot send more than wLength in the data stage.
        radio.set_reply(Command::BoardIdRead, vec![7, 8, 9]);
        assert_eq!(read(&radio, Command::BoardIdRead, 1), [7]);
        assert_eq!(read(&radio, Command::VersionStringRead, 6), *b"AirSpy");
        assert_eq!(read(&radio, Command::BoardPartIdSerialNoRead, 4), [0; 4]);
        // A shorter reply stays short.
        assert_eq!(read(&radio, Command::BoardIdRead, 8), [7, 8, 9]);
    }

    /// Whether each kind of outcome may complete now: a lossless block,
    /// a free-running block and a fault.
    fn due(queue: &SampleQueue) -> [bool; 3] {
        let block = |pacing| Scripted::Block { fill: 0, pacing };
        [
            block(Pacing::Lossless),
            block(Pacing::FreeRunning),
            Scripted::Fault(TransferError::Disconnected),
        ]
        .map(|outcome| outcome.is_due(queue))
    }

    #[test]
    fn a_lossless_block_waits_for_a_ring_slot_and_a_fault_for_the_callback() {
        // One ring slot and two buffers.
        let queue = SampleQueue::with_pool(1, 2, 4);
        assert_eq!(due(&queue), [true, true, true]);
        queue.push_filled(queue.try_acquire_free().expect("buffer"));
        // The ring is full.
        assert_eq!(due(&queue), [false, true, false]);
        let (delivered, _) = queue.pop_filled().expect("block");
        // The callback still holds the block.
        assert_eq!(due(&queue), [true, true, false]);
        queue.recycle(delivered);
        assert_eq!(due(&queue), [true, true, true]);
    }

    #[test]
    fn a_lossless_block_waits_for_a_free_buffer() {
        // Two ring slots and one buffer.
        let queue = SampleQueue::with_pool(2, 1, 4);
        queue.push_filled(queue.try_acquire_free().expect("buffer"));
        assert_eq!(due(&queue), [false, true, false]);
        let (delivered, _) = queue.pop_filled().expect("block");
        assert_eq!(due(&queue), [false, true, false]);
        queue.recycle(delivered);
        assert_eq!(due(&queue), [true, true, true]);
    }
}
