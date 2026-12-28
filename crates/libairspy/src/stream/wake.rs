//! Let a stop end the reader's wait for a USB completion (#246).
//!
//! nusb's blocking wait returns for a completion or at its timeout, and
//! not when the stream stops. An Airspy R2 fails its pending transfers
//! about 1 ms after receiver OFF, which ended that wait in practice. A
//! radio that leaves them pending kept a stop waiting for up to one
//! [`EVENT_TIMEOUT`](super::EVENT_TIMEOUT).
//!
//! The reader therefore polls the endpoint with a waker of its own and
//! parks between polls. nusb wakes it for a completion and the driver
//! for a stop. C reaches the same end by cancelling its transfers from
//! the stopping thread (`kill_io_threads`). Here the reader owns the
//! endpoint, so the stop wakes it to cancel them itself.
//!
//! C cancels after receiver OFF, and so does the reader. A stop reason on
//! record ends its loop, as `stop_requested` ends the loop of C's
//! transfer thread. It then keeps its transfers in flight until the
//! owner has finished OFF and clears the live flag.

use core::marker::PhantomData;
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Wake;
use std::thread::Thread;
use std::time::Instant;

use super::StreamShared;

/// Unparks the reader's thread.
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// The waker of a stream's reader, once its thread has registered.
///
/// A lock orders registration against a stop. Either the stop finds the
/// waker, or the reader registered after the stop cleared the live flag
/// and sees that before it parks.
#[derive(Default)]
pub(super) struct ReaderWaker {
    registered: Mutex<Option<Waker>>,
    /// Lets a test see who has asked for a wake so far, without waiting
    /// for the reader to act on it.
    #[cfg(test)]
    requests: std::sync::atomic::AtomicUsize,
    /// Tells a test that the reader has left its loop and holds its
    /// transfers in flight for the release.
    #[cfg(test)]
    holding: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
}

impl ReaderWaker {
    fn register(&self) -> Waker {
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        *self.lock() = Some(waker.clone());
        waker
    }

    /// End the reader's wait. If it is not waiting, its next park returns
    /// at once, so a wake is never lost.
    pub(super) fn wake(&self) {
        #[cfg(test)]
        self.requests.fetch_add(1, Ordering::SeqCst);
        if let Some(waker) = self.lock().as_ref() {
            waker.wake_by_ref();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Waker>> {
        self.registered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The reader's wait for a completion, which a stop also ends.
pub(crate) struct ReaderWait<'a> {
    shared: &'a StreamShared,
    waker: Waker,
    /// The waker unparks the thread that registered. Keep the wait there.
    thread: PhantomData<*const ()>,
}

impl StreamShared {
    /// Make the calling thread the reader that a stop wakes.
    pub(crate) fn reader_wait(&self) -> ReaderWait<'_> {
        ReaderWait {
            shared: self,
            waker: self.reader_waker.register(),
            thread: PhantomData,
        }
    }
}

#[cfg(test)]
impl StreamShared {
    /// Report each time the reader parks to hold its transfers.
    pub(crate) fn observe_reader_hold(&self) -> std::sync::mpsc::Receiver<()> {
        let (holding, held) = std::sync::mpsc::channel();
        let observer = &self.reader_waker.holding;
        observer.set(holding).expect("one observer");
        held
    }
}

impl ReaderWait<'_> {
    /// Park until `poll` yields a completion, the stream stops or `timeout`
    /// passes. `poll` must have its context's waker woken when it can
    /// yield, as [`nusb::Endpoint::poll_next_complete`] does.
    ///
    /// This is nusb's own `wait_next_complete` loop with the stop added.
    pub(crate) fn until<T>(
        &self,
        timeout: Duration,
        mut poll: impl FnMut(&mut Context<'_>) -> Poll<T>,
    ) -> Option<T> {
        let mut cx = Context::from_waker(&self.waker);
        let start = Instant::now();
        loop {
            if let Poll::Ready(completed) = poll(&mut cx) {
                return Some(completed);
            }
            // Look after the poll and before every park. A stop clears the
            // live flag before it unparks this thread, and an unpark that
            // comes first makes the park return at once.
            if !self.shared.running() {
                return None;
            }
            std::thread::park_timeout(timeout.checked_sub(start.elapsed())?);
        }
    }

    /// Park until the stream is released: its live flag is clear.
    ///
    /// A recorded stop reason ends the reader's loop, as `stop_requested`
    /// ends the loop of C's transfer thread. C's transfers then stay in
    /// flight until `kill_io_threads` cancels them, after receiver OFF.
    /// The reader cancels its own, so it waits here for the owner to
    /// finish OFF. A consumer that ended the stream and a reader that
    /// failed clear the flag at once.
    ///
    /// An R2 fails its transfers when it acts on OFF, before the owner's
    /// OFF call has returned. Waiting for the owner then costs a thread
    /// hand-off, about 0.3 ms for each stop.
    pub(crate) fn until_released(&self) {
        while self.shared.streaming.load(Ordering::SeqCst) {
            #[cfg(test)]
            if let Some(holding) = self.shared.reader_waker.holding.get() {
                let _ = holding.send(());
            }
            std::thread::park();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use super::*;
    use crate::control::tests::mock_device;
    use crate::stream::test_support::{WAIT, bounded, wait_for_reader_exit};
    use crate::stream::{EVENT_TIMEOUT, RxStopReason, SampleQueue, TRANSFER_COUNT};
    use crate::transport::mock::{BulkRead, MockTransport, wire};

    /// No completion and no time limit: only a stop's wake ends this wait.
    fn wait_for_stop(reader: &ReaderWait<'_>) -> Option<()> {
        reader.until(Duration::MAX, |_| Poll::Pending)
    }

    /// Long enough to see that a wait went on past a wake, and short
    /// enough to sit out in a test.
    const SHORT_WAIT: Duration = Duration::from_millis(20);

    fn live_stream() -> Arc<StreamShared> {
        let shared = StreamShared::new(SampleQueue::for_streaming(false));
        shared.streaming.store(true, Ordering::SeqCst);
        Arc::new(shared)
    }

    #[test]
    fn a_completion_that_is_ready_returns_without_parking() {
        let shared = live_stream();
        let reader = shared.reader_wait();
        assert_eq!(reader.until(Duration::MAX, |_| Poll::Ready(7)), Some(7));
    }

    #[test]
    fn a_completion_wakes_the_wait() {
        bounded(|| {
            let shared = live_stream();
            let reader = shared.reader_wait();
            let done = Arc::new(AtomicBool::new(false));
            let (subscribe, subscribed) = mpsc::channel::<Waker>();
            let endpoint = std::thread::spawn({
                let done = Arc::clone(&done);
                move || {
                    let waker = subscribed.recv_timeout(WAIT).expect("subscription");
                    done.store(true, Ordering::SeqCst);
                    waker.wake();
                }
            });
            let completed = reader.until(Duration::MAX, |cx| {
                if done.load(Ordering::SeqCst) {
                    return Poll::Ready(7);
                }
                let _ = subscribe.send(cx.waker().clone());
                Poll::Pending
            });
            assert_eq!(completed, Some(7));
            endpoint.join().expect("endpoint");
        });
    }

    #[test]
    fn a_stop_ends_the_wait_without_a_completion() {
        bounded(|| {
            let shared = live_stream();
            let (polled, waiting) = mpsc::channel();
            let owner = std::thread::spawn({
                let shared = Arc::clone(&shared);
                move || {
                    waiting.recv_timeout(WAIT).expect("reader polled");
                    shared.shutdown();
                }
            });
            let reader = shared.reader_wait();
            let completed = reader.until(Duration::MAX, |_| {
                let _ = polled.send(());
                Poll::<()>::Pending
            });
            assert_eq!(completed, None);
            owner.join().expect("owner");
        });
    }

    #[test]
    fn a_stop_before_the_reader_registers_is_seen_without_parking() {
        bounded(|| {
            let shared = live_stream();
            shared.shutdown();
            assert_eq!(wait_for_stop(&shared.reader_wait()), None);
        });
    }

    #[test]
    fn a_wake_while_the_stream_runs_waits_on_until_the_timeout() {
        let shared = live_stream();
        let reader = shared.reader_wait();
        // The first park returns at once for this wake.
        shared.reader_waker.wake();
        let mut polls = 0;
        let started = Instant::now();
        let completed = reader.until(SHORT_WAIT, |_| {
            polls += 1;
            Poll::<()>::Pending
        });
        assert_eq!(completed, None);
        assert!(started.elapsed() >= SHORT_WAIT);
        assert!(polls >= 2, "polled {polls} times");
    }

    /// Wakes requested for this stream's reader so far.
    fn wake_requests(shared: &StreamShared) -> usize {
        shared.reader_waker.requests.load(Ordering::SeqCst)
    }

    /// Reports that the consumer thread has finished with the callback.
    struct ConsumerGone(mpsc::Sender<()>);

    impl Drop for ConsumerGone {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    /// A stream whose first block is held in its callback while the
    /// reader waits on transfers that stay pending.
    struct Parked {
        release: mpsc::Sender<()>,
        consumer_gone: mpsc::Receiver<()>,
    }

    impl Parked {
        /// Let the callback return.
        fn resume(&self) {
            self.release.send(()).expect("callback waiting");
        }
    }

    /// The callback returns `keep_going` once the test lets it.
    fn park_stream(usb: &MockTransport, device: &mut crate::Device, keep_going: bool) -> Parked {
        let reads = vec![BulkRead::Fill(1), BulkRead::WaitForStop];
        park_stream_on(usb, device, keep_going, reads)
    }

    /// As [`park_stream`], with the reader waiting on the second of `reads`.
    fn park_stream_on(
        usb: &MockTransport,
        device: &mut crate::Device,
        keep_going: bool,
        reads: Vec<BulkRead>,
    ) -> Parked {
        usb.script_bulk(reads);
        let (entered, first_block) = mpsc::channel();
        let (release, resume) = mpsc::channel::<()>();
        let (gone, consumer_gone) = mpsc::channel();
        let gone = ConsumerGone(gone);
        device
            .start_rx(move |_| {
                let _dropped_with_the_callback = &gone;
                entered.send(()).expect("test waiting");
                resume
                    .recv_timeout(WAIT)
                    .expect("test resumes the callback");
                keep_going
            })
            .expect("start");
        first_block.recv_timeout(WAIT).expect("first block");
        let deadline = Instant::now() + WAIT;
        while usb.bulk_calls.lock().expect("mock lock").len() < 2 {
            assert!(Instant::now() < deadline, "reader never waited");
            std::thread::yield_now();
        }
        assert_eq!(
            usb.bulk_calls.lock().expect("mock lock")[1].timeout,
            EVENT_TIMEOUT
        );
        Parked {
            release,
            consumer_gone,
        }
    }

    /// Receiver OFF requests since RX was last switched on.
    fn receiver_off_requests(usb: &MockTransport) -> usize {
        let calls = usb.take_recorded();
        let mode =
            |call: &&crate::transport::mock::ControlCall| call.request == wire::RECEIVER_MODE;
        calls
            .iter()
            .filter(mode)
            .rev()
            .take_while(|call| call.value == wire::RECEIVER_MODE_OFF)
            .count()
    }

    /// The transfers of this stream never complete and its wait has no
    /// time limit, so the stop returns only if it wakes the reader.
    #[test]
    fn stop_ends_a_wait_that_no_transfer_completes() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            park_stream(&usb, &mut device, true).resume();
            device.stop_rx().expect("stop");
            let end = device.rx_termination().expect("report");
            assert_eq!(end.reason, RxStopReason::Requested);
            assert!(!end.drain_timed_out);
            assert_eq!(receiver_off_requests(&usb), 1);
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT);
        });
    }

    /// A stop from the owner wakes the reader only once receiver OFF is
    /// sent, as C cancels its transfers after OFF. The stop reason is on
    /// record before OFF, so a radio that fails its transfers at OFF does
    /// not have them counted as retries.
    #[test]
    fn stop_records_its_reason_and_sends_off_before_it_wakes_the_reader() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            park_stream(&usb, &mut device, true).resume();
            let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
            let (off, resume) = usb.pause_next_control();
            std::thread::scope(|scope| {
                let stop = scope.spawn(|| device.stop_rx());
                off.recv_timeout(WAIT).expect("receiver OFF in flight");
                assert!(shared.status.stopped());
                assert_eq!(wake_requests(&shared), 0);
                resume.send(()).expect("finish OFF");
                stop.join().expect("owner").expect("stop");
            });
            assert!(wake_requests(&shared) > 0);
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT);
            let end = device.rx_termination().expect("report");
            assert_eq!(end.reason, RxStopReason::Requested);
        });
    }

    /// A consumer that sees the owner's stop while receiver OFF is still
    /// in flight must not wake the reader. C never cancels before OFF.
    #[test]
    fn a_consumer_that_sees_the_owners_stop_leaves_the_wake_to_the_owner() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            let parked = park_stream(&usb, &mut device, true);
            let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
            let (off, resume) = usb.pause_next_control();
            std::thread::scope(|scope| {
                let stop = scope.spawn(|| device.stop_rx());
                off.recv_timeout(WAIT).expect("receiver OFF in flight");
                parked.resume();
                parked
                    .consumer_gone
                    .recv_timeout(WAIT)
                    .expect("consumer exit");
                assert_eq!(wake_requests(&shared), 0);
                resume.send(()).expect("finish OFF");
                stop.join().expect("owner").expect("stop");
            });
            assert!(wake_requests(&shared) > 0);
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT);
        });
    }

    /// How many transfers the reader has cancelled by the time it holds
    /// the rest for the owner, or by the time it has cancelled any.
    fn cancelled_before_the_hold(usb: &MockTransport, holding: &mpsc::Receiver<()>) -> usize {
        let deadline = Instant::now() + WAIT;
        loop {
            let cancelled = usb.cancelled.load(Ordering::SeqCst);
            if cancelled > 0 || holding.try_recv().is_ok() {
                return cancelled;
            }
            assert!(
                Instant::now() < deadline,
                "reader neither held nor cancelled"
            );
            std::thread::yield_now();
        }
    }

    /// Stop from the owner with receiver OFF held in flight, and `stir` the
    /// reader out of its wait. Returns how many transfers it cancelled
    /// before OFF was done.
    fn cancelled_during_off(
        usb: &MockTransport,
        device: &mut crate::Device,
        stir: impl FnOnce(&StreamShared),
    ) -> usize {
        let shared = Arc::clone(&device.stream_workers().expect("workers").shared);
        let held = shared.observe_reader_hold();
        let (off, resume) = usb.pause_next_control();
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| device.stop_rx());
            off.recv_timeout(WAIT).expect("receiver OFF in flight");
            stir(&shared);
            let early = cancelled_before_the_hold(usb, &held);
            resume.send(()).expect("finish OFF");
            stop.join().expect("owner").expect("stop");
            early
        })
    }

    /// The stop reason is on record before receiver OFF, and a reader
    /// whose thread is unparked for any reason then leaves its wait. It
    /// must keep its transfers in flight until OFF is done, as C cancels
    /// after OFF. The consumer has already gone here, and that must not
    /// release the reader either.
    #[test]
    fn a_reader_that_sees_the_stop_before_off_holds_its_transfers() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            let parked = park_stream(&usb, &mut device, true);
            let early = cancelled_during_off(&usb, &mut device, |shared| {
                parked.resume();
                parked
                    .consumer_gone
                    .recv_timeout(WAIT)
                    .expect("consumer exit");
                shared.reader_waker.wake();
            });
            assert_eq!(early, 0, "cancelled with receiver OFF in flight");
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT);
        });
    }

    /// A transfer that completes while receiver OFF is in flight takes the
    /// reader out of its loop. It cancels the others only after OFF.
    #[test]
    fn a_transfer_that_completes_during_off_does_not_cancel_the_rest_early() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            let (gate, gated) = mpsc::channel();
            let reads = vec![BulkRead::Fill(1), BulkRead::GatedFill(2, gate)];
            park_stream_on(&usb, &mut device, true, reads).resume();
            let early = cancelled_during_off(&usb, &mut device, |_| {
                let complete = gated.recv_timeout(WAIT).expect("transfer in flight");
                complete.send(()).expect("reader waiting");
            });
            assert_eq!(early, 0, "cancelled with receiver OFF in flight");
            assert_eq!(usb.cancelled.load(Ordering::SeqCst), TRANSFER_COUNT - 1);
        });
    }

    /// A callback that stops the stream leaves OFF to the reader, which
    /// must not wait for a completion first.
    #[test]
    fn a_callback_stop_ends_a_wait_that_no_transfer_completes() {
        bounded(|| {
            let (usb, mut device) = mock_device();
            park_stream(&usb, &mut device, false).resume();
            wait_for_reader_exit(&device);
            assert_eq!(receiver_off_requests(&usb), 1);
            device.stop_rx().expect("join");
            let end = device.rx_termination().expect("report");
            assert_eq!(end.reason, RxStopReason::Callback);
        });
    }
}
