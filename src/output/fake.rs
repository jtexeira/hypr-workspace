//! A minimal compositor for tests: `wl_display`, `wl_registry` and
//! `zwlr_output_manager_v1` over a Unix socket, written against the wire
//! format, so the output thread is tested without a session.
//!
//! It behaves like Hyprland 0.57 where that matters:
//!
//! - An apply is followed by a `done` with nothing new on the applying
//!   binding. Object ids are reused once the client released them. A new
//!   binding always gets the current state (spike 3).
//! - Every connection has saved settings per connector (spike 6). An apply
//!   adds to them, and `disable_head` does so when it is received, without
//!   any `apply`. They go when the connection closes, not with the monitor.
//! - The outputs follow the compositor's own rules, with the settings of the
//!   first connection that has any for the connector on top. That is worked
//!   out when a monitor is plugged in, and for all of them on the next frame
//!   after `apply`, `disable_head` or a rule change, but not after a
//!   connection closed.
//! - A monitor that comes up disabled is not announced. The connections learn
//!   of it on the next such frame.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wayland_client::Connection;

use super::client::Connect;

const SERVER_IDS: u32 = 0xff00_0000;
const FALLBACK: &str = "FALLBACK";
const MANAGER: &str = "zwlr_output_manager_v1";

/// `(width, height, refresh)`.
pub type FakeMode = (i32, i32, i32);

#[derive(Clone, Debug, PartialEq)]
pub struct FakeHead {
    pub name: String,
    pub model: String,
    pub modes: Vec<FakeMode>,
    /// `None`: disabled.
    pub current: Option<FakeMode>,
    pub position: (i32, i32),
}

impl FakeHead {
    fn is_fallback(&self) -> bool {
        self.name == FALLBACK
    }
}

/// What the compositor does with an `apply` request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OnApply {
    Succeed,
    /// Reports success but changes nothing.
    Lie,
    Fail,
    Cancel,
    /// Takes effect, but no result is sent.
    Mute,
    /// No effect and no result.
    Ignore,
    /// Nothing is rendered: what is asked for is saved, but no rule is worked
    /// out and no result comes until this ends.
    Blank,
    /// As `Succeed`, but nothing on the screens changes, so the next frame,
    /// and with it the result, only comes with [`Fake::redraw`].
    Still,
}

enum Object {
    Manager,
    Head(String),
    Mode(FakeMode),
    Config(Vec<(String, Option<Pending>)>),
    ConfigHead { config: u32, index: usize },
}

/// The settings one configuration gives a head. Without any, the head is only
/// enabled.
#[derive(Clone, Debug, Default)]
struct Pending {
    mode: Option<FakeMode>,
    position: Option<(i32, i32)>,
}

/// What a connection holds for one connector.
#[derive(Clone, Debug, Default)]
struct Saved {
    enabled: bool,
    set: Pending,
}

/// What a configuration asked of a head.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Asked {
    Off,
    /// Enabled, without settings.
    Bare,
    Settings,
}

struct Peer {
    stream: UnixStream,
    registry: u32,
    manager: u32,
    objects: HashMap<u32, Object>,
    /// Live head objects by connector, with their mode objects.
    heads: HashMap<String, (u32, Vec<u32>)>,
    saved: HashMap<String, Saved>,
    closed: bool,
}

struct Inner {
    heads: Vec<FakeHead>,
    /// By connector, what the compositor's own rules say.
    rules: HashMap<String, (Option<FakeMode>, (i32, i32))>,
    /// Heads that the rules put to the right of another one.
    beside: HashMap<String, String>,
    /// The rules are worked out again on the next frame.
    scheduled: bool,
    /// Every state the outputs were in, except for plugs and unplugs.
    history: Vec<Vec<FakeHead>>,
    configurations: Vec<BTreeMap<String, Asked>>,
    peers: Vec<Peer>,
    on_apply: OnApply,
    /// Connections from this one on are accepted but never answered.
    deaf_from: usize,
    offer_manager: bool,
    /// The last configuration of the first connection left without a result.
    unanswered: Option<u32>,
    /// `(peer, configuration)` that gets its result on the next frame.
    waiting: Option<(usize, u32)>,
    redraws: usize,
    /// Before each request is handled.
    slowness: Duration,
    /// Plugged right after the first connection's first `done`.
    late: Option<FakeHead>,
    /// `(peer, request)` for every configuration request and release.
    log: Vec<(usize, &'static str)>,
    serial: u32,
}

#[derive(Clone)]
pub struct Fake {
    dir: Arc<tempfile::TempDir>,
    inner: Arc<Mutex<Inner>>,
    open: Arc<AtomicUsize>,
}

/// The compositor's own rules put it at `x`.
pub fn head(name: &str, x: i32) -> FakeHead {
    FakeHead {
        name: name.into(),
        model: format!("Model of {name}"),
        modes: vec![(1920, 1080, 60000), (1280, 720, 60000)],
        current: Some((1920, 1080, 60000)),
        position: (x, 0),
    }
}

/// Another monitor on the connector `name`.
pub fn other(name: &str, x: i32) -> FakeHead {
    FakeHead {
        model: format!("Other on {name}"),
        ..head(name, x)
    }
}

/// What Hyprland lights while no monitor is on.
pub fn fallback() -> FakeHead {
    head(FALLBACK, 0)
}

impl Fake {
    pub fn start(heads: Vec<FakeHead>) -> Self {
        Fake::start_with_late_head(heads, None)
    }

    /// `late` is plugged right after the first connection's first `done`.
    pub fn start_with_late_head(heads: Vec<FakeHead>, late: Option<FakeHead>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("wl")).unwrap();
        let inner = Arc::new(Mutex::new(Inner {
            rules: heads.iter().map(own_rule).collect(),
            beside: HashMap::new(),
            heads,
            scheduled: false,
            history: Vec::new(),
            configurations: Vec::new(),
            peers: Vec::new(),
            on_apply: OnApply::Succeed,
            deaf_from: usize::MAX,
            offer_manager: true,
            unanswered: None,
            waiting: None,
            redraws: 0,
            slowness: Duration::ZERO,
            late,
            log: Vec::new(),
            serial: 0,
        }));
        let open = Arc::new(AtomicUsize::new(0));
        let (accepting, counter) = (Arc::clone(&inner), Arc::clone(&open));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let reader = stream.try_clone().unwrap();
                let mut i = accepting.lock().unwrap();
                let peer = i.peers.len();
                i.peers.push(Peer {
                    stream,
                    registry: 0,
                    manager: 0,
                    objects: HashMap::new(),
                    heads: HashMap::new(),
                    saved: HashMap::new(),
                    closed: false,
                });
                drop(i);
                counter.fetch_add(1, Ordering::SeqCst);
                let (inner, counter) = (Arc::clone(&accepting), Arc::clone(&counter));
                thread::spawn(move || {
                    client_loop(reader, peer, &inner);
                    counter.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Fake {
            dir: Arc::new(dir),
            inner,
            open,
        }
    }

    /// The socket, for `WAYLAND_DISPLAY`.
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("wl")
    }

    pub fn connect(&self) -> Connect {
        let path = self.path();
        Arc::new(move || -> Result<Connection> {
            let stream = UnixStream::connect(&path).context("fake")?;
            Ok(Connection::from_socket(stream)?)
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    pub fn set_on_apply(&self, v: OnApply) {
        self.lock().on_apply = v;
    }

    /// Answers the next `n` connections and none after them.
    pub fn answer_next(&self, n: usize) {
        let mut i = self.lock();
        i.deaf_from = i.peers.len() + n;
    }

    pub fn hide_manager(&self) {
        self.lock().offer_manager = false;
    }

    pub fn heads(&self) -> Vec<FakeHead> {
        let mut i = self.lock();
        i.frame();
        i.heads.clone()
    }

    /// The states that the frames brought since the last call.
    pub fn take_history(&self) -> Vec<Vec<FakeHead>> {
        std::mem::take(&mut self.lock().history)
    }

    /// What the configurations applied since the last call asked for.
    pub fn take_configurations(&self) -> Vec<BTreeMap<String, Asked>> {
        std::mem::take(&mut self.lock().configurations)
    }

    /// The connectors for which an open connection holds settings.
    pub fn held(&self) -> Vec<String> {
        let mut i = self.lock();
        i.reap();
        let names: BTreeSet<_> = i.peers.iter().flat_map(|p| p.saved.keys()).collect();
        names.into_iter().cloned().collect()
    }

    /// Connections that are open now.
    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Plugs a monitor in and announces it, without `done`. Its settings are
    /// the ones the compositor's own rules give it. If a connection holds it
    /// off, nobody is told.
    pub fn plug(&self, head: FakeHead) {
        let mut i = self.lock();
        i.add(head.clone());
        let Some(h) = i.heads.iter().find(|h| h.name == head.name) else {
            unreachable!()
        };
        let h = h.clone();
        if h.current.is_some() {
            i.managers().for_each(|p| p.announce(&h));
        }
    }

    /// Every connection there has been.
    pub fn connections(&self) -> usize {
        self.lock().peers.len()
    }

    /// Adds a head without telling anybody.
    pub fn plug_silently(&self, head: FakeHead) {
        self.lock().add(head);
    }

    /// Removes a head and ends its objects, without `done`. `end_modes` ends
    /// its mode objects too, after the head as Hyprland does.
    pub fn unplug(&self, name: &str, end_modes: bool) {
        let mut i = self.lock();
        i.frame();
        i.heads.retain(|h| h.name != name);
        for p in i.managers() {
            let Some((head, modes)) = p.heads.remove(name) else {
                continue;
            };
            p.send(head, 9, &[]);
            for m in modes.into_iter().filter(|_| end_modes) {
                p.send(m, 3, &[]);
            }
        }
    }

    /// Moves a head without telling anybody and against every rule, until the
    /// next frame that works them out.
    pub fn move_silently(&self, name: &str, x: i32) {
        let mut i = self.lock();
        i.frame();
        let h = i.heads.iter_mut().find(|h| h.name == name).unwrap();
        h.position.0 = x;
    }

    /// Changes the compositor's own rule for a connector, as `hl.monitor`
    /// does. Nobody is told what changed.
    pub fn set_rule(&self, name: &str, on: bool, x: i32) {
        let mut i = self.lock();
        let h = i.heads.iter().find(|h| h.name == name).unwrap();
        let rule = (on.then_some(h.modes[0]), (x, 0));
        i.rules.insert(name.into(), rule);
        i.scheduled = true;
        i.frame();
    }

    /// Makes the compositor's own rules put `name` to the right of `other`, or
    /// at 0 while that one is off, as `position = "auto"` does.
    pub fn put_beside(&self, name: &str, other: &str) {
        let mut i = self.lock();
        i.beside.insert(name.into(), other.into());
        i.scheduled = true;
        i.frame();
    }

    /// Works the rules out again, as any change of a workspace rule makes
    /// Hyprland do.
    pub fn evaluate(&self) {
        let mut i = self.lock();
        i.scheduled = true;
        i.frame();
    }

    /// Works the rules out and draws a frame, as a refresh of its state makes
    /// Hyprland do.
    pub fn redraw(&self) {
        let mut i = self.lock();
        i.redraws += 1;
        i.scheduled = true;
        if i.on_apply != OnApply::Blank {
            i.evaluate();
        }
        if let Some((p, config)) = i.waiting.take() {
            i.peers[p].send(config, 0, &[]);
        }
    }

    /// Waits this long before it handles each request from now on.
    pub fn take_requests_late(&self, by: Duration) {
        self.lock().slowness = by;
    }

    /// How often [`Fake::redraw`] was called.
    pub fn redraws(&self) -> usize {
        self.lock().redraws
    }

    /// `done` on every connection.
    pub fn done(&self) {
        let mut i = self.lock();
        i.serial += 1;
        let serial = i.serial;
        i.managers().for_each(|p| p.send(p.manager, 1, &[serial]));
    }

    /// Sends `cancelled` for the configuration that has no result yet.
    pub fn cancel_unanswered(&self) {
        let mut i = self.lock();
        let config = i.unanswered.take().expect("nothing is unanswered");
        i.peers[0].send(config, 2, &[]);
    }

    /// Ends the manager of every connection.
    pub fn finish_manager(&self) {
        let mut i = self.lock();
        i.managers().for_each(|p| p.send(p.manager, 2, &[]));
    }

    /// Closes every connection.
    pub fn hang_up(&self) {
        for p in &self.lock().peers {
            let _ = p.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// The requests logged so far on the first connection.
    pub fn log(&self) -> Vec<&'static str> {
        let i = self.lock();
        i.log.iter().filter(|(p, _)| *p == 0).map(|l| l.1).collect()
    }

    /// Configuration requests on any connection but the first.
    pub fn foreign_configurations(&self) -> usize {
        let i = self.lock();
        i.log
            .iter()
            .filter(|(p, what)| *p != 0 && *what != "release")
            .count()
    }

    /// Head and mode objects the first connection still holds.
    pub fn live_objects(&self) -> usize {
        self.lock().peers[0]
            .objects
            .values()
            .filter(|o| matches!(o, Object::Head(_) | Object::Mode(_)))
            .count()
    }
}

/// Polls `f` for up to 30 s, which leaves room for a starved machine.
pub fn eventually(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn own_rule(h: &FakeHead) -> (String, (Option<FakeMode>, (i32, i32))) {
    (h.name.clone(), (h.current, h.position))
}

fn string(s: &str) -> Vec<u32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    let len = bytes.len() as u32;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let words = bytes
        .chunks(4)
        .map(|c| u32::from_ne_bytes(c.try_into().unwrap()));
    std::iter::once(len).chain(words).collect()
}

impl Peer {
    fn send(&mut self, object: u32, opcode: u32, args: &[u32]) {
        let size = 8 + 4 * args.len() as u32;
        let mut out = Vec::new();
        for w in [object, size << 16 | opcode].iter().chain(args) {
            out.extend(w.to_ne_bytes());
        }
        let _ = self.stream.write_all(&out);
    }

    /// The lowest free server id: ids are reused as soon as possible.
    fn create(&mut self, object: Object) -> u32 {
        let used: BTreeSet<u32> = self.objects.keys().copied().collect();
        let id = (SERVER_IDS..).find(|i| !used.contains(i)).unwrap();
        self.objects.insert(id, object);
        id
    }

    fn announce(&mut self, h: &FakeHead) {
        let head = self.create(Object::Head(h.name.clone()));
        self.send(self.manager, 0, &[head]);
        self.send(head, 0, &string(&h.name));
        if !h.is_fallback() {
            self.send(head, 10, &string("Make"));
            self.send(head, 11, &string(&h.model));
        }
        let mut modes = Vec::new();
        for (n, &m) in h.modes.iter().enumerate() {
            let id = self.create(Object::Mode(m));
            modes.push(id);
            self.send(head, 3, &[id]);
            self.send(id, 0, &[m.0 as u32, m.1 as u32]);
            self.send(id, 1, &[m.2 as u32]);
            if n == 0 {
                self.send(id, 2, &[]);
            }
        }
        self.send(head, 4, &[h.current.is_some() as u32]);
        if let Some(cur) = h.current {
            // As Hyprland does, nothing for a mode that is not listed.
            if let Some(n) = h.modes.iter().position(|&m| m == cur) {
                self.send(head, 5, &[modes[n]]);
            }
            self.send(head, 6, &[h.position.0 as u32, h.position.1 as u32]);
            self.send(head, 7, &[0]);
            self.send(head, 8, &[256]);
        }
        self.heads.insert(h.name.clone(), (head, modes));
    }
}

fn client_loop(mut stream: UnixStream, peer: usize, inner: &Mutex<Inner>) {
    loop {
        let mut header = [0; 8];
        if stream.read_exact(&mut header).is_err() {
            return;
        }
        let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let mut body = vec![0; (word >> 16) as usize - 8];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        let args: Vec<u32> = body
            .chunks(4)
            .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
            .collect();
        let slowness = inner.lock().unwrap().slowness;
        thread::sleep(slowness);
        let mut i = inner.lock().unwrap();
        if peer < i.deaf_from {
            i.request(peer, object, word & 0xffff, &args);
        }
    }
}

impl Inner {
    /// Notices the connections that the clients have closed. Hyprland sees a
    /// close before anything that the client does after it; here, the thread
    /// that reads the socket may not have come to it yet.
    fn reap(&mut self) {
        for p in self.peers.iter_mut().filter(|p| !p.closed) {
            // Writing nothing fails only when the other end is closed.
            if p.stream.write(&[]).is_err() {
                p.closed = true;
                p.saved.clear();
            }
        }
    }

    /// The open connections with a manager.
    fn managers(&mut self) -> impl Iterator<Item = &mut Peer> {
        self.reap();
        let peers = self.peers.iter_mut();
        peers.filter(|p| !p.closed && p.manager != 0)
    }

    fn add(&mut self, mut head: FakeHead) {
        self.frame();
        let (name, rule) = own_rule(&head);
        self.rules.insert(name, rule);
        self.reap();
        (head.current, head.position) = self.wanted(&head);
        self.heads.push(head);
    }

    /// The compositor's own rule with the saved settings on top.
    fn wanted(&self, h: &FakeHead) -> (Option<FakeMode>, (i32, i32)) {
        let (mode, position) = self.rules[&h.name];
        let saved = self.peers.iter().find_map(|p| p.saved.get(&h.name));
        match saved {
            None => (mode, position),
            Some(_) if h.is_fallback() => (mode, position),
            Some(s) if !s.enabled => (None, position),
            Some(s) => (
                s.set.mode.or(mode).or(h.modes.first().copied()),
                s.set.position.unwrap_or(position),
            ),
        }
    }

    fn frame(&mut self) {
        if self.scheduled && !matches!(self.on_apply, OnApply::Blank | OnApply::Still) {
            self.evaluate();
        }
    }

    fn evaluate(&mut self) {
        self.scheduled = false;
        self.reap();
        let mut heads = std::mem::take(&mut self.heads);
        for h in &mut heads {
            (h.current, h.position) = self.wanted(h);
        }
        for (name, other) in &self.beside {
            let saved = self.peers.iter().find_map(|p| p.saved.get(name));
            if saved.is_some_and(|s| s.set.position.is_some()) {
                continue;
            }
            let other = heads.iter().find(|h| h.name == *other);
            let x = other.map_or(0, |o| o.current.map_or(0, |mode| o.position.0 + mode.0));
            if let Some(h) = heads.iter_mut().find(|h| h.name == *name) {
                h.position.0 = x;
            }
        }
        self.history.push(heads.clone());
        for p in 0..self.peers.len() {
            let known = |h: &&FakeHead| !self.peers[p].heads.contains_key(&h.name);
            let missing: Vec<_> = heads.iter().filter(known).cloned().collect();
            let peer = &mut self.peers[p];
            if peer.closed || peer.manager == 0 || missing.is_empty() {
                continue;
            }
            missing.iter().for_each(|h| peer.announce(h));
            self.serial += 1;
            peer.send(peer.manager, 1, &[self.serial]);
        }
        self.heads = heads;
    }

    fn request(&mut self, p: usize, object: u32, opcode: u32, a: &[u32]) {
        if object == 1 {
            match opcode {
                0 => {
                    self.peers[p].send(a[0], 0, &[0]);
                    self.peers[p].send(1, 1, &[a[0]]);
                }
                _ => {
                    self.peers[p].registry = a[0];
                    let global = |n: u32, name: &str| {
                        let mut args = vec![n];
                        args.extend(string(name));
                        args.push(4);
                        args
                    };
                    self.peers[p].send(a[0], 0, &global(1, "wl_compositor"));
                    if self.offer_manager {
                        self.peers[p].send(a[0], 0, &global(2, MANAGER));
                    }
                }
            }
            return;
        }
        if object == self.peers[p].registry {
            assert_eq!(a[0], 2, "only the output manager is bound");
            self.frame();
            let id = *a.last().unwrap();
            self.peers[p].manager = id;
            self.peers[p].objects.insert(id, Object::Manager);
            for h in self.heads.clone() {
                self.peers[p].announce(&h);
            }
            self.serial += 1;
            self.peers[p].send(id, 1, &[self.serial]);
            if let Some(late) = self.late.take() {
                self.add(late.clone());
                self.peers[p].announce(&late);
                self.serial += 1;
                self.peers[p].send(id, 1, &[self.serial]);
            }
            return;
        }
        let peer = &mut self.peers[p];
        let named = |peer: &Peer, id: u32| match &peer.objects[&id] {
            Object::Head(name) => name.clone(),
            _ => panic!("{id} is not a head"),
        };
        match (peer.objects.get_mut(&object), opcode) {
            (Some(Object::Manager), 0) => {
                peer.objects.insert(a[0], Object::Config(Vec::new()));
                self.log.push((p, "create"));
            }
            (Some(Object::Head(_) | Object::Mode(_)), 0) => {
                peer.objects.remove(&object);
                self.log.push((p, "release"));
            }
            (Some(Object::Config(_)), 0) => {
                let name = named(peer, a[1]);
                let Some(Object::Config(c)) = peer.objects.get_mut(&object) else {
                    unreachable!()
                };
                c.push((name, Some(Pending::default())));
                let index = c.len() - 1;
                peer.objects.insert(
                    a[0],
                    Object::ConfigHead {
                        config: object,
                        index,
                    },
                );
            }
            (Some(Object::Config(_)), 1) => {
                let name = named(peer, a[0]);
                let Some(Object::Config(c)) = peer.objects.get_mut(&object) else {
                    unreachable!()
                };
                c.push((name.clone(), None));
                self.log.push((p, "disable"));
                peer.saved.entry(name).or_default().enabled = false;
                self.scheduled = true;
            }
            (Some(Object::Config(c)), 2) => {
                let entries = std::mem::take(c);
                self.log.push((p, "apply"));
                self.apply(p, object, entries);
            }
            (Some(Object::Config(_)), 4) => {
                peer.objects.remove(&object);
                peer.send(1, 1, &[object]);
                self.log.push((p, "destroy"));
            }
            (Some(&mut Object::ConfigHead { config, index }), _) => {
                let mode = match (opcode, peer.objects.get(&a[0])) {
                    (0, Some(&Object::Mode(m))) => Some(m),
                    (0, _) => panic!("set_mode with a dead mode"),
                    _ => None,
                };
                let Some(Object::Config(c)) = peer.objects.get_mut(&config) else {
                    panic!("configuration head outlived its configuration");
                };
                let set = c[index].1.as_mut().unwrap();
                match opcode {
                    0 => set.mode = mode,
                    2 => set.position = Some((a[0] as i32, a[1] as i32)),
                    3 => assert_eq!(a, [0]),
                    4 => assert_eq!(a, [256]),
                    _ => panic!("unexpected configuration head request {opcode}"),
                }
            }
            _ => panic!("unexpected request {opcode} on {object}"),
        }
    }

    fn apply(&mut self, p: usize, config: u32, entries: Vec<(String, Option<Pending>)>) {
        let asked: BTreeMap<String, Asked> = entries
            .iter()
            .map(|(name, set)| {
                let asked = match set {
                    None => Asked::Off,
                    Some(s) if s.mode.is_none() && s.position.is_none() => Asked::Bare,
                    Some(s) if s.mode.is_some() && s.position.is_some() => Asked::Settings,
                    Some(s) => panic!("{name}: only half of its settings: {s:?}"),
                };
                (name.clone(), asked)
            })
            .collect();
        assert_eq!(entries.len(), asked.len(), "a head was configured twice");
        // Hyprland takes a configuration that leaves heads out, but only the
        // one that brings its own rules back may do so.
        if asked.values().any(|a| *a != Asked::Bare) {
            let monitors = self.heads.iter().filter(|h| !h.is_fallback());
            let connected: BTreeSet<&String> = monitors.map(|h| &h.name).collect();
            assert_eq!(asked.keys().collect::<BTreeSet<_>>(), connected);
        }
        self.configurations.push(asked);
        if matches!(
            self.on_apply,
            OnApply::Succeed | OnApply::Mute | OnApply::Blank | OnApply::Still
        ) {
            for (name, set) in entries {
                let Some(set) = set else { continue };
                let saved = self.peers[p].saved.entry(name).or_default();
                saved.enabled = true;
                saved.set.mode = set.mode.or(saved.set.mode);
                saved.set.position = set.position.or(saved.set.position);
                self.scheduled = true;
            }
        }
        // As Hyprland does: a `done` with nothing new, then, once the rules
        // were worked out, the result.
        self.serial += 1;
        let (manager, serial) = (self.peers[p].manager, self.serial);
        self.peers[p].send(manager, 1, &[serial]);
        if self.on_apply == OnApply::Still {
            self.waiting = Some((p, config));
            return;
        }
        let reached = self.scheduled;
        self.frame();
        match self.on_apply {
            OnApply::Succeed if !reached => self.unanswered = Some(config),
            OnApply::Succeed | OnApply::Lie => self.peers[p].send(config, 0, &[]),
            OnApply::Fail => self.peers[p].send(config, 1, &[]),
            OnApply::Cancel => self.peers[p].send(config, 2, &[]),
            OnApply::Mute | OnApply::Ignore | OnApply::Blank => self.unanswered = Some(config),
            OnApply::Still => unreachable!("returned above"),
        }
    }
}
