use super::{RAW_BUFFER_COUNT, SampleQueue};
use crate::Device;
use std::sync::mpsc;
use std::time::Duration;

// Independent of the driver geometry. In airspy.c, airspy_open_init
// and airspy_set_packing select the transfer sizes. consumer_threadproc
// converts bytes to ADC samples and halves that count for I/Q pairs.
pub(super) const UNPACKED_ADC_SAMPLES: u64 = 262_144 / 2;
pub(super) const PACKED_ADC_SAMPLES: u64 = (6_144 * 24 / 2) * 4 / 3;
pub(super) const UNPACKED_IQ_PAIRS: u64 = UNPACKED_ADC_SAMPLES / 2;
pub(super) const PACKED_IQ_PAIRS: u64 = PACKED_ADC_SAMPLES / 2;

impl SampleQueue {
    /// Used before the first transfer, while the queue is still empty.
    pub(crate) fn wait_for_idle_consumer(&self) {
        let state = self.state.lock().expect("queue");
        let (state, _) = self
            .cv
            .wait_timeout_while(state, WAIT, |s| !s.consumer_waited && !s.shutdown)
            .expect("queue");
        assert!(
            state.consumer_waited && !state.shutdown,
            "consumer never blocked"
        );
    }

    /// Wait until every queued block has crossed the adapter's send.
    /// Only valid with the normal streaming pool and a paused producer.
    pub(crate) fn wait_for_delivery(&self) {
        let state = self.state.lock().expect("queue");
        let (state, _) = self
            .cv
            .wait_timeout_while(state, WAIT, |s| {
                !s.shutdown && s.free.len() != RAW_BUFFER_COUNT + 1
            })
            .expect("queue");
        assert_eq!(state.free.len(), RAW_BUFFER_COUNT + 1);
    }
}

pub(super) const WAIT: Duration = Duration::from_secs(5);

/// Poll again only after a wake. A spin loop would hide lost notifications.
#[cfg(any(feature = "smol", feature = "tokio"))]
pub(super) fn run<F: Future + Send>(task: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct Notify(mpsc::SyncSender<()>);
    impl Wake for Notify {
        fn wake(self: Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }

    let (tx, wake) = mpsc::sync_channel(1);
    let waker = Waker::from(Arc::new(Notify(tx)));
    let mut task = std::pin::pin!(task);
    loop {
        if let Poll::Ready(output) = task.as_mut().poll(&mut Context::from_waker(&waker)) {
            return output;
        }
        wake.recv_timeout(WAIT).expect("future woke executor");
    }
}

/// Drive the public stream with a fresh waker on each request.
#[cfg(any(feature = "smol", feature = "tokio"))]
pub(super) fn stream_blocks<S: futures_core::Stream + Unpin + Send>(
    mut stream: S,
) -> impl Iterator<Item = S::Item> {
    std::iter::from_fn(move || {
        run(std::future::poll_fn(|cx| {
            std::pin::Pin::new(&mut stream).poll_next(cx)
        }))
    })
}

pub(super) fn bounded(test: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        test();
        done.send(()).expect("test owner");
    });
    assert_ne!(
        finished.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Timeout),
        "RX test blocked"
    );
    thread.join().expect("RX test");
}

// Wait for automatic OFF to finish, even when the streaming flag
// has already cleared. Leave the worker handles with the device.
pub(super) fn wait_for_reader_exit(device: &Device) {
    let reader = device
        .stream_workers()
        .expect("workers")
        .reader
        .as_ref()
        .expect("reader");
    let deadline = std::time::Instant::now() + WAIT;
    while !reader.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reader.is_finished());
    assert!(!device.is_streaming());
}
