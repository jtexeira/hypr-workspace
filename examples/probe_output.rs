//! Spike 3 probe for `zwlr_output_manager_v1` (wlr-output-management v4).
//!
//! ```text
//! probe_output                              watch: print every snapshot (read-only)
//! probe_output --nudge <connector>          move <connector> +10 px in x, verify, restore
//! probe_output --reject <connector> [mode|serial|both]
//!                                           send configurations that should be refused, verify, restore
//! probe_output --apply-test <connector>     the same +10 px through the library's `OutputHandle`,
//!                                           then disable and enable <connector>, restore
//! probe_output --snapshot                   print what `OutputHandle::snapshot` returns (read-only)
//! ```
//!
//! Without a flag the probe never creates a configuration: it binds the
//! manager, feeds a [`Tracker`] and prints each snapshot until killed, with a
//! timestamp on every `head`, `finished` and `done` (use it for unplug/replug).
//!
//! `--nudge` applies one configuration naming every head with its live state,
//! except `<connector>` moved by +10 px in x. It prints every `done`,
//! `succeeded`, `failed` and `cancelled` with a timestamp, waits for late
//! `done`s on the applying manager, then binds a fresh manager and compares
//! every head of its first snapshot with the plan, then restores the original
//! state the same way.
//!
//! `--reject` sends `mode` (a custom mode the head does not offer) and/or
//! `serial` (the nudge with a stale serial), each followed by a fresh-binding
//! comparison and a restore.
//!
//! `--apply-test` and `--snapshot` do not use this file's Wayland code: they
//! start the library's output thread. `--apply-test` applies the move
//! (expected: `Verified`), then asks for a move of +20 px with an old
//! generation (expected: `Stale`, nothing sent), reads a snapshot (expected:
//! +10 px), disables the target and enables it again at its original state
//! (expected: `Verified` twice; it prints whether each moved the generation
//! or sent a `Topology` event), and restores.
//!
//! Safety:
//! - `--nudge`, `--reject` and `--apply-test` refuse a target that reports a make or a model:
//!   they only ever change a headless output, never a real monitor.
//!   `--apply-test` also refuses when no other output is enabled, because it
//!   disables its target.
//! - Every configuration, restores included, goes through one manager:
//!   binding 0's, or for `--apply-test` the output thread's. Fresh bindings are read-only (verification only): Hyprland
//!   keeps applied settings per manager, keyed by monitor name, and uses the
//!   first manager that has an entry for that name, so a restore sent on
//!   another manager would not undo binding 0's change.
//! - The recovery commands are printed before the first apply.
//! - Once a configuration has been sent, the restore is always attempted,
//!   also after an error or a SIGINT/SIGTERM; a second signal exits at once.
//!   If the head set or the mode objects changed meanwhile, nothing more is
//!   sent: the probe exits non-zero with the recovery commands.
//! - A restore that is not `succeeded` with every head matching exits
//!   non-zero and prints the recovery commands.
//! - Every wait has a deadline. Timer threads wake the dispatch with
//!   `wl_display.sync`; when the compositor does not answer at all, a
//!   watchdog thread prints the recovery commands and exits with status 3
//!   (std has no `poll(2)` with a timeout, and no new dependency is allowed).
//!   Exception: `--reject … mode` runs `hyprctl -j monitors all`
//!   (`print_hyprctl_monitor`) between its apply and the restore, outside
//!   the watchdog; if hyprctl hangs, the restore waits for it.
//! - Output ignores write errors, so a closed pipe never aborts a restore.
//!
//! The pure helpers have tests: `cargo test --locked --example probe_output`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use workspace_rs::events::{ApplyOutcome, DaemonEvent, Outputs, Shared};
use workspace_rs::model::{Mode, Snapshot, Transform};
use workspace_rs::output::tracker::{Feed, HeadEv, Tracker, TrackerOut};
use workspace_rs::output::{spawn, transform_event};
use workspace_rs::plan::{head_matches, HeadTarget, HeadsTarget};

/// `println!` that ignores write errors (a closed pipe must not panic).
macro_rules! out {
    ($($t:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

/// `eprintln!` that ignores write errors.
macro_rules! err {
    ($($t:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

/// A custom mode no real or headless output is expected to list.
const BOGUS_MODE: (i32, i32, i32) = (1234, 777, 12345);
const FIRST_DONE_TIMEOUT: Duration = Duration::from_secs(3);
const RESULT_TIMEOUT: Duration = Duration::from_secs(5);
const LATE_DONE_WINDOW: Duration = Duration::from_secs(1);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a waiting dispatch is woken to check the signal flag.
const TICK: Duration = Duration::from_millis(100);
/// Extra time past a wait's own deadline before the watchdog exits.
const WATCHDOG_GRACE: Duration = Duration::from_secs(3);
/// How long `--apply-test` waits for events that follow an apply.
const SETTLE: Duration = Duration::from_secs(1);
/// wl_fixed resolution, as in `plan::head_matches`.
const SCALE_TOLERANCE: f64 = 1.0 / 256.0;
/// The one manager binding that sends configurations; later bindings only
/// read (see the module docs).
const APPLY_BINDING: usize = 0;

// ---------------------------------------------------------------------------
// Pure helpers (tested below)
// ---------------------------------------------------------------------------

/// One head of a configuration: disabled, or enabled with these settings.
#[derive(Clone, Debug, PartialEq)]
struct HeadPlan {
    head_id: u32,
    connector: String,
    set: Option<Settings>,
}

#[derive(Clone, Debug, PartialEq)]
struct Settings {
    mode: ModeChoice,
    size: (i32, i32),
    refresh_mhz: i32,
    position: (i32, i32),
    transform: Transform,
    scale: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ModeChoice {
    /// A mode object of the head, by protocol id.
    Existing(u32),
    /// `set_custom_mode` with the settings' size and refresh.
    Custom,
}

/// A configuration plan made from binding 0's state.
#[derive(Clone, Debug)]
struct Plan {
    heads: Vec<HeadPlan>,
    /// The binding's topology-event count when the plan was made.
    topology_at: u64,
    /// The binding's last `done` serial when the plan was made.
    serial: u32,
}

impl Plan {
    fn ids(&self) -> Vec<(u32, String)> {
        self.heads
            .iter()
            .map(|h| (h.head_id, h.connector.clone()))
            .collect()
    }
}

/// True when the live heads are the planned ones (id *and* connector, since
/// ids are reused after a fast replug) and no head was created or finished
/// since the plan was made.
fn head_set_unchanged(
    planned: &[(u32, String)],
    live: &[(u32, String)],
    topology_at: u64,
    topology_now: u64,
) -> bool {
    if topology_at != topology_now || planned.len() != live.len() {
        return false;
    }
    let a: HashSet<&(u32, String)> = planned.iter().collect();
    let b: HashSet<&(u32, String)> = live.iter().collect();
    a == b
}

fn fmt_mode(m: &Mode) -> String {
    format!(
        "{}x{}@{}.{:03}{}",
        m.width,
        m.height,
        m.refresh_mhz / 1000,
        m.refresh_mhz.rem_euclid(1000),
        if m.preferred { " (preferred)" } else { "" }
    )
}

/// Every difference between a plan and a snapshot; empty means MATCH.
fn diff_plan(heads: &[HeadPlan], snap: &Snapshot) -> Vec<String> {
    let mut d = Vec::new();
    for p in heads {
        let c = &p.connector;
        let Some(h) = snap.heads.iter().find(|h| &h.connector == c) else {
            d.push(format!("{c}: missing from the snapshot"));
            continue;
        };
        let Some(s) = &p.set else {
            if h.enabled {
                d.push(format!("{c}: enabled, expected disabled"));
            }
            continue;
        };
        if !h.enabled {
            d.push(format!("{c}: disabled, expected enabled"));
            continue;
        }
        match h.current_mode {
            None => d.push(format!(
                "{c}: no current mode reported (expected {}x{}@{} mHz)",
                s.size.0, s.size.1, s.refresh_mhz
            )),
            Some(m) => {
                if (m.width, m.height) != s.size {
                    d.push(format!(
                        "{c}: size {}x{}, expected {}x{}",
                        m.width, m.height, s.size.0, s.size.1
                    ));
                }
                if m.refresh_mhz != s.refresh_mhz {
                    d.push(format!(
                        "{c}: refresh {} mHz, expected {} mHz",
                        m.refresh_mhz, s.refresh_mhz
                    ));
                }
            }
        }
        if h.position != s.position {
            d.push(format!(
                "{c}: position {:?}, expected {:?}",
                h.position, s.position
            ));
        }
        if (h.scale - s.scale).abs() >= SCALE_TOLERANCE {
            d.push(format!("{c}: scale {}, expected {}", h.scale, s.scale));
        }
        if h.transform != s.transform {
            d.push(format!(
                "{c}: transform {:?}, expected {:?}",
                h.transform, s.transform
            ));
        }
    }
    for h in &snap.heads {
        if !heads.iter().any(|p| p.connector == h.connector) {
            d.push(format!("{}: not in the plan", h.connector));
        }
    }
    d
}

/// Runs `step`; if `applied` then holds, always runs `restore`, calling
/// `on_restore_failure` when it fails. Returns the step's error first (with
/// the restore's error appended), else the restore's error.
fn with_restore<S>(
    s: &mut S,
    step: impl FnOnce(&mut S) -> Result<()>,
    applied: impl Fn(&S) -> bool,
    restore: impl FnOnce(&mut S) -> Result<()>,
    on_restore_failure: impl FnOnce(&anyhow::Error),
) -> Result<()> {
    let step_res = step(s);
    if !applied(s) {
        return step_res;
    }
    let restore_res = restore(s);
    if let Err(e) = &restore_res {
        on_restore_failure(e);
    }
    match (step_res, restore_res) {
        (Err(a), Err(b)) => Err(anyhow!("{a:#}; restore also failed: {b:#}")),
        (Err(a), Ok(())) => Err(a),
        (Ok(()), Err(b)) => Err(b),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// True when a head reports a make or a model, i.e. it is not a headless
/// output.
fn is_real(make: Option<&str>, model: Option<&str>) -> bool {
    make.is_some_and(|s| !s.is_empty()) || model.is_some_and(|s| !s.is_empty())
}

/// Errors unless `connector` exists and is headless (no make, no model).
fn check_headless(connector: &str, real: Option<bool>) -> Result<()> {
    match real {
        None => bail!("no head named {connector}"),
        Some(true) => {
            bail!("{connector} reports a make or model; the probe only moves headless outputs")
        }
        Some(false) => Ok(()),
    }
}

/// Every head's live state as an apply target. An enabled head without a
/// current mode is an error: its state could not be restored.
fn live_targets(snap: &Snapshot) -> Result<HeadsTarget> {
    snap.heads
        .iter()
        .map(|h| {
            let target = match (h.enabled, h.current_mode) {
                (false, _) => HeadTarget::Disabled,
                (true, Some(mode)) => HeadTarget::Enabled {
                    mode,
                    position: h.position,
                    scale: h.scale,
                    transform: h.transform,
                },
                (true, None) => bail!("{} is enabled but has no current mode", h.connector),
            };
            Ok((h.connector.clone(), target))
        })
        .collect()
}

/// `original` with `connector` moved by `dx`.
fn shifted(original: &HeadsTarget, connector: &str, dx: i32) -> Result<HeadsTarget> {
    let mut t = original.clone();
    match t.get_mut(connector) {
        Some(HeadTarget::Enabled { position, .. }) => position.0 += dx,
        Some(HeadTarget::Disabled) => bail!("{connector} is disabled; enable it first"),
        Some(HeadTarget::AsIs { .. }) => bail!("{connector} runs a mode it does not list"),
        None => bail!("no head named {connector}"),
    }
    Ok(t)
}

/// `original` with `connector` disabled. Refuses when nothing else is
/// enabled: that would leave no output on.
fn disabled(original: &HeadsTarget, connector: &str) -> Result<HeadsTarget> {
    let mut t = original.clone();
    if t.insert(connector.into(), HeadTarget::Disabled).is_none() {
        bail!("no head named {connector}");
    }
    if t.values().all(|h| *h == HeadTarget::Disabled) {
        bail!("{connector} is the only enabled output; not disabling it");
    }
    Ok(t)
}

fn recovery_text(connector: &str) -> String {
    format!(
        "recovery: run `hyprctl output remove {connector}`, then `hyprctl reload` \
         if a real monitor differs from the baseline"
    )
}

// ---------------------------------------------------------------------------
// Wayland state
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct RawHead {
    name: String,
    make: Option<String>,
    model: Option<String>,
    serial: Option<String>,
    current_mode: Option<u32>,
}

struct Binding {
    manager: ZwlrOutputManagerV1,
    tracker: Tracker,
    heads: HashMap<u32, ZwlrOutputHeadV1>,
    modes: HashMap<u32, ZwlrOutputModeV1>,
    raw: HashMap<u32, RawHead>,
    last: Option<TrackerOut>,
    dones: u32,
    topology_events: u64,
    finished: bool,
}

/// Exits the process when a wait outlives its deadline (compositor not
/// answering), printing the recovery commands once a configuration was sent.
#[derive(Default)]
struct Watchdog {
    deadline: Mutex<Option<Instant>>,
    recovery: Mutex<Option<String>>,
}

impl Watchdog {
    fn start(self: &Arc<Self>) {
        let w = Arc::clone(self);
        thread::spawn(move || loop {
            thread::sleep(TICK);
            let expired = w
                .deadline
                .lock()
                .map(|d| d.is_some_and(|d| Instant::now() > d))
                .unwrap_or(false);
            if expired {
                err!("probe_output: the compositor did not answer in time; giving up");
                if let Some(r) = w.recovery.lock().ok().and_then(|r| r.clone()) {
                    err!("probe_output: {r}");
                }
                std::process::exit(3);
            }
        });
    }

    fn arm(&self, d: Duration) {
        if let Ok(mut g) = self.deadline.lock() {
            *g = Some(Instant::now() + d);
        }
    }

    fn disarm(&self) {
        if let Ok(mut g) = self.deadline.lock() {
            *g = None;
        }
    }

    fn set_recovery(&self, r: String) {
        if let Ok(mut g) = self.recovery.lock() {
            *g = Some(r);
        }
    }
}

struct State {
    t0: Instant,
    global: Option<(u32, u32)>,
    registry: Option<wl_registry::WlRegistry>,
    bindings: Vec<Binding>,
    head_binding: HashMap<u32, usize>,
    mode_head: HashMap<u32, u32>,
    results: HashMap<u32, &'static str>,
    next_token: u32,
    ticks: HashSet<u32>,
    /// Set by SIGINT/SIGTERM.
    term: Arc<AtomicBool>,
    /// A configuration has been sent; the restore must run.
    applied: bool,
    /// The restore is running; signals no longer interrupt waits.
    restoring: bool,
}

impl State {
    fn ts(&self) -> String {
        format!("{:>8.3}s", self.t0.elapsed().as_secs_f64())
    }

    fn feed(&mut self, b: usize, ev: HeadEv) {
        let ts = self.ts();
        match &ev {
            HeadEv::New(id) => out!("[{ts}] binding {b}: head {id} new"),
            HeadEv::Finished(id) => out!("[{ts}] binding {b}: head {id} finished"),
            HeadEv::Done(serial) => out!("[{ts}] binding {b}: done serial={serial}"),
            _ => {}
        }
        let binding = &mut self.bindings[b];
        match binding.tracker.feed(ev) {
            Feed::Nothing => {}
            Feed::TopologyNow => {
                binding.topology_events += 1;
                out!("[{ts}] binding {b}: TopologyNow");
            }
            Feed::Done(out) => {
                binding.dones += 1;
                print_snapshot(b, &out, &binding.raw);
                binding.last = Some(out);
            }
        }
    }
}

fn print_snapshot(b: usize, out: &TrackerOut, raw: &HashMap<u32, RawHead>) {
    out!(
        "  snapshot (binding {b}, serial {}, topology {}): {} head(s)",
        out.serial,
        out.topology,
        out.snapshot.heads.len()
    );
    for h in &out.snapshot.heads {
        let r = raw.values().find(|r| r.name == h.connector);
        out!("  - {}", h.connector);
        out!("      key       {:?}", h.key);
        if let Some(r) = r {
            out!(
                "      make      {:?}\n      model     {:?}\n      serial    {:?}",
                r.make,
                r.model,
                r.serial
            );
        }
        out!("      enabled   {}", h.enabled);
        out!(
            "      mode      {}",
            h.current_mode
                .as_ref()
                .map_or("no current mode reported".into(), fmt_mode)
        );
        let preferred = h.modes.iter().find(|m| m.preferred);
        out!(
            "      modes     {} offered, preferred {}",
            h.modes.len(),
            preferred.map_or("-".into(), fmt_mode)
        );
        out!("      position  {:?}", h.position);
        out!("      scale     {}", h.scale);
        out!("      transform {:?}", h.transform);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ZwlrOutputManagerV1::interface().name {
                state.global = Some((name, version));
            }
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        b: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let b = *b;
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                let id = head.id().protocol_id();
                state.head_binding.insert(id, b);
                state.bindings[b].heads.insert(id, head);
                state.bindings[b].raw.insert(id, RawHead::default());
                state.feed(b, HeadEv::New(id));
            }
            zwlr_output_manager_v1::Event::Done { serial } => state.feed(b, HeadEv::Done(serial)),
            zwlr_output_manager_v1::Event::Finished => {
                out!("[{}] binding {b}: manager finished", state.ts());
                state.bindings[b].finished = true;
            }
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
        let Some(&b) = state.head_binding.get(&id) else {
            return;
        };
        let bind = &mut state.bindings[b];
        let raw = bind.raw.entry(id).or_default();
        let ev = match event {
            E::Name { name } => {
                raw.name = name.clone();
                Some(HeadEv::Name(id, name))
            }
            E::Make { make } => {
                raw.make = Some(make.clone());
                Some(HeadEv::Make(id, make))
            }
            E::Model { model } => {
                raw.model = Some(model.clone());
                Some(HeadEv::Model(id, model))
            }
            E::SerialNumber { serial_number } => {
                raw.serial = Some(serial_number.clone());
                Some(HeadEv::Serial(id, serial_number))
            }
            E::Enabled { enabled } => Some(HeadEv::Enabled(id, enabled != 0)),
            E::Mode { mode } => {
                let m = mode.id().protocol_id();
                bind.modes.insert(m, mode);
                state.mode_head.insert(m, id);
                Some(HeadEv::Mode(id, m))
            }
            E::CurrentMode { mode } => {
                let m = mode.id().protocol_id();
                raw.current_mode = Some(m);
                Some(HeadEv::CurrentMode(id, m))
            }
            E::Position { x, y } => Some(HeadEv::Position(id, x, y)),
            E::Transform { transform } => transform_event(id, transform),
            E::Scale { scale } => Some(HeadEv::Scale(id, scale)),
            E::Finished => {
                state.head_binding.remove(&id);
                bind.raw.remove(&id);
                if let Some(h) = bind.heads.remove(&id) {
                    if h.version() >= 3 {
                        h.release();
                    }
                }
                // Hyprland sends the head's `finished` before its modes'
                // `finished`; drop (and release) the modes now so no stale
                // mode proxy stays behind.
                let gone: Vec<u32> = state
                    .mode_head
                    .iter()
                    .filter(|&(_, &h)| h == id)
                    .map(|(&m, _)| m)
                    .collect();
                for m in gone {
                    state.mode_head.remove(&m);
                    if let Some(mp) = bind.modes.remove(&m) {
                        if mp.version() >= 3 {
                            mp.release();
                        }
                    }
                }
                Some(HeadEv::Finished(id))
            }
            _ => None,
        };
        if let Some(ev) = ev {
            state.feed(b, ev);
        }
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
        let owner = state
            .mode_head
            .get(&m)
            .and_then(|h| state.head_binding.get(h).map(|&b| (*h, b)));
        let Some((h, b)) = owner else {
            if matches!(event, E::Finished) && mode.version() >= 3 {
                mode.release();
            }
            return;
        };
        let ev = match event {
            E::Size { width, height } => Some(HeadEv::ModeSize(m, width, height)),
            E::Refresh { refresh } => Some(HeadEv::ModeRefresh(m, refresh)),
            E::Preferred => Some(HeadEv::ModePreferred(m)),
            E::Finished => {
                out!(
                    "[{}] binding {b}: mode {m} of head {h} finished",
                    state.ts()
                );
                state.mode_head.remove(&m);
                state.bindings[b].modes.remove(&m);
                if mode.version() >= 3 {
                    mode.release();
                }
                Some(HeadEv::ModeFinished(m))
            }
            _ => None,
        };
        if let Some(ev) = ev {
            state.feed(b, ev);
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        token: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_configuration_v1::Event as E;
        let r = match event {
            E::Succeeded => "succeeded",
            E::Failed => "failed",
            E::Cancelled => "cancelled",
            _ => return,
        };
        out!("[{}] configuration {token}: {r}", state.ts());
        state.results.insert(*token, r);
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

/// Callback token 0 is the periodic wake-up; others end a wait.
impl Dispatch<wl_callback::WlCallback, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        token: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if *token != 0 {
                state.ticks.insert(*token);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

struct Probe {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    watchdog: Arc<Watchdog>,
}

impl Probe {
    fn token(&mut self) -> u32 {
        self.state.next_token += 1;
        self.state.next_token
    }

    /// Dispatches events until `stop` holds (`Ok(true)`) or `dur` has passed
    /// (`Ok(false)`). A timer thread sends a `wl_display.sync` every
    /// [`TICK`] so a signal is noticed, and one at the deadline. The
    /// watchdog covers a compositor that answers nothing. Outside the
    /// restore a signal ends the wait with an error.
    fn pump(&mut self, dur: Duration, stop: impl Fn(&State) -> bool) -> Result<bool> {
        let tick = self.token();
        let deadline = Instant::now() + dur;
        let done = Arc::new(AtomicBool::new(false));
        {
            let (display, qh, conn) = (self.conn.display(), self.qh.clone(), self.conn.clone());
            let done = Arc::clone(&done);
            thread::spawn(move || loop {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    display.sync(&qh, tick);
                    let _ = conn.flush();
                    break;
                }
                thread::sleep(TICK.min(deadline - now));
                if !done.load(Ordering::SeqCst) {
                    display.sync(&qh, 0);
                    let _ = conn.flush();
                }
            });
        }
        self.watchdog.arm(dur + WATCHDOG_GRACE);
        let r = loop {
            if stop(&self.state) {
                break Ok(true);
            }
            if self.state.ticks.remove(&tick) {
                break Ok(false);
            }
            if !self.state.restoring && self.state.term.load(Ordering::SeqCst) {
                break Err(anyhow!("interrupted by a signal"));
            }
            if let Err(e) = self.queue.blocking_dispatch(&mut self.state) {
                break Err(e.into());
            }
        };
        done.store(true, Ordering::SeqCst);
        self.watchdog.disarm();
        r
    }

    /// Binds a new manager and waits for its first `done`.
    fn bind(&mut self) -> Result<usize> {
        let (name, version) = self
            .state
            .global
            .ok_or_else(|| anyhow!("compositor does not advertise zwlr_output_manager_v1"))?;
        let b = self.state.bindings.len();
        let registry = self.state.registry.as_ref().expect("registry bound");
        let manager = registry.bind::<ZwlrOutputManagerV1, _, _>(name, version.min(4), &self.qh, b);
        out!(
            "[{}] binding {b}: bound zwlr_output_manager_v1 v{}",
            self.state.ts(),
            version.min(4)
        );
        self.state.bindings.push(Binding {
            manager,
            tracker: Tracker::new(),
            heads: HashMap::new(),
            modes: HashMap::new(),
            raw: HashMap::new(),
            last: None,
            dones: 0,
            topology_events: 0,
            finished: false,
        });
        if !self.pump(FIRST_DONE_TIMEOUT, |s| s.bindings[b].dones >= 1)? {
            bail!("binding {b}: no done within {FIRST_DONE_TIMEOUT:?}");
        }
        Ok(b)
    }

    /// Stops a binding and waits (bounded) for its `finished`.
    fn unbind(&mut self, b: usize) -> Result<()> {
        if self.state.bindings[b].finished {
            return Ok(());
        }
        self.state.bindings[b].manager.stop();
        self.conn.flush()?;
        if !self.pump(VERIFY_TIMEOUT, |s| s.bindings[b].finished)? {
            out!("  binding {b}: no finished within {VERIFY_TIMEOUT:?} after stop");
        }
        Ok(())
    }

    fn live_ids(&self, b: usize) -> Vec<(u32, String)> {
        self.state.bindings[b]
            .raw
            .iter()
            .map(|(&id, r)| (id, r.name.clone()))
            .collect()
    }

    fn head_is_real(&self, b: usize, connector: &str) -> Option<bool> {
        self.state.bindings[b]
            .raw
            .values()
            .find(|r| r.name == connector)
            .map(|r| is_real(r.make.as_deref(), r.model.as_deref()))
    }
}

/// Every head of binding 0 with its live state. An enabled head without a
/// resolvable current mode is an error.
fn live_plan(p: &Probe) -> Result<Plan> {
    let b = APPLY_BINDING;
    let bind = &p.state.bindings[b];
    let out = bind
        .last
        .as_ref()
        .ok_or_else(|| anyhow!("binding {b}: no snapshot yet"))?;
    let mut heads = Vec::new();
    for (&id, raw) in &bind.raw {
        let info = out
            .snapshot
            .heads
            .iter()
            .find(|h| h.connector == raw.name)
            .ok_or_else(|| anyhow!("head {id} ({}) not in the last snapshot", raw.name))?;
        let set = if info.enabled {
            let m = raw
                .current_mode
                .filter(|m| bind.modes.contains_key(m))
                .ok_or_else(|| anyhow!("{} is enabled but has no current mode", raw.name))?;
            let cur = info
                .current_mode
                .ok_or_else(|| anyhow!("{} has no resolved current mode", raw.name))?;
            Some(Settings {
                mode: ModeChoice::Existing(m),
                size: (cur.width, cur.height),
                refresh_mhz: cur.refresh_mhz,
                position: info.position,
                transform: info.transform,
                scale: info.scale,
            })
        } else {
            None
        };
        heads.push(HeadPlan {
            head_id: id,
            connector: raw.name.clone(),
            set,
        });
    }
    heads.sort_by(|a, b| a.connector.cmp(&b.connector));
    Ok(Plan {
        heads,
        topology_at: bind.topology_events,
        serial: out.serial,
    })
}

fn target_mut<'a>(plan: &'a mut Plan, connector: &str) -> Result<&'a mut Settings> {
    plan.heads
        .iter_mut()
        .find(|h| h.connector == connector)
        .ok_or_else(|| anyhow!("no head named {connector}"))?
        .set
        .as_mut()
        .ok_or_else(|| anyhow!("{connector} is disabled; enable it first"))
}

/// Sends one configuration on binding 0 (the only manager that ever applies)
/// and waits for its result and for late `done`s. Returns
/// `succeeded`/`failed`/`cancelled`/`timeout`.
fn apply(p: &mut Probe, label: &str, serial: u32, plan: &Plan) -> Result<&'static str> {
    let b = APPLY_BINDING;
    let token = p.token();
    let cfg = {
        let bind = &p.state.bindings[b];
        if bind.tracker.pending_topology()
            || !head_set_unchanged(
                &plan.ids(),
                &p.live_ids(b),
                plan.topology_at,
                bind.topology_events,
            )
        {
            bail!("{label}: head set changed since the plan was made; not applying");
        }
        let mut chosen = Vec::new();
        for h in &plan.heads {
            let head = bind
                .heads
                .get(&h.head_id)
                .ok_or_else(|| anyhow!("{label}: head {} is gone", h.connector))?;
            let mode = match h.set.as_ref().map(|s| s.mode) {
                Some(ModeChoice::Existing(m)) => Some(
                    bind.modes
                        .get(&m)
                        .ok_or_else(|| anyhow!("{label}: mode {m} of {} is gone", h.connector))?,
                ),
                _ => None,
            };
            chosen.push((head, mode));
        }
        let cfg = bind.manager.create_configuration(serial, &p.qh, token);
        for (h, (head, mode)) in plan.heads.iter().zip(chosen) {
            match &h.set {
                None => cfg.disable_head(head),
                Some(s) => {
                    let ch = cfg.enable_head(head, &p.qh, ());
                    match mode {
                        Some(m) => ch.set_mode(m),
                        None => ch.set_custom_mode(s.size.0, s.size.1, s.refresh_mhz),
                    }
                    ch.set_position(s.position.0, s.position.1);
                    ch.set_transform(s.transform.to_wl());
                    ch.set_scale(s.scale);
                }
            }
        }
        cfg.apply();
        cfg
    };
    p.state.applied = true;
    p.conn.flush()?;
    out!(
        "[{}] configuration {token} ({label}): apply sent on binding {b} with serial {serial}",
        p.state.ts()
    );
    for h in &plan.heads {
        match &h.set {
            None => out!("    {} disabled", h.connector),
            Some(s) => out!(
                "    {} mode {} {}x{}@{}mHz pos {:?} transform {:?} scale {}",
                h.connector,
                match s.mode {
                    ModeChoice::Existing(m) => format!("object {m}"),
                    ModeChoice::Custom => "custom".into(),
                },
                s.size.0,
                s.size.1,
                s.refresh_mhz,
                s.position,
                s.transform,
                s.scale
            ),
        }
    }
    let dones_before = p.state.bindings[b].dones;
    let got = p.pump(RESULT_TIMEOUT, |s| s.results.contains_key(&token));
    let result = match got {
        Ok(true) => p.state.results[&token],
        Ok(false) => "timeout",
        Err(e) => {
            cfg.destroy();
            let _ = p.conn.flush();
            return Err(e.context(format!("{label}: waiting for the result")));
        }
    };
    let dones_at_result = p.state.bindings[b].dones;
    let late = p.pump(LATE_DONE_WINDOW, |_| false);
    let dones_after = p.state.bindings[b].dones;
    cfg.destroy();
    p.conn.flush()?;
    late?;
    out!(
        "  {label}: result {result}; applying manager sent {} done(s) between apply and result, {} in the {LATE_DONE_WINDOW:?} after",
        dones_at_result - dones_before,
        dones_after - dones_at_result
    );
    Ok(result)
}

/// Binds a fresh manager, compares every head of its first snapshot with
/// the plan, stops the binding. Returns the differences (empty = MATCH).
fn verify(p: &mut Probe, label: &str, heads: &[HeadPlan]) -> Result<Vec<String>> {
    out!("[{}] {label}: binding a fresh manager", p.state.ts());
    let b = p.bind()?;
    let snap: Snapshot = p.state.bindings[b]
        .last
        .as_ref()
        .expect("first done")
        .snapshot
        .clone();
    let diffs = diff_plan(heads, &snap);
    if diffs.is_empty() {
        out!("  {label}: fresh binding matches the plan on every head -> MATCH");
    } else {
        out!(
            "  {label}: fresh binding differs from the plan -> DIFFERENT ({} difference(s))",
            diffs.len()
        );
        for d in &diffs {
            out!("    - {d}");
        }
    }
    p.unbind(b)?;
    Ok(diffs)
}

/// Restores `original` through binding 0. If the head set or the mode
/// objects changed since the plan, nothing is sent and the restore fails
/// (the caller prints the recovery commands). Ok only for `succeeded` with
/// every head matching.
fn restore(p: &mut Probe, original: &Plan) -> Result<()> {
    p.state.restoring = true;
    let b0 = &p.state.bindings[APPLY_BINDING];
    let modes_alive = original.heads.iter().all(|h| match h.set.as_ref() {
        Some(Settings {
            mode: ModeChoice::Existing(m),
            ..
        }) => b0.modes.contains_key(m),
        _ => true,
    });
    let unchanged = !b0.tracker.pending_topology()
        && head_set_unchanged(
            &original.ids(),
            &p.live_ids(APPLY_BINDING),
            original.topology_at,
            b0.topology_events,
        )
        && modes_alive;
    if !unchanged {
        bail!("head set or mode objects changed since the plan; not restoring");
    }
    let mut plan = original.clone();
    plan.serial = b0
        .last
        .as_ref()
        .map(|o| o.serial)
        .ok_or_else(|| anyhow!("binding 0 has no snapshot"))?;
    let r = apply(p, "restore", plan.serial, &plan)?;
    let diffs = verify(p, &format!("restore ({r})"), &plan.heads)?;
    if r != "succeeded" || !diffs.is_empty() {
        bail!(
            "restore did not verify: result {r}, {} difference(s)",
            diffs.len()
        );
    }
    out!("  restore: verified");
    Ok(())
}

/// Best-effort `hyprctl -j monitors all` entry for `connector`.
fn print_hyprctl_monitor(connector: &str) {
    let res = Command::new("hyprctl")
        .args(["-j", "monitors", "all"])
        .output();
    let out = match res {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            out!("  hyprctl monitors: exit {}", o.status);
            return;
        }
        Err(e) => {
            out!("  hyprctl monitors: {e}");
            return;
        }
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out) else {
        out!("  hyprctl monitors: reply is not JSON");
        return;
    };
    let entry = v
        .as_array()
        .and_then(|a| a.iter().find(|m| m["name"] == connector));
    match entry {
        Some(m) => out!(
            "  hyprctl monitors: {connector} width {} height {} refreshRate {} x {} y {}",
            m["width"],
            m["height"],
            m["refreshRate"],
            m["x"],
            m["y"]
        ),
        None => out!("  hyprctl monitors: no entry named {connector}"),
    }
}

/// Runs `step` and then, once anything was applied, the restore.
fn guarded(
    p: &mut Probe,
    target: &str,
    original: &Plan,
    step: impl FnOnce(&mut Probe) -> Result<()>,
) -> Result<()> {
    let recovery = recovery_text(target);
    out!("If this probe dies before printing `restore: verified`, {recovery}");
    p.watchdog.set_recovery(recovery.clone());
    let res = with_restore(
        p,
        step,
        |p| p.state.applied,
        |p| restore(p, original),
        |e| {
            err!("probe_output: restore failed: {e:#}");
            err!("probe_output: {recovery}");
        },
    );
    p.state.applied = false;
    p.state.restoring = false;
    if res.is_ok() && p.state.term.load(Ordering::SeqCst) {
        bail!("interrupted by a signal (state restored)");
    }
    res
}

fn nudge(p: &mut Probe, target: &str, stale_serial: bool) -> Result<()> {
    let original = live_plan(p)?;
    let mut plan = original.clone();
    target_mut(&mut plan, target)?.position.0 += 10;
    let (label, serial) = if stale_serial {
        ("stale-serial", original.serial.wrapping_sub(1))
    } else {
        ("nudge", original.serial)
    };
    guarded(p, target, &original, |p| {
        let r = apply(p, label, serial, &plan)?;
        verify(p, &format!("{label} ({r})"), &plan.heads)?;
        Ok(())
    })
}

fn bogus_mode(p: &mut Probe, target: &str) -> Result<()> {
    let original = live_plan(p)?;
    let mut plan = original.clone();
    let (w, h, r) = BOGUS_MODE;
    let offered = p.state.bindings[0]
        .last
        .as_ref()
        .and_then(|o| o.snapshot.heads.iter().find(|x| x.connector == target))
        .is_some_and(|x| x.modes.iter().any(|m| m.width == w && m.height == h));
    if offered {
        bail!("{target} already offers {w}x{h}; pick another BOGUS_MODE");
    }
    let t = target_mut(&mut plan, target)?;
    t.mode = ModeChoice::Custom;
    t.size = (w, h);
    t.refresh_mhz = r;
    guarded(p, target, &original, |p| {
        let res = apply(p, "bogus-mode", original.serial, &plan)?;
        let verified = verify(p, &format!("bogus-mode ({res})"), &plan.heads);
        print_hyprctl_monitor(target);
        verified.map(|_| ())
    })
}

// ---------------------------------------------------------------------------
// The library's output thread
// ---------------------------------------------------------------------------

/// A coherent read, tried for up to 2 s: a head set that is changing gives
/// an error.
fn read_coherent(shared: &Shared, outputs: &impl Outputs) -> Result<(u64, Snapshot)> {
    let end = Instant::now() + VERIFY_TIMEOUT;
    loop {
        if let Ok((gen, snap, _)) = shared.coherent(outputs) {
            return Ok((gen, snap));
        }
        if Instant::now() >= end {
            bail!("no coherent snapshot within {VERIFY_TIMEOUT:?}");
        }
        thread::sleep(TICK);
    }
}

fn print_heads(snap: &Snapshot) {
    for h in &snap.heads {
        out!(
            "  - {} {:?}: enabled {}, mode {}, position {:?}, scale {}, transform {:?}",
            h.connector,
            h.key,
            h.enabled,
            h.current_mode.as_ref().map_or("-".into(), fmt_mode),
            h.position,
            h.scale,
            h.transform
        );
    }
}

fn snapshot_cmd() -> Result<()> {
    let shared = Shared::default();
    let (tx, _events) = mpsc::channel();
    let outputs = spawn(shared.clone(), tx, Box::new(|| {}), VERIFY_TIMEOUT)?;
    let (gen, snap) = read_coherent(&shared, &outputs)?;
    out!("snapshot at generation {gen}: {} head(s)", snap.heads.len());
    print_heads(&snap);
    Ok(())
}

/// See the module docs. Signals are only noted: every call here is bounded,
/// so the steps and the restore always run to the end.
fn apply_test(target: &str) -> Result<()> {
    struct Run<O> {
        shared: Shared,
        outputs: O,
        events: mpsc::Receiver<DaemonEvent>,
        applied: bool,
    }
    impl<O: Outputs> Run<O> {
        /// Applies `heads` at the current generation, waits [`SETTLE`] for
        /// late events and prints what the apply did to the generation.
        /// Errors unless it verified.
        fn apply_and_watch(&self, what: &str, heads: &HeadsTarget) -> Result<()> {
            let earlier = self.events.try_iter().count();
            if earlier > 0 {
                out!("{earlier} event(s) before {what}");
            }
            let gen = self.shared.generation();
            let got = self.outputs.apply(heads, None, gen);
            out!("{what}, generation {gen}: {got:?}");
            thread::sleep(SETTLE);
            let now = self.shared.generation();
            let (topology, other): (Vec<_>, Vec<_>) = self
                .events
                .try_iter()
                .partition(|e| matches!(e, DaemonEvent::Topology));
            let moved = if now == gen { "did not move" } else { "MOVED" };
            out!(
                "{what}: generation {moved} ({gen} -> {now}), {} Topology event(s)",
                topology.len()
            );
            for e in other {
                out!("{what}: other event {e:?}");
            }
            if got != ApplyOutcome::Verified {
                bail!("{what} did not verify");
            }
            Ok(())
        }
    }
    let shared = Shared::default();
    let (tx, events) = mpsc::channel();
    let outputs = spawn(shared.clone(), tx, Box::new(|| {}), VERIFY_TIMEOUT)?;
    let (gen, snap) = read_coherent(&shared, &outputs)?;
    out!("before, generation {gen}:");
    print_heads(&snap);
    let live = snap.heads.iter().find(|h| h.connector == target);
    // The key is `make model [serial]`: only blanks for a headless output.
    check_headless(target, live.map(|h| !h.key.trim().is_empty()))?;
    let original = live_targets(&snap)?;
    let plus_10 = shifted(&original, target, 10)?;
    let plus_20 = shifted(&original, target, 20)?;
    let off = disabled(&original, target)?;
    let recovery = recovery_text(target);
    out!("If this probe dies before printing `restore: verified`, {recovery}");

    let mut run = Run {
        shared,
        outputs,
        events,
        applied: false,
    };
    with_restore(
        &mut run,
        |r| {
            r.applied = true;
            let got = r.outputs.apply(&plus_10, None, gen);
            out!("apply +10 px, generation {gen}: {got:?}");
            if got != ApplyOutcome::Verified {
                bail!("the apply did not verify");
            }
            let now = r.shared.generation();
            let old = now.wrapping_sub(1);
            let got = r.outputs.apply(&plus_20, None, old);
            out!("apply +20 px, generation {old} of {now}: {got:?}");
            if got != ApplyOutcome::Stale {
                bail!("the old generation was not refused");
            }
            let (now, snap) = read_coherent(&r.shared, &r.outputs)?;
            out!("after, generation {now}:");
            print_heads(&snap);
            let as_applied = snap.heads.iter().all(|h| {
                plus_10
                    .get(&h.connector)
                    .is_some_and(|t| head_matches(h, t))
            });
            if !as_applied {
                bail!("the snapshot does not show the +10 px state");
            }
            out!("snapshot: shows the +10 px state on every head");
            r.apply_and_watch("disable", &off)?;
            let (now, snap) = read_coherent(&r.shared, &r.outputs)?;
            out!("disabled, generation {now}:");
            print_heads(&snap);
            r.apply_and_watch("enable", &original)
        },
        |r| r.applied,
        |r| {
            for _ in 0..3 {
                let now = r.shared.generation();
                let got = r.outputs.apply(&original, None, now);
                out!("restore, generation {now}: {got:?}");
                match got {
                    ApplyOutcome::Verified => {
                        out!("restore: verified");
                        return Ok(());
                    }
                    ApplyOutcome::Stale | ApplyOutcome::Cancelled => thread::sleep(TICK),
                    _ => break,
                }
            }
            bail!("restore did not verify")
        },
        |e| {
            err!("probe_output: restore failed: {e:#}");
            err!("probe_output: {recovery}");
        },
    )
}

enum Cmd {
    Watch,
    Snapshot,
    ApplyTest(String),
    Nudge(String),
    Reject(String, String),
}

fn parse_args() -> Result<Cmd> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        [] => Ok(Cmd::Watch),
        ["--snapshot"] => Ok(Cmd::Snapshot),
        ["--apply-test", c] => Ok(Cmd::ApplyTest((*c).into())),
        ["--nudge", c] => Ok(Cmd::Nudge((*c).into())),
        ["--reject", c] => Ok(Cmd::Reject((*c).into(), "both".into())),
        ["--reject", c, k @ ("mode" | "serial" | "both")] => {
            Ok(Cmd::Reject((*c).into(), (*k).into()))
        }
        _ => bail!(
            "usage: probe_output [--snapshot | --nudge <connector> \
             | --reject <connector> [mode|serial|both] | --apply-test <connector>]"
        ),
    }
}

fn run() -> Result<()> {
    let cmd = parse_args()?;
    let term = Arc::new(AtomicBool::new(false));
    if !matches!(cmd, Cmd::Watch) {
        // First signal sets the flag (restore, then exit); a second one,
        // with the flag already set, exits at once.
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register_conditional_shutdown(sig, 130, Arc::clone(&term))?;
            signal_hook::flag::register(sig, Arc::clone(&term))?;
        }
    }
    match &cmd {
        Cmd::Snapshot => return snapshot_cmd(),
        Cmd::ApplyTest(c) => {
            apply_test(c)?;
            if term.load(Ordering::SeqCst) {
                bail!("interrupted by a signal (state restored)");
            }
            return Ok(());
        }
        Cmd::Watch | Cmd::Nudge(_) | Cmd::Reject(..) => {}
    }
    let watchdog = Arc::new(Watchdog::default());
    watchdog.start();
    let conn = Connection::connect_to_env().context("connecting to the Wayland display")?;
    let queue = conn.new_event_queue();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    let mut p = Probe {
        conn,
        queue,
        qh,
        state: State {
            t0: Instant::now(),
            global: None,
            registry: Some(registry),
            bindings: Vec::new(),
            head_binding: HashMap::new(),
            mode_head: HashMap::new(),
            results: HashMap::new(),
            next_token: 0,
            ticks: HashSet::new(),
            term,
            applied: false,
            restoring: false,
        },
        watchdog,
    };
    // First roundtrip, with a deadline: a sync after get_registry returns
    // once every global has been announced.
    let reg_token = p.token();
    p.conn.display().sync(&p.qh, reg_token);
    p.conn.flush()?;
    if !p.pump(FIRST_DONE_TIMEOUT, |s| s.ticks.contains(&reg_token))? {
        bail!("no registry roundtrip within {FIRST_DONE_TIMEOUT:?}");
    }
    p.bind()?;
    match cmd {
        Cmd::Watch => {
            out!("watching (read-only); Ctrl-C to stop");
            loop {
                p.queue.blocking_dispatch(&mut p.state)?;
            }
        }
        Cmd::Snapshot | Cmd::ApplyTest(_) => unreachable!("handled above"),
        Cmd::Nudge(c) => {
            check_headless(&c, p.head_is_real(APPLY_BINDING, &c))?;
            nudge(&mut p, &c, false)
        }
        Cmd::Reject(c, kind) => {
            check_headless(&c, p.head_is_real(APPLY_BINDING, &c))?;
            if kind == "mode" || kind == "both" {
                bogus_mode(&mut p, &c)?;
            }
            if kind == "serial" || kind == "both" {
                nudge(&mut p, &c, true)?;
            }
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            err!("probe_output: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_rs::model::HeadInfo;

    fn ids(v: &[(u32, &str)]) -> Vec<(u32, String)> {
        v.iter().map(|&(i, c)| (i, c.to_string())).collect()
    }

    #[test]
    fn head_set_same_ids_and_connectors_in_any_order() {
        let a = ids(&[(1, "DP-2"), (2, "eDP-1")]);
        let b = ids(&[(2, "eDP-1"), (1, "DP-2")]);
        assert!(head_set_unchanged(&a, &b, 3, 3));
    }

    #[test]
    fn head_set_reused_id_with_other_connector_is_a_change() {
        let a = ids(&[(1, "DP-2"), (2, "eDP-1")]);
        let b = ids(&[(1, "DP-3"), (2, "eDP-1")]);
        assert!(!head_set_unchanged(&a, &b, 3, 3));
    }

    #[test]
    fn head_set_topology_event_since_plan_is_a_change() {
        // Fast replug: same id and connector, but New/Finished arrived.
        let a = ids(&[(1, "DP-2")]);
        assert!(!head_set_unchanged(&a, &a, 3, 5));
    }

    #[test]
    fn head_set_missing_or_extra_head_is_a_change() {
        let a = ids(&[(1, "DP-2"), (2, "eDP-1")]);
        assert!(!head_set_unchanged(&a, &ids(&[(1, "DP-2")]), 0, 0));
        let c = ids(&[(1, "DP-2"), (2, "eDP-1"), (3, "SPIKE-3")]);
        assert!(!head_set_unchanged(&a, &c, 0, 0));
    }

    fn settings(pos: (i32, i32)) -> Settings {
        Settings {
            mode: ModeChoice::Existing(10),
            size: (2560, 1440),
            refresh_mhz: 59951,
            position: pos,
            transform: Transform::Normal,
            scale: 1.0,
        }
    }

    fn plan_head(c: &str, set: Option<Settings>) -> HeadPlan {
        HeadPlan {
            head_id: 1,
            connector: c.into(),
            set,
        }
    }

    fn head(c: &str, pos: (i32, i32)) -> HeadInfo {
        let m = Mode {
            width: 2560,
            height: 1440,
            refresh_mhz: 59951,
            preferred: true,
        };
        HeadInfo {
            connector: c.into(),
            key: "k".into(),
            enabled: true,
            current_mode: Some(m),
            modes: vec![m],
            position: pos,
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    #[test]
    fn diff_plan_matches_when_every_field_agrees() {
        let mut h = head("DP-2", (0, 0));
        h.scale = 1.0 + 1.0 / 512.0; // inside the 1/256 tolerance
        let mut off = head("eDP-1", (0, 0));
        off.enabled = false;
        let snap = Snapshot::new(vec![h, off]);
        let plan = vec![
            plan_head("DP-2", Some(settings((0, 0)))),
            plan_head("eDP-1", None),
        ];
        assert_eq!(diff_plan(&plan, &snap), Vec::<String>::new());
    }

    #[test]
    fn diff_plan_lists_every_field_difference() {
        let mut h = head("DP-2", (10, 0));
        h.current_mode = Some(Mode {
            width: 1920,
            height: 1080,
            refresh_mhz: 60000,
            preferred: false,
        });
        h.scale = 1.25;
        h.transform = Transform::R90;
        let snap = Snapshot::new(vec![h]);
        let d = diff_plan(&[plan_head("DP-2", Some(settings((0, 0))))], &snap);
        assert_eq!(d.len(), 5, "{d:?}");
        assert!(d[0].contains("size 1920x1080"));
        assert!(d[1].contains("refresh 60000"));
        assert!(d[2].contains("position (10, 0)"));
        assert!(d[3].contains("scale 1.25"));
        assert!(d[4].contains("transform R90"));
    }

    #[test]
    fn diff_plan_reports_missing_current_mode_not_zero_size() {
        let mut h = head("SPIKE-3", (0, 0));
        h.current_mode = None;
        let snap = Snapshot::new(vec![h]);
        let d = diff_plan(&[plan_head("SPIKE-3", Some(settings((0, 0))))], &snap);
        assert_eq!(d.len(), 1);
        assert!(d[0].contains("no current mode reported"), "{d:?}");
        assert!(!d[0].contains("(0, 0)"));
    }

    #[test]
    fn diff_plan_reports_enable_state_and_head_set() {
        let mut off = head("DP-2", (0, 0));
        off.enabled = false;
        let snap = Snapshot::new(vec![off, head("eDP-1", (0, 0)), head("DP-9", (0, 0))]);
        let plan = vec![
            plan_head("DP-2", Some(settings((0, 0)))),
            plan_head("eDP-1", None),
            plan_head("HDMI-A-1", None),
        ];
        let d = diff_plan(&plan, &snap);
        assert_eq!(
            d,
            vec![
                "DP-2: disabled, expected enabled".to_string(),
                "eDP-1: enabled, expected disabled".to_string(),
                "HDMI-A-1: missing from the snapshot".to_string(),
                "DP-9: not in the plan".to_string(),
            ]
        );
    }

    #[test]
    fn diff_plan_scale_at_tolerance_differs() {
        let mut h = head("DP-2", (0, 0));
        h.scale = 1.0 + 1.0 / 256.0;
        let d = diff_plan(
            &[plan_head("DP-2", Some(settings((0, 0))))],
            &Snapshot::new(vec![h]),
        );
        assert_eq!(d.len(), 1);
    }

    /// Records the order of calls in `with_restore`.
    #[derive(Default)]
    struct Fake {
        log: Vec<&'static str>,
        applied: bool,
    }

    #[test]
    fn restore_runs_after_a_failing_step_and_step_error_comes_first() {
        let mut f = Fake::default();
        let mut failure_seen = false;
        let r = with_restore(
            &mut f,
            |f| {
                f.applied = true;
                f.log.push("step");
                bail!("verify timed out")
            },
            |f| f.applied,
            |f| {
                f.log.push("restore");
                Ok(())
            },
            |_| failure_seen = true,
        );
        assert_eq!(f.log, ["step", "restore"]);
        assert!(!failure_seen);
        assert_eq!(r.unwrap_err().to_string(), "verify timed out");
    }

    #[test]
    fn nothing_applied_means_no_restore() {
        let mut f = Fake::default();
        let r = with_restore(
            &mut f,
            |f| {
                f.log.push("step");
                bail!("no head named X")
            },
            |f| f.applied,
            |f| {
                f.log.push("restore");
                Ok(())
            },
            |_| panic!("no restore, no failure"),
        );
        assert_eq!(f.log, ["step"]);
        assert!(r.is_err());
    }

    #[test]
    fn failing_restore_is_an_error_and_reports_recovery() {
        let mut f = Fake::default();
        let mut failure_seen = false;
        let r = with_restore(
            &mut f,
            |f| {
                f.applied = true;
                Ok(())
            },
            |f| f.applied,
            |_| bail!("restore did not verify"),
            |_| failure_seen = true,
        );
        assert!(failure_seen);
        assert_eq!(r.unwrap_err().to_string(), "restore did not verify");
    }

    #[test]
    fn both_failing_keeps_both_messages_step_first() {
        let mut f = Fake::default();
        let r = with_restore(
            &mut f,
            |f| {
                f.applied = true;
                bail!("interrupted by a signal")
            },
            |f| f.applied,
            |_| bail!("restore did not verify"),
            |_| {},
        );
        assert_eq!(
            r.unwrap_err().to_string(),
            "interrupted by a signal; restore also failed: restore did not verify"
        );
    }

    #[test]
    fn success_on_both_is_ok() {
        let mut f = Fake::default();
        let r = with_restore(
            &mut f,
            |f| {
                f.applied = true;
                Ok(())
            },
            |f| f.applied,
            |f| {
                f.log.push("restore");
                Ok(())
            },
            |_| panic!(),
        );
        assert!(r.is_ok());
        assert_eq!(f.log, ["restore"]);
    }

    #[test]
    fn real_monitor_detection() {
        assert!(is_real(Some("Dell Inc."), Some("DELL S2722DC")));
        assert!(is_real(None, Some("M2280D")));
        assert!(!is_real(None, None));
        assert!(!is_real(Some(""), Some("")));
    }

    #[test]
    fn recovery_names_headless_output() {
        assert!(recovery_text("SPIKE-3").contains("hyprctl output remove SPIKE-3"));
        assert!(recovery_text("SPIKE-3").contains("hyprctl reload"));
    }

    #[test]
    fn only_headless_targets_are_accepted() {
        assert!(check_headless("SPIKE-3", Some(false)).is_ok());
        let real = check_headless("DP-2", Some(true)).unwrap_err().to_string();
        assert!(real.contains("only moves headless outputs"), "{real}");
        let missing = check_headless("DP-9", None).unwrap_err().to_string();
        assert!(missing.contains("no head named DP-9"), "{missing}");
    }

    #[test]
    fn apply_test_targets_move_one_head_and_keep_the_rest() {
        let mut off = head("DP-9", (0, 0));
        off.enabled = false;
        let snap = Snapshot::new(vec![head("DP-2", (5, 6)), head("TEST-1", (-220, 0)), off]);
        let original = live_targets(&snap).unwrap();
        let matches = |t: &HeadsTarget| -> Vec<bool> {
            let shown = |h: &HeadInfo| head_matches(h, &t[&h.connector]);
            snap.heads.iter().map(shown).collect()
        };
        assert_eq!(matches(&original), [true, true, true]);
        let moved = shifted(&original, "TEST-1", 10).unwrap();
        assert_eq!(matches(&moved), [true, true, false]);
        assert!(matches!(
            moved["TEST-1"],
            HeadTarget::Enabled {
                position: (-210, 0),
                ..
            }
        ));
        let off = disabled(&original, "TEST-1").unwrap();
        assert_eq!(matches(&off), [true, true, false]);
        assert!(disabled(&original, "DP-7").is_err());
        assert!(shifted(&original, "DP-9", 10).is_err());
        assert!(shifted(&original, "DP-7", 10).is_err());
    }

    #[test]
    fn the_last_enabled_output_is_never_disabled() {
        let mut off = head("DP-2", (0, 0));
        off.enabled = false;
        let snap = Snapshot::new(vec![off, head("TEST-1", (0, 0))]);
        let original = live_targets(&snap).unwrap();
        assert!(disabled(&original, "TEST-1").is_err());
    }

    #[test]
    fn live_targets_need_a_current_mode() {
        let mut h = head("DP-2", (0, 0));
        h.current_mode = None;
        assert!(live_targets(&Snapshot::new(vec![h])).is_err());
    }
}
