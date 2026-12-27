//! Hardware-free scripted USB transport and independent C wire expectations.

mod bulk;
mod control;
pub(crate) mod wire;

pub(crate) use bulk::{BulkCall, BulkRead};
pub(crate) use control::{ControlCall, WriteCompletion};
use control::{ReadReply, WriteReply};

use super::{ReaderStartup, UsbTransport};
use crate::error::{Error, Result};
use crate::stream::StreamShared;
use nusb::transfer::{ControlIn, ControlOut};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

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
    latencies: Mutex<VecDeque<Duration>>,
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

impl UsbTransport for MockTransport {
    fn write_control(&self, request: ControlOut<'_>, timeout: Duration) -> Result<usize> {
        self.record_write(request, timeout)
    }

    fn read_control(&self, request: ControlIn, timeout: Duration) -> Result<Vec<u8>> {
        self.record_read(request, timeout)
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
        self.run_script(endpoint, shared, buffer_size, startup)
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
