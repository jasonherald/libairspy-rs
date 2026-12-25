//! The CLI owns one output worker. Never put a blocking device or file
//! operation on the driver callback or the thread responsible for bias OFF.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use airspy_tools::wav::wav_header_placeholder;

use super::{Destination, WavParams, rewrite_wav_header};

/// Allow a full reporting interval for one block or the final flush and
/// close. Even a final, buffered write to a connected pipe can stall.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);

/// The producer waits for each reply before sending the next request.
/// A single slot lets either side send without waiting for the other.
const HANDOFF_CAPACITY: usize = 1;

pub(super) struct Writer {
    blocks: SyncSender<Request>,
    written: Receiver<io::Result<Vec<u8>>>,
    closed: Receiver<Completion>,
    pub(super) buffer: Vec<u8>,
}

enum Request {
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
        for request in self.pending {
            match request {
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

pub(super) struct Completion {
    pub(super) flush_error: Option<io::Error>,
    pub(super) header_error: Option<io::Error>,
}

fn wait<T>(reply: &Receiver<T>) -> io::Result<T> {
    reply.recv_timeout(OUTPUT_TIMEOUT).map_err(|err| match err {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(
            io::ErrorKind::TimedOut,
            "output stalled for one second, recording may be incomplete",
        ),
        mpsc::RecvTimeoutError::Disconnected => io::Error::other("output worker stopped"),
    })
}

impl Writer {
    pub(super) fn start(destination: Destination) -> io::Result<Self> {
        Self::start_with(destination, Worker::spawn)
    }

    fn start_with(
        destination: Destination,
        spawn: impl FnOnce(Worker) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (blocks, pending) = mpsc::sync_channel(HANDOFF_CAPACITY);
        let (reply, written) = mpsc::sync_channel(HANDOFF_CAPACITY);
        let (complete, closed) = mpsc::sync_channel(HANDOFF_CAPACITY);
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
        })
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

    pub(super) fn finish(self, params: WavParams, rate: u32) -> io::Result<Completion> {
        self.send(Request::Finish(params, rate))?;
        wait(&self.closed)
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

fn finish(mut destination: Destination, params: WavParams, rate: u32) -> Completion {
    let flush_error = destination.writer().flush().err();
    let header_error = match destination {
        Destination::Stream(stream) => {
            drop(stream);
            None
        }
        Destination::Wav(buffer) => {
            // Never retry pending sample bytes over the header on drop.
            // Only describe complete frames on disk.
            let (mut file, _) = buffer.into_parts();
            let error = rewrite_wav_header(&mut *file, params, rate).err();
            drop(file);
            error
        }
    };
    Completion {
        flush_error,
        header_error,
    }
}

#[cfg(test)]
mod tests {
    use super::{Destination, Writer, io};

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
