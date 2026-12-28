//! A simulated radio for the tests of code that uses a [`Device`].
//!
//! This module exists only with the `test-util` feature. Enable it for
//! your tests and leave it out of your release build:
//!
//! ```toml
//! [dev-dependencies]
//! libairspy-rs = { version = "0.4.7", features = ["test-util"] }
//! ```
//!
//! [`SimulatedRadio::open`] returns a real [`Device`]. Everything above
//! the USB layer is the driver's own code: its request encoding, its
//! receive workers, its errors and its [termination report]. Only the
//! radio at the other end of the cable is replaced.
//!
//! ```
//! use libairspy_rs::commands::Command;
//! use libairspy_rs::test_util::SimulatedRadio;
//! use libairspy_rs::{ErrorKind, TransferError};
//! use std::sync::mpsc;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let radio = SimulatedRadio::r2();
//! let mut device = radio.open();
//!
//! // Receive two blocks, then stop.
//! let (blocks, received) = mpsc::channel();
//! device.start_rx(move |transfer| blocks.send(transfer.sample_type).is_ok())?;
//! radio.queue_blocks(2);
//! received.recv()?;
//! received.recv()?;
//! device.stop_rx()?;
//!
//! // Make one request fail and see the driver's own error.
//! radio.fail_next(Command::SetFreq, TransferError::Stall);
//! let error = device.set_freq(100_000_000).expect_err("stalled");
//! assert_eq!(error.kind(), ErrorKind::Rejected);
//!
//! // Check what the driver sent, in order.
//! let sent = radio.requests();
//! assert_eq!(sent.last().map(|request| request.command), Some(Command::SetFreq));
//! # Ok(())
//! # }
//! ```
//!
//! # What is simulated
//!
//! The radio answers every vendor request. By default it reports the
//! serial, the sample rates and the firmware version that it was built
//! with, and zeros for everything else: a status byte, a register, a GPIO
//! level, flash contents. [`SimulatedRadio::set_reply`] replaces the reply
//! to one command, and [`SimulatedRadio::fail_next`] fails one request.
//!
//! It sends a sample block only when the test queues one, and it sends
//! the queue in order. A block from [`SimulatedRadio::queue_blocks`] is
//! never lost: the radio holds it back until the driver has room, however
//! slow the callback is. A failure from [`SimulatedRadio::fail_stream`]
//! waits until the callback has returned for every block before it. So a
//! script gives the same result on every run and can be queued in one go,
//! before or after the stream starts. Between blocks the stream is idle,
//! and that idle time does not count against the driver's retry limit.
//!
//! Two things end that guarantee, as they do on a real radio. A stream
//! that stops discards what it has taken from the queue and not yet
//! delivered, so wait in the callback for the blocks that a test needs
//! before it stops the stream. And the radio serves one stream at a time:
//! while one device receives, another device of the same radio gets
//! [`Error::Busy`](crate::Error::Busy) from its start.
//!
//! It is a scripted peer and no model of the firmware. It checks no
//! ranges, keeps no state between requests and reads back nothing that
//! was written. [`Device::open`], [`Device::open_serial`],
//! [`Device::open_verified`] and [`list_devices`] never find it: they
//! scan the host's USB bus as they do without this feature. Keeping your
//! own tests off that bus stays your job, by injecting the function that
//! opens the radio.
//!
//! # Stability
//!
//! This module follows the crate's version, with one difference: the
//! requests that the driver sends for a call, and their order, are not
//! part of the public API. A test that compares the whole request log
//! with a fixed list can fail after a patch release. Assert the requests
//! that your test is about.
//!
//! [termination report]: crate::RxTermination
//! [`list_devices`]: crate::list_devices

use std::sync::Arc;

use crate::commands::Command;
use crate::transport::simulated::{Identity, Pacing, SimulatedTransport};
use crate::{Device, TransferError};

/// The serial of [`SimulatedRadio::r2`]: the ASCII bytes of `SIMULATE`.
pub const DEFAULT_SERIAL: u64 = u64::from_be_bytes(*b"SIMULATE");

/// IQ rates of an Airspy R2, in the order of its firmware table.
const R2_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];

/// A version that the driver reads as a current release and that no real
/// firmware build reports.
const DEFAULT_VERSION: &str = "AirSpy NOS v1.0.0-rc10-6-simulated";

/// A radio that exists only in the test process.
///
/// A clone is another handle to the same radio. Keep one in the test and
/// move the [`Device`] into the code under test.
#[derive(Debug, Clone)]
pub struct SimulatedRadio {
    transport: Arc<SimulatedTransport>,
}

impl SimulatedRadio {
    /// An idle Airspy R2 with the serial [`DEFAULT_SERIAL`] and the rates
    /// 10 and 2.5 MSPS.
    #[must_use]
    pub fn r2() -> Self {
        Self::builder().build()
    }

    /// Choose the serial, the sample rates or the firmware version.
    #[must_use]
    pub fn builder() -> SimulatedRadioBuilder {
        SimulatedRadioBuilder {
            identity: Identity {
                serial: DEFAULT_SERIAL,
                samplerates: R2_SAMPLERATES.to_vec(),
                version: DEFAULT_VERSION.to_owned(),
            },
        }
    }

    /// Open the radio as the driver opens a claimed USB interface: it
    /// reads the sample rates and switches packing off.
    ///
    /// Each call returns a new handle to the same radio. Unlike a real
    /// radio, this one does not refuse a second handle. It refuses a
    /// second stream: while one device receives, another device's start
    /// returns [`Error::Busy`](crate::Error::Busy).
    #[must_use]
    pub fn open(&self) -> Device {
        Device::from_transport(Arc::clone(&self.transport) as _)
    }

    /// The serial that [`Device::partid_serialno`] reports.
    #[must_use]
    pub fn serial(&self) -> u64 {
        self.transport.serial()
    }

    /// Every vendor request received so far, oldest first. Opening the
    /// device and dropping it send requests too.
    ///
    /// So do the driver's worker threads. When a stream ends by itself,
    /// the reader switches the receiver off some time after the callback
    /// was dropped. Call [`Device::stop_rx`] first, which joins the
    /// workers, if a test compares the end of the log.
    #[must_use]
    pub fn requests(&self) -> Vec<VendorRequest> {
        self.transport.requests()
    }

    /// Return the requests received so far and start an empty log, for
    /// example to leave out what opening the device sent.
    pub fn take_requests(&self) -> Vec<VendorRequest> {
        self.transport.take_requests()
    }

    /// Fail the next request of this command with a USB transfer error.
    /// Requests of other commands pass. Each call fails one request.
    ///
    /// The driver returns [`Error::Transfer`](crate::Error::Transfer), as
    /// it does for a real radio: a stall has the kind
    /// [`Rejected`](crate::ErrorKind::Rejected), `Cancelled` is a timeout
    /// and has the kind [`TimedOut`](crate::ErrorKind::TimedOut).
    pub fn fail_next(&self, command: Command, error: TransferError) {
        self.transport.fail_next(command, error);
    }

    /// Answer every later read request of this command with these bytes.
    /// The driver takes as many as it asked for. A reply that is too
    /// short makes it report what it reports for a real radio.
    pub fn set_reply(&self, command: Command, reply: impl Into<Vec<u8>>) {
        self.transport.set_reply(command, reply.into());
    }

    /// Queue this many complete sample blocks of zero bytes.
    ///
    /// A running stream receives them in order and loses none: the radio
    /// sends a block once the driver has room for it. Blocks that are
    /// queued while the receiver is off wait for the next stream.
    ///
    /// A stream that stops discards the blocks that it has taken and not
    /// yet delivered, and [`Self::queued_blocks`] no longer counts those.
    pub fn queue_blocks(&self, count: usize) {
        self.transport.queue_blocks(count, 0, Pacing::Lossless);
    }

    /// Queue one complete sample block in which every byte has this
    /// value, sent like the blocks of [`Self::queue_blocks`]. With
    /// [`SampleType::Raw`](crate::commands::SampleType::Raw) the callback
    /// receives these bytes unchanged.
    pub fn queue_filled_block(&self, fill: u8) {
        self.transport.queue_blocks(1, fill, Pacing::Lossless);
    }

    /// Queue this many blocks of zero bytes that the radio sends without
    /// waiting for the driver, as a real radio does at its sample rate.
    ///
    /// Use it to make the consumer fall behind. The driver drops each
    /// block that it has no room for and reports the loss in
    /// [`Transfer::dropped_samples`](crate::stream::Transfer::dropped_samples)
    /// and in [`RxTermination::dropped_samples`](crate::RxTermination::dropped_samples).
    /// It has room for eight blocks while the callback holds one, so
    /// block the callback and queue more than that. How many are lost
    /// depends on timing. That at least one is lost does not.
    pub fn flood_blocks(&self, count: usize) {
        self.transport.queue_blocks(count, 0, Pacing::FreeRunning);
    }

    /// Queue a failed bulk transfer behind the blocks queued so far.
    ///
    /// `Disconnected`, `Stall` and `InvalidArgument` end the stream, and
    /// [`Device::rx_termination`] reports
    /// [`RxStopReason::Transfer`](crate::RxStopReason::Transfer). The
    /// driver retries after any other error. Queue more failures in a
    /// row than it retries, and it ends the stream with
    /// [`RxStopReason::RetryLimit`](crate::RxStopReason::RetryLimit).
    ///
    /// The transfer fails once the callback has returned for every block
    /// queued before it, so those blocks are delivered first. A failure
    /// that the stream takes just as it stops is discarded like a block.
    pub fn fail_stream(&self, error: TransferError) {
        self.transport.fail_stream(error);
    }

    /// Queued blocks that no stream has taken yet. Zero does not mean
    /// that the callback has returned for the last block.
    #[must_use]
    pub fn queued_blocks(&self) -> usize {
        self.transport.queued_blocks()
    }
}

/// Builds a [`SimulatedRadio`] that differs from [`SimulatedRadio::r2`].
#[derive(Debug, Clone)]
pub struct SimulatedRadioBuilder {
    identity: Identity,
}

impl SimulatedRadioBuilder {
    /// The 64-bit serial of the board.
    #[must_use]
    pub fn serial(mut self, serial: u64) -> Self {
        self.identity.serial = serial;
        self
    }

    /// The IQ rates in Hz that the firmware reports, in table order.
    ///
    /// The driver validates them as it does for a real radio. An empty
    /// table or a rate of zero leaves the opened device without sample
    /// rates, and [`Device::try_samplerates`] returns the error.
    #[must_use]
    pub fn samplerates(mut self, rates: impl IntoIterator<Item = u32>) -> Self {
        self.identity.samplerates = rates.into_iter().collect();
        self
    }

    /// The text that [`Device::version_string`] returns.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.identity.version = version.into();
        self
    }

    /// Create the radio.
    #[must_use]
    pub fn build(self) -> SimulatedRadio {
        SimulatedRadio {
            transport: Arc::new(SimulatedTransport::new(self.identity)),
        }
    }
}

/// One vendor request that the simulated radio received.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VendorRequest {
    /// The request number.
    pub command: Command,
    /// The request's `wValue`.
    pub value: u16,
    /// The request's `wIndex`.
    pub index: u16,
    /// The payload of a write. Empty for a read.
    pub data: Vec<u8>,
    /// The request's `wLength`: the bytes written, or the most that a
    /// read accepts.
    pub length: u16,
    read: bool,
}

impl VendorRequest {
    pub(crate) fn read(command: Command, value: u16, index: u16, length: u16) -> Self {
        Self {
            command,
            value,
            index,
            data: Vec::new(),
            length,
            read: true,
        }
    }

    pub(crate) fn write(command: Command, value: u16, index: u16, data: &[u8]) -> Self {
        Self {
            command,
            value,
            index,
            data: data.to_vec(),
            // The driver rejects a longer payload before it is sent.
            length: u16::try_from(data.len()).unwrap_or(u16::MAX),
            read: false,
        }
    }

    /// Whether the radio sends data to the host for this request. Most
    /// setters are reads too: the firmware answers them with a status
    /// byte.
    #[must_use]
    pub fn is_read(&self) -> bool {
        self.read
    }
}
