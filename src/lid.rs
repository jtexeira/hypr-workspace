//! Lid state and resume events from logind.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::mpsc::{self, Sender};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use futures_core::Stream;
use log::{debug, warn};
use zbus::connection::Builder;
use zbus::fdo::{PropertiesChangedStream, PropertiesProxy};
use zbus::proxy::{CacheProperties, OwnerChangedStream, SignalStream};
use zbus::Proxy;

use crate::events::{DaemonEvent, Shared};

const SERVICE: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

/// How long [`spawn`] waits for the bus and logind.
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one method call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Follows the lid and resume in a thread of its own.
///
/// The current lid state is in `shared` when this returns, after at most 5 s.
/// If logind or its `LidClosed` cannot be read by then, logs a warning and
/// leaves the lid open, and no events follow.
pub fn spawn(shared: Shared, tx: Sender<DaemonEvent>) -> anyhow::Result<()> {
    spawn_on(Builder::system, SETUP_TIMEOUT, CALL_TIMEOUT, shared, tx)
}

fn spawn_on(
    bus: impl FnOnce() -> Builder<'static> + Send + 'static,
    setup: Duration,
    call: Duration,
    shared: Shared,
    tx: Sender<DaemonEvent>,
) -> anyhow::Result<()> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let watched = shared.clone();
    let deadline = Instant::now() + setup;
    let watch = async move {
        let (logind, closed) = match Logind::connect(bus().method_timeout(call), deadline).await {
            Ok(found) => found,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        // `spawn_on` stores the first lid state before any change is handled.
        // If it gave up waiting, this fails and nothing is ever sent.
        if ready_tx.send(Ok(closed)).is_err() || go_rx.recv().is_err() {
            return;
        }
        let watcher = Watcher {
            shared: watched,
            closed,
            send: |event| tx.send(event).is_ok(),
        };
        logind.watch(watcher).await;
    };
    // On a bus that accepts the connection and never answers, this thread
    // stays blocked for the life of the process: zbus has no timeout for it.
    thread::Builder::new()
        .name("logind".to_owned())
        .spawn(move || zbus::block_on(watch))?;

    match ready_rx.recv_timeout(setup) {
        Ok(Ok(closed)) => {
            shared.set_lid(closed);
            let _ = go_tx.send(());
        }
        Ok(Err(e)) => warn!("no lid and resume events, logind is unavailable: {e}"),
        Err(e) => warn!("no lid and resume events, logind did not answer: {e}"),
    }
    Ok(())
}

/// The subscriptions to logind, and the proxy to read the lid.
struct Logind {
    manager: Proxy<'static>,
    properties: PropertiesChangedStream,
    sleep: SignalStream<'static>,
    owner: OwnerChangedStream<'static>,
}

fn timed_out(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(e) if e.kind() == ErrorKind::TimedOut)
}

impl Logind {
    /// Subscribes, and only then reads the lid, so that no change is lost in
    /// between. Repeats a read that times out until `deadline`.
    ///
    /// This listens to `PropertiesChanged` itself instead of using zbus's
    /// property stream: that one starts with an item that is no change, and
    /// does not end when the connection is lost.
    async fn connect(bus: Builder<'static>, deadline: Instant) -> zbus::Result<(Self, bool)> {
        let conn = bus.build().await?;
        let manager: Proxy = zbus::proxy::Builder::new(&conn)
            .destination(SERVICE)
            .path(PATH)
            .interface(MANAGER)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let properties = PropertiesProxy::builder(&conn)
            .destination(SERVICE)
            .path(PATH)
            .cache_properties(CacheProperties::No)
            .build()
            .await?
            .receive_properties_changed_with_args(&[(0, MANAGER)])
            .await?;
        let sleep = manager.receive_signal("PrepareForSleep").await?;
        let owner = manager.receive_owner_changed().await?;
        let closed = loop {
            match manager.get_property("LidClosed").await {
                // logind may be busy, for example while the system starts.
                Err(e) if timed_out(&e) && Instant::now() < deadline => {}
                read => break read?,
            }
        };
        let logind = Self {
            manager,
            properties,
            sleep,
            owner,
        };
        Ok((logind, closed))
    }

    /// Runs until the connection is lost or nobody listens.
    async fn watch<S: FnMut(DaemonEvent) -> bool>(mut self, mut watcher: Watcher<S>) {
        while let Some(signal) = self.next().await {
            let read = async || match self.manager.get_property("LidClosed").await {
                Ok(closed) => Some(closed),
                Err(e) => {
                    warn!("cannot read the lid state: {e}");
                    None
                }
            };
            if !watcher.handle(signal, read).await {
                return;
            }
        }
        warn!("lost the system bus: no more lid and resume events");
    }

    /// The next signal of interest, or `None` when the connection is lost.
    async fn next(&mut self) -> Option<Signal> {
        poll_fn(|cx| {
            while let Poll::Ready(message) = Pin::new(&mut self.sleep).poll_next(cx) {
                let Some(message) = message else {
                    return Poll::Ready(None);
                };
                match message.body().deserialize() {
                    Ok(start) => return Poll::Ready(Some(Signal::Sleep(start))),
                    Err(e) => warn!("bad PrepareForSleep signal: {e}"),
                }
            }
            while let Poll::Ready(owner) = Pin::new(&mut self.owner).poll_next(cx) {
                match owner {
                    // logind restarted: its lid state may have changed without
                    // a signal.
                    Some(Some(_)) => return Poll::Ready(Some(Signal::Lid(None))),
                    Some(None) => {}
                    None => return Poll::Ready(None),
                }
            }
            while let Poll::Ready(change) = Pin::new(&mut self.properties).poll_next(cx) {
                let Some(change) = change else {
                    return Poll::Ready(None);
                };
                match change.args() {
                    Ok(args) => {
                        if let Some(value) = args.changed_properties.get("LidClosed") {
                            return Poll::Ready(Some(Signal::Lid(bool::try_from(value).ok())));
                        }
                        if args.invalidated_properties.contains(&"LidClosed") {
                            return Poll::Ready(Some(Signal::Lid(None)));
                        }
                    }
                    Err(e) => warn!("bad PropertiesChanged signal: {e}"),
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// What logind signalled.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Signal {
    /// `LidClosed` changed, to this value if the signal carries it, or may
    /// have changed.
    Lid(Option<bool>),
    /// `PrepareForSleep`: `true` before sleep, `false` after.
    Sleep(bool),
}

/// Turns signals into [`Shared`] updates and events. `send` returns whether
/// the daemon loop still listens.
struct Watcher<S> {
    shared: Shared,
    closed: bool,
    send: S,
}

impl<S: FnMut(DaemonEvent) -> bool> Watcher<S> {
    /// Returns whether to go on. `read` reads the lid state now; its result is
    /// newer than any signal still in the queue, so it wins over them.
    async fn handle(&mut self, signal: Signal, read: impl AsyncFnOnce() -> Option<bool>) -> bool {
        debug!("logind: {signal:?}");
        match signal {
            Signal::Sleep(true) => true,
            Signal::Sleep(false) => {
                // First, so that a run in progress stops without waiting for
                // the read.
                self.shared.bump();
                // The lid may have moved while asleep without a signal.
                if let Some(closed) = read().await {
                    self.store(closed);
                }
                (self.send)(DaemonEvent::Resume)
            }
            Signal::Lid(signalled) => match read().await.or(signalled) {
                Some(closed) if self.store(closed) => (self.send)(DaemonEvent::Lid(closed)),
                _ => true,
            },
        }
    }

    /// Returns whether `closed` is a change.
    fn store(&mut self, closed: bool) -> bool {
        let changed = closed != self.closed;
        if changed {
            debug!("the lid is {}", if closed { "closed" } else { "open" });
            self.closed = closed;
            self.shared.set_lid(closed);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};

    use zbus::fdo::Properties;
    use zbus::names::InterfaceName;
    use zbus::object_server::{InterfaceRef, SignalEmitter};
    use zbus::zvariant::Variant;
    use zbus::Connection;

    use super::*;
    use crate::notify::test_bus::{SilentBus, TestBus};

    const LONG: Duration = Duration::from_secs(10);

    /// Handles `signals`, each with the lid state a read finds then. Returns
    /// per event its text, and the lid state and generation at the time it was
    /// sent, and per read the generation at that time.
    fn run(
        closed: bool,
        signals: &[(Signal, Option<bool>)],
    ) -> (Vec<(String, bool, u64)>, Vec<u64>) {
        let shared = Shared::default();
        assert_eq!(shared.set_lid(closed), 1);
        let mut sent = Vec::new();
        let reads = RefCell::new(Vec::new());
        let mut watcher = Watcher {
            shared: shared.clone(),
            closed,
            send: |event| {
                sent.push((
                    format!("{event:?}"),
                    shared.lid_closed(),
                    shared.generation(),
                ));
                true
            },
        };
        for (signal, found) in signals {
            let read = async || {
                reads.borrow_mut().push(shared.generation());
                *found
            };
            assert!(zbus::block_on(watcher.handle(*signal, read)));
        }
        drop(watcher);
        (sent, reads.into_inner())
    }

    fn event(text: &str, closed: bool, generation: u64) -> (String, bool, u64) {
        (text.to_owned(), closed, generation)
    }

    #[test]
    fn lid_change_is_stored_before_it_is_sent() {
        let (sent, _) = run(
            false,
            &[
                (Signal::Lid(Some(true)), Some(true)),
                (Signal::Lid(None), Some(false)),
            ],
        );
        assert_eq!(
            sent,
            [event("Lid(true)", true, 2), event("Lid(false)", false, 3)]
        );
    }

    #[test]
    fn unchanged_lid_sends_nothing() {
        let (sent, _) = run(true, &[(Signal::Lid(Some(true)), Some(true))]);
        assert_eq!(sent, []);
    }

    #[test]
    fn a_read_wins_over_the_value_of_an_older_signal() {
        let (sent, _) = run(false, &[(Signal::Lid(Some(true)), Some(false))]);
        assert_eq!(sent, []);
    }

    #[test]
    fn a_failed_read_falls_back_to_the_signal() {
        let (sent, _) = run(
            false,
            &[(Signal::Lid(None), None), (Signal::Lid(Some(true)), None)],
        );
        assert_eq!(sent, [event("Lid(true)", true, 2)]);
    }

    #[test]
    fn going_to_sleep_sends_nothing() {
        let (sent, reads) = run(false, &[(Signal::Sleep(true), Some(true))]);
        assert_eq!(sent, []);
        assert_eq!(reads, [0; 0]);
    }

    #[test]
    fn resume_bumps_before_the_read_and_sends_last() {
        // Lid unchanged, changed, and unreadable. The run in progress must go
        // stale at once, not after a read that may take a while.
        let (sent, reads) = run(
            false,
            &[
                (Signal::Sleep(false), Some(false)),
                (Signal::Sleep(false), Some(true)),
                (Signal::Sleep(false), None),
            ],
        );
        assert_eq!(
            sent,
            [
                event("Resume", false, 2),
                event("Resume", true, 4),
                event("Resume", true, 5)
            ]
        );
        assert_eq!(reads, [2, 3, 5]);
    }

    #[test]
    fn stops_when_nobody_listens() {
        let mut watcher = Watcher {
            shared: Shared::default(),
            closed: false,
            send: |_| false,
        };
        assert!(!zbus::block_on(
            watcher.handle(Signal::Lid(None), async || Some(true))
        ));
        assert!(!zbus::block_on(
            watcher.handle(Signal::Sleep(false), async || None)
        ));
    }

    #[derive(Default)]
    struct FakeLogind {
        closed: AtomicBool,
        reads: AtomicUsize,
        /// The reads, counted from 0, that are never answered.
        hangs: Range<usize>,
        /// The lid closes during the first read, which still finds it open.
        closes_during_first_read: bool,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        #[zbus(property)]
        async fn lid_closed(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> bool {
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            if self.hangs.contains(&read) {
                std::future::pending::<()>().await;
            }
            let closed = self.closed.load(Ordering::SeqCst);
            if self.closes_during_first_read && read == 0 {
                self.closed.store(true, Ordering::SeqCst);
                properties_changed(&emitter, &[("LidClosed", true)], &[]).await;
            }
            closed
        }

        #[zbus(signal)]
        async fn prepare_for_sleep(emitter: &SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
    }

    async fn properties_changed(
        emitter: &SignalEmitter<'_>,
        changed: &[(&str, bool)],
        invalidated: &[&str],
    ) {
        let changed: HashMap<&str, Variant> = changed
            .iter()
            .map(|(k, v)| (*k, Variant::from(*v)))
            .collect();
        let manager = InterfaceName::from_static_str(MANAGER).unwrap();
        Properties::properties_changed(emitter, manager, changed, invalidated.into())
            .await
            .unwrap();
    }

    impl FakeLogind {
        fn new(closed: bool) -> Self {
            Self {
                closed: closed.into(),
                ..Self::default()
            }
        }

        /// Takes the name of logind on `bus`.
        fn serve(self, bus: &TestBus) -> (Connection, InterfaceRef<Self>) {
            zbus::block_on(async {
                let server = (bus.builder())()
                    .serve_at(PATH, self)
                    .name(SERVICE)
                    .build()
                    .await
                    .unwrap();
                let logind = server.object_server().interface(PATH).await.unwrap();
                (server, logind)
            })
        }
    }

    struct Fixture {
        logind: InterfaceRef<FakeLogind>,
        server: Connection,
        shared: Shared,
        rx: Receiver<DaemonEvent>,
        bus: TestBus,
    }

    impl Fixture {
        fn start(logind: FakeLogind, call: Duration) -> Option<Self> {
            let bus = TestBus::start()?;
            let (server, logind) = logind.serve(&bus);
            let shared = Shared::default();
            let (tx, rx) = mpsc::channel();
            spawn_on(bus.builder(), LONG, call, shared.clone(), tx).unwrap();
            Some(Self {
                logind,
                server,
                shared,
                rx,
                bus,
            })
        }

        /// Changes the lid without a signal.
        fn move_lid(&self, closed: bool) {
            zbus::block_on(async {
                let logind = self.logind.get().await;
                logind.closed.store(closed, Ordering::SeqCst);
            });
        }

        fn signal(&self, changed: &[(&str, bool)], invalidated: &[&str]) {
            let emitter = self.logind.signal_emitter();
            zbus::block_on(properties_changed(emitter, changed, invalidated));
        }

        fn sleep(&self, start: bool) {
            zbus::block_on(FakeLogind::prepare_for_sleep(
                self.logind.signal_emitter(),
                start,
            ))
            .unwrap();
        }

        /// Replaces logind with one that finds the lid like this.
        fn restart_logind(&mut self, closed: bool) {
            assert!(zbus::block_on(self.server.release_name(SERVICE)).unwrap());
            (self.server, self.logind) = FakeLogind::new(closed).serve(&self.bus);
        }

        fn next(&self) -> String {
            format!("{:?}", self.rx.recv_timeout(LONG).unwrap())
        }
    }

    #[test]
    fn follows_logind_on_a_bus() {
        let Some(mut f) = Fixture::start(FakeLogind::new(true), LONG) else {
            return;
        };
        assert!(f.shared.lid_closed());
        assert_eq!(f.shared.generation(), 1);

        // Other properties and the way into sleep send nothing: the next event
        // is the lid opening. One lid signal only, because each one reads the
        // lid again, and a second one could already see the change below.
        f.signal(&[("IdleHint", true)], &["BlockInhibited"]);
        f.sleep(true);
        f.move_lid(false);
        f.signal(&[("LidClosed", false)], &[]);
        assert_eq!(f.next(), "Lid(false)");
        assert!(!f.shared.lid_closed());
        assert_eq!(f.shared.generation(), 2);

        // A signal may leave the value out.
        f.move_lid(true);
        f.signal(&[], &["LidClosed"]);
        assert_eq!(f.next(), "Lid(true)");
        assert_eq!(f.shared.generation(), 3);

        // The change signal was lost while asleep.
        f.move_lid(false);
        f.sleep(false);
        assert_eq!(f.next(), "Resume");
        assert!(!f.shared.lid_closed());

        // The bus goes away: the thread ends and drops its sender.
        f.bus.stop();
        assert_eq!(
            f.rx.recv_timeout(LONG).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        assert!(!f.shared.lid_closed());
    }

    #[test]
    fn an_open_lid_is_stored_too() {
        let Some(f) = Fixture::start(FakeLogind::new(false), LONG) else {
            return;
        };
        assert!(!f.shared.lid_closed());
        assert_eq!(f.shared.generation(), 1);
    }

    #[test]
    fn a_change_during_the_first_read_is_not_lost() {
        let logind = FakeLogind {
            closes_during_first_read: true,
            ..FakeLogind::default()
        };
        let Some(f) = Fixture::start(logind, LONG) else {
            return;
        };
        assert_eq!(f.next(), "Lid(true)");
        assert!(f.shared.lid_closed());
    }

    #[test]
    fn the_first_read_is_tried_again() {
        let logind = FakeLogind {
            hangs: 0..2,
            ..FakeLogind::new(true)
        };
        let Some(f) = Fixture::start(logind, Duration::from_millis(500)) else {
            return;
        };
        assert!(f.shared.lid_closed());
    }

    #[test]
    fn resume_does_not_wait_for_a_hung_logind() {
        let logind = FakeLogind {
            // A first read slower than the timeout would be tried again, and hang.
            hangs: 1..usize::MAX,
            ..FakeLogind::new(true)
        };
        let Some(f) = Fixture::start(logind, Duration::from_secs(1)) else {
            return;
        };
        f.sleep(false);
        assert_eq!(f.next(), "Resume");
        assert!(f.shared.lid_closed());
    }

    #[test]
    fn a_restarted_logind_is_read_again() {
        let Some(mut f) = Fixture::start(FakeLogind::new(false), LONG) else {
            return;
        };
        f.restart_logind(true);
        assert_eq!(f.next(), "Lid(true)");
        assert_eq!(f.shared.generation(), 2);

        // Nothing changed: the next event is the resume, from the new logind.
        f.restart_logind(true);
        f.sleep(false);
        assert_eq!(f.next(), "Resume");
        assert_eq!(f.shared.generation(), 3);
    }

    /// `spawn_on` gives up within `LONG`, changes nothing and sends nothing.
    fn assert_unavailable(
        bus: impl FnOnce() -> Builder<'static> + Send + 'static,
        setup: Duration,
    ) -> Receiver<DaemonEvent> {
        let shared = Shared::default();
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        spawn_on(bus, setup, setup / 4, shared.clone(), tx).unwrap();
        assert!(start.elapsed() < LONG);
        assert!(!shared.lid_closed());
        assert_eq!(shared.generation(), 0);
        rx
    }

    #[test]
    fn no_bus_leaves_the_lid_open() {
        let rx = assert_unavailable(|| Builder::address("unix:path=/nonexistent/bus"), LONG);
        assert_eq!(
            rx.recv_timeout(LONG).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
    }

    #[test]
    fn no_logind_or_no_property_leaves_the_lid_open() {
        struct NoLid;
        #[zbus::interface(name = "org.freedesktop.login1.Manager")]
        impl NoLid {
            #[zbus(property)]
            fn idle_hint(&self) -> bool {
                false
            }
        }

        let Some(bus) = TestBus::start() else {
            return;
        };
        assert_unavailable(bus.builder(), LONG);
        let _server = zbus::block_on(
            (bus.builder())()
                .serve_at(PATH, NoLid)
                .name(SERVICE)
                .build(),
        )
        .unwrap();
        assert_unavailable(bus.builder(), LONG);
    }

    #[test]
    fn hung_bus_does_not_hold_up_spawn() {
        let silent = SilentBus::start();
        let rx = assert_unavailable(silent.builder(), Duration::from_millis(200));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn logind_that_never_answers_is_given_up() {
        let Some(bus) = TestBus::start() else {
            return;
        };
        let logind = FakeLogind {
            hangs: 0..usize::MAX,
            ..FakeLogind::new(true)
        };
        let _logind = logind.serve(&bus);
        let rx = assert_unavailable(bus.builder(), Duration::from_millis(400));
        // The thread stops trying, too.
        assert_eq!(
            rx.recv_timeout(LONG).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
    }

    /// Prints what the real logind reports; changes nothing. Run with
    /// `cargo test --locked --lib -- --ignored --nocapture lid::tests::live`,
    /// for `LID_WATCH_SECS` seconds (default 60).
    #[test]
    #[ignore = "watches the real lid"]
    fn live() {
        let secs = std::env::var("LID_WATCH_SECS").map_or(60, |s| s.parse().unwrap());
        let shared = Shared::default();
        let (tx, rx) = mpsc::channel();
        spawn(shared.clone(), tx).unwrap();
        println!(
            "lid closed: {}, generation {} (0: logind unavailable)",
            shared.lid_closed(),
            shared.generation()
        );
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(event) => println!("{event:?}, generation {}", shared.generation()),
                Err(RecvTimeoutError::Timeout) => break,
                Err(e) => panic!("the watcher ended: {e}"),
            }
        }
    }
}
