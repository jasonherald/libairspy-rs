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
    pub(super) fn start(mut destination: Destination) -> io::Result<Self> {
        let (blocks, pending) = mpsc::sync_channel(1);
        let (reply, written) = mpsc::sync_channel(1);
        let (complete, closed) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("airspy-output".into())
            .spawn(move || {
                if let Err(err) = write_placeholder(&mut destination) {
                    let _ = reply.send(Err(err));
                    return;
                }
                if reply.send(Ok(Vec::new())).is_err() {
                    return;
                }
                for request in pending {
                    match request {
                        Request::Block(block) => {
                            let result = destination.writer().write_all(&block).map(|()| block);
                            if reply.send(result).is_err() {
                                return;
                            }
                        }
                        Request::Finish(params, rate) => {
                            // Drop the original output handle before reporting completion.
                            let _ = complete.send(finish(destination, params, rate));
                            return;
                        }
                    }
                }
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
    let header_error = if let Destination::Wav(buffer) = destination {
        // Never retry pending sample bytes over the header on drop.
        // Only describe complete frames on disk.
        let (mut file, _) = buffer.into_parts();
        rewrite_wav_header(&mut *file, params, rate).err()
    } else {
        None
    };
    Completion {
        flush_error,
        header_error,
    }
}
