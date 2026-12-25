//! Bounded diagnostics for the capture command.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

// Keep only the next line behind a blocked stderr write. Each caller
// needs room for a single acknowledgement even if it stops waiting.
const PENDING_MESSAGES: usize = 1;
const ACKNOWLEDGEMENTS_PER_MESSAGE: usize = 1;

/// Send one complete RX diagnostic to stderr, including any trailing newline.
/// Keep a single worker for the CLI's lifetime. A stalled pipe can hold
/// one message in `write_all` and one in the queue. Further messages are
/// skipped until the reader catches up. Never touch stderr on the RX owner.
pub fn diagnostic(message: Vec<u8>) {
    type Message = (Vec<u8>, SyncSender<()>);
    static STDERR: OnceLock<Option<SyncSender<Message>>> = OnceLock::new();
    const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_millis(200);

    let sender = STDERR.get_or_init(|| {
        let (sender, messages) = sync_channel::<Message>(PENDING_MESSAGES);
        std::thread::Builder::new()
            .name("airspy-diagnostics".into())
            .spawn(move || {
                for (bytes, done) in messages {
                    let _ = std::io::stderr().write_all(&bytes);
                    let _ = done.send(());
                }
            })
            .ok()
            .map(|_| sender)
    });
    if let Some(sender) = sender {
        let (done, written) = sync_channel(ACKNOWLEDGEMENTS_PER_MESSAGE);
        if sender.try_send((message, done)).is_ok() {
            let _ = written.recv_timeout(DIAGNOSTIC_TIMEOUT);
        }
    }
}
