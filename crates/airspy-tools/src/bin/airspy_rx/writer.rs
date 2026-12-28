//! The CLI owns one output worker. Never put a blocking device or file
//! operation on the driver callback or the thread responsible for bias OFF.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use airspy_tools::wav::wav_header_placeholder;

use super::{Destination, WavParams, rewrite_wav_header};

/// Allow a full reporting interval for one block, and for the final
/// flush and close of a pipe, FIFO, terminal or character device, named
/// or on stdout. Even a final, buffered write to a connected pipe can
/// stall. `airspy_rx.c` has no limit, so a reader that stops draining
/// holds it for good. A regular file or a block device is closed under
/// [`wait_for_file`] instead.
pub(super) const OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);

/// How often a regular file or a block device that is slow to close
/// checks for a stop request.
const STOP_POLL: Duration = Duration::from_millis(100);

/// The producer waits for each reply before sending the next block.
/// A single slot lets either side send without waiting for the other.
const HANDOFF_CAPACITY: usize = 1;

/// A file start is the one request sent without waiting for its reply.
/// RX can end, and the finish request follow, before the worker takes it.
const REQUEST_CAPACITY: usize = HANDOFF_CAPACITY + 1;

pub(super) struct Writer {
    blocks: SyncSender<Request>,
    written: Receiver<io::Result<Vec<u8>>>,
    closed: Receiver<Completion>,
    pub(super) buffer: Vec<u8>,
    start: Start,
    /// Closing waits on a filesystem or a block device, and on no
    /// reader.
    storage: bool,
}

/// Only a regular file has work left once samples flow.
enum Start {
    Deferred,
    Requested,
    Done,
}

enum Request {
    Begin,
    Block(Vec<u8>),
    Finish(WavParams, u32),
}

struct Worker {
    destination: Destination,
    pending: Receiver<Request>,
    reply: SyncSender<io::Result<Vec<u8>>>,
    complete: SyncSender<Completion>,
}

impl Worker {
    fn spawn(self) -> io::Result<()> {
        // Joining could block on an OS write. Completion goes through
        // the bounded reply channels, including during shutdown.
        std::thread::Builder::new()
            .name("airspy-output".into())
            .spawn(move || self.run())
            .map(drop)
    }

    fn run(mut self) {
        if let Err(err) = write_placeholder(&mut self.destination) {
            let _ = self.reply.send(Err(err));
            return;
        }
        if self.reply.send(Ok(Vec::new())).is_err() {
            return;
        }
        self.serve();
    }

    fn serve(mut self) {
        for request in self.pending {
            match request {
                Request::Begin => {
                    let result = self.destination.begin().map(|()| Vec::new());
                    if self.reply.send(result).is_err() {
                        return;
                    }
                }
                Request::Block(block) => {
                    let result = self.destination.writer().write_all(&block).map(|()| block);
                    if self.reply.send(result).is_err() {
                        return;
                    }
                }
                Request::Finish(params, rate) => {
                    let result = finish(self.destination, params, rate);
                    let _ = self.complete.send(result);
                    return;
                }
            }
        }
    }
}

/// What failed while the output was finished, step by step.
pub(super) struct Completion {
    pub(super) flush: Option<io::Error>,
    pub(super) header: Option<io::Error>,
    pub(super) sync: Option<io::Error>,
}

/// Wait up to `limit` for the worker's reply. `None` means that the
/// worker needs longer.
fn poll<T>(reply: &Receiver<T>, limit: Duration) -> io::Result<Option<T>> {
    match reply.recv_timeout(limit) {
        Ok(reply) => Ok(Some(reply)),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("output worker stopped")),
    }
}

fn wait<T>(reply: &Receiver<T>) -> io::Result<T> {
    poll(reply, OUTPUT_TIMEOUT)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "output stalled for one second, recording may be incomplete",
        )
    })
}

/// Wait for a regular file to be synced and closed, for as long as its
/// filesystem needs.
///
/// Nothing drains a regular file, so a slow close is no stalled reader.
/// It can outlast [`OUTPUT_TIMEOUT`] with every sample written. The
/// sync in [`finish`] waits until the recording is on storage. btrfs
/// flushes a file on close after it was truncated, and a network
/// filesystem sends its cached data then. A close also queues behind the
/// truncation of a large recording.
///
/// A block device is waited for in the same way. Writes to it go to
/// the page cache, and the sync in [`finish`] waits until the device
/// has them. Without it Linux writes that cache out when the last
/// handle on the device closes (`blkdev_put_whole` in `block/bdev.c`),
/// which a slow device does not finish within [`OUTPUT_TIMEOUT`].
///
/// A regular file on stdout is closed here as a duplicate of fd 1. Linux
/// asks the filesystem to flush on every `close` of a descriptor
/// (`filp_close` in `fs/open.c`), and NFS, SMB and FUSE send their
/// cached data then, although fd 1 stays open.
///
/// Once the wait has lasted as long as a stream may take, `announce`
/// tells the user. Only then is `stop` cleared. Whatever set it until
/// then was about the capture, or came before anybody could have read
/// the notice. From then on `stop` is read every [`STOP_POLL`], and a
/// new stop request ends the wait. A mount that never answers must not
/// leave the tool unstoppable.
///
/// `fclose` in `airspy_rx.c` has no limit either. There a second Ctrl-C
/// changes nothing, because its handler only sets `do_exit` again.
fn wait_for_file<T>(
    reply: &Receiver<T>,
    announce: impl FnOnce(),
    stop: &AtomicBool,
) -> io::Result<T> {
    if let Some(reply) = poll(reply, OUTPUT_TIMEOUT)? {
        return Ok(reply);
    }
    announce();
    stop.store(false, Ordering::SeqCst);
    while !stop.load(Ordering::SeqCst) {
        if let Some(reply) = poll(reply, STOP_POLL)? {
            return Ok(reply);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "stopped waiting for the file to close, recording may be incomplete",
    ))
}

impl Writer {
    pub(super) fn start(destination: Destination) -> io::Result<Self> {
        Self::start_with(destination, Worker::spawn)
    }

    fn start_with(
        destination: Destination,
        spawn: impl FnOnce(Worker) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (blocks, pending) = mpsc::sync_channel(REQUEST_CAPACITY);
        let (reply, written) = mpsc::sync_channel(HANDOFF_CAPACITY);
        let (complete, closed) = mpsc::sync_channel(HANDOFF_CAPACITY);
        let start = if matches!(destination, Destination::File(_)) {
            Start::Deferred
        } else {
            Start::Done
        };
        let storage = matches!(
            destination,
            Destination::Storage(_) | Destination::File(_) | Destination::Wav(_)
        );
        spawn(Worker {
            destination,
            pending,
            reply,
            complete,
        })?;
        let buffer = wait(&written)??;
        Ok(Self {
            blocks,
            written,
            closed,
            buffer,
            start,
            storage,
        })
    }

    /// Whether the destination can take samples.
    pub(super) fn begun(&self) -> bool {
        matches!(self.start, Start::Done)
    }

    /// Ask the worker to truncate or create a regular file, then pick up
    /// its reply on a later call. Never wait. Replacing a recording of
    /// several gigabytes takes longer than the driver can buffer. There
    /// is no deadline either: nothing is recorded, or lost, until then.
    pub(super) fn poll_begin(&mut self) -> io::Result<()> {
        match self.start {
            Start::Done => {}
            Start::Deferred => {
                self.send(Request::Begin)?;
                self.start = Start::Requested;
            }
            Start::Requested => match self.written.try_recv() {
                Ok(reply) => {
                    reply?;
                    self.start = Start::Done;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::other("output worker stopped"));
                }
            },
        }
        Ok(())
    }

    fn send(&self, request: Request) -> io::Result<()> {
        self.blocks
            .try_send(request)
            .map_err(|_| io::Error::other("output worker unavailable"))
    }

    /// The callback gives up the only sample buffer until the write
    /// completes. No second block can queue behind a stalled write.
    pub(super) fn write_block(mut self) -> io::Result<(Self, io::Result<()>)> {
        let block = std::mem::take(&mut self.buffer);
        self.send(Request::Block(block))?;
        // An ordinary I/O error still allows finalizing a partial WAV.
        // On timeout, disconnect instead of waiting again or joining.
        let result = wait(&self.written)?.map(|buffer| self.buffer = buffer);
        Ok((self, result))
    }

    /// Flush and close the destination, as [`finish`] describes. A
    /// regular file or a block device is waited for as [`wait_for_file`]
    /// describes. Without `stop` nobody can end that wait, so it gets
    /// the limit of a stream.
    pub(super) fn finish(
        self,
        params: WavParams,
        rate: u32,
        stop: Option<&AtomicBool>,
        announce: impl FnOnce(),
    ) -> io::Result<Completion> {
        self.send(Request::Finish(params, rate))?;
        let completion = match stop {
            Some(stop) if self.storage => wait_for_file(&self.closed, announce, stop)?,
            _ => wait(&self.closed)?,
        };
        // RX can end before the callback picks up a failed file start.
        // The worker replied to the start before it took this request.
        if matches!(self.start, Start::Requested)
            && let Ok(reply) = self.written.try_recv()
        {
            reply?;
        }
        Ok(completion)
    }
}

fn write_placeholder(destination: &mut Destination) -> io::Result<()> {
    if let Destination::Wav(buffer) = destination {
        // Do not leave any placeholder bytes for BufWriter to retry on drop.
        let file = buffer.get_mut();
        file.write_all(&wav_header_placeholder())?;
        file.flush()?;
    }
    Ok(())
}

/// Flush what is buffered, finish a WAV header, and close.
///
/// A regular file or a block device is synced before it is dropped.
/// Dropping a `File` closes it and discards the result, and a
/// filesystem may say only then that it could not store an earlier
/// write. NFS sends its cached data when a file is closed, and a quota
/// can run out there. The standard library names `sync_all` for an
/// error that must be seen. `File` has no close that returns one, and
/// closing its descriptor by hand is `unsafe`.
///
/// The cost: a sync returns once the recording is on storage, where a
/// close leaves that to the kernel. The tool waits for it as it waits
/// for the close, under [`wait_for_file`]. An error that a filesystem
/// keeps for the close itself, with nothing left to write, is still
/// not seen.
///
/// The directory that holds a new recording is not synced, so this
/// reports errors and promises nothing about a power loss. That sync
/// needs a handle that may list the directory, which a capture does
/// not otherwise need, and the recording may have been moved since.
///
/// `airspy_rx.c` ignores the result of `fclose` and reports success.
fn finish(mut destination: Destination, params: WavParams, rate: u32) -> Completion {
    let flush = destination.writer().flush().err();
    let mut header = None;
    let sync = match destination {
        // Not synced. `fsync` has nothing to do for a pipe, a FIFO or a
        // terminal and answers `EINVAL`, and a character device keeps
        // the second that a stream has to close.
        Destination::Stream(stream) => {
            drop(stream);
            None
        }
        Destination::Storage(mut file) => file.sync().err(),
        Destination::File(mut file) => file.sync().err(),
        Destination::Wav(buffer) => {
            // Never retry pending sample bytes over the header on drop.
            // Only describe complete frames on disk.
            let (mut file, _) = buffer.into_parts();
            header = rewrite_wav_header(&mut *file, params, rate).err();
            file.sync().err()
        }
    };
    Completion {
        flush,
        header,
        sync,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{Completion, Destination, Request, WavParams, Worker, Writer, io, wait};
    use crate::{DeferredFile, Durable, SampleType};

    const WATCHDOG: Duration = Duration::from_secs(5);

    /// A regular file that only notes what the worker did to it.
    struct Journal(Arc<Mutex<Vec<&'static str>>>);

    impl Journal {
        fn note(&self, event: &'static str) {
            self.0.lock().expect("journal").push(event);
        }
    }

    impl Write for Journal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.note("write");
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.note("flush");
            Ok(())
        }
    }

    impl DeferredFile for Journal {
        fn begin(&mut self) -> io::Result<()> {
            self.note("begin");
            Ok(())
        }
    }

    impl Durable for Journal {
        fn sync(&mut self) -> io::Result<()> {
            self.note("sync");
            Ok(())
        }
    }

    impl Drop for Journal {
        fn drop(&mut self) {
            self.note("close");
        }
    }

    // Nothing is stored behind a sink.
    impl Durable for io::Sink {
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A regular file that takes every write. Asked to sync, it reports
    /// that the filesystem did not store them.
    struct Unstored;

    impl Write for Unstored {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Durable for Unstored {
        fn sync(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::QuotaExceeded.into())
        }
    }

    /// Serve one finish request for `destination` on this thread.
    fn finished(destination: Destination) -> Completion {
        let (writer, parked) = parked(destination);
        let params = WavParams::for_sample_type(SampleType::Int16Iq);
        writer.send(Request::Finish(params, 0)).expect("finish");
        parked.serve();
        wait(&writer.closed).expect("finished")
    }

    #[test]
    fn a_regular_file_is_synced_after_the_last_write_and_before_it_closes() {
        let journal = Arc::new(Mutex::new(Vec::new()));
        let completion = finished(Destination::storage(Journal(Arc::clone(&journal))));
        assert!(completion.sync.is_none());
        assert_eq!(
            *journal.lock().expect("journal"),
            ["flush", "sync", "close"]
        );
    }

    #[test]
    fn a_sync_error_reaches_the_completion_with_every_write_accepted() {
        let completion = finished(Destination::storage(Unstored));
        assert!(completion.flush.is_none());
        assert!(completion.header.is_none());
        let refused = completion.sync.expect("sync error");
        assert_eq!(refused.kind(), io::ErrorKind::QuotaExceeded);
    }

    #[test]
    fn a_worker_lost_during_the_start_fails_instead_of_waiting_forever() {
        let mut parked = None;
        let mut writer = Writer::start_with(Destination::file(Journal(Arc::default())), |worker| {
            worker.reply.send(Ok(Vec::new())).expect("ready");
            parked = Some(worker);
            Ok(())
        })
        .expect("ready");
        writer.poll_begin().expect("start requested");
        drop(parked);
        let failure = writer.poll_begin().expect_err("lost output worker");
        assert_eq!(failure.kind(), io::ErrorKind::Other);
        assert!(!writer.begun());
    }

    #[test]
    fn finishing_can_follow_a_start_the_worker_has_not_taken() {
        let journal = Arc::new(Mutex::new(Vec::new()));
        let file = Destination::file(Journal(Arc::clone(&journal)));
        let mut parked = None;
        let mut writer = Writer::start_with(file, |worker| {
            worker.reply.send(Ok(Vec::new())).expect("ready");
            parked = Some(worker);
            Ok(())
        })
        .expect("ready");
        writer.poll_begin().expect("start requested");
        // RX can end before the worker thread wakes up for the start.
        let params = WavParams::for_sample_type(SampleType::Int16Iq);
        writer
            .send(Request::Finish(params, 0))
            .expect("finish queued behind the start");
        parked.expect("worker").serve();
        let completion = wait(&writer.closed).expect("finished");
        assert!(completion.flush.is_none());
        assert!(completion.header.is_none());
        assert!(completion.sync.is_none());
        let journal = journal.lock().expect("journal");
        assert_eq!(*journal, ["begin", "flush", "sync", "close"]);
    }

    /// A writer whose worker is parked. Nothing answers a request until
    /// the test does.
    fn parked(destination: Destination) -> (Writer, Worker) {
        let mut parked = None;
        let writer = Writer::start_with(destination, |worker| {
            worker.reply.send(Ok(Vec::new())).expect("ready");
            parked = Some(worker);
            Ok(())
        })
        .expect("ready");
        (writer, parked.expect("parked worker"))
    }

    fn parked_file() -> (Writer, Worker) {
        parked(Destination::file(Journal(Arc::default())))
    }

    #[test]
    fn a_file_is_waited_for_until_a_stop_request_follows_the_notice() {
        waits_until_a_stop_request_follows_the_notice(parked_file());
    }

    #[test]
    fn a_regular_file_on_stdout_is_waited_for_like_a_named_recording() {
        let redirected = Destination::storage(io::sink());
        waits_until_a_stop_request_follows_the_notice(parked(redirected));
    }

    fn waits_until_a_stop_request_follows_the_notice((writer, parked): (Writer, Worker)) {
        // Ctrl-C ended the capture. That request is not about the file.
        let stop = AtomicBool::new(true);
        let announced = AtomicBool::new(false);
        let failure = std::thread::scope(|scope| {
            // Told that the tool is waiting, the user asks again.
            scope.spawn(|| {
                let started = Instant::now();
                while stop.load(Ordering::SeqCst) {
                    assert!(started.elapsed() < WATCHDOG, "the notice never came");
                    std::thread::yield_now();
                }
                stop.store(true, Ordering::SeqCst);
            });
            writer.finish(
                WavParams::for_sample_type(SampleType::Int16Iq),
                0,
                Some(&stop),
                || announced.store(true, Ordering::SeqCst),
            )
        })
        .err()
        .expect("stopped waiting");
        assert_eq!(failure.kind(), io::ErrorKind::Interrupted);
        assert!(announced.load(Ordering::SeqCst));
        drop(parked);
    }

    #[test]
    fn a_stop_request_while_the_notice_is_written_does_not_end_the_wait() {
        let (writer, parked) = parked_file();
        let stop = AtomicBool::new(false);
        let closed = writer.finish(
            WavParams::for_sample_type(SampleType::Int16Iq),
            0,
            Some(&stop),
            || {
                // Nobody has read the notice yet. Then the file closes.
                stop.store(true, Ordering::SeqCst);
                let done = Completion {
                    flush: None,
                    header: None,
                    sync: None,
                };
                parked.complete.send(done).expect("close");
            },
        );
        assert!(closed.is_ok(), "{:?}", closed.err());
    }

    #[test]
    fn a_worker_lost_while_a_file_closes_fails_instead_of_waiting_forever() {
        let (writer, parked) = parked_file();
        let failure = writer
            .finish(
                WavParams::for_sample_type(SampleType::Int16Iq),
                0,
                Some(&AtomicBool::new(false)),
                || drop(parked),
            )
            .err()
            .expect("lost output worker");
        assert_eq!(failure.kind(), io::ErrorKind::Other);
    }

    #[test]
    fn failure_to_spawn_or_report_ready_fails_setup() {
        let output = || Destination::stream(io::sink());
        let failed = Writer::start_with(output(), |_| Err(io::ErrorKind::WouldBlock.into()));
        assert_eq!(
            failed.err().expect("spawn failure").kind(),
            io::ErrorKind::WouldBlock
        );
        let disconnected = Writer::start_with(output(), |_| Ok(()));
        assert_eq!(
            disconnected.err().expect("lost worker").kind(),
            io::ErrorKind::Other
        );
    }

    #[test]
    fn failed_handoff_after_readiness_stops_recording() {
        let writer = Writer::start_with(Destination::stream(io::sink()), |worker| {
            worker.reply.send(Ok(Vec::new())).expect("ready");
            Ok(())
        })
        .expect("ready before disconnect");
        let failure = writer.write_block().err().expect("lost output worker");
        assert_eq!(failure.kind(), io::ErrorKind::Other);
    }
}
