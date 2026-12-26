//! Desktop notifications over `org.freedesktop.Notifications`.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use log::warn;
use zbus::connection::Builder;
use zbus::proxy::CacheProperties;
use zbus::zvariant::Variant;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// How long [`DesktopNotifier`] keeps its caller waiting.
const WAIT: Duration = Duration::from_secs(2);
/// How long a call may take before its thread gives up. Longer than [`WAIT`]:
/// the bus may have to start the notification daemon first.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

pub trait Notifier {
    fn notify(&self, summary: &str, body: &str);
}

/// Sends notifications to the session bus. Errors are logged.
///
/// A thread does the sending, and `notify` waits up to 2 s for it, so that a
/// process about to exit still gets the notification out. While that thread is
/// stuck, `notify` does not wait and starts no other: it leaves the
/// notification for the thread to send next, in place of one already left.
#[derive(Default)]
pub struct DesktopNotifier(Arc<Mutex<Queue>>);

#[derive(Default)]
struct Queue {
    /// Summary and body to send next.
    next: Option<(String, String)>,
    /// Alive while a thread will still look at `next`.
    sender: Weak<()>,
}

impl Notifier for DesktopNotifier {
    fn notify(&self, summary: &str, body: &str) {
        self.notify_on(Builder::session, WAIT, CALL_TIMEOUT, summary, body);
    }
}

impl DesktopNotifier {
    fn notify_on(
        &self,
        bus: impl Fn() -> Builder<'static> + Send + 'static,
        wait: Duration,
        call: Duration,
        summary: &str,
        body: &str,
    ) {
        let mut queue = lock(&self.0);
        let next = (summary.to_owned(), body.to_owned());
        if let Some((summary, body)) = queue.next.replace(next) {
            warn!("notification dropped for a newer one: {summary}: {body}");
        }
        if queue.sender.strong_count() > 0 {
            warn!("notification delayed, an earlier one is still being sent: {summary}: {body}");
            return;
        }
        let alive = Arc::new(());
        queue.sender = Arc::downgrade(&alive);
        drop(queue);

        // Disconnects when the thread ends, however it ends.
        let (ended_tx, ended) = mpsc::channel::<()>();
        let shared = self.0.clone();
        let spawned = thread::Builder::new()
            .name("notify".to_owned())
            .spawn(move || {
                let _until_the_end = (alive, ended_tx);
                while let Some((summary, body)) = take_next(&shared) {
                    let sent = zbus::block_on(send(bus().method_timeout(call), &summary, &body));
                    if let Err(e) = sent {
                        warn!("notification not sent ({e}): {summary}: {body}");
                    }
                }
            });
        if let Err(e) = spawned {
            warn!("notification not sent ({e}): {summary}: {body}");
        } else if ended.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
            warn!("the notification service is slow to answer");
        }
    }
}

/// The critical sections are plain assignments, so the queue is valid even if
/// a thread panicked while it held the lock.
fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The next notification to send. When there is none, marks the sender as gone
/// under the same lock, so that none can be left for a thread about to end.
fn take_next(queue: &Mutex<Queue>) -> Option<(String, String)> {
    let mut queue = lock(queue);
    if queue.next.is_none() {
        queue.sender = Weak::new();
    }
    queue.next.take()
}

async fn send(bus: Builder<'static>, summary: &str, body: &str) -> zbus::Result<()> {
    let conn = bus.build().await?;
    let server: zbus::Proxy = zbus::proxy::Builder::new(&conn)
        .destination(SERVICE)
        .path(PATH)
        .interface(SERVICE)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    // Some servers read the body as markup, and would hide the `<name>` in it.
    let capabilities: Vec<String> = server.call("GetCapabilities", &()).await?;
    let body = if capabilities.iter().any(|c| c == "body-markup") {
        escape(body)
    } else {
        body.to_owned()
    };
    let actions: &[&str] = &[];
    let hints: HashMap<&str, Variant> = HashMap::new();
    // 0: replaces nothing; "": no icon; -1: the server decides when it expires.
    let message = (
        "workspace-rs",
        0u32,
        "",
        summary,
        body,
        actions,
        hints,
        -1i32,
    );
    let _id: u32 = server.call("Notify", &message).await?;
    Ok(())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Suppresses a notification that repeats the last one.
#[derive(Default)]
pub struct Dedup {
    last: Option<String>,
}

impl Dedup {
    /// Whether `key` differs from the last key sent. If so, remembers it.
    pub fn should_send(&mut self, key: &str) -> bool {
        if self.last.as_deref() == Some(key) {
            return false;
        }
        self.last = Some(key.to_owned());
        true
    }

    /// Forgets the last key, so that it is sent again.
    pub fn clear(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
pub(crate) mod test_bus;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Instant;

    use super::test_bus::{SilentBus, TestBus};
    use super::*;

    const LONG: Duration = Duration::from_secs(10);

    impl DesktopNotifier {
        fn is_sending(&self) -> bool {
            lock(&self.0).sender.strong_count() > 0
        }
    }

    #[test]
    fn dedup_suppresses_repeats_until_key_changes() {
        let mut d = Dedup::default();
        assert!(d.should_send("A + B"));
        assert!(!d.should_send("A + B"));
        assert!(d.should_send("A"));
        assert!(d.should_send("A + B"));
        // Unknown A+B, then a matched set, then unknown A+B notifies again.
        d.clear();
        assert!(d.should_send("A + B"));
    }

    type Sent = (String, u32, String, String, Vec<String>, i32);

    struct FakeServer {
        markup: bool,
        /// Never answers `Notify`.
        hangs: bool,
        seen: Sender<Sent>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeServer {
        fn get_capabilities(&self) -> Vec<String> {
            let mut caps = vec!["body".to_owned()];
            if self.markup {
                caps.push("body-markup".to_owned());
            }
            caps
        }

        #[allow(clippy::too_many_arguments)]
        async fn notify(
            &self,
            app_name: String,
            replaces_id: u32,
            _app_icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            _hints: HashMap<String, zbus::zvariant::OwnedVariant>,
            expire_timeout: i32,
        ) -> u32 {
            let sent = (
                app_name,
                replaces_id,
                summary,
                body,
                actions,
                expire_timeout,
            );
            self.seen.send(sent).unwrap();
            if self.hangs {
                std::future::pending::<()>().await;
            }
            1
        }
    }

    fn serve(bus: &TestBus, markup: bool, hangs: bool) -> (zbus::Connection, Receiver<Sent>) {
        let (seen, seen_rx) = mpsc::channel();
        let server = FakeServer {
            markup,
            hangs,
            seen,
        };
        let conn = (bus.builder())()
            .serve_at(PATH, server)
            .name(SERVICE)
            .build();
        (zbus::block_on(conn).unwrap(), seen_rx)
    }

    fn notify_fake_server(markup: bool, body: &str) -> Option<Sent> {
        let bus = TestBus::start()?;
        let (_server, seen) = serve(&bus, markup, false);
        let notifier = DesktopNotifier::default();
        notifier.notify_on(bus.builder(), LONG, LONG, "No group", body);
        // `notify_on` waited for the reply.
        let sent = seen.try_recv().unwrap();
        assert!(!notifier.is_sending());
        Some(sent)
    }

    #[test]
    fn sends_app_name_summary_and_body() {
        let Some(sent) = notify_fake_server(false, "A & B. Run: save <name>") else {
            return;
        };
        let expected = (
            "workspace-rs".to_owned(),
            0,
            "No group".to_owned(),
            "A & B. Run: save <name>".to_owned(),
            vec![],
            -1,
        );
        assert_eq!(sent, expected);
    }

    #[test]
    fn escapes_the_body_for_a_server_that_reads_markup() {
        let Some(sent) = notify_fake_server(true, "A & B. Run: save <name>") else {
            return;
        };
        assert_eq!(sent.3, "A &amp; B. Run: save &lt;name&gt;");
    }

    #[test]
    fn missing_server_or_bus_is_not_an_error() {
        let notifier = DesktopNotifier::default();
        let start = Instant::now();
        let nowhere = || Builder::address("unix:path=/nonexistent/bus");
        notifier.notify_on(nowhere, LONG, LONG, "s", "b");
        if let Some(bus) = TestBus::start() {
            notifier.notify_on(bus.builder(), LONG, LONG, "s", "b");
        }
        assert!(start.elapsed() < LONG);
        assert!(!notifier.is_sending());
    }

    #[test]
    fn hung_bus_costs_one_bounded_wait() {
        let silent = SilentBus::start();
        let notifier = DesktopNotifier::default();
        let wait = Duration::from_millis(200);
        let start = Instant::now();
        notifier.notify_on(silent.builder(), wait, LONG, "s", "b");
        assert!(start.elapsed() >= wait);
        assert!(start.elapsed() < LONG);
        // The first thread still hangs: the next call does not wait at all.
        let start = Instant::now();
        notifier.notify_on(silent.builder(), LONG, LONG, "s", "b");
        assert!(start.elapsed() < LONG);
        assert!(notifier.is_sending());
        // The bus goes away, and the thread ends.
        drop(silent);
        let deadline = Instant::now() + LONG;
        while notifier.is_sending() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn server_that_never_answers_is_given_up() {
        let Some(bus) = TestBus::start() else {
            return;
        };
        let (_server, _seen) = serve(&bus, false, true);
        let notifier = DesktopNotifier::default();
        let start = Instant::now();
        let call = Duration::from_millis(200);
        notifier.notify_on(bus.builder(), LONG, call, "s", "b");
        assert!(start.elapsed() < LONG);
        assert!(!notifier.is_sending());
    }

    #[test]
    fn latest_notification_is_sent_when_the_stuck_one_ends() {
        let Some(bus) = TestBus::start() else {
            return;
        };
        let (_server, seen) = serve(&bus, false, false);
        let silent = SilentBus::start();
        // The first connection hangs, later ones work.
        let (connecting_tx, connecting) = mpsc::channel();
        let first = AtomicBool::new(true);
        let (hung, working) = (silent.builder(), bus.builder());
        let connect = move || {
            if first.swap(false, Ordering::Relaxed) {
                connecting_tx.send(()).unwrap();
                hung()
            } else {
                working()
            }
        };
        let notifier = DesktopNotifier::default();
        notifier.notify_on(connect, Duration::from_millis(50), LONG, "stuck", "b");
        // On a busy machine the thread may start after that wait.
        connecting.recv_timeout(LONG).unwrap();
        notifier.notify_on(bus.builder(), LONG, LONG, "older", "b");
        notifier.notify_on(bus.builder(), LONG, LONG, "latest", "b");
        assert!(notifier.is_sending());
        assert!(seen.try_recv().is_err());

        drop(silent);
        assert_eq!(seen.recv_timeout(LONG).unwrap().2, "latest");
        // Nothing is left over, whether that thread has ended by now or not.
        notifier.notify_on(bus.builder(), LONG, LONG, "next", "b");
        assert_eq!(seen.recv_timeout(LONG).unwrap().2, "next");
        assert!(seen.try_recv().is_err());
    }
}
