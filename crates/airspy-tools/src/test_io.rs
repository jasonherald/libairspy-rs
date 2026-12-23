//! Real closed-pipe tests in this test binary must coordinate with child
//! launches. Even a close-on-exec reader can be inherited between fork
//! and exec, which lets a write succeed after the test closes its reader.

use std::io;
use std::sync::{RwLock, RwLockReadGuard};

static PIPE_READERS: RwLock<()> = RwLock::new(());

// Fields drop in declaration order. Close the reader before allowing
// another child to inherit descriptors.
pub(super) struct Reader {
    _reader: io::PipeReader,
    _guard: RwLockReadGuard<'static, ()>,
}

// Multiple tests can have readers open at once.
pub(super) fn pipe() -> (Reader, io::PipeWriter) {
    let guard = PIPE_READERS.read().expect("guard pipe creation");
    let (reader, writer) = io::pipe().expect("test pipe");
    let reader = Reader {
        _reader: reader,
        _guard: guard,
    };
    (reader, writer)
}

#[cfg(target_os = "linux")]
pub(super) fn spawn(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    // Only exclude readers during spawn. Child I/O and wait run unlocked.
    let _guard = PIPE_READERS.write().expect("guard process launch");
    command.spawn()
}
