//! One writer at a time: the instance lock, and the control socket over which
//! `workspace-rs apply` asks a running daemon to do the work.
//!
//! Every path is under a directory the caller names, `$XDG_RUNTIME_DIR`
//! outside of tests. The protocol is one line each way: `apply`, answered by
//! `ok` or `error: <text>` once the run has ended.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::events::DaemonEvent;

const LOCK: &str = "workspace-rs.lock";
const SOCKET: &str = "workspace-rs.sock";
/// Where the socket is made before it is moved to its name.
const NEW: &str = "workspace-rs.new";
const APPLY: &[u8] = b"apply";

/// How long a client may take to send its line, or to take the answer.
const LINE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the server waits for the daemon loop. A run without failures
/// takes well under 30 s with the default settings, and an `apply` can come
/// while another run is under way or be restarted by a topology event.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
/// For the whole exchange, seen from the client: longer than the server
/// takes at most, so that the server's error arrives.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(130);
/// How long [`take_turn`] tries, and how often.
const TURN_TIMEOUT: Duration = Duration::from_secs(3);
const TURN_POLL: Duration = Duration::from_millis(100);

/// The right to change outputs and rules. The daemon holds it for its whole
/// life and a standalone `apply` for its run.
#[derive(Debug)]
pub struct InstanceLock(#[allow(dead_code)] File);

impl InstanceLock {
    /// Takes the lock in `dir`, or returns `None` when another process has
    /// it. The kernel releases it when the value is dropped or the process
    /// ends, however it ends. The file stays.
    pub fn try_acquire(dir: &Path) -> io::Result<Option<InstanceLock>> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(LOCK))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(InstanceLock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Listens on the control socket in a thread of its own, and one more per
/// connection. Each `apply` becomes a [`DaemonEvent::Explicit`].
///
/// The lock makes this process the only one that replaces the socket, so one
/// that is there already was left by a daemon that is gone.
pub fn serve(dir: &Path, lock: &InstanceLock, tx: Sender<DaemonEvent>) -> anyhow::Result<()> {
    serve_with(dir, lock, tx, LINE_TIMEOUT, REPLY_TIMEOUT)
}

fn serve_with(
    dir: &Path,
    _lock: &InstanceLock,
    tx: Sender<DaemonEvent>,
    line: Duration,
    reply: Duration,
) -> anyhow::Result<()> {
    let socket = dir.join(SOCKET);
    let listener = bind(dir).with_context(|| format!("creating {}", socket.display()))?;
    thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let served = conn.and_then(|conn| {
                    let tx = tx.clone();
                    thread::Builder::new()
                        .name("control-client".into())
                        .spawn(move || answer(&conn, &tx, line, reply))
                });
                if let Err(e) = served {
                    log::warn!("control socket: {e}");
                    // Out of files or threads: do not spin.
                    thread::sleep(TURN_POLL);
                }
            }
        })
        .context("starting the control thread")?;
    Ok(())
}

/// Deletes the control socket, if there is one. For the end of the daemon.
/// Logs nothing itself, see `handle_signals` in `main.rs`.
pub fn remove_socket(dir: &Path, _lock: &InstanceLock) -> io::Result<()> {
    match fs::remove_file(dir.join(SOCKET)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Binds the socket inside a directory only the user can enter, and moves it
/// to its name once its own mode is right. `bind` itself follows the umask.
fn bind(dir: &Path) -> io::Result<UnixListener> {
    let private = dir.join(NEW);
    match fs::remove_dir_all(&private) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    DirBuilder::new().mode(0o700).create(&private)?;
    let socket = private.join("sock");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    fs::rename(&socket, dir.join(SOCKET))?;
    fs::remove_dir(&private)?;
    Ok(listener)
}

/// Serves one connection. A client that is gone is no error.
fn answer(mut conn: &UnixStream, tx: &Sender<DaemonEvent>, line: Duration, reply: Duration) {
    let text = match read_line(conn, line).and_then(|()| run(tx, reply)) {
        Ok(()) => "ok\n".to_string(),
        Err(e) => format!("error: {}\n", one_line(&e)),
    };
    let _ = conn
        .set_write_timeout(Some(line))
        .and_then(|()| conn.write_all(text.as_bytes()));
}

/// Takes the request, which must be the line `apply`. `limit` is for all of
/// it, however it is split.
fn read_line(mut conn: &UnixStream, limit: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    let mut got = Vec::new();
    let mut buf = [0; 64];
    loop {
        // A timeout of zero is refused.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("no request in time".into());
        }
        conn.set_read_timeout(Some(left))
            .map_err(|e| e.to_string())?;
        match conn.read(&mut buf) {
            Ok(0) => return Err("incomplete request".into()),
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // Out of time: the next turn says so.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.to_string()),
        }
        match got.iter().position(|&b| b == b'\n') {
            Some(end) if &got[..end] == APPLY => return Ok(()),
            None if got.len() <= APPLY.len() => {}
            _ => return Err("unknown request".into()),
        }
    }
}

/// Hands the request to the daemon loop and waits for the end of the run.
fn run(tx: &Sender<DaemonEvent>, limit: Duration) -> Result<(), String> {
    let (reply, result) = mpsc::channel();
    let stopping = || "the daemon is stopping".to_string();
    tx.send(DaemonEvent::Explicit(reply))
        .map_err(|_| stopping())?;
    match result.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Disconnected) => Err(stopping()),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "the daemon has not finished after {} s; see its log",
            limit.as_secs()
        )),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Asks the daemon to apply and waits for the result. `Ok(None)` when no
/// daemon listens. `Err` when the socket cannot be used, or when there is no
/// result after 130 s.
pub fn request_apply(dir: &Path) -> io::Result<Option<Result<(), String>>> {
    request_with(dir, CLIENT_TIMEOUT)
}

fn request_with(dir: &Path, limit: Duration) -> io::Result<Option<Result<(), String>>> {
    let socket = dir.join(SOCKET);
    let (tx, rx) = mpsc::channel();
    // On a thread, because `connect` blocks while the daemon's backlog is
    // full and std cannot bound it. After a timeout the thread is left
    // behind; the process is about to end then.
    thread::Builder::new()
        .name("control-request".into())
        .spawn(move || {
            let _ = tx.send(exchange(socket));
        })?;
    rx.recv_timeout(limit)
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "the daemon does not answer"))?
}

fn exchange(socket: PathBuf) -> io::Result<Option<Result<(), String>>> {
    let mut conn = match UnixStream::connect(socket) {
        Ok(conn) => conn,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    // From here on there was a daemon. If it ends before it answers, the
    // connection breaks, in the write or in the read.
    let mut answer = String::new();
    let done = conn
        .write_all(b"apply\n")
        .and_then(|()| conn.read_to_string(&mut answer));
    Ok(Some(match (answer.trim_end(), done) {
        ("ok", _) => Ok(()),
        (text, done) => Err(match (text.strip_prefix("error:"), done) {
            (Some(error), _) => error.trim_start().to_string(),
            (None, Err(e)) => format!("the daemon did not answer: {e}"),
            (None, Ok(_)) => "the daemon ended without an answer".to_string(),
        }),
    }))
}

/// Who does an `apply`.
#[derive(Debug)]
pub enum Turn {
    /// The daemon has done it, with this result.
    Daemon(Result<(), String>),
    /// The caller, while it keeps the lock.
    Alone(InstanceLock),
}

/// Has the daemon apply, or takes the lock when there is no daemon. `None`
/// when neither works for 3 s: another `apply` is running, or a daemon has
/// the lock and does not listen.
pub fn take_turn(dir: &Path) -> io::Result<Option<Turn>> {
    take_turn_within(dir, TURN_TIMEOUT)
}

fn take_turn_within(dir: &Path, limit: Duration) -> io::Result<Option<Turn>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(result) = request_apply(dir)? {
            return Ok(Some(Turn::Daemon(result)));
        }
        if let Some(lock) = InstanceLock::try_acquire(dir)? {
            return Ok(Some(Turn::Alone(lock)));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(TURN_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    const SHORT: Duration = Duration::from_millis(50);
    /// Leaves room for a starved machine.
    const LONG: Duration = Duration::from_secs(30);

    fn dir() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn lock(dir: &TempDir) -> InstanceLock {
        InstanceLock::try_acquire(dir.path()).unwrap().unwrap()
    }

    /// A daemon loop that answers each `Explicit` with `answer()`.
    fn fake_loop(answer: impl Fn() -> Result<(), String> + Send + 'static) -> Sender<DaemonEvent> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for event in rx {
                match event {
                    DaemonEvent::Explicit(reply) => reply.send(answer()).unwrap(),
                    other => panic!("unexpected {other:?}"),
                }
            }
        });
        tx
    }

    /// Sends `bytes` as they are and returns everything that comes back.
    fn raw(dir: &TempDir, bytes: &[u8]) -> String {
        let mut conn = UnixStream::connect(dir.path().join(SOCKET)).unwrap();
        conn.set_read_timeout(Some(LONG)).unwrap();
        conn.write_all(bytes).unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn second_lock_is_refused_until_first_drops() {
        let d = dir();
        let first = lock(&d);
        assert!(InstanceLock::try_acquire(d.path()).unwrap().is_none());
        drop(first);
        // Another test may be starting a process, which shares this one's open
        // files, and so the lock, for a moment.
        let deadline = Instant::now() + LONG;
        while InstanceLock::try_acquire(d.path()).unwrap().is_none() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn lock_needs_the_directory() {
        assert!(InstanceLock::try_acquire(&dir().path().join("none")).is_err());
    }

    #[test]
    fn standalone_apply_while_daemon_holds_lock_goes_through_socket() {
        let d = dir();
        let held = lock(&d);
        serve(d.path(), &held, fake_loop(|| Ok(()))).unwrap();
        assert_eq!(request_apply(d.path()).unwrap(), Some(Ok(())));
        assert!(matches!(
            take_turn(d.path()).unwrap(),
            Some(Turn::Daemon(Ok(())))
        ));
    }

    #[test]
    fn the_loops_error_reaches_the_client_on_one_line() {
        let d = dir();
        let held = lock(&d);
        let tx = fake_loop(|| Err("no\n  luck\r\n".into()));
        serve(d.path(), &held, tx).unwrap();
        assert_eq!(raw(&d, b"apply\n"), "error: no luck\n");
        assert_eq!(
            request_apply(d.path()).unwrap(),
            Some(Err("no luck".into()))
        );
    }

    #[test]
    fn nobody_listens_without_a_socket_or_on_a_stale_one() {
        let d = dir();
        assert_eq!(request_apply(d.path()).unwrap(), None);
        assert_eq!(request_apply(&d.path().join("none")).unwrap(), None);
        // What a daemon that crashed leaves behind.
        drop(UnixListener::bind(d.path().join(SOCKET)).unwrap());
        assert_eq!(request_apply(d.path()).unwrap(), None);
        assert!(matches!(take_turn(d.path()).unwrap(), Some(Turn::Alone(_))));
    }

    #[test]
    fn serve_replaces_what_a_crash_left() {
        let d = dir();
        drop(UnixListener::bind(d.path().join(SOCKET)).unwrap());
        fs::create_dir(d.path().join(NEW)).unwrap();
        drop(UnixListener::bind(d.path().join(NEW).join("sock")).unwrap());
        let held = lock(&d);
        serve(d.path(), &held, fake_loop(|| Ok(()))).unwrap();
        assert_eq!(request_apply(d.path()).unwrap(), Some(Ok(())));
        assert!(!d.path().join(NEW).exists());
    }

    #[test]
    fn only_the_user_can_use_the_files() {
        let d = dir();
        let held = lock(&d);
        serve(d.path(), &held, fake_loop(|| Ok(()))).unwrap();
        for name in [LOCK, SOCKET] {
            let mode = fs::metadata(d.path().join(name)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600, "{name}");
        }
    }

    #[test]
    fn remove_socket_leaves_nothing_to_connect_to() {
        let d = dir();
        let held = lock(&d);
        serve(d.path(), &held, fake_loop(|| Ok(()))).unwrap();
        remove_socket(d.path(), &held).unwrap();
        assert!(!d.path().join(SOCKET).exists());
        assert_eq!(request_apply(d.path()).unwrap(), None);
        remove_socket(d.path(), &held).unwrap();
    }

    #[test]
    fn a_silent_client_blocks_nobody() {
        let d = dir();
        let held = lock(&d);
        serve_with(d.path(), &held, fake_loop(|| Ok(())), LONG, LONG).unwrap();
        let mut silent = UnixStream::connect(d.path().join(SOCKET)).unwrap();
        assert_eq!(request_apply(d.path()).unwrap(), Some(Ok(())));
        // The server is still waiting for the first one's line.
        silent.set_nonblocking(true).unwrap();
        let read = silent.read(&mut [0; 64]);
        assert_eq!(read.unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn a_silent_client_is_dropped() {
        let d = dir();
        let held = lock(&d);
        serve_with(d.path(), &held, fake_loop(|| Ok(())), SHORT, LONG).unwrap();
        assert!(raw(&d, b"").starts_with("error: "));
    }

    #[test]
    fn a_client_that_drips_is_dropped() {
        let d = dir();
        let held = lock(&d);
        serve_with(d.path(), &held, fake_loop(|| Ok(())), SHORT, LONG).unwrap();
        let mut conn = UnixStream::connect(d.path().join(SOCKET)).unwrap();
        let start = Instant::now();
        // Each byte arrives in time, the line never does.
        while conn.write_all(b"a").is_ok() {
            assert!(start.elapsed() < LONG);
            thread::sleep(SHORT / 10);
        }
    }

    #[test]
    fn bad_requests_get_an_error_and_run_nothing() {
        let d = dir();
        let held = lock(&d);
        let (tx, rx) = mpsc::channel();
        serve(d.path(), &held, tx).unwrap();
        for bad in [&b"reload\n"[..], b"\n", b"apply it\n", b"\xff\xfe\n"] {
            assert!(raw(&d, bad).starts_with("error: "), "{bad:?}");
        }
        // Over the limit, without an end of line. The rest may be refused.
        let mut conn = UnixStream::connect(d.path().join(SOCKET)).unwrap();
        let _ = conn.write_all(&[b'a'; 1 << 20]);
        // A client that gives up in the middle asked for nothing.
        let mut conn = UnixStream::connect(d.path().join(SOCKET)).unwrap();
        conn.write_all(b"apply").unwrap();
        conn.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("error: "), "{answer:?}");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_loop_that_hangs_or_ends_gives_an_error() {
        let d = dir();
        let held = lock(&d);
        let (tx, rx) = mpsc::channel();
        serve_with(d.path(), &held, tx, LONG, SHORT).unwrap();
        // `rx` is alive and nobody reads it.
        let hung = request_apply(d.path()).unwrap().unwrap().unwrap_err();
        // The queued requests are dropped with it.
        drop(rx);
        let ended = request_apply(d.path()).unwrap().unwrap().unwrap_err();
        assert_ne!(hung, ended);
    }

    #[test]
    fn a_daemon_that_dies_before_it_answers_is_an_error() {
        let d = dir();
        let listener = UnixListener::bind(d.path().join(SOCKET)).unwrap();
        let server = thread::spawn(move || drop(listener.accept().unwrap()));
        assert!(matches!(request_apply(d.path()).unwrap(), Some(Err(_))));
        server.join().unwrap();
    }

    #[test]
    fn a_daemon_that_never_answers_does_not_hang_the_client() {
        let d = dir();
        // Accepted by the kernel, never by the process.
        let _listener = UnixListener::bind(d.path().join(SOCKET)).unwrap();
        let e = request_with(d.path(), SHORT).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn two_standalone_applies_do_not_overlap() {
        let d = Arc::new(dir());
        let inside = Arc::new(AtomicUsize::new(0));
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let (d, inside) = (d.clone(), inside.clone());
                thread::spawn(move || {
                    let turn = take_turn_within(d.path(), LONG).unwrap();
                    let Some(Turn::Alone(_lock)) = turn else {
                        panic!("{turn:?}")
                    };
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    thread::sleep(2 * TURN_POLL);
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for run in runs {
            run.join().unwrap();
        }
    }

    #[test]
    fn take_turn_gives_up_while_the_lock_is_held() {
        let d = dir();
        let _held = lock(&d);
        assert!(take_turn_within(d.path(), SHORT).unwrap().is_none());
    }

    #[test]
    fn take_turn_waits_for_a_daemon_that_is_starting() {
        let d = dir();
        let held = lock(&d);
        let path = d.path().to_path_buf();
        let client = thread::spawn(move || take_turn_within(&path, LONG).unwrap());
        thread::sleep(2 * TURN_POLL);
        serve(d.path(), &held, fake_loop(|| Err("ran".into()))).unwrap();
        let turn = client.join().unwrap();
        assert!(
            matches!(&turn, Some(Turn::Daemon(Err(e))) if e == "ran"),
            "{turn:?}"
        );
    }
}
