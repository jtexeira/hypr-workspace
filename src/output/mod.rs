//! wlr-output-management client.
//!
//! [`spawn`] connects, waits for the first complete state and starts the
//! output thread. That thread owns the long-lived ("persistent") manager
//! binding, reports heads that come and go, and is the only place that ever
//! creates a configuration. [`OutputHandle`] is the daemon's end.
//!
//! Hyprland keeps what a connection applied until that connection closes, so
//! the thread replaces its own to make it forget (`release`).
//!
//! The persistent binding's own snapshot goes stale after an apply
//! (Hyprland sends it no update), so it is used only for the set of
//! connectors, the head and mode objects and the `done` serial. Live state
//! always comes from [`read_heads`], which opens a short-lived second
//! connection. Those reads run on the caller's thread, never on the output
//! thread, so the generation keeps moving while one is in progress.
//!
//! Every wait is bounded. The two locks ([`Shared`]'s and the one around
//! [`View`]) are each held for a few assignments only and never together.

mod client;
pub(crate) mod connect;
pub mod tracker;

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use wayland_client::protocol::wl_output;
use wayland_client::WEnum;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_configuration_v1::ZwlrOutputConfigurationV1;

use crate::events::{ApplyOutcome, DaemonEvent, Outputs, Release, Released, Shared, Unread};
use crate::model::{Mode, Snapshot, Transform};
use crate::plan::{differences, head_matches, leave_shown, HeadTarget, HeadsTarget};
use client::{Client, Connect, Link};
use tracker::{Feed, HeadEv, Tracker};

/// Translates a head's `transform` event into [`HeadEv::Transform`].
///
/// A value this crate does not know (`WEnum::Unknown`, or a
/// `wl_output::Transform` variant newer than [`Transform::from_wl`] knows)
/// is logged at warn level and dropped: no event reaches the tracker, so
/// the head keeps its previous transform (`Normal` if it never had one).
/// Verification can then compare against that stale value; this only
/// happens if a compositor sends a transform outside `wl_output`'s 0..=7.
pub fn transform_event(head: u32, raw: WEnum<wl_output::Transform>) -> Option<HeadEv> {
    let known = match raw {
        WEnum::Value(t) => Transform::from_wl(t),
        WEnum::Unknown(_) => None,
    };
    if known.is_none() {
        log::warn!("head {head}: unknown transform {raw:?}, keeping the previous one");
    }
    known.map(|t| HeadEv::Transform(head, t))
}

/// What a manager binding is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The output thread's long-lived binding: source of topology events,
    /// and the only one that creates configurations.
    Persistent,
    /// A short-lived read-only binding ([`read_heads`]).
    Verify,
}

/// Bumps the generation for a topology event of the persistent binding and
/// returns true when `DaemonEvent::Topology` must be sent.
fn on_feed(role: Role, feed: &Feed, shared: &Shared) -> bool {
    let topology = role == Role::Persistent && matches!(feed, Feed::TopologyNow);
    if topology {
        shared.bump();
    }
    topology
}

/// What the persistent binding last said, for the threads that call
/// [`OutputHandle`].
#[derive(Debug, Default)]
struct View {
    /// A head was created or finished and the `done` has not arrived yet.
    pending: bool,
    /// The connection is gone; it never comes back.
    lost: bool,
    connectors: BTreeSet<String>,
}

impl View {
    /// Takes in what one event of the persistent binding produced.
    fn note(&mut self, feed: &Feed) {
        match feed {
            Feed::Nothing => {}
            Feed::TopologyNow => self.pending = true,
            Feed::Done(out) => {
                self.pending = false;
                self.connectors = connectors(&out.snapshot);
            }
        }
    }

    /// Fresh reads can be trusted: connected, and no head change under way.
    fn settled(&self) -> bool {
        !self.pending && !self.lost
    }
}

fn connectors(snap: &Snapshot) -> BTreeSet<String> {
    snap.heads.iter().map(|h| h.connector.clone()).collect()
}

/// Passes a fresh read on only if the persistent binding is settled and
/// sees the same connectors.
fn accept_read(view: &View, read: Snapshot) -> Result<Snapshot, Unread> {
    if !view.settled() {
        Err(Unread::Unsettled)
    } else if connectors(&read) != view.connectors {
        Err(Unread::Unannounced)
    } else {
        Ok(read)
    }
}

/// One entry per connected head, in snapshot order. Errors if a connected
/// head is missing from `heads` (sending that would be a protocol error,
/// `unconfigured_head`) or if two connected heads share a connector name.
/// Targets for heads that are not connected are left out.
fn config_entries(
    snap: &Snapshot,
    heads: &HeadsTarget,
) -> Result<Vec<(String, HeadTarget)>, String> {
    let mut entries: Vec<(String, HeadTarget)> = Vec::with_capacity(snap.heads.len());
    for h in &snap.heads {
        let c = &h.connector;
        if entries.last().is_some_and(|(prev, _)| prev == c) {
            return Err(format!("two heads are named {c:?}"));
        }
        let target = heads
            .get(c)
            .ok_or_else(|| format!("connected head {c} has no target"))?;
        entries.push((c.clone(), target.clone()));
    }
    Ok(entries)
}

/// The offered mode with the wanted size and refresh. A head can list the
/// same mode twice; the preferred one wins, then the first.
fn choose_mode(offered: &[(u32, Mode)], want: &Mode) -> Option<u32> {
    let same = |m: &Mode| {
        (m.width, m.height, m.refresh_mhz) == (want.width, want.height, want.refresh_mhz)
    };
    let mut matching = offered.iter().filter(|(_, m)| same(m));
    let first = matching.clone().next();
    matching
        .find(|(_, m)| m.preferred)
        .or(first)
        .map(|&(id, _)| id)
}

/// One head of a configuration, with protocol ids resolved.
#[derive(Debug, Clone, PartialEq)]
enum HeadPlan {
    Disable {
        head: u32,
    },
    /// Without `settings` the head only stays on, or comes on with what the
    /// compositor gives it.
    Enable {
        head: u32,
        settings: Option<Settings>,
    },
}

impl HeadPlan {
    fn keep_on(head: u32) -> Self {
        HeadPlan::Enable {
            head,
            settings: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Settings {
    mode: u32,
    position: (i32, i32),
    scale: f64,
    transform: Transform,
}

/// Resolves `heads` to the persistent binding's objects. Errors, so that
/// nothing is sent, when [`config_entries`] does, when no connected head
/// would stay enabled, or when a head does not offer its target mode.
fn plan_heads(
    tracker: &Tracker,
    snap: &Snapshot,
    heads: &HeadsTarget,
) -> Result<Vec<HeadPlan>, String> {
    let entries = config_entries(snap, heads)?;
    if !entries.iter().any(|(_, t)| t.is_on()) {
        return Err("the target leaves no connected head enabled".into());
    }
    let mut plan = Vec::with_capacity(entries.len());
    for (c, target) in entries {
        let head = tracker
            .head_id(&c)
            .ok_or_else(|| format!("head {c} is gone"))?;
        plan.push(match target {
            HeadTarget::Disabled => HeadPlan::Disable { head },
            HeadTarget::AsIs { .. } => HeadPlan::keep_on(head),
            HeadTarget::Enabled {
                mode,
                position,
                scale,
                transform,
            } => HeadPlan::Enable {
                head,
                settings: Some(Settings {
                    mode: choose_mode(&tracker.head_modes(head), &mode).ok_or_else(|| {
                        format!(
                            "{c} does not offer {}x{} at {} mHz",
                            mode.width, mode.height, mode.refresh_mhz
                        )
                    })?,
                    position,
                    scale,
                    transform,
                }),
            },
        });
    }
    Ok(plan)
}

/// A run may only apply while the generation it started from is current and
/// no head change is under way.
fn is_stale(generation: u64, run_gen: u64, pending_topology: bool) -> bool {
    generation != run_gen || pending_topology
}

/// The output thread's answer to one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    Succeeded,
    /// A release that ended with heads still held on.
    KeptOn,
    Failed,
    Cancelled,
    /// Sent, but the compositor did not answer in time. For a release: it did
    /// not say that it was done.
    NoResult,
    Stale,
}

/// The answer to the configuration `token`, once there is one: the
/// compositor's result, or [`Reply::NoResult`] from `deadline` on.
fn settle(
    token: u32,
    result: Option<(u32, Reply)>,
    now: Instant,
    deadline: Instant,
) -> Option<Reply> {
    match result {
        Some((t, reply)) if t == token => Some(reply),
        _ if now >= deadline => Some(Reply::NoResult),
        _ => None,
    }
}

/// Every connected head has a target and shows it, and every head with a
/// target is connected.
fn shows_target(snap: &Snapshot, heads: &HeadsTarget) -> bool {
    heads
        .keys()
        .all(|c| snap.heads.iter().any(|h| &h.connector == c))
        && snap
            .heads
            .iter()
            .all(|h| heads.get(&h.connector).is_some_and(|t| head_matches(h, t)))
}

/// Turns the thread's answer into the outcome. `read` (a fresh read) runs
/// only when a configuration may have taken effect.
fn outcome(
    reply: Reply,
    heads: &HeadsTarget,
    read: impl FnOnce() -> Result<Snapshot>,
) -> ApplyOutcome {
    let sent_ok = match reply {
        Reply::Failed | Reply::KeptOn => return ApplyOutcome::Failed,
        Reply::Cancelled => return ApplyOutcome::Cancelled,
        Reply::Stale => return ApplyOutcome::Stale,
        Reply::Succeeded => true,
        Reply::NoResult => false,
    };
    match read() {
        Ok(snap) if shows_target(&snap, heads) => ApplyOutcome::Verified,
        Ok(snap) if sent_ok => {
            log::debug!("apply: {}", differences(&snap, heads));
            ApplyOutcome::Mismatch(snap)
        }
        Ok(snap) => {
            log::debug!("apply: {}", differences(&snap, heads));
            log::warn!("apply: no result in time, and the outputs do not show the target");
            ApplyOutcome::Timeout
        }
        Err(e) => {
            log::warn!("apply: cannot check the result: {e:#}");
            ApplyOutcome::Timeout
        }
    }
}

/// How long the output thread sleeps when nothing happens. Requests and
/// events wake it at once; this only keeps its wait bounded.
const IDLE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 5 });
/// How long a persistent connection may take, up to its first complete state:
/// the one of [`spawn`], and each one that replaces another.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 5 });
/// Extra time [`OutputHandle`] gives the thread past the thread's own
/// deadlines.
const REPLY_GRACE: Duration = Duration::from_secs(1);

/// A place where a test can act on the output thread.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    /// The request is taken, and nothing has been looked at.
    Start,
    /// The configuration is built and passed the first stale check.
    BetweenChecks,
    /// The persistent connection is closed, and the next one is not open.
    Disconnected,
    /// The configuration that resets the outputs is sent.
    Resetting,
}

#[cfg(test)]
#[derive(Clone, Default)]
struct Hook(Arc<Mutex<Option<TestAction>>>);

#[cfg(test)]
type TestAction = (Point, Box<dyn FnOnce() + Send>);

#[cfg(test)]
impl Hook {
    /// Runs `action` the next time the output thread reaches `point`.
    fn set(&self, point: Point, action: impl FnOnce() + Send + 'static) {
        *lock(&self.0) = Some((point, Box::new(action)));
    }

    fn reach(&self, point: Point) {
        let action = lock(&self.0).take_if(|(p, _)| *p == point);
        if let Some((_, action)) = action {
            action();
        }
    }
}

/// Makes the compositor draw a frame. Hyprland only notes a configuration,
/// and works it out and confirms it with the next frame of any monitor. On a
/// still screen, such as a locked one, there may be none for a long time.
///
/// The output thread calls it once for each configuration, after the
/// compositor has taken that, so it must return soon.
pub type Redraw = Box<dyn Fn() + Send>;

type ReadHeads = Arc<dyn Fn(Duration) -> Result<Snapshot> + Send + Sync>;

/// One call on its way to the output thread.
struct Request {
    ask: Ask,
    run_gen: u64,
    /// Nothing is sent after this: the caller may have given up by then.
    start_by: Instant,
    /// Dropped without an answer when the connection is lost, but only after
    /// the view says so.
    reply: Sender<Reply>,
}

enum Ask {
    Apply(HeadsTarget),
    Release(Release),
}

/// A configuration that was applied and has no result yet.
struct Flight {
    token: u32,
    config: ZwlrOutputConfigurationV1,
    deadline: Instant,
    /// The [`Redraw`] is still to come.
    undrawn: bool,
}

/// The daemon's end of the output thread. Dropping it ends the thread.
pub struct OutputHandle {
    requests: Sender<Request>,
    /// One byte here wakes the thread.
    wake: UnixStream,
    view: Arc<Mutex<View>>,
    read: ReadHeads,
    timeout: Duration,
    #[cfg(test)]
    hook: Hook,
}

impl OutputHandle {
    /// Sends the thread a request and waits for the answer, up to `limit`
    /// after the time it has to start.
    fn ask(&self, ask: Ask, run_gen: u64, limit: Duration) -> Reply {
        let (reply, answer) = mpsc::channel();
        let request = Request {
            ask,
            run_gen,
            start_by: Instant::now() + self.timeout,
            reply,
        };
        if self.requests.send(request).is_err() {
            return Reply::Failed;
        }
        // The request is queued before the wake-up, and the thread empties
        // the socket before it looks at the queue, so no request is missed.
        // A full socket means a wake-up is already waiting there.
        let _ = (&self.wake).write(&[1]);
        match answer.recv_timeout(self.timeout + limit + REPLY_GRACE) {
            Ok(reply) => reply,
            Err(RecvTimeoutError::Timeout) => Reply::NoResult,
            Err(RecvTimeoutError::Disconnected) => Reply::Failed,
        }
    }
}

impl Outputs for OutputHandle {
    fn snapshot(&self) -> Result<Snapshot, Unread> {
        if !lock(&self.view).settled() {
            return Err(Unread::Unsettled);
        }
        match (self.read)(self.timeout) {
            Ok(read) => accept_read(&lock(&self.view), read),
            Err(e) => {
                log::warn!("reading the outputs failed: {e:#}");
                Err(Unread::Unsettled)
            }
        }
    }

    fn apply(&self, heads: &HeadsTarget, shown: Option<&Snapshot>, run_gen: u64) -> ApplyOutcome {
        // The check must not look at their settings either: with automatic
        // positions they can move when another head goes on or off.
        let heads = match shown {
            Some(live) => &leave_shown(heads, live),
            None => heads,
        };
        let reply = self.ask(Ask::Apply(heads.clone()), run_gen, self.timeout);
        outcome(reply, heads, || (self.read)(self.timeout))
    }

    fn release(&self, how: &Release, run_gen: u64) -> Released {
        // Two connections and a read at most, and one result.
        let limit = 3 * CONNECT_TIMEOUT + self.timeout;
        match (self.ask(Ask::Release(how.clone()), run_gen, limit), how) {
            (Reply::Succeeded, _) => Released::Clear,
            (Reply::KeptOn, _) => Released::KeptOn,
            (Reply::NoResult, Release::Reset(_)) => Released::Unconfirmed,
            _ => Released::NotDone,
        }
    }
}

/// Connects to the compositor, waits for the first complete state and starts
/// the output thread. `verify_timeout` bounds each of: a fresh read, the wait
/// for an apply to start, and the wait for its result.
///
/// The heads found at startup are no topology events: the daemon's startup run
/// covers them. When the connection is lost later, or a release cannot open
/// the next one, the thread sends [`DaemonEvent::Fatal`] and ends; from then
/// on `snapshot` fails, `apply` returns `Failed` and `release` returns `NotDone`.
///
/// `redraw` is for a compositor that takes over a configuration only with the
/// next frame it draws, see [`Redraw`].
pub fn spawn(
    shared: Shared,
    events: Sender<DaemonEvent>,
    redraw: Redraw,
    verify_timeout: Duration,
) -> Result<OutputHandle> {
    spawn_with(
        Arc::new(client::connect_to_env),
        Arc::new(read_heads),
        shared,
        events,
        redraw,
        Limits {
            result: verify_timeout,
            connect: CONNECT_TIMEOUT,
        },
    )
}

/// The output thread's own deadlines.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// For the result of a configuration.
    result: Duration,
    /// For a persistent connection.
    connect: Duration,
}

fn spawn_with(
    connect: Connect,
    read: ReadHeads,
    shared: Shared,
    events: Sender<DaemonEvent>,
    redraw: Redraw,
    limits: Limits,
) -> Result<OutputHandle> {
    let view = Arc::new(Mutex::new(View::default()));
    let link = Link {
        shared,
        events: Some(events.clone()),
        view: Arc::clone(&view),
        #[cfg(test)]
        hook: Hook::default(),
    };
    #[cfg(test)]
    let hook = link.hook.clone();
    let start_by = Instant::now() + limits.connect;
    let client = Client::open(Arc::clone(&connect), Role::Persistent, link, start_by)?;

    let (requests, queue) = mpsc::channel();
    let (wake, woken) = UnixStream::pair().context("creating the wake-up socket")?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    let handle = OutputHandle {
        requests,
        wake,
        view: Arc::clone(&view),
        read,
        timeout: limits.result,
        #[cfg(test)]
        hook,
    };
    thread::Builder::new()
        .name("outputs".into())
        .spawn(move || {
            // Owned here and not by `serve`, so that an error or a panic
            // there does not drop it.
            let mut current = None;
            let run = AssertUnwindSafe(|| {
                serve(
                    client,
                    &connect,
                    &queue,
                    &woken,
                    &mut current,
                    &redraw,
                    limits,
                )
            });
            let end =
                catch_unwind(run).unwrap_or_else(|_| Err(anyhow!("the output thread panicked")));
            if let Err(e) = end {
                // First the flag: the drops release the waiting callers, and
                // those must not see a live connection any more.
                lock(&view).lost = true;
                drop(current);
                drop(queue);
                let _ = events.send(DaemonEvent::Fatal(format!("outputs: {e:#}")));
            }
        })
        .context("starting the output thread")?;
    Ok(handle)
}

/// The output thread's loop. Returns `Ok` when the handle is gone and an
/// error when the connection is. `current` holds the request in progress
/// until it is answered. The compositor's events keep being handled
/// while an apply waits for its result.
fn serve(
    mut client: Client,
    connect: &Connect,
    queue: &Receiver<Request>,
    woken: &UnixStream,
    current: &mut Option<Request>,
    redraw: &Redraw,
    limits: Limits,
) -> Result<()> {
    let mut token = 0;
    let mut flight: Option<Flight> = None;
    loop {
        if let Some(f) = &flight {
            let now = Instant::now();
            if let Some(reply) = settle(f.token, client.state.result, now, f.deadline) {
                f.config.destroy();
                flight = None;
                answer(current, reply);
            }
        }
        if let Some(f) = flight.as_mut().filter(|f| f.undrawn && client.received()) {
            f.undrawn = false;
            redraw();
        }
        while flight.is_none() {
            match queue.try_recv() {
                Ok(request) => {
                    token += 1;
                    let request = current.insert(request);
                    let begun = match &request.ask {
                        Ask::Apply(heads) => begin(&mut client, request, heads, token, limits)?,
                        Ask::Release(how) => {
                            let reply;
                            (client, reply) =
                                release(client, connect, how, request, token, redraw, limits)?;
                            Err(reply)
                        }
                    };
                    match begun {
                        Ok(sent) => flight = Some(sent),
                        Err(reply) => answer(current, reply),
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let idle = Instant::now() + IDLE_WAIT;
        let until = flight.as_ref().map_or(idle, |f| f.deadline.min(idle));
        if client.step(until, Some(woken.as_fd()))? && !drain(woken) {
            return Ok(());
        }
    }
}

fn answer(current: &mut Option<Request>, reply: Reply) {
    if let Some(request) = current.take() {
        // No receiver: the caller has given up.
        let _ = request.reply.send(reply);
    }
}

/// Empties the wake-up socket. False when the other end is closed.
fn drain(mut woken: &UnixStream) -> bool {
    let mut buf = [0; 64];
    loop {
        match woken.read(&mut buf) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // `WouldBlock`: empty.
            Err(_) => return true,
        }
    }
}

/// Why a request that waited in the queue may not start any more.
fn refusal(client: &mut Client, request: &Request) -> Result<Option<Reply>> {
    #[cfg(test)]
    client.state.link.hook.reach(Point::Start);
    // Take in what the compositor has already sent, so that every check sees
    // it. This does not wait.
    client.step(Instant::now(), None)?;
    if Instant::now() > request.start_by {
        log::error!("request refused: it waited too long to start");
        return Ok(Some(Reply::Failed));
    }
    Ok(stale(client, request).then_some(Reply::Stale))
}

fn stale(client: &Client, request: &Request) -> bool {
    is_stale(
        client.state.link.shared.generation(),
        request.run_gen,
        client.state.tracker.pending_topology(),
    )
}

/// Checks one request and sends its configuration, or returns the answer
/// when nothing may be applied. The outer error means the connection is lost.
fn begin(
    client: &mut Client,
    request: &Request,
    heads: &HeadsTarget,
    token: u32,
    limits: Limits,
) -> Result<Result<Flight, Reply>> {
    if let Some(reply) = refusal(client, request)? {
        return Ok(Err(reply));
    }
    let refuse = |why: &str| {
        log::error!("apply refused: {why}");
        Ok(Err(Reply::Failed))
    };
    let state = &client.state;
    let Some(live) = &state.last else {
        return refuse("no head state yet");
    };
    let plan = match plan_heads(&state.tracker, &live.snapshot, heads) {
        Ok(plan) => plan,
        Err(why) => return refuse(&why),
    };
    let Some(config) = client.configure(&plan, live.serial, token) else {
        return refuse("a head or mode object is gone");
    };
    #[cfg(test)]
    state.link.hook.reach(Point::BetweenChecks);
    if stale(client, request) {
        config.destroy();
        return Ok(Err(Reply::Stale));
    }
    // From here on outputs change, so nothing may come in between.
    client.commit(&config, &plan)?;
    client.sync();
    Ok(Ok(Flight {
        token,
        config,
        deadline: Instant::now() + limits.result,
        undrawn: true,
    }))
}

/// Makes the compositor forget what it holds for this process. Hyprland keeps
/// the settings of a connection until it closes, and the first connection that
/// has any for a connector wins, so the connection is replaced.
///
/// A reset replaces it once more, so that nothing is held on. It does not when
/// the compositor's own rules could then turn off a panel or leave every head
/// off, nor when their return was not confirmed.
fn release(
    mut client: Client,
    connect: &Connect,
    how: &Release,
    request: &Request,
    token: u32,
    redraw: &Redraw,
    limits: Limits,
) -> Result<(Client, Reply)> {
    if let Some(reply) = refusal(&mut client, request)? {
        return Ok((client, reply));
    }
    client = replace(client, connect, limits)?;
    let Release::Reset(panels) = how else {
        return Ok((client, Reply::Succeeded));
    };
    if stale(&client, request) {
        return Ok((client, Reply::Stale));
    }
    let live = client.state.last.as_ref().context("no head state")?;
    let kept = kept_on(&live.snapshot, panels);
    if kept.is_empty() {
        return Ok((client, Reply::Succeeded));
    }
    if !reset(&mut client, &kept, token, redraw, limits)? {
        return Ok((client, Reply::NoResult));
    }
    let keeps_panels = kept.iter().any(|c| panels.contains(c));
    if keeps_panels || !lit_without(connect, &kept, limits) {
        return Ok((client, Reply::KeptOn));
    }
    client = replace(client, connect, limits)?;
    Ok((client, Reply::Succeeded))
}

/// The heads that a reset keeps on, while the compositor's own rules decide
/// about the others: one that is no panel. The rules can turn a panel off, and
/// the run has to see that, because the panel policy turns it on again. With
/// only panels on, that policy wants all of them.
fn kept_on(live: &Snapshot, panels: &BTreeSet<String>) -> BTreeSet<String> {
    let on: Vec<_> = live.heads.iter().filter(|h| h.enabled).collect();
    match on.iter().find(|h| !panels.contains(&h.connector)) {
        Some(one) => [one.connector.clone()].into(),
        None => on.iter().map(|h| h.connector.clone()).collect(),
    }
}

/// Some other head is on than the ones in `kept`, so the compositor's own
/// rules keep it on. False if that cannot be read.
fn lit_without(connect: &Connect, kept: &BTreeSet<String>, limits: Limits) -> bool {
    match read_heads_via(Arc::clone(connect), limits.connect) {
        Ok(live) => {
            let mut on = live.heads.iter().filter(|h| h.enabled);
            on.any(|h| !kept.contains(&h.connector))
        }
        Err(e) => {
            log::warn!("reading the outputs after a reset failed: {e:#}");
            false
        }
    }
}

/// Closes the persistent connection and opens the next one. Its heads are no
/// events, but if they are not the same ones as before, or if one came or went
/// in between, that is one: the generation moves and the daemon is told.
fn replace(mut client: Client, connect: &Connect, limits: Limits) -> Result<Client> {
    let deadline = Instant::now() + limits.connect;
    let open = |role, link| {
        Client::open(Arc::clone(connect), role, link, deadline)
            .context("connecting to the compositor again")
    };
    // Sees what happens while there is no persistent connection.
    let mut watch = open(Role::Verify, Link::default())?;
    client.roundtrip(deadline)?;
    let before = client.monitors();

    let link = std::mem::take(&mut client.state.link);
    lock(&link.view).pending = true;
    #[cfg(test)]
    let hook = link.hook.clone();
    // Before the next connection exists: if the compositor worked out its
    // rules while both are open, the settings of this one would win.
    drop(client);
    #[cfg(test)]
    hook.reach(Point::Disconnected);
    let mut client = open(Role::Persistent, link)?;
    // The compositor can come to the first requests of the new connection
    // before it sees that the old one is closed, but not to these.
    client.roundtrip(deadline)?;
    watch.roundtrip(deadline)?;

    if watch.state.changed || client.monitors() != before {
        client.state.link.shared.bump();
        client.state.link.announce();
    }
    Ok(client)
}

/// Makes the compositor work out its own rules for every output, with nothing
/// of this process on top except that `kept` stays on. The other heads are
/// left out, because `disable_head` would hold them off; Hyprland accepts
/// that. `false` when the compositor did not say that it is done.
fn reset(
    client: &mut Client,
    kept: &BTreeSet<String>,
    token: u32,
    redraw: &Redraw,
    limits: Limits,
) -> Result<bool> {
    let state = &client.state;
    let serial = state.last.as_ref().context("no head state")?.serial;
    let heads = kept.iter().filter_map(|c| state.tracker.head_id(c));
    let plan: Vec<HeadPlan> = heads.map(HeadPlan::keep_on).collect();
    let config = client.configure(&plan, serial, token);
    let config = config.context("a head object is gone")?;
    client.commit(&config, &plan)?;
    client.sync();
    #[cfg(test)]
    client.state.link.hook.reach(Point::Resetting);
    let deadline = Instant::now() + limits.result;
    let mut undrawn = true;
    let reply = loop {
        if let Some(reply) = settle(token, client.state.result, Instant::now(), deadline) {
            break reply;
        }
        if undrawn && client.received() {
            undrawn = false;
            redraw();
        }
        client.step(deadline, None)?;
    };
    config.destroy();
    log::debug!("reset: {reply:?}");
    Ok(reply == Reply::Succeeded)
}

/// Reads the live state of every head over a new connection, which is
/// closed before this returns. `timeout` covers the whole call. Creates no
/// configuration and touches neither the generation nor the event queue.
pub fn read_heads(timeout: Duration) -> Result<Snapshot> {
    read_heads_via(Arc::new(client::connect_to_env), timeout)
}

fn read_heads_via(connect: Connect, timeout: Duration) -> Result<Snapshot> {
    let deadline = Instant::now() + timeout;
    let client = Client::open(connect, Role::Verify, Link::default(), deadline)?;
    let last = client.state.last.context("no head state")?;
    Ok(last.snapshot)
}

/// Locks, ignoring poison: every critical section is a few assignments that
/// leave the value valid.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The output thread, and its reads, on a fake compositor.
#[cfg(test)]
pub(crate) fn spawn_on(
    fake: &fake::Fake,
    shared: Shared,
    events: Sender<DaemonEvent>,
    result: Duration,
    connect: Duration,
) -> OutputHandle {
    let limits = Limits { result, connect };
    let connect = fake.connect();
    let read = Arc::new(move |t| read_heads_via(Arc::clone(&connect), t));
    let screens = fake.clone();
    let redraw = Box::new(move || screens.redraw());
    spawn_with(fake.connect(), read, shared, events, redraw, limits).unwrap()
}

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod thread_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HeadInfo;

    const LAPTOP: &str = "Lenovo Group Limited 0x40A9";
    const HOME_DELL: &str = "Dell Inc. DELL S2722DC ABC1234";
    const FHD: Mode = Mode {
        width: 1920,
        height: 1080,
        refresh_mhz: 60000,
        preferred: true,
    };

    fn snap(heads: &[(&str, &str)]) -> Snapshot {
        Snapshot::new(
            heads
                .iter()
                .map(|&(connector, key)| HeadInfo {
                    connector: connector.into(),
                    key: key.into(),
                    enabled: true,
                    current_mode: Some(FHD),
                    modes: vec![FHD],
                    position: (0, 0),
                    scale: 1.0,
                    transform: Transform::Normal,
                })
                .collect(),
        )
    }

    fn enabled_at(x: i32, y: i32) -> HeadTarget {
        HeadTarget::Enabled {
            mode: FHD,
            position: (x, y),
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    fn btree<const N: usize>(t: [(&str, HeadTarget); N]) -> HeadsTarget {
        t.into_iter().map(|(c, h)| (c.to_string(), h)).collect()
    }

    /// Heads `1` (eDP-1, mode 10) and `2` (DP-2, modes 20 and 21), after
    /// their `done`.
    fn tracked() -> (Tracker, Snapshot) {
        let mut t = Tracker::new();
        for (head, name, modes) in [(1, "eDP-1", vec![10]), (2, "DP-2", vec![20, 21])] {
            t.feed(HeadEv::New(head));
            t.feed(HeadEv::Name(head, name.into()));
            t.feed(HeadEv::Enabled(head, true));
            for m in modes {
                t.feed(HeadEv::Mode(head, m));
                t.feed(HeadEv::ModeSize(m, FHD.width, FHD.height));
                t.feed(HeadEv::ModeRefresh(m, FHD.refresh_mhz));
            }
        }
        t.feed(HeadEv::ModePreferred(21));
        let Feed::Done(out) = t.feed(HeadEv::Done(1)) else {
            panic!()
        };
        (t, out.snapshot)
    }

    // ---- config_entries / plan_heads ------------------------------------

    #[test]
    fn entries_cover_every_head() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        let e = config_entries(
            &s,
            &btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(0, 0))]),
        )
        .unwrap();
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn entries_reject_missing_head() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        let e = config_entries(&s, &btree([("DP-2", enabled_at(0, 0))])).unwrap_err();
        assert!(e.contains("eDP-1"), "{e}");
    }

    #[test]
    fn entries_reject_two_heads_with_one_name() {
        let s = snap(&[("DP-2", HOME_DELL), ("DP-2", LAPTOP)]);
        assert!(config_entries(&s, &btree([("DP-2", enabled_at(0, 0))])).is_err());
    }

    #[test]
    fn plan_names_every_head_with_its_objects() {
        let (t, s) = tracked();
        let p = plan_heads(
            &t,
            &s,
            &btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(5, 7))]),
        );
        assert_eq!(
            p.unwrap(),
            [
                HeadPlan::Enable {
                    head: 2,
                    settings: Some(Settings {
                        mode: 21,
                        position: (5, 7),
                        scale: 1.0,
                        transform: Transform::Normal
                    })
                },
                HeadPlan::Disable { head: 1 },
            ]
        );
    }

    #[test]
    fn plan_gives_no_settings_to_a_head_that_shows_its_target() {
        let (t, s) = tracked();
        let live = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        let settings = |heads: &HeadsTarget, shown: &Snapshot| -> Vec<Option<bool>> {
            let plan = plan_heads(&t, &s, &leave_shown(heads, shown)).unwrap();
            plan.iter()
                .map(|h| match h {
                    HeadPlan::Disable { .. } => None,
                    HeadPlan::Enable { settings, .. } => Some(settings.is_some()),
                })
                .collect()
        };
        // In connector order: DP-2, then eDP-1.
        let heads = btree([("eDP-1", enabled_at(0, 0)), ("DP-2", enabled_at(5, 7))]);
        assert_eq!(settings(&heads, &live), [Some(true), Some(false)]);
        let heads = btree([("eDP-1", enabled_at(0, 0)), ("DP-2", HeadTarget::Disabled)]);
        assert_eq!(settings(&heads, &live), [None, Some(false)]);
        // Unknown to `shown`, so it is not known to show anything.
        let only = snap(&[("eDP-1", LAPTOP)]);
        let heads = btree([("eDP-1", enabled_at(0, 0)), ("DP-2", enabled_at(0, 0))]);
        assert_eq!(settings(&heads, &only), [Some(true), Some(false)]);
    }

    #[test]
    fn plan_refuses_to_disable_every_connected_head() {
        let (t, s) = tracked();
        let off = [
            ("eDP-1", HeadTarget::Disabled),
            ("DP-2", HeadTarget::Disabled),
        ];
        assert!(plan_heads(&t, &s, &btree(off.clone())).is_err());
        // An enabled target only counts when its head is connected.
        let mut with_absent = btree(off);
        with_absent.insert("DP-9".into(), enabled_at(0, 0));
        assert!(plan_heads(&t, &s, &with_absent).is_err());
        assert!(plan_heads(&Tracker::new(), &Snapshot::default(), &btree([])).is_err());
    }

    #[test]
    fn plan_refuses_a_mode_that_is_not_offered() {
        let (t, s) = tracked();
        let HeadTarget::Enabled {
            position,
            scale,
            transform,
            ..
        } = enabled_at(0, 0)
        else {
            panic!()
        };
        let odd = HeadTarget::Enabled {
            mode: Mode {
                refresh_mhz: 59999,
                ..FHD
            },
            position,
            scale,
            transform,
        };
        let heads = btree([("eDP-1", enabled_at(0, 0)), ("DP-2", odd)]);
        let e = plan_heads(&t, &s, &heads);
        assert!(e.unwrap_err().contains("DP-2"));
    }

    #[test]
    fn mode_choice_matches_size_and_refresh_and_prefers_preferred() {
        let plain = Mode {
            preferred: false,
            ..FHD
        };
        let slow = Mode {
            refresh_mhz: 50000,
            ..FHD
        };
        let tall = Mode {
            height: 1200,
            ..FHD
        };
        // The wanted mode's own preferred flag plays no part.
        for want in [FHD, plain] {
            assert_eq!(
                choose_mode(&[(1, slow), (2, tall), (3, plain), (4, FHD)], &want),
                Some(4)
            );
            assert_eq!(choose_mode(&[(3, plain), (5, plain)], &want), Some(3));
            assert_eq!(choose_mode(&[(1, slow), (2, tall)], &want), None);
        }
        assert_eq!(choose_mode(&[], &FHD), None);
    }

    // ---- topology, view, stale check ------------------------------------

    #[test]
    fn verification_binding_never_bumps_generation() {
        let sh = Shared::default();
        assert!(!on_feed(Role::Verify, &Feed::TopologyNow, &sh));
        assert_eq!(sh.generation(), 0);
        assert!(on_feed(Role::Persistent, &Feed::TopologyNow, &sh));
        assert_eq!(sh.generation(), 1);
    }

    #[test]
    fn only_topology_bumps_the_generation() {
        let sh = Shared::default();
        let mut t = Tracker::new();
        let done = t.feed(HeadEv::Done(1));
        assert!(!on_feed(Role::Persistent, &Feed::Nothing, &sh));
        assert!(!on_feed(Role::Persistent, &done, &sh));
        assert_eq!(sh.generation(), 0);
    }

    #[test]
    fn view_is_unsettled_between_topology_and_done() {
        let mut v = View::default();
        assert!(v.settled());
        v.note(&Feed::TopologyNow);
        assert!(!v.settled());
        v.note(&Feed::Nothing);
        assert!(!v.settled());
        v.note(&Feed::Done(tracker::TrackerOut {
            snapshot: snap(&[("DP-2", HOME_DELL)]),
            topology: true,
            serial: 3,
        }));
        assert!(v.settled());
        assert_eq!(v.connectors, BTreeSet::from(["DP-2".to_string()]));
        v.lost = true;
        assert!(!v.settled());
    }

    #[test]
    fn read_is_accepted_only_when_settled_with_the_same_connectors() {
        let both = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        let mut v = View {
            connectors: connectors(&both),
            ..View::default()
        };
        assert_eq!(accept_read(&v, both.clone()), Ok(both.clone()));
        let one = snap(&[("eDP-1", LAPTOP)]);
        let renamed = snap(&[("eDP-1", LAPTOP), ("DP-3", HOME_DELL)]);
        let three = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL), ("DP-3", HOME_DELL)]);
        for other in [&one, &renamed, &three] {
            assert_eq!(accept_read(&v, other.clone()), Err(Unread::Unannounced));
        }
        // While a change is under way, the difference means nothing.
        v.pending = true;
        assert_eq!(accept_read(&v, both.clone()), Err(Unread::Unsettled));
        assert_eq!(accept_read(&v, three.clone()), Err(Unread::Unsettled));
        v.pending = false;
        v.lost = true;
        assert_eq!(accept_read(&v, both), Err(Unread::Unsettled));
        assert_eq!(accept_read(&v, three), Err(Unread::Unsettled));
    }

    #[test]
    fn stale_when_the_generation_moved_or_topology_is_pending() {
        assert!(!is_stale(4, 4, false));
        assert!(is_stale(5, 4, false));
        assert!(is_stale(4, 5, false));
        assert!(is_stale(4, 4, true));
    }

    // ---- results --------------------------------------------------------

    #[test]
    fn settle_waits_for_its_own_result_until_the_deadline() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(settle(3, None, now, later), None);
        assert_eq!(settle(3, Some((2, Reply::Succeeded)), now, later), None);
        assert_eq!(
            settle(3, Some((3, Reply::Cancelled)), now, later),
            Some(Reply::Cancelled)
        );
        assert_eq!(settle(3, None, later, later), Some(Reply::NoResult));
        // A result that came in with the deadline still counts.
        assert_eq!(
            settle(3, Some((3, Reply::Succeeded)), later, later),
            Some(Reply::Succeeded)
        );
    }

    #[test]
    fn target_is_shown_only_when_every_head_agrees() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        let good = btree([("eDP-1", enabled_at(0, 0)), ("DP-2", enabled_at(0, 0))]);
        assert!(shows_target(&s, &good));
        let mut moved = good.clone();
        moved.insert("DP-2".into(), enabled_at(10, 0));
        assert!(!shows_target(&s, &moved));
        assert!(!shows_target(&s, &btree([("DP-2", enabled_at(0, 0))])));
        assert!(!shows_target(&snap(&[("DP-2", HOME_DELL)]), &good));
    }

    #[test]
    fn results_that_changed_nothing_are_not_verified() {
        for (reply, want) in [
            (Reply::Failed, ApplyOutcome::Failed),
            (Reply::Cancelled, ApplyOutcome::Cancelled),
            (Reply::Stale, ApplyOutcome::Stale),
        ] {
            let got = outcome(reply, &btree([]), || panic!("no read for {reply:?}"));
            assert_eq!(got, want);
        }
    }

    #[test]
    fn success_is_checked_against_a_fresh_read() {
        let s = snap(&[("DP-2", HOME_DELL)]);
        let good = btree([("DP-2", enabled_at(0, 0))]);
        let bad = btree([("DP-2", enabled_at(10, 0))]);
        let read = || Ok(s.clone());
        assert_eq!(
            outcome(Reply::Succeeded, &good, read),
            ApplyOutcome::Verified
        );
        assert_eq!(
            outcome(Reply::Succeeded, &bad, read),
            ApplyOutcome::Mismatch(s.clone())
        );
        assert_eq!(
            outcome(Reply::Succeeded, &good, || anyhow::bail!("timed out")),
            ApplyOutcome::Timeout
        );
    }

    #[test]
    fn missing_result_is_verified_only_if_the_target_is_live() {
        let s = snap(&[("DP-2", HOME_DELL)]);
        let read = || Ok(s.clone());
        assert_eq!(
            outcome(Reply::NoResult, &btree([("DP-2", enabled_at(0, 0))]), read),
            ApplyOutcome::Verified
        );
        assert_eq!(
            outcome(Reply::NoResult, &btree([("DP-2", enabled_at(10, 0))]), read),
            ApplyOutcome::Timeout
        );
        assert_eq!(
            outcome(Reply::NoResult, &btree([]), || anyhow::bail!("timed out")),
            ApplyOutcome::Timeout
        );
    }

    // ---- transform_event ------------------------------------------------

    #[test]
    fn known_transform_translates() {
        assert_eq!(
            transform_event(4, WEnum::Value(wl_output::Transform::_90)),
            Some(HeadEv::Transform(4, Transform::R90))
        );
        assert_eq!(
            transform_event(4, WEnum::Value(wl_output::Transform::Flipped270)),
            Some(HeadEv::Transform(4, Transform::Flipped270))
        );
    }

    #[test]
    fn unknown_transform_is_dropped_and_head_keeps_previous() {
        assert_eq!(transform_event(4, WEnum::Unknown(99)), None);

        let mut t = Tracker::new();
        t.feed(HeadEv::New(4));
        t.feed(HeadEv::Name(4, "DP-2".into()));
        let evs = [
            transform_event(4, WEnum::Value(wl_output::Transform::_180)),
            transform_event(4, WEnum::Unknown(99)),
        ];
        for ev in evs.into_iter().flatten() {
            t.feed(ev);
        }
        let Feed::Done(out) = t.feed(HeadEv::Done(1)) else {
            panic!()
        };
        assert_eq!(out.snapshot.heads[0].transform, Transform::R180);
    }
}
