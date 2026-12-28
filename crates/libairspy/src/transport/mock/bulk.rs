//! Simulate bulk submissions, completions, cancellation and draining.

use super::{MockTransport, Pause};
use crate::error::{Error, Result};
use crate::stream::{ReaderStartup, ReaderWait, StreamShared, TRANSFER_COUNT};
use crate::transport::{BulkEndpoint, run_bulk_pool};
use nusb::transfer::{Buffer, Completion, TransferError};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::task::Poll;
use std::time::Duration;

/// One recorded (simulated) bulk transfer's parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BulkCall {
    pub(crate) endpoint: u8,
    /// Position in the original submission batch, retained across retries.
    pub(crate) slot: usize,
    pub(crate) buf_len: usize,
    pub(crate) timeout: Duration,
}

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
    /// Hold the pending transfer until RX stops. No completion arrives
    /// and the wait has no time limit, so only the driver's wake ends it.
    WaitForStop,
    /// Simulate unwinding inside the endpoint wait.
    Unwind,
}

impl MockTransport {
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

    /// Hold the first nonblocking poll after all buffers were queued.
    pub(crate) fn pause_startup(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        Pause::arm(&self.startup_pause)
    }

    /// Hold the first cancelled completion while the reader still owns the endpoint.
    pub(crate) fn pause_drain(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        Pause::arm(&self.drain_pause)
    }

    pub(super) fn run_script(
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
        self.complete(timeout, None)
    }

    fn wait_running(
        &mut self,
        reader: &ReaderWait<'_>,
        timeout: Duration,
    ) -> Option<Self::Completed> {
        self.complete(timeout, Some(reader))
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

impl ScriptedEndpoint<'_> {
    /// Deliver the next scripted outcome. `reader` is set for the wait of
    /// a running stream, which a stop can end.
    fn complete(
        &mut self,
        timeout: Duration,
        reader: Option<&ReaderWait<'_>>,
    ) -> Option<Rc<Completion>> {
        match self.next_outcome(timeout)? {
            // These two leave the transfer in flight.
            BulkRead::Timeout => None,
            BulkRead::WaitForStop => {
                reader.and_then(|wait| wait.until(Duration::MAX, |_| Poll::Pending))
            }
            outcome => Some(self.finish_oldest(outcome)),
        }
    }

    /// Complete the oldest transfer with this outcome.
    fn finish_oldest(&mut self, outcome: BulkRead) -> Rc<Completion> {
        let (slot, mut completion) = self.buffers.pop_front().expect("pending transfer");
        let data = Rc::get_mut(&mut completion).expect("endpoint owns the transfer");
        let buffer = &mut data.buffer;
        buffer.clear();
        data.status = match outcome {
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
            BulkRead::Timeout | BulkRead::WaitForStop => {
                unreachable!("the transfer stays in flight")
            }
        };
        data.actual_len = buffer.len();
        self.record_completion(slot, &completion);
        completion
    }
}

fn wait_for_release(ready: &mpsc::Sender<mpsc::Sender<()>>) {
    let (release, resume) = mpsc::channel();
    ready.send(release).expect("test waiting for reader");
    resume
        .recv_timeout(Duration::from_secs(5))
        .expect("release reader");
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
