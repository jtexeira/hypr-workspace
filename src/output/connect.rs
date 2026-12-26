//! A deadline for calls that std cannot bound, for both sockets of the
//! compositor.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};

/// Calls that may hang at the same time.
const MAX_RUNNING: usize = 32;

/// Runs `f` on a helper thread and waits for it until `deadline`. A Unix
/// `connect` blocks while the server's backlog is full (a compositor that
/// hangs), which is what this is for. On a timeout the thread is left behind;
/// it ends, and drops a late result, as soon as `f` returns.
pub(crate) fn by_deadline<T: Send + 'static>(
    deadline: Instant,
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    if RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_RUNNING {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
        bail!("{MAX_RUNNING} earlier connection attempts still hang");
    }
    let (tx, rx) = mpsc::channel();
    let helper = thread::Builder::new()
        .name("connect".into())
        .spawn(move || {
            let result = f();
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(result);
        });
    if let Err(e) = helper {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
        return Err(e).context("starting the connection thread");
    }
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| anyhow!("no connection in time"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_connect_that_hangs_is_abandoned() {
        let start = Instant::now();
        let r = by_deadline(start + Duration::from_millis(30), || {
            thread::sleep(Duration::from_secs(20));
            Ok(())
        });
        assert!(r.unwrap_err().to_string().contains("in time"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
