use super::{RAW_BUFFER_COUNT, SampleQueue};
use crate::Device;
use std::sync::mpsc;
use std::time::Duration;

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
