//! The bulk-transfer streaming engine, ported from `airspy.c`'s
//! transfer machinery: `airspy_start_rx` / `airspy_stop_rx` /
//! `airspy_is_streaming`, the libusb transfer callback's 8-slot swap
//! ring, and the producer/consumer thread pair.
//!
//! ## The transfer pool
//!
//! C queues `TRANSFER_COUNT` asynchronous transfers and swaps
//! completed buffers into the ring from libusb's event loop. The reader
//! side of that model lives behind the transport
//! (`UsbTransport::run_bulk_stream`): the nusb backend keeps
//! `TRANSFER_COUNT` bulk transfers in flight and resubmits each on
//! completion, handing every full buffer into `SampleQueue`
//! **non-blocking** (drop-and-count when the consumer is behind) so the
//! pipe never starves. The ring, drop accounting, and
//! stop semantics below are shared by the production and mock readers.
//!
//! ## Backpressure
//!
//! The reader can queue eight full blocks while the consumer holds one
//! more for conversion or a callback. This deliberately absorbs one more
//! block during a stall than [upstream C](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L429-L477),
//! which counts the callback's block against its eight slots. The tradeoff
//! is up to one extra block of queueing delay.
//!
//! If the callback holds block 1, blocks 2–9 can wait in order. Block 10
//! is the first discarded if the callback is still blocked. The next
//! successful enqueue carries the accumulated loss in
//! [`Transfer::dropped_samples`]. After shutdown, [`RxTermination::dropped_samples`]
//! includes every such loss, even if that enqueue or delivery never happens.
//! USB transfers and the bounded channels used by the iterator and async
//! streams are separate from this ring.
//!
//! ## Windows scheduling
//!
//! Upstream requests `THREAD_PRIORITY_HIGHEST` for both the
//! [consumer](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L340-L352)
//! and [transfer worker](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L493-L503).
//! The Rust reader and consumer use the platform's default thread
//! scheduling. Keep callbacks short. A blocked callback can fill the
//! ring and cause losses reported in [`Transfer::dropped_samples`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::commands::{Command, ReceiverMode, SampleType};
use crate::conversion::{Samples, Scratch, convert_block, samples_per_block};
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transfer::{NO_WINDEX, vendor_out};
use crate::transport::UsbTransport;

#[cfg(any(feature = "smol", feature = "tokio"))]
mod asynchronous;
#[cfg(any(feature = "smol", feature = "tokio"))]
pub use asynchronous::AsyncTransferStream;
#[cfg(any(feature = "smol", feature = "tokio"))]
pub(crate) use asynchronous::PendingRx;
mod termination;
pub(crate) use termination::RxStatus;
pub use termination::{RxRetryCause, RxStopReason, RxTermination};
mod wake;
pub(crate) use wake::ReaderWait;

/// `RAW_BUFFER_COUNT` in airspy.c — slots in the received-samples ring.
pub(crate) const RAW_BUFFER_COUNT: usize = 8;

/// `device->buffer_size` in `airspy_open_init` (airspy.c) — bytes per
/// bulk transfer, for the unpacked (default) geometry.
pub(crate) const BUFFER_SIZE: usize = 262_144;

/// `device->buffer_size` while packing is enabled — `6144 * 24`
/// (`airspy_set_packing`, airspy.c) — the smaller geometry the 12-bit
/// packed stream uses.
pub(crate) const PACKED_BUFFER_SIZE: usize = 6144 * 24;

/// The bulk-transfer byte size for a stream's packing mode: unpacked
/// transfers carry [`BUFFER_SIZE`] bytes of 16-bit words, packed
/// transfers carry [`PACKED_BUFFER_SIZE`] bytes of 12-bit words.
fn buffer_size_for(packing_enabled: bool) -> usize {
    if packing_enabled {
        PACKED_BUFFER_SIZE
    } else {
        BUFFER_SIZE
    }
}

/// `transfer_count` in `airspy_open_init` (airspy.c) — the number of
/// bulk transfers the reader keeps in flight simultaneously so the USB
/// pipe never starves between completions.
pub(crate) const TRANSFER_COUNT: usize = 16;

/// Conservative upper bound on blocks already in the host pipeline that
/// can still reach a [`Device::start_rx`] callback, including in-flight USB
/// requests. This excludes receiver-side storage and application queues.
///
/// The reader can hold one initial batch of snapshots while the next
/// batch is in flight. It delivers all snapshots before reading any more
/// completions, so blocks in the ring or consumer during that phase are
/// part of the snapshot batch. Afterwards only the ring and one consumer
/// block can be outstanding in addition to the USB pool.
pub const MAX_RX_BACKLOG_BLOCKS: usize = TRANSFER_COUNT
    + if TRANSFER_COUNT > RAW_BUFFER_COUNT {
        TRANSFER_COUNT
    } else {
        RAW_BUFFER_COUNT + 1
    };

/// `LIBUSB_ENDPOINT_IN | 1` — the bulk sample endpoint
/// (`create_io_threads` / `airspy_start_rx` in airspy.c).
pub(crate) const BULK_ENDPOINT: u8 = 0x81;

/// The 500 ms event/read timeout from `transfer_threadproc`'s
/// `struct timeval timeout = { 0, 500000 }` (airspy.c).
pub(crate) const EVENT_TIMEOUT: Duration = Duration::from_millis(500);

/// One delivered block of samples — the `airspy_transfer` view handed
/// to the `airspy_start_rx` callback.
#[derive(Debug)]
pub struct Transfer<'a> {
    /// Samples in the format selected before `start_rx`
    /// (`airspy_transfer.samples` + `sample_type`).
    pub samples: Samples<'a>,
    /// The latched sample type for this stream.
    pub sample_type: SampleType,
    /// Samples lost when the reader ran out of free buffers or ring
    /// slots before this block was queued. Each discarded full buffer
    /// contributes one block's sample count, in IQ pairs for IQ formats
    /// or ADC samples for real and RAW, even with packing enabled.
    ///
    /// This is a delta. The pending buffer count saturates at `u32::MAX`.
    /// A loss with no subsequent delivery cannot appear here. For the
    /// full run use [`RxTermination::dropped_samples`] after shutdown.
    /// It already includes these deltas.
    pub dropped_samples: u64,
}

/// The 8-slot ring from `airspy_libusb_transfer_callback` +
/// `consumer_threadproc`, with C's buffer swap expressed as a bounded
/// recycling pool: producers take free buffers, push them filled, and
/// consumers recycle them after delivery — zero steady-state
/// allocation, exactly one owner per buffer.
pub(crate) struct SampleQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
    capacity: usize,
    /// Every buffer that the queue owns, wherever each one is now.
    #[cfg(feature = "test-util")]
    pool: usize,
}

struct QueueState {
    /// Filled buffers awaiting the consumer, each carrying the
    /// dropped-buffer count accumulated before it was queued
    /// (`dropped_buffers_queue` in airspy.c).
    filled: VecDeque<(Vec<u8>, u32)>,
    /// Recycled buffers available to the producer.
    free: Vec<Vec<u8>>,
    /// `device->dropped_buffers` — buffers discarded since the last
    /// successful queue insert.
    dropped: u32,
    /// All overruns this run, including those already attached to blocks.
    total_dropped_blocks: u64,
    /// Set by [`SampleQueue::shutdown`]; wakes and finishes waiters.
    shutdown: bool,
    #[cfg(test)]
    consumer_waited: bool,
}

impl QueueState {
    /// Count once at discard, regardless of later enqueue or delivery.
    fn record_drop(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
        self.total_dropped_blocks = self.total_dropped_blocks.saturating_add(1);
    }
}

impl SampleQueue {
    /// A queue with `slots` ring positions and a pool of `pool`
    /// preallocated buffers.
    pub(crate) fn with_pool(slots: usize, pool: usize, buffer_size: usize) -> Self {
        Self {
            state: Mutex::new(QueueState {
                filled: VecDeque::with_capacity(slots),
                free: (0..pool).map(|_| vec![0u8; buffer_size]).collect(),
                dropped: 0,
                total_dropped_blocks: 0,
                shutdown: false,
                #[cfg(test)]
                consumer_waited: false,
            }),
            cv: Condvar::new(),
            capacity: slots,
            #[cfg(feature = "test-util")]
            pool,
        }
    }

    /// Reserve a buffer for the consumer in addition to the eight queue
    /// slots. A pop frees a slot immediately, but the buffer stays with
    /// the consumer until its callback returns.
    pub(crate) fn for_streaming(packing_enabled: bool) -> Self {
        Self::with_pool(
            RAW_BUFFER_COUNT,
            RAW_BUFFER_COUNT + 1,
            buffer_size_for(packing_enabled),
        )
    }

    /// Take a free buffer without blocking. `None` when the pool is
    /// exhausted (bounded by construction). This is the reader's handoff
    /// primitive: the nusb (and mock) `run_bulk_stream` acquires a free
    /// buffer, copies a completed transfer into it, and pushes it — never
    /// blocking, so a slow consumer causes drops rather than pool
    /// starvation. On exhaustion the reader drops the transfer's data, so
    /// we count that here (holding the lock) — otherwise pool-exhaustion
    /// losses would escape `Transfer::dropped_samples`, which only the
    /// full-ring path (`push_filled`) would otherwise record.
    pub(crate) fn try_acquire_free(&self) -> Option<Vec<u8>> {
        match self.state.lock() {
            Ok(mut s) => {
                let buf = s.free.pop();
                if buf.is_none() {
                    s.record_drop();
                }
                buf
            }
            Err(_) => None,
        }
    }

    /// Take a free buffer, blocking until one is recycled or the queue
    /// shuts down (`None`). Retained for the queue's own unit tests; the
    /// streaming readers use the non-blocking
    /// [`SampleQueue::try_acquire_free`].
    #[cfg(test)]
    pub(crate) fn acquire_free(&self) -> Option<Vec<u8>> {
        let mut s = self.state.lock().ok()?;
        loop {
            // Shutdown wins over an available buffer so a stopping
            // stream never starts another read.
            if s.shutdown {
                return None;
            }
            if let Some(buf) = s.free.pop() {
                return Some(buf);
            }
            s = self.cv.wait(s).ok()?;
        }
    }

    /// Queue a filled buffer. On a full ring the buffer is recycled
    /// and the drop counter increments (C: `dropped_buffers++`, the
    /// transfer resubmits).
    pub(crate) fn push_filled(&self, buf: Vec<u8>) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.filled.len() >= self.capacity {
            s.record_drop();
            s.free.push(buf);
            drop(s);
            // The recycled buffer may unblock a waiting reader.
            self.cv.notify_all();
            return;
        }
        let dropped = std::mem::take(&mut s.dropped);
        s.filled.push_back((buf, dropped));
        drop(s);
        // One condvar serves both directions (filled and free);
        // notify_all so a waiting consumer AND a buffer-starved
        // reader can each re-check their predicate.
        self.cv.notify_all();
    }

    /// Blocking pop: waits until a filled buffer arrives or
    /// [`SampleQueue::shutdown`] runs. `None` means shut down.
    pub(crate) fn pop_filled(&self) -> Option<(Vec<u8>, u32)> {
        let mut s = self.state.lock().ok()?;
        loop {
            // Shutdown wins over queued data: C's consumer discards
            // undelivered buffers once streaming clears (the
            // !streaming break in consumer_threadproc).
            if s.shutdown {
                return None;
            }
            if let Some(entry) = s.filled.pop_front() {
                return Some(entry);
            }
            // The mock can acquire the lock only after wait has atomically
            // released it and blocked the consumer on this empty queue.
            #[cfg(test)]
            if !s.consumer_waited {
                s.consumer_waited = true;
                self.cv.notify_all();
            }
            s = self.cv.wait(s).ok()?;
        }
    }

    /// Return a consumed buffer to the free pool, waking a
    /// buffer-starved reader.
    pub(crate) fn recycle(&self, buf: Vec<u8>) {
        if let Ok(mut s) = self.state.lock() {
            s.free.push(buf);
            drop(s);
            self.cv.notify_all();
        }
    }

    /// Called after joining both workers. Even after a panic, the
    /// counter can be read without reusing any poisoned buffer state.
    fn dropped_samples(&self, samples_per_block: u64) -> u64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_dropped_blocks.saturating_mul(samples_per_block)
    }

    /// Wake all waiters and make further pops return `None`
    /// (`kill_io_threads`' condvar signal in airspy.c).
    pub(crate) fn shutdown(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.shutdown = true;
        }
        self.cv.notify_all();
    }
}

/// What a simulated radio waits for, so that a scripted stream gives the
/// same result however fast the consumer is. A poisoned queue never
/// holds the radio back: the stream is ending.
#[cfg(feature = "test-util")]
impl SampleQueue {
    /// The reader can queue one more block without dropping it. Only the
    /// reader takes room away, so a `true` holds until its next block.
    pub(crate) fn has_room(&self) -> bool {
        self.state.lock().map_or(true, |s| {
            s.filled.len() < self.capacity && !s.free.is_empty()
        })
    }

    /// Nothing is queued and every buffer is back: the callback has
    /// returned for each block that the reader queued.
    pub(crate) fn is_idle(&self) -> bool {
        self.state
            .lock()
            .map_or(true, |s| s.filled.is_empty() && s.free.len() == self.pool)
    }
}

/// State shared between the reader thread, the consumer thread, and
/// the owning [`Device`] — the streaming fields of `airspy_device_t`.
pub(crate) struct StreamShared {
    /// `device->streaming`. The reader keeps its transfers in flight
    /// until this is clear.
    pub(crate) streaming: AtomicBool,
    /// The owner has taken responsibility for switching the receiver off.
    owner_handles_off: AtomicBool,
    /// Serialize automatic OFF with an explicit stop. Only touched
    /// during teardown, never on the sample path.
    receiver_off: Mutex<bool>,
    pub(crate) status: Arc<RxStatus>,
    pub(crate) queue: SampleQueue,
    /// Ends the reader's wait for a USB completion when the stream stops.
    reader_waker: wake::ReaderWaker,
    /// Optional observation point after the last stop check, before the send.
    #[cfg(test)]
    pub(crate) callback_started: std::sync::OnceLock<Sender<()>>,
}

impl StreamShared {
    /// Create the streaming state: a live flag plus a fresh sample
    /// queue, over the reader's [`SampleQueue`].
    pub(crate) fn new(queue: SampleQueue) -> Self {
        Self {
            streaming: AtomicBool::new(false),
            owner_handles_off: AtomicBool::new(false),
            receiver_off: Mutex::new(false),
            status: Arc::default(),
            queue,
            reader_waker: wake::ReaderWaker::default(),
            #[cfg(test)]
            callback_started: std::sync::OnceLock::new(),
        }
    }

    fn request_stop(&self) {
        // Claim OFF before publishing the reason that ends the reader's
        // loop. The reader then holds its transfers until `shutdown`.
        self.owner_handles_off.store(true, Ordering::SeqCst);
        self.status.record(RxStopReason::Requested);
    }

    fn shutdown(&self) {
        self.stop_streaming();
        self.queue.shutdown();
    }

    /// Clear the live flag, then wake the reader out of its wait (#246).
    /// This releases it to cancel its transfers. C's `kill_io_threads`
    /// clears `streaming` and cancels the transfers here, which ends its
    /// transfer thread's wait.
    /// The reader owns the endpoint in this driver and cancels them
    /// itself, so it must not depend on a completion to learn of the stop.
    fn stop_streaming(&self) {
        self.streaming.store(false, Ordering::SeqCst);
        self.reader_waker.wake();
    }

    /// The consumer has left its loop. If it ended the stream itself, wake
    /// the reader, which cancels its transfers and switches the receiver
    /// off. C clears `streaming` here and its transfer thread notices at
    /// its next USB event, or after 500 ms on a silent endpoint. Waking
    /// the reader sends receiver OFF without that wait (#246).
    ///
    /// After a stop that the owner requested, leave the live flag and the
    /// wake to the owner. It sends receiver OFF first, and C never cancels
    /// before OFF.
    fn consumer_exited(&self) {
        if !self.owner_handles_off.load(Ordering::SeqCst) {
            self.stop_streaming();
        }
    }

    /// Close delivery at the point of failure, before logging, cancelling
    /// outstanding transfers or waiting for the endpoint to drain.
    pub(crate) fn reader_failed(&self, reason: RxStopReason) {
        self.status.record(reason);
        self.shutdown();
    }

    /// Publish the failure before waking consumers, even if USB cleanup
    /// has yet to finish. Repeating this at the reader boundary is safe.
    pub(crate) fn reader_panicked(&self) {
        self.status.record_panic(RxStopReason::ReaderPanicked);
        self.shutdown();
    }

    /// A failed automatic OFF leaves the caller free to retry with `stop_rx`.
    fn stop_receiver(&self, handle: &dyn UsbTransport) -> Result<()> {
        let mut off = self
            .receiver_off
            .lock()
            .map_err(|_| Error::Thread)
            .inspect_err(|err| self.status.record_off_error(err))?;
        if !*off {
            set_receiver_mode(handle, ReceiverMode::Off)
                .inspect_err(|err| self.status.record_off_error(err))?;
            *off = true;
        }
        Ok(())
    }

    /// Publishing the first stop reason also closes callback admission,
    /// even if the worker has yet to wake the queue.
    pub(crate) fn running(&self) -> bool {
        self.streaming.load(Ordering::SeqCst) && !self.status.stopped()
    }
}

/// `consumer_threadproc`: pop filled buffers, run the sample-type
/// dispatch, hand the typed block to the callback, recycle. A `false`
/// return stops streaming.
pub(crate) fn run_consumer(
    shared: &StreamShared,
    sample_type: SampleType,
    packing_enabled: bool,
    callback: &mut (impl FnMut(Transfer<'_>) -> bool + ?Sized),
) {
    // A callback can unwind past the loop. Always signal the reader to
    // finish its transfers and switch the receiver off.
    struct ConsumerExit<'a>(&'a StreamShared);
    impl Drop for ConsumerExit<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.0.status.record_panic(RxStopReason::ConsumerPanicked);
            }
            self.0.consumer_exited();
        }
    }
    let _exit = ConsumerExit(shared);
    // Preallocated so the hot loop never grows a buffer.
    let mut scratch = Scratch::for_stream(
        sample_type,
        packing_enabled,
        buffer_size_for(packing_enabled),
    );
    while shared.running() {
        let Some((buf, dropped)) = shared.queue.pop_filled() else {
            break;
        };
        let (samples, sample_count) =
            convert_block(sample_type, packing_enabled, &buf, &mut scratch);
        // A stop may race the pop or conversion. Once this final check
        // passes, the callback is in progress and can finish without
        // holding up the reader.
        if !shared.running() {
            shared.queue.recycle(buf);
            break;
        }
        #[cfg(test)]
        if let Some(started) = shared.callback_started.get() {
            let _ = started.send(());
        }
        // C: dropped_samples = dropped_buffers * sample_count, with
        // the block's own converted count.
        let keep_going = callback(Transfer {
            samples,
            sample_type,
            dropped_samples: u64::from(dropped) * sample_count as u64,
        });
        if !keep_going {
            shared.status.record(RxStopReason::Callback);
        }
        shared.queue.recycle(buf);
        if !keep_going {
            break;
        }
    }
}

/// A successful readiness notification transfers responsibility for
/// automatic OFF from the startup caller to the reader.
pub(crate) struct ReaderStartup(Option<Sender<Result<()>>>);

impl ReaderStartup {
    fn channel() -> (Self, Receiver<Result<()>>) {
        let (tx, rx) = mpsc::channel();
        (Self(Some(tx)), rx)
    }

    pub(crate) fn ready(&mut self) -> Result<()> {
        self.0
            .as_ref()
            .ok_or(Error::Thread)?
            .send(Ok(()))
            .map_err(|_| Error::Thread)?;
        self.0 = None;
        Ok(())
    }
}

fn run_reader(
    handle: &dyn UsbTransport,
    shared: &StreamShared,
    buffer_size: usize,
    mut startup: ReaderStartup,
) {
    // Also cover unwinds opening the endpoint or draining the pool. Run
    // OFF outside the unwind, after the endpoint drops, then resume for join.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle.run_bulk_stream(BULK_ENDPOINT, shared, buffer_size, &mut startup)
    }));
    if result.is_err() {
        shared.reader_panicked();
    } else {
        shared.shutdown();
    }
    if let Some(tx) = startup.0 {
        // Before readiness the caller alone rolls back after joining us.
        if let Ok(Err(err)) = result {
            let _ = tx.send(Err(err));
            return;
        }
    } else if !shared.owner_handles_off.load(Ordering::SeqCst)
        && let Err(err) = shared.stop_receiver(handle)
    {
        tracing::warn!(?err, "could not switch receiver off after stream ended");
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

/// Worker-thread handles held by a streaming [`Device`].
pub(crate) struct StreamWorkers {
    pub(crate) shared: Arc<StreamShared>,
    samples_per_block: u64,
    reader: Option<JoinHandle<()>>,
    consumer: Option<JoinHandle<()>>,
}

impl StreamWorkers {
    fn stop(self, handle: &dyn UsbTransport) -> Result<()> {
        self.shared.request_stop();
        let mode_result = self.shared.stop_receiver(handle);
        self.shared.shutdown();
        self.join().and(mode_result)
    }

    fn is_current(&self) -> bool {
        let current = std::thread::current().id();
        [&self.reader, &self.consumer]
            .into_iter()
            .flatten()
            .any(|worker| worker.thread().id() == current)
    }

    /// Only the owner can join. Always wait for both workers, even if the
    /// first one failed or the receiver could not be switched off.
    fn join(self) -> Result<()> {
        let mut result = Ok(());
        for (worker, reason) in [
            (self.reader, RxStopReason::ReaderPanicked),
            (self.consumer, RxStopReason::ConsumerPanicked),
        ] {
            if let Some(worker) = worker
                && worker.join().is_err()
            {
                self.shared.status.record_panic(reason);
                result = Err(Error::StreamingThread);
            }
        }
        // The reader can still finish a handoff after the stop reason
        // becomes visible. Only publish the final count after joining.
        let total = self.shared.queue.dropped_samples(self.samples_per_block);
        self.shared.status.finish_loss_count(total);
        result
    }
}

/// Allow tests to fail either spawn without exhausting system resources.
trait WorkerSpawner {
    fn spawn(
        &self,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>>;
}

struct SystemThreads;

impl WorkerSpawner for SystemThreads {
    fn spawn(
        &self,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name(name.into()).spawn(run)
    }
}

/// `airspy_set_receiver_mode` sends the mode in wValue and no payload.
/// Both the owning Device and the reader can end an RX session.
fn set_receiver_mode(handle: &dyn UsbTransport, mode: ReceiverMode) -> Result<()> {
    vendor_out(handle, Command::ReceiverMode, mode as u16, NO_WINDEX, &[])
}

impl Device {
    /// Start streaming (`airspy_start_rx`): confirm RX is off, clear the
    /// bulk endpoint halt, receiver on, then spawn the reader and
    /// consumer threads. Returns [`Error::Busy`] while streaming.
    /// See [`Device::prepare_rx`] to confirm shutdown and packing in advance.
    /// If rate discovery failed at open, returns that error before USB I/O.
    ///
    /// Success means the reader opened the bulk endpoint, queued the initial
    /// transfers and checked this batch's immediately available completions
    /// in order.
    /// This does not wait for samples. nusb reports submission failures through
    /// completions, so errors behind a pending transfer or arriving later are
    /// handled by the running stream. On startup failure the driver joins any
    /// workers, attempts receiver OFF and returns the original error. Use
    /// [`Device::stop_rx`] to explicitly confirm shutdown before flash writes.
    ///
    /// The sample type and packing mode are latched here (see
    /// [`Device::set_sample_type`]); every sample type is supported.
    ///
    /// The callback runs on the consumer thread. Return `true` to keep
    /// streaming or `false` to cancel. Let the owner call [`Device::stop_rx`]
    /// to join the workers. Never wait in the callback for shutdown to
    /// finish. Release any locks the callback needs before stopping,
    /// preparing, restarting or dropping the device. These operations can
    /// wait for the callback to return.
    ///
    /// The reader can queue eight more blocks while the callback holds
    /// one. Further full blocks are discarded until space is available.
    /// See [backpressure](crate::stream#backpressure) for the loss policy.
    ///
    /// Dropping the device inside its own callback leaves the OFF attempt
    /// to the reader. Drop can return before OFF completes. Keep the device
    /// on the owner thread and check [`Device::stop_rx`] to confirm shutdown.
    ///
    /// The reader retries up to 64 consecutive short reads, transient
    /// transfer errors or 500 ms waits with no completion. A full transfer
    /// resets the count. Disconnects, endpoint stalls and invalid requests
    /// stop RX immediately. A terminal error ends delivery before USB
    /// cleanup. Queued blocks are discarded. A callback that passed the
    /// final stop check after conversion can still run to completion.
    /// The reader switches the receiver off on automatic stops, including
    /// a callback returning `false`. Restart waits for both workers.
    /// See [`Device::rx_termination`] for the cause and cleanup errors.
    ///
    /// The driver drops the callback when delivery ends: after a `false`
    /// return, a failed stream or a stop. It does not wait for
    /// [`Device::stop_rx`]. By then [`Device::is_streaming`] is false
    /// and [`Device::rx_termination`] has the cause, which a later
    /// `stop_rx` does not replace. A value that the closure owns can
    /// therefore tell another thread from its `Drop` that no more
    /// samples will come.
    ///
    /// Send that word from `Drop`, not from the callback before it
    /// returns `false`. The driver has yet to see that return, and a
    /// `stop_rx` from the other thread would then be recorded first, as
    /// [`RxStopReason::Requested`].
    ///
    /// ## Wait up to two seconds for one block
    ///
    /// Configure the radio first. The callback borrows its samples only for
    /// the call. Copy the first block into an owned transfer and use a
    /// nonblocking send so the consumer never waits on the owner. The wait
    /// limit excludes synchronous startup and shutdown.
    ///
    /// ```no_run
    /// use libairspy_rs::{Device, reader::OwnedTransfer};
    /// use std::{sync::mpsc, time::Duration};
    ///
    /// fn capture_one(device: &mut Device) -> Result<OwnedTransfer, Box<dyn std::error::Error>> {
    ///     let (tx, rx) = mpsc::sync_channel(1);
    ///     device.start_rx(move |transfer| {
    ///         let _ = tx.try_send(OwnedTransfer::from(transfer));
    ///         false
    ///     })?;
    ///
    ///     let received = rx.recv_timeout(Duration::from_secs(2));
    ///     // Join the workers even on timeout or early disconnection.
    ///     device.stop_rx()?;
    ///     Ok(received?)
    /// }
    /// ```
    pub fn start_rx(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
    ) -> Result<()> {
        self.start_rx_with(callback, &SystemThreads)
    }

    fn start_rx_with(
        &mut self,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
        threads: &impl WorkerSpawner,
    ) -> Result<()> {
        let packing_enabled = self.prepare_rx()?;
        let workers = Self::start_prepared(
            &self.usb_handle_arc(),
            self.sample_type(),
            packing_enabled,
            callback,
            threads,
            &mut self.rx_off_confirmed,
        )?;
        self.rx_status = Some(Arc::clone(&workers.shared.status));
        self.set_stream_workers(Some(workers));
        Ok(())
    }

    fn start_prepared(
        handle: &Arc<dyn UsbTransport>,
        sample_type: SampleType,
        packing_enabled: bool,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
        threads: &impl WorkerSpawner,
        off_confirmed: &mut bool,
    ) -> Result<StreamWorkers> {
        // Clear the halt between confirmed OFF and RX, before the reader
        // claims the endpoint (#75). Like C, ignore a failed halt clear.
        let _ = handle.clear_halt(BULK_ENDPOINT);
        *off_confirmed = false;
        set_receiver_mode(handle.as_ref(), ReceiverMode::Rx)
            .and_then(|()| {
                Self::spawn_workers(
                    Arc::clone(handle),
                    sample_type,
                    callback,
                    packing_enabled,
                    threads,
                )
            })
            .inspect_err(|_| {
                // RX may be on even if the status stage or a thread spawn
                // failed. Record the OFF result and keep the original error.
                *off_confirmed = set_receiver_mode(handle.as_ref(), ReceiverMode::Off).is_ok();
            })
    }

    /// Confirm that RX is off and return the packing mode for the next stream.
    ///
    /// Use this before creating a capture file. Returns `true` for packed
    /// samples and `false` for unpacked. An unknown mode is retried as
    /// unpacked after shutdown. A failed rate probe, a live stream, an
    /// unacknowledged shutdown or an unresolved wire format returns an error.
    ///
    /// [`Device::start_rx`] performs the same checks. It reuses an acknowledged
    /// OFF on this handle until the next RX attempt. Explicit [`Device::stop_rx`]
    /// still requests OFF. Enabling RX and starting workers can still fail.
    ///
    /// Joining a previous stream can return [`Error::StreamingThread`] if
    /// a worker panicked. Inspect [`Device::rx_termination`] before retrying.
    /// Calling this from the callback returns [`Error::Busy`].
    pub fn prepare_rx(&mut self) -> Result<bool> {
        self.iq_samplerates()?;
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if self.async_rx.is_some() {
            self.finish_async_rx_blocking()?;
        }
        let reaped = self.reap_finished_workers()?;
        if !self.rx_off_confirmed {
            // This OFF still completes teardown of the reaped session.
            // Later idle commands and startup rollbacks belong to no stream.
            self.stop_rx().inspect_err(|err| {
                if let Some(status) = reaped {
                    status.record_off_error(err);
                }
            })?;
        }
        self.stream_packing()
    }

    /// Start both workers or join any live worker before returning an error.
    fn spawn_workers(
        reader_handle: Arc<dyn UsbTransport>,
        sample_type: SampleType,
        callback: impl FnMut(Transfer<'_>) -> bool + Send + 'static,
        packing_enabled: bool,
        threads: &impl WorkerSpawner,
    ) -> Result<StreamWorkers> {
        let shared = Arc::new(StreamShared::new(SampleQueue::for_streaming(
            packing_enabled,
        )));
        shared.streaming.store(true, Ordering::SeqCst);

        let consumer_shared = Arc::clone(&shared);
        let mut cb = callback;
        let consumer = threads
            .spawn("airspy-consumer", move || {
                run_consumer(&consumer_shared, sample_type, packing_enabled, &mut cb);
            })
            .map_err(|_| Error::Thread)?;

        let reader_shared = Arc::clone(&shared);
        let buffer_size = buffer_size_for(packing_enabled);
        let (ready, startup) = ReaderStartup::channel();
        let reader = threads
            .spawn("airspy-reader", move || {
                run_reader(reader_handle.as_ref(), &reader_shared, buffer_size, ready);
            })
            .ok();
        let workers = StreamWorkers {
            shared,
            samples_per_block: samples_per_block(sample_type, packing_enabled, buffer_size),
            reader,
            consumer: Some(consumer),
        };
        // A failed spawn drops the last sender along with its closure.
        // A reader unwinding before readiness likewise cannot strand us.
        let started = startup.recv().map_err(|_| Error::Thread).flatten();
        if let Err(err) = started {
            workers.shared.shutdown();
            if workers.join().is_err() {
                tracing::warn!("RX worker panicked during startup");
            }
            return Err(err);
        }
        Ok(workers)
    }

    /// C gates on `streaming || stop_requested` only, so a device
    /// whose callback stopped the stream can be restarted; reap any
    /// finished workers, or report [`Error::Busy`] for a live stream.
    fn reap_finished_workers(&mut self) -> Result<Option<Arc<RxStatus>>> {
        if let Some(workers) = self.take_stream_workers() {
            if workers.shared.running() || workers.is_current() {
                self.set_stream_workers(Some(workers));
                return Err(Error::Busy);
            }
            let status = Arc::clone(&workers.shared.status);
            workers.shared.shutdown();
            workers.join()?;
            return Ok(Some(status));
        }
        Ok(None)
    }

    /// Mark the request before disconnecting. A blocked sender can then
    /// return false without turning an adapter drop into a callback stop.
    pub(crate) fn stop_adapter<T>(&mut self, receiver: T) {
        if let Some(workers) = self.stream_workers() {
            workers.shared.request_stop();
        }
        drop(receiver);
        let _ = self.stop_rx();
    }

    /// Stop streaming (`airspy_stop_rx`): request stop, switch the
    /// receiver off, then join the worker threads.
    ///
    /// An automatic stop may already have switched the receiver off.
    /// Retry a failed OFF here. As in C, a call with no workers still
    /// sends OFF to recover a receiver left in RX by a failed start.
    /// Call this successfully before the first flash write or erase on
    /// a new handle and again after RX, even after an automatic stop.
    /// A successful stop can follow a failed stream. Check
    /// [`Device::rx_termination`] for the original cause and the final
    /// [driver loss total](RxTermination::dropped_samples).
    ///
    /// This waits for an in-progress callback. Release locks it needs
    /// first. From the callback, prefer returning `false`. A call here
    /// from a worker requests cancellation and returns [`Error::Busy`].
    /// Call again from the owner to finish shutdown.
    ///
    /// If either worker panicked, both are joined and this returns
    /// [`Error::StreamingThread`]. A simultaneous OFF failure is preserved
    /// in [`RxTermination::receiver_off_error`]. Retry to confirm OFF.
    /// After collecting pending async cleanup, this sends a fresh OFF even
    /// if the background OFF succeeded. The stream's report stays intact.
    pub fn stop_rx(&mut self) -> Result<()> {
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if self.async_rx.is_some()
            && let Err(err @ (Error::Thread | Error::StreamingThread)) =
                self.finish_async_rx_blocking()
        {
            // A fresh OFF cannot recover a worker failure.
            let _ = self.stop_and_join();
            return Err(err);
        }
        let result = self.stop_and_join();
        self.rx_off_confirmed = result.is_ok();
        result
    }

    fn stop_and_join(&mut self) -> Result<()> {
        if let Some(workers) = self.stream_workers()
            && workers.is_current()
        {
            // Leave both handles for the owner. Calling request_stop here
            // would suppress automatic OFF when the callback drops Device.
            workers.shared.status.record(RxStopReason::Requested);
            workers.shared.shutdown();
            return Err(Error::Busy);
        }
        let Some(workers) = self.take_stream_workers() else {
            return set_receiver_mode(self.usb_handle(), ReceiverMode::Off);
        };
        workers.stop(self.usb_handle())
    }

    /// `airspy_is_streaming`: true while RX is accepting samples.
    /// This also includes pending async startup, which can still enable RX.
    /// A false result can precede callback completion, USB transfer
    /// cleanup and receiver shutdown.
    /// Use [`Device::stop_rx`] to complete teardown.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if let Some(pending) = &self.async_rx {
            return pending.running();
        }
        self.stream_workers().is_some_and(|w| w.shared.running())
    }

    /// The reader can still own the bulk endpoint after delivery has ended.
    pub(crate) fn reader_active(&self) -> bool {
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if self.async_rx.is_some() {
            return true;
        }
        self.stream_workers()
            .and_then(|workers| workers.reader.as_ref())
            .is_some_and(|reader| !reader.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::wait_for_reader_exit;
    use super::*;
    use crate::transport::mock::WriteCompletion::{Full, SyntheticLength};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    #[test]
    fn constants_match_c() {
        // RAW_BUFFER_COUNT (8), device->buffer_size (262144), and the
        // bulk endpoint (LIBUSB_ENDPOINT_IN | 1) from airspy.c.
        assert_eq!(RAW_BUFFER_COUNT, 8);
        assert_eq!(BUFFER_SIZE, 262_144);
        assert_eq!(TRANSFER_COUNT, 16);
        assert_eq!(BULK_ENDPOINT, 0x81);
        assert_eq!(EVENT_TIMEOUT, core::time::Duration::from_millis(500));
        // device->buffer_size while packing is enabled (airspy_set_packing).
        assert_eq!(PACKED_BUFFER_SIZE, 6144 * 24);
    }

    #[test]
    fn backlog_covers_startup_and_steady_state() {
        assert_eq!(
            MAX_RX_BACKLOG_BLOCKS,
            TRANSFER_COUNT + TRANSFER_COUNT.max(RAW_BUFFER_COUNT + 1)
        );
    }

    fn make_queue() -> SampleQueue {
        SampleQueue::with_pool(3, 4, BUFFER_SIZE) // 3 slots, 4-buffer pool, tiny for tests
    }

    /// Phase 1: the production queue must size its pool from the
    /// packing mode — packed transfers get the 6144*24-byte geometry,
    /// unpacked get the 256 KiB one — the same reassignment
    /// `airspy_set_packing` makes to `device->buffer_size` (airspy.c).
    #[test]
    fn streaming_queue_sizes_buffers_from_packing_mode() {
        let packed = SampleQueue::for_streaming(true);
        {
            let s = packed.state.lock().expect("queue lock");
            assert_eq!(s.free.len(), RAW_BUFFER_COUNT + 1);
            for buf in &s.free {
                assert_eq!(buf.len(), PACKED_BUFFER_SIZE);
            }
        }
        let unpacked = SampleQueue::for_streaming(false);
        {
            let s = unpacked.state.lock().expect("queue lock");
            assert_eq!(s.free.len(), RAW_BUFFER_COUNT + 1);
            for buf in &s.free {
                assert_eq!(buf.len(), BUFFER_SIZE);
            }
        }
    }

    #[test]
    fn buffers_pass_through_in_fifo_order() {
        let q = make_queue();
        let mut a = q.acquire_free().expect("pool has buffers");
        a[0] = 1;
        let mut b = q.acquire_free().expect("pool has buffers");
        b[0] = 2;
        q.push_filled(a);
        q.push_filled(b);
        let (first, dropped) = q.pop_filled().expect("filled");
        assert_eq!((first[0], dropped), (1, 0));
        let (second, dropped) = q.pop_filled().expect("filled");
        assert_eq!((second[0], dropped), (2, 0));
    }

    #[test]
    fn full_queue_drops_and_next_entry_carries_the_count() {
        let q = make_queue();
        for _ in 0..3 {
            let buf = q.acquire_free().expect("pool");
            q.push_filled(buf);
        }
        // Queue full: this push is dropped, its buffer recycled
        // (C: dropped_buffers++ and the transfer resubmits).
        let buf = q.acquire_free().expect("pool");
        q.push_filled(buf);

        // Drain one slot, then push again: the new entry carries the
        // accumulated drop count and the counter resets (C's
        // dropped_buffers_queue[head] = dropped_buffers; dropped = 0).
        let (buf, dropped) = q.pop_filled().expect("filled");
        assert_eq!(dropped, 0);
        q.recycle(buf);
        let buf = q.acquire_free().expect("pool");
        q.push_filled(buf);
        let (_, d0) = q.pop_filled().expect("filled");
        assert_eq!(d0, 0); // second slot, filled before the drop
        let (_, d1) = q.pop_filled().expect("filled");
        assert_eq!(d1, 0); // third slot
        let (_, d2) = q.pop_filled().expect("filled");
        assert_eq!(d2, 1); // the post-drop push carries the count
    }

    #[test]
    fn pool_exhaustion_drop_is_counted() {
        // Two distinct drop paths must both reach dropped_samples: a full
        // ring (push_filled) AND an exhausted pool (try_acquire_free ->
        // None, when the reader can't even acquire a buffer to fill). This
        // covers the latter.
        let q = make_queue(); // 3 slots, 4-buffer pool
        let held: Vec<_> = (0..4)
            .map(|_| q.try_acquire_free().expect("pool"))
            .collect();
        // Pool empty: the reader would drop this transfer's data.
        assert!(q.try_acquire_free().is_none(), "pool exhausted");

        // Recycle one buffer and queue it: the entry carries the
        // pool-exhaustion drop accumulated while the pool was empty.
        let mut held = held;
        q.recycle(held.pop().expect("held"));
        let buf = q.acquire_free().expect("recycled");
        q.push_filled(buf);
        let (_, dropped) = q.pop_filled().expect("filled");
        assert_eq!(dropped, 1, "a pool-exhaustion loss must be counted");
        drop(held);
    }

    #[test]
    fn pool_is_bounded() {
        let q = make_queue();
        let held: Vec<_> = (0..4)
            .map(|_| q.try_acquire_free().expect("pool"))
            .collect();
        assert!(q.try_acquire_free().is_none(), "pool must be bounded");
        drop(held);
    }

    #[test]
    fn blocking_acquire_wakes_on_recycle() {
        let q = Arc::new(make_queue());
        let held: Vec<_> = (0..4)
            .map(|_| q.try_acquire_free().expect("pool"))
            .collect();
        let q2 = Arc::clone(&q);
        let waiter = std::thread::spawn(move || q2.acquire_free());
        std::thread::sleep(core::time::Duration::from_millis(50));
        let mut held = held;
        q.recycle(held.pop().expect("held"));
        assert!(waiter.join().expect("join").is_some());
    }

    #[test]
    fn blocking_acquire_wakes_none_on_shutdown() {
        let q = Arc::new(make_queue());
        let _held: Vec<_> = (0..4)
            .map(|_| q.try_acquire_free().expect("pool"))
            .collect();
        let q2 = Arc::clone(&q);
        let waiter = std::thread::spawn(move || q2.acquire_free());
        std::thread::sleep(core::time::Duration::from_millis(50));
        q.shutdown();
        assert!(waiter.join().expect("join").is_none());
    }

    #[test]
    fn shutdown_wakes_blocking_pop() {
        let q = Arc::new(make_queue());
        let q2 = Arc::clone(&q);
        let waiter = std::thread::spawn(move || q2.pop_filled());
        std::thread::sleep(core::time::Duration::from_millis(50));
        q.shutdown();
        assert!(waiter.join().expect("join").is_none());
    }

    #[test]
    fn unwinding_callback_signals_the_reader_to_stop() {
        let shared = StreamShared::new(make_queue());
        shared.streaming.store(true, Ordering::SeqCst);
        shared
            .queue
            .push_filled(shared.queue.acquire_free().expect("pool"));
        let result = std::panic::catch_unwind(|| {
            run_consumer(&shared, SampleType::Raw, false, &mut |_| {
                std::panic::resume_unwind(Box::new("callback failed"));
            });
        });
        assert!(result.is_err());
        assert!(!shared.running());
    }

    #[test]
    fn consumer_loop_delivers_transfers_and_stops_on_false() {
        // Mirrors consumer_threadproc: pops buffers, hands the caller
        // a Transfer with the accumulated dropped-sample count, and a
        // callback returning false clears `streaming` (C: nonzero
        // return → device->streaming = false).
        let shared = Arc::new(StreamShared::new(SampleQueue::with_pool(3, 4, BUFFER_SIZE)));
        shared.streaming.store(true, Ordering::SeqCst);

        for fill in [1u8, 2, 3] {
            let mut buf = shared.queue.acquire_free().expect("pool");
            buf[0] = fill;
            shared.queue.push_filled(buf);
        }

        let mut seen = Vec::new();
        let shared2 = Arc::clone(&shared);
        let consumer = std::thread::spawn(move || {
            run_consumer(
                &shared2,
                SampleType::Raw,
                false,
                &mut |transfer: Transfer<'_>| {
                    let Samples::Raw(bytes) = transfer.samples else {
                        unreachable!("RAW stream delivers raw bytes");
                    };
                    seen.push((bytes[0], transfer.dropped_samples));
                    seen.len() < 2 // stop after the second delivery
                },
            );
            seen
        });

        let seen = consumer.join().expect("join");
        assert_eq!(seen, vec![(1, 0), (2, 0)]);
        assert!(!shared.streaming.load(Ordering::SeqCst));
    }

    /// Full blocks on either side of a timeout arrive in order.
    #[test]
    fn end_to_end_stream_over_mock_transport() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use std::sync::mpsc;

        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![
            BulkRead::Fill(0xAB),
            BulkRead::Timeout,
            BulkRead::Fill(0xCD),
            BulkRead::Fill(0xEF),
            BulkRead::WaitForStop,
        ]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");

        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                tx.send((bytes[0], bytes.len(), transfer.dropped_samples))
                    .is_ok()
            })
            .expect("start_rx");

        // The three scripted buffers arrive in order, full-sized.
        for expected in [0xAB, 0xCD, 0xEF] {
            let (first, len, dropped) = rx
                .recv_timeout(core::time::Duration::from_secs(5))
                .expect("block");
            assert_eq!(first, expected);
            assert_eq!(len, BUFFER_SIZE);
            assert_eq!(dropped, 0);
        }

        // The stream survived the timeout and can still be stopped cleanly.
        assert!(device.is_streaming());
        device.stop_rx().expect("stop");
        assert!(!device.is_streaming());

        // The unpacked end-to-end stream must record the unpacked
        // transfer geometry for every delivery.
        let bulk = transport.bulk_calls.lock().expect("mock lock").clone();
        assert_ne!(bulk, []);
        for call in &bulk {
            assert_eq!(call.endpoint, BULK_ENDPOINT);
            assert_eq!(call.buf_len, BUFFER_SIZE);
        }

        let modes: Vec<(u8, u16)> = transport
            .take_recorded()
            .into_iter()
            .filter(|c| c.request == wire::RECEIVER_MODE)
            .map(|c| (c.request, c.value))
            .collect();
        // start_rx: OFF then RX; stop_rx: OFF.
        assert_eq!(
            modes,
            vec![
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
            ]
        );
    }

    #[test]
    fn bulk_reads_use_c_parameters() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};

        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![BulkRead::Fill(0x11), BulkRead::WaitForStop]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");
        device.start_rx(|_| true).expect("start_rx");
        // Wait (bounded) for the reader's first bulk call so an
        // instant stop can't win the race.
        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
        while transport.bulk_calls.lock().expect("mock lock").is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(core::time::Duration::from_millis(5));
        }
        device.stop_rx().expect("stop");

        // Every bulk read routed to the C bulk-IN endpoint. (buf_len and
        // timeout are recorded by the mock from the same BUFFER_SIZE /
        // EVENT_TIMEOUT constants, so asserting them here would be
        // self-referential; `constants_match_c` pins their values.)
        let bulk = transport.bulk_calls.lock().expect("mock lock").clone();
        assert_ne!(bulk, []);
        for call in &bulk {
            assert_eq!(call.endpoint, BULK_ENDPOINT);
        }
    }

    /// Phase 1: after `set_packing(true)` + `start_rx` the reader's bulk
    /// transfers must carry the packed geometry (6144*24), not the
    /// unpacked 256 KiB buffer — and deliveries must come back at that
    /// size too.
    #[test]
    fn packed_stream_uses_packed_buffer_size() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;
        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![BulkRead::Fill(0x33), BulkRead::WaitForStop]);
        let mut device = transport.open_device();
        // Drain the open-time control traffic before
        // scripting the IN-with-status status byte set_packing needs.
        transport.take_recorded();
        transport.script_reads(vec![Ok(vec![0u8])]); // IN-with-status status byte
        device.set_sample_type(SampleType::Raw).expect("set type");
        device.set_packing(true).expect("packing");
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream delivers raw bytes");
                };
                tx.send((bytes[0], bytes.len(), transfer.dropped_samples))
                    .is_ok()
            })
            .expect("start_rx");

        // The three scripted buffers arrive in order, full-sized.
        let (first, len, dropped) = rx
            .recv_timeout(core::time::Duration::from_secs(5))
            .expect("block");
        assert_eq!(first, 0x33);
        assert_eq!(len, PACKED_BUFFER_SIZE);
        assert_eq!(dropped, 0);

        // Wait (bounded) for the reader's first bulk call so an
        // instant stop can't win the race.
        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
        while transport.bulk_calls.lock().expect("mock lock").is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(core::time::Duration::from_millis(5));
        }
        device.stop_rx().expect("stop");

        let bulk = transport.bulk_calls.lock().expect("mock lock").clone();
        assert_ne!(bulk, []);
        for call in &bulk {
            assert_eq!(call.endpoint, BULK_ENDPOINT);
            assert_eq!(call.buf_len, PACKED_BUFFER_SIZE);
        }
    }

    /// A disconnect stops the reader immediately, regardless of budget.
    #[test]
    fn disconnect_stops_stream() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};

        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![BulkRead::Fail(
            nusb::transfer::TransferError::Disconnected,
        )]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");
        device.start_rx(|_| true).expect("start_rx");

        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
        while device.is_streaming() && std::time::Instant::now() < deadline {
            std::thread::sleep(core::time::Duration::from_millis(10));
        }
        assert!(!device.is_streaming(), "a disconnect must stop the stream");
        device.stop_rx().expect("stop");
    }

    #[test]
    fn unrecoverable_error_stops_stream() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};

        // A halted endpoint (Stall) or a bad argument (InvalidArgument)
        // fails identically on every resubmit — clear_halt cannot run with
        // transfers in flight — so retrying would spin the reader with no
        // samples forever. These must stop the stream (unlike a transient
        // Fault), letting the caller restart the source.
        for status in [
            nusb::transfer::TransferError::Stall,
            nusb::transfer::TransferError::InvalidArgument,
        ] {
            let transport = Arc::new(MockTransport::default());
            transport.script_bulk(vec![BulkRead::Fail(status)]);
            let mut device = transport.open_device();
            device.set_sample_type(SampleType::Raw).expect("set type");
            device.start_rx(|_| true).expect("start_rx");

            let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
            while device.is_streaming() && std::time::Instant::now() < deadline {
                std::thread::sleep(core::time::Duration::from_millis(10));
            }
            assert!(
                !device.is_streaming(),
                "{status:?} must stop the stream, not spin",
            );
            device.stop_rx().expect("stop");
        }
    }

    #[test]
    fn start_rx_clears_halt_between_receiver_modes() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport, wire};

        // C airspy_start_rx order: receiver OFF -> clear_halt -> receiver
        // RX -> threads; stop_rx sends OFF. The clear must land BETWEEN the
        // OFF and RX commands (issue #75, finding #3), not deferred into
        // the reader.
        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![BulkRead::Fill(0x11), BulkRead::WaitForStop]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");
        device.start_rx(|_| true).expect("start_rx");
        device.stop_rx().expect("stop");

        let seq: Vec<(u8, u16)> = transport
            .take_recorded()
            .into_iter()
            .filter(|c| c.request == wire::RECEIVER_MODE || c.request == wire::CLEAR_HALT_MARKER)
            .map(|c| (c.request, c.value))
            .collect();
        assert_eq!(
            seq,
            vec![
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
                (wire::CLEAR_HALT_MARKER, 0),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
            ]
        );
    }

    #[test]
    fn failed_packing_setup_must_recover_before_rx() {
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use nusb::transfer::TransferError;

        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_with_packing(vec![
            Err(TransferError::Fault), // initial packing setup
            Ok(vec![]),                // no status on first retry
            Ok(vec![0]),
        ]);
        transport.take_recorded();
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::TransferLengthMismatch {
                expected: 1,
                actual: 0
            })
        ));
        assert!(!device.is_streaming());
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            (calls[0].request, calls[0].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
        assert_eq!((calls[1].request, calls[1].index), (wire::SET_PACKING, 0));

        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("retry succeeded");
        device.stop_rx().expect("stop");
        let calls = transport.take_recorded();
        // The first attempt confirmed OFF. Retry only the failed packing step.
        assert_eq!(calls.len(), 4);
        assert_eq!((calls[0].request, calls[0].index), (wire::SET_PACKING, 0));
        assert_eq!(calls[1].request, wire::CLEAR_HALT_MARKER);
        assert_eq!(
            (calls[2].request, calls[2].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX)
        );
        assert_eq!(
            (calls[3].request, calls[3].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
    }

    #[test]
    fn packing_retry_and_start_share_one_receiver_off_acknowledgement() {
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use nusb::transfer::TransferError::Fault;

        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_with_packing(vec![Err(Fault), Ok(vec![0])]);
        transport.take_recorded();
        assert!(!device.prepare_rx().expect("retry packing"));
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("start");
        assert!(matches!(device.prepare_rx(), Err(Error::Busy)));
        assert!(device.is_streaming());
        let calls = transport.take_recorded();
        device.stop_rx().expect("stop");
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.request, c.value))
                .collect::<Vec<_>>(),
            [
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
                (wire::SET_PACKING, 0),
                (wire::CLEAR_HALT_MARKER, 0),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_RX),
            ]
        );
    }

    #[test]
    fn packing_can_be_confirmed_before_creating_a_capture() {
        use crate::transport::mock::{MockTransport, wire};
        use nusb::transfer::TransferError::Stall;

        let transport = Arc::new(MockTransport::default());
        let truncated = Ok(b"AirSpy NOS v1.0.0-rc5".to_vec());
        let mut device = transport.open_with_packing(vec![
            Err(Stall),
            truncated.clone(),
            Err(Stall),
            truncated,
            Err(Stall),
            Ok(b"AirSpy NOS v1.0.0-rc5\0".to_vec()),
        ]);
        transport.take_recorded();
        assert!(matches!(device.prepare_rx(), Err(Error::Transfer(Stall))));
        assert!(!device.is_streaming());
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].request, wire::RECEIVER_MODE);
        assert_eq!(calls[0].value, wire::RECEIVER_MODE_OFF);
        assert_eq!(calls[1].request, wire::SET_PACKING);
        assert_eq!(calls[2].request, wire::VERSION_STRING_READ);

        assert!(!device.prepare_rx().expect("complete rc5"));
        assert_eq!(transport.take_recorded().len(), 2);
        assert!(!device.prepare_rx().expect("cached unpacked"));
        assert_eq!(transport.take_recorded(), []);
    }

    #[test]
    fn packing_confirmation_preserves_explicit_packed_mode() {
        use crate::transport::mock::wire;
        use nusb::transfer::TransferError::Fault;

        let (transport, mut device) = crate::control::tests::mock_device();
        transport.script_reads(vec![Ok(vec![0])]);
        device.set_packing(true).expect("enable packing");
        transport.take_recorded();
        transport.script_writes(vec![Err(Fault), Ok(Full)]);
        assert!(matches!(device.prepare_rx(), Err(Error::Transfer(Fault))));
        assert!(device.prepare_rx().expect("retry OFF"));
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(call.request, wire::RECEIVER_MODE);
            assert_eq!(call.value, wire::RECEIVER_MODE_OFF);
        }
        assert!(device.prepare_rx().expect("cached packed"));
        assert_eq!(transport.take_recorded(), []);
    }

    #[test]
    fn stalled_packing_probe_after_packed_capture_keeps_format_unknown() {
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use nusb::transfer::TransferError;

        for version in [
            Ok(Vec::new()),
            Ok(vec![0]),
            Ok(b"AirSpy NOS v1.0.0-rc5".to_vec()), // missing terminator
            Ok(b"AirSpy NOS v1.0.0-rc5\0junk\0".to_vec()),
            Ok(b"AirSpy NOS v1.0.0-rc5 \xff\0".to_vec()),
            Ok(b"AirSpy NOS v1.0.0-rc10-0-g946184a".to_vec()),
            Ok(b"custom".to_vec()),
            Err(TransferError::Fault),
        ] {
            let transport = Arc::new(MockTransport::default());
            let mut first = transport.open_device();
            transport.script_reads(vec![Ok(vec![0])]);
            first.set_packing(true).expect("packing on");
            drop(first);
            transport.take_recorded();

            let mut reopened = transport.open_with_packing(vec![
                Err(TransferError::Stall), // packing on open
                version.clone(),
                Err(TransferError::Stall), // retry before RX
                version,
                Ok(vec![0]),
            ]);
            assert!(matches!(
                reopened.start_rx(|_| true),
                Err(Error::Transfer(TransferError::Stall))
            ));
            let calls = transport.take_recorded();
            assert_eq!(calls[3].request, wire::VERSION_STRING_READ);
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.request == wire::SET_PACKING)
                    .count(),
                2
            );
            assert!(
                !calls
                    .iter()
                    .any(|c| c.request == wire::RECEIVER_MODE && c.value == wire::RECEIVER_MODE_RX)
            );
            transport.script_bulk(vec![BulkRead::WaitForStop]);
            reopened.start_rx(|_| true).expect("confirmed mode");
            reopened.stop_rx().expect("stop");
        }
    }

    #[test]
    fn legacy_firmware_can_be_identified_again_after_usb_errors() {
        use crate::transport::mock::{BulkRead, MockTransport};
        use nusb::transfer::TransferError::{Fault, Stall};

        let version = b"AirSpy NOS v1.0.0-rc5\0".to_vec();
        for open_reads in [vec![Err(Fault)], vec![Err(Stall), Err(Fault)]] {
            let transport = Arc::new(MockTransport::default());
            let mut device = transport.open_with_packing(open_reads);
            for after_setter_error in [false, true] {
                if after_setter_error {
                    transport.script_reads(vec![Err(Fault)]);
                    assert!(device.set_packing(true).is_err());
                }
                transport.script_reads(vec![Err(Stall), Ok(version.clone())]);
                transport.script_bulk(vec![BulkRead::WaitForStop]);
                device.start_rx(|_| true).expect("recover legacy mode");
                device.stop_rx().expect("stop");
            }
        }
    }

    #[test]
    fn legacy_firmware_without_packing_can_still_stream() {
        use crate::transport::mock::{BulkRead, MockTransport};
        use nusb::transfer::TransferError;

        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_with_packing(vec![
            Err(TransferError::Stall),
            Ok(b"AirSpy NOS v1.0.0-rc5-0-g123abcd\0".to_vec()),
        ]);
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device.start_rx(|_| true).expect("unpacked stream");
        device.stop_rx().expect("stop");
        transport.script_reads(vec![Err(TransferError::Stall)]);
        assert!(matches!(
            device.set_packing(true),
            Err(Error::Transfer(TransferError::Stall))
        ));
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device
            .start_rx(|_| true)
            .expect("unpacked mode still works");
        device.stop_rx().expect("stop");
    }

    #[test]
    fn worker_start_failures_preserve_the_error_and_require_confirmed_off() {
        use crate::control::tests::mock_device;
        use crate::transport::mock::wire;
        use nusb::transfer::TransferError;

        struct FailSpawn(&'static str);

        impl WorkerSpawner for FailSpawn {
            fn spawn(
                &self,
                name: &str,
                run: impl FnOnce() + Send + 'static,
            ) -> std::io::Result<JoinHandle<()>> {
                if name == self.0 {
                    return Err(std::io::Error::other("scripted thread creation failure"));
                }
                SystemThreads.spawn(name, run)
            }
        }

        for worker in ["airspy-consumer", "airspy-reader"] {
            for rollback in [Ok(Full), Err(TransferError::Fault)] {
                let failed = rollback.is_err();
                let (transport, mut device) = mock_device();
                transport.script_writes(vec![Ok(Full), Ok(Full), rollback]);
                // When reader creation fails, the consumer must have
                // exited and released its callback before start returns.
                let owner = Arc::new(());
                let held = Arc::clone(&owner);
                let start = device.start_rx_with(
                    move |_| {
                        let _ = &held;
                        true
                    },
                    &FailSpawn(worker),
                );
                assert!(matches!(start, Err(Error::Thread)));
                assert!(device.stream_workers().is_none());
                assert_eq!(Arc::strong_count(&owner), 1);
                let calls = transport.take_recorded();
                assert_eq!(calls.len(), 4);
                assert_eq!(
                    (calls[3].request, calls[3].value),
                    (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
                );
                if failed {
                    assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
                    assert_eq!(transport.take_recorded(), []);
                    device.stop_rx().expect("retry OFF");
                }
                device.spiflash_erase().expect("confirmed OFF");
            }
        }
    }

    #[test]
    fn failed_rx_enable_attempts_off_and_preserves_original_error() {
        use crate::transport::mock::{MockTransport, wire};
        use nusb::transfer::TransferError;
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        transport.take_recorded();
        transport.script_writes(vec![
            Ok(Full),
            Err(TransferError::Fault),
            Err(TransferError::Disconnected),
        ]);
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::Transfer(TransferError::Fault))
        ));
        assert!(!device.is_streaming());
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            (calls[3].request, calls[3].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
    }

    #[test]
    fn malformed_rx_acknowledgement_rolls_back_and_reports_the_length() {
        use crate::transport::mock::{MockTransport, wire};
        use nusb::transfer::TransferError;
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        transport.take_recorded();
        transport.script_writes(vec![
            Ok(Full),
            Ok(SyntheticLength(1)),
            Err(TransferError::Fault),
        ]);
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::TransferLengthMismatch {
                expected: 0,
                actual: 1
            })
        ));
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            (calls[3].request, calls[3].value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
        assert!(device.stream_workers().is_none());
    }

    #[test]
    fn stop_rx_retries_failed_automatic_off_and_joins_workers() {
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use nusb::transfer::TransferError;
        let transport = Arc::new(MockTransport::default());
        let mut device = transport.open_device();
        transport.take_recorded();
        transport.script_writes(vec![
            Ok(Full),
            Ok(Full),
            Err(TransferError::Fault),
            Ok(Full),
        ]);
        transport.script_bulk(vec![BulkRead::Fail(TransferError::Stall)]);
        device.start_rx(|_| true).expect("start");
        wait_for_reader_exit(&device);
        assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
        device.stop_rx().expect("retry");
        assert!(device.stream_workers().is_none());
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 5);
        for call in &calls[3..] {
            assert_eq!(
                (call.request, call.value),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
            );
        }
    }

    #[test]
    fn receiver_off_is_retried_on_failure_and_shared_on_success() {
        use crate::transport::mock::MockTransport;
        use nusb::transfer::TransferError;
        let transport = MockTransport::default();
        transport.script_writes(vec![Err(TransferError::Fault), Ok(Full)]);
        let shared = StreamShared::new(make_queue());
        assert!(shared.stop_receiver(&transport).is_err());
        shared.stop_receiver(&transport).expect("retry");
        shared.stop_receiver(&transport).expect("already off");
        assert_eq!(transport.take_recorded().len(), 2);
    }

    #[test]
    fn automatic_stop_turns_receiver_off_before_device_drop() {
        use crate::transport::mock::{BulkRead, MockTransport, wire};
        use nusb::transfer::TransferError;

        for event in [BulkRead::Fail(TransferError::Stall), BulkRead::Fill(0xAB)] {
            let transport = Arc::new(MockTransport::default());
            transport.script_bulk(vec![event, BulkRead::WaitForStop]);
            let mut device = transport.open_device();
            device.set_sample_type(SampleType::Raw).expect("type");
            transport.take_recorded();
            device.start_rx(|_| false).expect("start");
            wait_for_reader_exit(&device);
            assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
            device.reap_finished_workers().expect("automatic stop");
            let calls = transport.take_recorded();
            assert_eq!(calls.len(), 4, "OFF, clear halt, RX, automatic OFF");
            assert_eq!(
                (calls[3].request, calls[3].value),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
            );
        }
    }

    /// Run through a complete failure streak. The callback must be
    /// released before the sentinel block, then a new session must work.
    fn assert_retry_limit(mut script: Vec<crate::transport::mock::BulkRead>) {
        use crate::transport::MAX_BULK_RETRIES;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;

        let transport = Arc::new(MockTransport::default());
        assert_eq!(script.len(), MAX_BULK_RETRIES + 1);
        // The terminal attempt must never be resubmitted. A timeout
        // also leaves the original transfer pending.
        let resubmissions = script[..MAX_BULK_RETRIES]
            .iter()
            .filter(|read| !matches!(read, BulkRead::Timeout))
            .count();
        script.push(BulkRead::Fill(0xAB));
        transport.script_bulk(script);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |_| tx.send(()).is_ok())
            .expect("start_rx");

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(!device.is_streaming());
        assert_eq!(
            transport.bulk_calls.lock().expect("mock lock").len(),
            MAX_BULK_RETRIES + 1
        );

        assert_eq!(
            transport.resubmissions.load(Ordering::SeqCst),
            resubmissions
        );

        // Restart without an intervening stop_rx. The first wait times out
        // again, which would stop the reader if the old counter survived.
        transport.script_bulk(vec![
            BulkRead::Timeout,
            BulkRead::Fill(0xAB),
            BulkRead::WaitForStop,
        ]);
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |_| tx.send(()).is_ok())
            .expect("restart");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("delivery after restart");
        device.stop_rx().expect("stop");
    }

    #[test]
    fn only_completed_transfers_are_resubmitted() {
        use crate::transport::mock::{BulkRead, MockTransport};
        use nusb::transfer::TransferError;

        let transport = MockTransport::default();
        // Leave the last initial request at the head. The next completion
        // wraps back to the first buffer resubmitted during startup.
        let last = TRANSFER_COUNT - 1;
        transport.script_initial(vec![BulkRead::Fill(0x11); last]);
        transport.script_bulk(vec![
            BulkRead::Timeout,
            BulkRead::Fill(0xAB),
            BulkRead::Timeout,
            BulkRead::Short(0),
            BulkRead::Short(7),
            BulkRead::Fail(TransferError::Fault),
            BulkRead::Fail(TransferError::Disconnected),
        ]);
        let shared = StreamShared::new(make_queue());
        shared.streaming.store(true, Ordering::SeqCst);
        let (ready, startup) = ReaderStartup::channel();
        run_reader(&transport, &shared, BUFFER_SIZE, ready);
        startup.recv().expect("startup").expect("ready");
        assert!(!shared.running());
        let calls = transport.bulk_calls.lock().expect("mock lock");
        let slots: Vec<_> = calls.iter().map(|call| call.slot).collect();
        // Both timeouts leave the same allocation at the head. Only the
        // full, short and transiently faulted reads get resubmitted.
        assert_eq!(slots, [last, last, 0, 0, 1, 2, 3]);
        assert_eq!(transport.submitted.load(Ordering::SeqCst), TRANSFER_COUNT);
        assert_eq!(transport.resubmissions.load(Ordering::SeqCst), last + 4);
        assert_eq!(
            transport.cancelled.load(Ordering::SeqCst),
            TRANSFER_COUNT - 1
        );
        assert_eq!(transport.drained.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
    }

    #[test]
    fn full_usb_transfer_resets_retries_even_when_dropped() {
        use crate::transport::MAX_BULK_RETRIES;
        use crate::transport::mock::{BulkRead, MockTransport};
        use nusb::transfer::TransferError;

        // No consumer. The first transfer uses the only queue buffer,
        // so the second transfer must reset the count without delivery.
        let shared = StreamShared::new(SampleQueue::with_pool(1, 1, BUFFER_SIZE));
        let transport = MockTransport::default();
        let mut script = vec![BulkRead::Fill(0xAB)];
        script.extend(std::iter::repeat_n(BulkRead::Timeout, MAX_BULK_RETRIES));
        script.push(BulkRead::Fill(0xCD));
        script.push(BulkRead::Timeout);
        script.push(BulkRead::Fail(TransferError::Disconnected));
        let waits = script.len();
        transport.script_bulk(script);
        shared.streaming.store(true, Ordering::SeqCst);
        let (ready, startup) = ReaderStartup::channel();
        run_reader(&transport, &shared, BUFFER_SIZE, ready);
        startup.recv().expect("startup").expect("ready");
        assert_eq!(transport.bulk_calls.lock().expect("mock lock").len(), waits);
        assert_eq!(shared.queue.state.lock().expect("queue").dropped, 1);
    }

    /// A silent endpoint must release the callback even without a USB completion.
    #[test]
    fn pending_transfer_timeouts_stop_at_the_retry_limit() {
        use crate::transport::{MAX_BULK_RETRIES, mock::BulkRead};
        // Keep the documented retry window independent of the implementation.
        assert_eq!(MAX_BULK_RETRIES, 64);
        assert_retry_limit(vec![BulkRead::Timeout; MAX_BULK_RETRIES + 1]);
    }

    /// A persistent fault must stop the reader even if the device stays connected.
    #[test]
    fn persistent_fault_stops_stream() {
        use crate::transport::{MAX_BULK_RETRIES, mock::BulkRead};
        use nusb::transfer::TransferError;
        assert_retry_limit(vec![
            BulkRead::Fail(TransferError::Fault);
            MAX_BULK_RETRIES + 1
        ]);
    }

    /// Changing failure modes must not extend the retry budget.
    #[test]
    fn mixed_failures_share_one_retry_limit() {
        use crate::transport::{MAX_BULK_RETRIES, mock::BulkRead};
        use nusb::transfer::TransferError;
        let failures = [
            BulkRead::Timeout,
            BulkRead::Short(0),
            BulkRead::Short(100),
            BulkRead::Fail(TransferError::Fault),
            BulkRead::Fail(TransferError::Cancelled),
            BulkRead::Fail(TransferError::Unknown(1)),
        ];
        assert_retry_limit(
            failures
                .into_iter()
                .cycle()
                .take(MAX_BULK_RETRIES + 1)
                .collect(),
        );
    }

    /// A full block can arrive on the last retry and restore the entire budget.
    #[test]
    fn full_transfer_resets_the_retry_limit() {
        use crate::transport::MAX_BULK_RETRIES;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;

        let transport = Arc::new(MockTransport::default());
        let mut script = vec![BulkRead::Timeout; MAX_BULK_RETRIES];
        script.push(BulkRead::Fill(0xAB));
        script.extend(std::iter::repeat_n(BulkRead::Short(0), MAX_BULK_RETRIES));
        script.push(BulkRead::Fill(0xCD));
        script.push(BulkRead::WaitForStop);
        transport.script_bulk(script);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");
        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                tx.send((bytes[0], bytes.len())).is_ok()
            })
            .expect("start_rx");

        for expected in [0xAB, 0xCD] {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(5)).expect("full block"),
                (expected, BUFFER_SIZE)
            );
        }
        assert!(device.is_streaming());
        device.stop_rx().expect("stop");
    }

    #[test]
    fn transient_error_does_not_stop_stream() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;

        // A transient Fault (the ~28s-under-load case from real
        // hardware) must NOT kill the stream: the faulted buffer is
        // dropped, and subsequent transfers keep delivering.
        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![
            BulkRead::Fail(nusb::transfer::TransferError::Fault),
            BulkRead::Fill(0xAB),
            BulkRead::Fill(0xCD),
            BulkRead::WaitForStop,
        ]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");

        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                tx.send(bytes[0]).is_ok()
            })
            .expect("start_rx");

        // The fault is dropped (no delivery); the two fills after it
        // still arrive, proving the stream tolerated the error.
        for expected in [0xAB, 0xCD] {
            let first = rx
                .recv_timeout(core::time::Duration::from_secs(5))
                .expect("delivery after a tolerated transient error");
            assert_eq!(first, expected);
        }
        assert!(
            device.is_streaming(),
            "a transient transfer error must not stop the stream"
        );
        device.stop_rx().expect("stop");
        assert!(!device.is_streaming());
    }

    #[test]
    fn slow_consumer_drops_without_stopping_the_stream() {
        // The whole point of the transfer pool: a consumer that can't
        // keep up must cause DROPS, never a blocked reader or a stopped
        // stream. Drive a burst of full buffers through the mock stream
        // against a deliberately slow consumer and prove the stream
        // keeps delivering and stays alive under the backpressure.
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;

        let transport = Arc::new(MockTransport::default());
        // Far more full buffers than the SampleQueue pool can hold at
        // once, so try_acquire_free must return None (→ drop) for many.
        let mut fills = vec![BulkRead::Fill(0x5A); 40];
        fills.push(BulkRead::WaitForStop);
        transport.script_bulk(fills);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");

        let (tx, rx) = mpsc::channel();
        device
            .start_rx(move |transfer| {
                // Hold each buffer long enough that the producer outruns
                // the consumer and the queue backs up.
                std::thread::sleep(core::time::Duration::from_millis(5));
                let Samples::Raw(bytes) = transfer.samples else {
                    unreachable!("RAW stream");
                };
                tx.send(bytes.len()).is_ok()
            })
            .expect("start_rx");

        // Deliveries must keep arriving (a stopped stream would drop the
        // sender and end recv); receive several under backpressure.
        for _ in 0..3 {
            let len = rx
                .recv_timeout(core::time::Duration::from_secs(5))
                .expect("delivery under backpressure");
            assert_eq!(len, BUFFER_SIZE);
        }
        assert!(
            device.is_streaming(),
            "backpressure must drop buffers, never stop the stream"
        );
        device.stop_rx().expect("stop");
        assert!(!device.is_streaming());
    }

    #[test]
    fn short_bulk_read_delivers_nothing_but_keeps_streaming() {
        use crate::commands::SampleType;
        use crate::transport::mock::{BulkRead, MockTransport};
        use std::sync::mpsc;

        let transport = Arc::new(MockTransport::default());
        transport.script_bulk(vec![BulkRead::Short(100), BulkRead::WaitForStop]);
        let mut device = transport.open_device();
        device.set_sample_type(SampleType::Raw).expect("set type");

        let (tx, rx) = mpsc::channel::<()>();
        device
            .start_rx(move |_| tx.send(()).is_ok())
            .expect("start_rx");

        // A short transfer (actual_length != length) delivers nothing,
        // but is now treated as transient — the stream stays alive
        // instead of stopping.
        assert!(
            rx.recv_timeout(core::time::Duration::from_millis(500))
                .is_err(),
            "no callback for a short transfer"
        );
        assert!(
            device.is_streaming(),
            "a short transfer must not stop the stream"
        );
        device.stop_rx().expect("stop");
        assert!(!device.is_streaming());
    }
}

#[cfg(test)]
mod adapters;

#[cfg(test)]
mod loss;

#[cfg(test)]
mod release;

#[cfg(test)]
mod scheduling;

#[cfg(test)]
mod startup;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod teardown;
