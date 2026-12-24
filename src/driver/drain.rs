//! Stopping without cutting a command short.
//!
//! A write is stored, then put in the replication log. A process that exits
//! between the two keeps a document the other nodes never get: a clean stop
//! has to let the commands under way end.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

static RUNNING: AtomicUsize = AtomicUsize::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

/// A command under way, its response included.
pub(super) struct Running;

impl Running {
    /// `None` once the server is stopping: the command is not to be run.
    pub(super) fn begin() -> Option<Self> {
        // Counted before the flag is read, and the flag set before the count
        // is: one of the two sees the other.
        RUNNING.fetch_add(1, Ordering::SeqCst);
        let running = Self;
        (!STOPPING.load(Ordering::SeqCst)).then_some(running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run no further command, and wait for those under way.
pub async fn drain() {
    STOPPING.store(true, Ordering::SeqCst);
    while RUNNING.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
