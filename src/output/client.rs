//! One Wayland connection with one output-manager binding: proxies, event
//! dispatch and bounded waits. Used by the output thread and by fresh reads.

use std::collections::HashMap;
use std::ffi::{c_int, c_short, c_ulong};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use super::connect::by_deadline;
use super::tracker::{Feed, HeadEv, Tracker, TrackerOut};
use super::{lock, on_feed, transform_event, HeadPlan, Reply, Role, View};
use crate::events::{DaemonEvent, Shared};

/// The highest `zwlr_output_manager_v1` version this client knows.
const MANAGER_VERSION: u32 = 4;
/// Heads and modes have a `release` request from this version on.
const RELEASE_SINCE: u32 = 3;

pub(super) type Connect = Arc<dyn Fn() -> Result<Connection> + Send + Sync>;

pub(super) fn connect_to_env() -> Result<Connection> {
    Connection::connect_to_env().context("connecting to the Wayland display")
}

/// Where a binding's topology events go. The default leads nowhere: a fresh
/// read gets its own unused counter and no event queue.
#[derive(Default)]
pub(super) struct Link {
    pub shared: Shared,
    pub events: Option<Sender<DaemonEvent>>,
    pub view: Arc<Mutex<View>>,
    #[cfg(test)]
    pub hook: super::Hook,
}

impl Link {
    /// Tells the daemon that the head set changed. The generation has moved
    /// already.
    pub fn announce(&self) {
        if let Some(events) = &self.events {
            // No receiver: the daemon is ending, and so is this thread.
            let _ = events.send(DaemonEvent::Topology);
        }
    }
}

pub(super) struct State {
    role: Role,
    pub link: Link,
    pub tracker: Tracker,
    /// The last complete state.
    pub last: Option<TrackerOut>,
    /// The last configuration result, with that configuration's token.
    pub result: Option<(u32, Reply)>,
    manager: Option<ZwlrOutputManagerV1>,
    manager_finished: bool,
    /// A head was created or finished since the first complete state.
    pub changed: bool,
    /// `sync` requests without an answer.
    syncs: u32,
    /// Live proxies by protocol id. The tracker knows which mode belongs to
    /// which head; entries go when it drops theirs, because ids are reused.
    heads: HashMap<u32, ZwlrOutputHeadV1>,
    modes: HashMap<u32, ZwlrOutputModeV1>,
}

impl State {
    fn feed(&mut self, ev: HeadEv) {
        let feed = self.tracker.feed(ev);
        // The view first: whoever sees the new generation must also see that
        // a head change is under way.
        lock(&self.link.view).note(&feed);
        // The heads of the first state are no events: they were there before
        // this connection.
        if self.last.is_some() {
            self.changed |= matches!(feed, Feed::TopologyNow);
            if on_feed(self.role, &feed, &self.link.shared) {
                self.link.announce();
            }
        }
        if let Feed::Done(out) = feed {
            self.last = Some(out);
        }
    }

    /// Releases the proxies of head `id` and of its modes. Must run before
    /// the tracker forgets the head. Hyprland announces the end of a head
    /// before the end of its modes and reuses the ids.
    fn release_head(&mut self, id: u32) {
        for (m, _) in self.tracker.head_modes(id) {
            if let Some(mode) = self.modes.remove(&m) {
                release_mode(&mode);
            }
        }
        if let Some(head) = self.heads.remove(&id) {
            if head.version() >= RELEASE_SINCE {
                head.release();
            }
        }
    }
}

fn release_mode(mode: &ZwlrOutputModeV1) {
    if mode.version() >= RELEASE_SINCE {
        mode.release();
    }
}

pub(super) struct Client {
    conn: Connection,
    queue: EventQueue<State>,
    pub state: State,
}

impl Client {
    /// Connects, binds the output manager and waits for its first `done`,
    /// all before `deadline`.
    pub fn open(connect: Connect, role: Role, link: Link, deadline: Instant) -> Result<Self> {
        let conn = by_deadline(deadline, move || connect())?;
        let mut client = Client::new(conn, role, link);
        while client.state.last.is_none() {
            // The answer to the first `sync` comes after every global.
            if client.state.syncs == 0 && client.state.manager.is_none() {
                bail!("the compositor does not offer zwlr_output_manager_v1");
            }
            if Instant::now() >= deadline {
                bail!("the compositor did not report its outputs in time");
            }
            client.step(deadline, None)?;
        }
        Ok(client)
    }

    /// The connector and key of every monitor in the last complete state.
    pub fn monitors(&self) -> Vec<(String, String)> {
        let last = self.state.last.iter();
        last.flat_map(|l| &l.snapshot.heads)
            .map(|h| (h.connector.clone(), h.key.clone()))
            .collect()
    }

    /// Waits until the compositor has handled everything sent so far, and
    /// takes in what it sent before that.
    pub fn roundtrip(&mut self, deadline: Instant) -> Result<()> {
        self.sync();
        while self.state.syncs > 0 {
            if Instant::now() >= deadline {
                bail!("the compositor did not answer in time");
            }
            self.step(deadline, None)?;
        }
        Ok(())
    }

    /// Asks for a sign that everything sent so far was handled, see
    /// [`Client::received`].
    pub fn sync(&mut self) {
        self.conn.display().sync(&self.queue.handle(), ());
        self.state.syncs += 1;
    }

    /// Every [`Client::sync`] was answered.
    pub fn received(&self) -> bool {
        self.state.syncs == 0
    }

    /// Queues the first requests; nothing is sent or read yet.
    fn new(conn: Connection, role: Role, link: Link) -> Self {
        let queue = conn.new_event_queue();
        // The registry handler binds the manager as soon as it is announced.
        conn.display().get_registry(&queue.handle(), ());
        let mut client = Client {
            conn,
            queue,
            state: State {
                role,
                link,
                tracker: Tracker::new(),
                last: None,
                result: None,
                manager: None,
                manager_finished: false,
                changed: false,
                syncs: 0,
                heads: HashMap::new(),
                modes: HashMap::new(),
            },
        };
        client.sync();
        client
    }

    /// Sends what is queued, waits until the compositor or `wake` has
    /// something or `deadline` passes, and handles the events that arrived.
    /// Returns whether `wake` is readable (or closed); a return for no
    /// reason is possible. An error means the connection is unusable.
    pub fn step(&mut self, deadline: Instant, wake: Option<BorrowedFd<'_>>) -> Result<bool> {
        self.dispatch()?;
        let flushed = self.flush()?;
        // `None`: events are queued already; the next call handles them.
        let Some(guard) = self.queue.prepare_read() else {
            return Ok(false);
        };
        let interest = if flushed { POLLIN } else { POLLIN | POLLOUT };
        let mut fds = [
            PollFd::new(guard.connection_fd().as_raw_fd(), interest),
            // poll(2) ignores negative descriptors.
            PollFd::new(wake.map_or(-1, |w| w.as_raw_fd()), POLLIN),
        ];
        poll_until(&mut fds, deadline)?;
        // Anything but POLLOUT: data, or an error that `read` reports.
        if fds[0].revents & !POLLOUT != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => {
                    // Handle what came before the error, then report it.
                    let _ = self.dispatch();
                    return Err(e).context("lost the Wayland connection");
                }
            }
        } else {
            drop(guard);
        }
        self.dispatch()?;
        Ok(fds[1].revents != 0)
    }

    fn dispatch(&mut self) -> Result<()> {
        self.queue
            .dispatch_pending(&mut self.state)
            .context("handling Wayland events")?;
        if self.state.manager_finished {
            bail!("the compositor ended the output manager");
        }
        Ok(())
    }

    /// Sends queued requests without waiting. False when the socket is full
    /// and some remain.
    pub fn flush(&self) -> Result<bool> {
        match self.queue.flush() {
            Ok(()) => Ok(true),
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e).context("lost the Wayland connection"),
        }
    }

    /// Starts a configuration with every head of `plan` that is to be
    /// enabled. Nothing takes effect yet, and destroying the configuration
    /// drops it; [`Client::commit`] completes it. `None`, with nothing sent,
    /// when an object is gone or this binding is read-only.
    pub fn configure(
        &self,
        plan: &[HeadPlan],
        serial: u32,
        token: u32,
    ) -> Option<ZwlrOutputConfigurationV1> {
        let state = &self.state;
        if state.role != Role::Persistent {
            return None;
        }
        let known = plan.iter().all(|h| match h {
            HeadPlan::Disable { head } => state.heads.contains_key(head),
            HeadPlan::Enable { head, settings } => {
                let mode = settings.as_ref().map(|s| s.mode);
                state.heads.contains_key(head) && mode.is_none_or(|m| state.modes.contains_key(&m))
            }
        });
        let manager = state.manager.as_ref().filter(|_| known)?;
        let qh = self.queue.handle();
        let config = manager.create_configuration(serial, &qh, token);
        for h in plan {
            if let HeadPlan::Enable { head, settings } = h {
                let set = config.enable_head(&state.heads[head], &qh, ());
                if let Some(s) = settings {
                    set.set_mode(&state.modes[&s.mode]);
                    set.set_position(s.position.0, s.position.1);
                    set.set_transform(s.transform.to_wl());
                    set.set_scale(s.scale);
                }
            }
        }
        Some(config)
    }

    /// Adds the heads of `plan` that are to be disabled, applies the
    /// configuration and flushes. Hyprland turns an output off as soon as it
    /// receives `disable_head`, and destroying the configuration does not
    /// undo that, so there is no way back from here. `plan` must be the one
    /// `config` was started with, with no event handled since.
    pub fn commit(&self, config: &ZwlrOutputConfigurationV1, plan: &[HeadPlan]) -> Result<()> {
        for h in plan {
            if let HeadPlan::Disable { head } = h {
                config.disable_head(&self.state.heads[head]);
            }
        }
        config.apply();
        self.flush().map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// poll(2)
// ---------------------------------------------------------------------------

// Values from <poll.h> on Linux.
const POLLIN: c_short = 0x1;
const POLLOUT: c_short = 0x4;

/// `struct pollfd` from <poll.h>.
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

impl PollFd {
    fn new(fd: c_int, events: c_short) -> Self {
        PollFd {
            fd,
            events,
            revents: 0,
        }
    }
}

extern "C" {
    /// poll(2), from the libc that std links anyway. No direct dependency
    /// exposes it, and std has no wait on two descriptors with a timeout.
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// Waits until a descriptor is ready or `deadline` passes. A signal ends the
/// wait early with nothing ready.
fn poll_until(fds: &mut [PollFd], deadline: Instant) -> Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    // Rounded up, so that the last millisecond is not a busy loop.
    let ms = c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(c_int::MAX);
    // SAFETY: the pointer and the count describe `fds`, which is borrowed
    // mutably for the whole call, and `PollFd` has the layout of the C
    // struct. poll(2) writes nothing but the `revents` fields. The
    // descriptors stay open during the call: the callers hold borrows of
    // their owners. A bad one would only be reported as POLLNVAL.
    let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, ms) };
    if n >= 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == ErrorKind::Interrupted {
        // `revents` is unspecified after an error.
        fds.iter_mut().for_each(|f| f.revents = 0);
        return Ok(());
    }
    Err(e).context("poll")
}

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ZwlrOutputManagerV1::interface().name && state.manager.is_none() {
                state.manager = Some(registry.bind(name, version.min(MANAGER_VERSION), qh, ()));
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.syncs -= 1;
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_manager_v1::Event as E;
        match event {
            E::Head { head } => {
                let id = head.id().protocol_id();
                state.release_head(id);
                state.heads.insert(id, head);
                state.feed(HeadEv::New(id));
            }
            E::Done { serial } => state.feed(HeadEv::Done(serial)),
            E::Finished => state.manager_finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for State {
    fn event(
        state: &mut Self,
        head: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event as E;
        let id = head.id().protocol_id();
        let ev = match event {
            E::Name { name } => HeadEv::Name(id, name),
            E::Make { make } => HeadEv::Make(id, make),
            E::Model { model } => HeadEv::Model(id, model),
            E::SerialNumber { serial_number } => HeadEv::Serial(id, serial_number),
            E::Enabled { enabled } => HeadEv::Enabled(id, enabled != 0),
            E::Mode { mode } => {
                let m = mode.id().protocol_id();
                state.modes.insert(m, mode);
                HeadEv::Mode(id, m)
            }
            E::CurrentMode { mode } => HeadEv::CurrentMode(id, mode.id().protocol_id()),
            E::Position { x, y } => HeadEv::Position(id, x, y),
            E::Transform { transform } => match transform_event(id, transform) {
                Some(ev) => ev,
                None => return,
            },
            E::Scale { scale } => HeadEv::Scale(id, scale),
            E::Finished => {
                state.release_head(id);
                HeadEv::Finished(id)
            }
            _ => return,
        };
        state.feed(ev);
    }

    event_created_child!(State, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for State {
    fn event(
        state: &mut Self,
        mode: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_mode_v1::Event as E;
        let m = mode.id().protocol_id();
        let ev = match event {
            E::Size { width, height } => HeadEv::ModeSize(m, width, height),
            E::Refresh { refresh } => HeadEv::ModeRefresh(m, refresh),
            E::Preferred => HeadEv::ModePreferred(m),
            E::Finished => {
                state.modes.remove(&m);
                release_mode(mode);
                HeadEv::ModeFinished(m)
            }
            _ => return,
        };
        state.feed(ev);
    }
}

/// The user data is the configuration's token.
impl Dispatch<ZwlrOutputConfigurationV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        &token: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_configuration_v1::Event as E;
        let reply = match event {
            E::Succeeded => Reply::Succeeded,
            E::Failed => Reply::Failed,
            E::Cancelled => Reply::Cancelled,
            _ => return,
        };
        state.result = Some((token, reply));
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrOutputConfigurationHeadV1,
        _: zwlr_output_configuration_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn step_sends_the_rest_once_a_full_socket_has_room() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let mut client = Client::new(conn.clone(), Role::Verify, Link::default());
        while client.flush().unwrap() {
            conn.display().sync(&client.queue.handle(), ());
        }
        // The other side makes room but never answers, so only the room can
        // end the wait.
        let start = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                while theirs.read(&mut [0; 4096]).is_ok() {}
            });
            client.step(start + Duration::from_secs(20), None).unwrap();
        });
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(client.flush().unwrap());
    }
}
