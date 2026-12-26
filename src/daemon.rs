//! The daemon: one apply run ([`Daemon::run_once`]) and the loop that decides
//! when to run it ([`Daemon::run_loop`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use log::{debug, error, info, warn};

use crate::config::{self, Config, Group};
use crate::events::{ApplyOutcome, DaemonEvent, Outputs, Release, Released, Shared, Unread};
use crate::matcher::is_internal;
use crate::model::{HeadInfo, Snapshot};
use crate::notify::{Dedup, Notifier};
use crate::plan::{
    compute_target, head_matches, heads_text, layout_stages, move_actions, show_actions,
    HeadTarget, HeadsTarget, Target, WsAction,
};
use crate::workspace::WorkspaceBackend;

/// How often a run restarts because the compositor cancelled its layout.
const MAX_RESTARTS: u32 = 3;
/// The pause between two reads while the monitors get ready.
const READY_POLL: Duration = Duration::from_millis(100);
/// The shortest wait before an abandoned run is repeated, whatever the
/// debounce is: the state may stay unreadable for a while.
const MIN_RETRY: Duration = Duration::from_millis(100);
/// Topology events that never pause for the debounce period delay a run by
/// about this many periods.
const MAX_DEBOUNCES: u32 = 10;

/// Why a run happens. It decides which phases the run has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Startup,
    /// A plug, an unplug, a lid change or a resume.
    Topology,
    /// Hyprland reloaded its configuration.
    HyprReloaded,
    /// Our configuration was read again; see [`Daemon::sighup_reason`].
    Sighup {
        layout: bool,
        moves: bool,
    },
    /// The user asked for it.
    Explicit,
}

impl Reason {
    /// The run applies the layout.
    pub fn layout(&self) -> bool {
        !matches!(self, Reason::Sighup { layout: false, .. })
    }

    /// The run moves workspaces and restores the focus.
    pub fn moves(&self) -> bool {
        match self {
            Reason::Startup | Reason::Topology | Reason::Explicit => true,
            Reason::HyprReloaded => false,
            Reason::Sighup { moves, .. } => *moves,
        }
    }

    /// Of two reasons, the one whose run also does what the other asks for.
    /// (Every reason that moves workspaces also applies the layout.)
    fn stronger(self, other: Reason) -> Reason {
        if (other.moves(), other.layout()) > (self.moves(), self.layout()) {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunResult {
    /// Everything that had to be done was done.
    Done,
    /// Like `Done`, but no group matches the monitors, so there was no layout
    /// and no workspace to set. A normal state for the daemon; the text is the
    /// error for somebody who asked for an apply.
    NoGroup(String),
    /// The run went through all its phases, but the layout, the readiness
    /// check, a move or a show failed. The text says what, in one line. The
    /// next trigger tries again; the caller must not.
    Incomplete(String),
    /// The head set, the lid or the power state changed, or the heads could
    /// not be read. The caller must run again.
    Abandoned,
}

/// Why a run ends early.
enum Stop {
    Abandoned,
    Backend(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Backend(e)
    }
}

/// The monitor that had the focus before a run touched anything.
struct Focus {
    connector: String,
    key: String,
    /// A run that restores the focus has started, and none has finished.
    owed: bool,
    /// A layout or a workspace command was sent since.
    disturbed: bool,
}

/// The layouts this process sent, as far as the compositor may still hold or
/// show them. Hyprland keeps the settings of a connection per connector, also
/// for the next monitor there.
#[derive(Default)]
struct Held {
    /// The key of the monitor that was on each configured connector.
    heads: BTreeMap<String, String>,
    /// A group's layout is among them.
    group: bool,
    /// They were forgotten, but the outputs were not changed since.
    forgotten: bool,
    /// The compositor did not confirm the last [`Release::Reset`].
    unconfirmed: bool,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    /// Takes in a configuration for the heads of `snap`.
    fn add(&mut self, snap: &Snapshot, group: bool) {
        if self.forgotten {
            *self = Held::default();
        }
        let heads = snap.heads.iter();
        self.heads
            .extend(heads.map(|h| (h.connector.clone(), h.key.clone())));
        self.group |= group;
    }

    /// Whether a run that wants `target` must release first, and why.
    /// `cfg` says which heads are panels.
    fn release_for(
        &self,
        cfg: &Config,
        snap: &Snapshot,
        target: &Target,
    ) -> Option<(Release, String)> {
        let changed = self.heads.iter().find_map(|(connector, key)| {
            match snap.heads.iter().find(|h| h.connector == *connector) {
                None => Some(format!("{connector} is gone")),
                Some(h) if h.key != *key => Some(format!("{connector} is now {:?}", h.key)),
                Some(_) => None,
            }
        });
        if target.matched.is_some() {
            let why = changed.filter(|_| !self.forgotten)?;
            return Some((Release::Forget, why));
        }
        let why = if let Some(why) = changed {
            why
        } else if self.group {
            "a group's layout is held".to_owned()
        } else if self.unconfirmed {
            "the last reset was not confirmed".to_owned()
        } else if self.forgotten && !self.is_empty() {
            "the monitors still show a layout that is not held any more".to_owned()
        } else if !layout_stages(snap, &target.heads).is_empty() {
            let differ = |h: &&HeadInfo| !head_matches(h, &target.heads[&h.connector]);
            let differing = snap.heads.iter().find(differ)?;
            format!("{} must change", differing.connector)
        } else {
            return None;
        };
        let panels = snap.heads.iter().filter(|h| is_internal(h, cfg));
        let panels = panels.map(|h| h.connector.clone()).collect();
        let why = format!("no group matches, and {why}");
        Some((Release::Reset(panels), why))
    }
}

pub struct Daemon<O: Outputs, W: WorkspaceBackend, N: Notifier> {
    pub cfg: Config,
    pub outputs: O,
    pub ws: W,
    pub notifier: N,
    pub shared: Shared,
    /// The compositor holds a layout for as long as this process runs. False
    /// when that ends with the run: such a process may send every setting, and
    /// has nothing to release before its first layout.
    pub stays: bool,
    dedup: Dedup,
    /// The matched group's name and settings, and the heads target, of the
    /// last run without a problem. `None` when that run matched no group, and
    /// after an incomplete run that had to move workspaces.
    last_applied: Option<(String, Group, HeadsTarget)>,
    /// The last finished run that had to apply the layout was incomplete.
    layout_owed: bool,
    /// The last finished run that had to move workspaces was incomplete.
    moves_owed: bool,
    /// Kept while runs are abandoned, if they can have changed the focus.
    focus: Option<Focus>,
    /// The value of [`Shared::reloads`] that the last successful `set_rules`
    /// covered.
    reloads_seen: u64,
    /// The full target this process last sent and saw verified. `None` after
    /// a layout that did not get that far, and after a release.
    sent_layout: Option<HeadsTarget>,
    held: Held,
    /// The last read found heads that were not announced to this process.
    unannounced: bool,
    /// Such a head was found and released, which counts as a plug: the next
    /// run must do everything.
    missed_plug: bool,
}

impl<O: Outputs, W: WorkspaceBackend, N: Notifier> Daemon<O, W, N> {
    pub fn new(cfg: Config, outputs: O, ws: W, notifier: N, shared: Shared) -> Self {
        Daemon {
            cfg,
            outputs,
            ws,
            notifier,
            shared,
            stays: true,
            dedup: Dedup::default(),
            last_applied: None,
            layout_owed: false,
            moves_owed: false,
            focus: None,
            reloads_seen: 0,
            sent_layout: None,
            held: Held::default(),
            unannounced: false,
            missed_plug: false,
        }
    }

    /// What a run must do after the config changed to `new_cfg`, compared
    /// with the last run without a problem: move workspaces when another group
    /// matches, and apply the layout when anything in the matched group or
    /// in its assignment to heads changed. What an incomplete run still owes
    /// is done as well.
    pub fn sighup_reason(&self, new_cfg: &Config, snap: &Snapshot, lid: bool) -> Reason {
        let target = compute_target(new_cfg, snap, lid);
        let new = applied(new_cfg, &target);
        let name = |a: &Option<(String, Group, HeadsTarget)>| a.as_ref().map(|a| a.0.clone());
        Reason::Sighup {
            layout: self.moves_owed || self.layout_owed || new != self.last_applied,
            moves: self.moves_owed || name(&new) != name(&self.last_applied),
        }
    }

    /// One apply run, in the phases of the spec's "Apply sequence". `Err`
    /// means that the compositor's IPC does not answer any more.
    pub fn run_once(&mut self, reason: Reason) -> anyhow::Result<RunResult> {
        match self.run_phases(reason) {
            Ok(result) => Ok(result),
            Err(Stop::Abandoned) => {
                info!("abandoned: {reason:?}, the monitors changed or could not be read");
                // Until the next run, the user can choose another monitor.
                self.focus.take_if(|f| !f.disturbed);
                Ok(RunResult::Abandoned)
            }
            Err(Stop::Backend(e)) => Err(e),
        }
    }

    /// The generation is checked after every call that can block, so that
    /// nothing is sent for a state that is gone.
    fn run_phases(&mut self, reason: Reason) -> Result<RunResult, Stop> {
        // Phase 1: target.
        let (run_gen, mut snap, lid) = self.read_outputs().ok_or(Stop::Abandoned)?;
        if snap.heads.is_empty() {
            info!("{reason:?}: no monitor is connected, nothing to do");
            self.focus = None;
            return Ok(RunResult::Done);
        }
        let before = self.ws.workspace_state()?;
        self.check(run_gen)?;
        // The layout can move the focus, and a replug can change the connector.
        if self.focus.is_none() {
            self.focus = before.focused_monitor.and_then(|connector| {
                let head = snap.heads.iter().find(|h| h.connector == connector)?;
                let key = head.key.clone();
                Some(Focus {
                    connector,
                    key,
                    owed: false,
                    disturbed: false,
                })
            });
        }
        if let Some(focus) = &mut self.focus {
            focus.owed |= reason.moves();
        }
        let mut target = compute_target(&self.cfg, &snap, lid);
        info!("{}", headline(reason, &target));
        self.report(&target, run_gen)?;

        // Phase 2: layout.
        let mut problems = Vec::new();
        let mut placeable = true;
        if reason.layout() {
            let release = self.held.release_for(&self.cfg, &snap, &target);
            if let Some((how, why)) = release.filter(|_| self.stays || !self.held.is_empty()) {
                if self.release(&how, &why, &snap, run_gen) == Released::NotDone {
                    return Err(Stop::Abandoned);
                }
                self.check(run_gen)?;
                if how != Release::Forget {
                    (snap, target) = self.plan_again(run_gen)?;
                }
            }
            // The own rules can still come, whatever the outputs show now.
            let unconfirmed = self.held.unconfirmed && target.matched.is_none();
            let mut restarts = 0;
            loop {
                let outcome = self.apply_layout(&snap, &target, run_gen)?;
                let problem = match outcome {
                    ApplyOutcome::Stale => return Err(Stop::Abandoned),
                    ApplyOutcome::Cancelled if restarts < MAX_RESTARTS => {
                        restarts += 1;
                        (snap, target) = self.plan_again(run_gen)?;
                        if enabled(&target.heads).next().is_some() {
                            continue;
                        }
                        // There was something to light when the run started.
                        "No monitor can be turned on any more."
                    }
                    _ if unconfirmed => {
                        "The compositor did not confirm that its own layout is back."
                    }
                    ApplyOutcome::Verified => break,
                    ApplyOutcome::Cancelled => "The compositor cancelled it every time.",
                    ApplyOutcome::Failed => "The compositor refused it.",
                    ApplyOutcome::Timeout => "The compositor did not confirm it in time.",
                    ApplyOutcome::Mismatch(live) => {
                        warn!("the monitors do not show the layout: {live:?}");
                        "The monitors do not show it."
                    }
                };
                placeable = false;
                let group = target.group_name.as_deref().unwrap_or("no group");
                let body = format!("{group}: {problem} Workspaces were not moved.");
                problems.push(self.notify("Monitor layout not applied", &body, run_gen)?);
                break;
            }
        }

        // Phase 3: readiness, only for a layout that this run applied: another
        // one can have monitors off that the user turned off by hand.
        if reason.layout() && !self.wait_ready(&target.heads, run_gen)? {
            let problem = "Not every monitor was ready in time, so workspaces were not moved.";
            warn!("{problem}");
            problems.push(problem.to_owned());
            placeable = false;
        }

        // Phase 4: rules. The count is read before the call: a reload that
        // comes during it is left for the next run.
        let reloads = self.shared.reloads();
        self.ws
            .set_rules(&target.rules, reloads != self.reloads_seen)?;
        self.reloads_seen = reloads;
        self.check(run_gen)?;

        if reason.moves() && placeable {
            problems.extend(self.place(&target, run_gen)?);
        }

        let incomplete = !problems.is_empty();
        // A run settles, or leaves open, only what it had to do itself.
        if reason.layout() {
            self.layout_owed = incomplete;
        }
        if reason.moves() {
            self.moves_owed = incomplete;
        }
        if !incomplete {
            self.last_applied = applied(&self.cfg, &target);
        } else if reason.moves() {
            self.last_applied = None;
        }
        self.focus.take_if(|f| reason.moves() || !f.owed);

        let no_group = target.unknown_set.as_deref();
        let no_group = no_group.map(|set| format!("no group for: {}", no_group_hint(set)));
        Ok(if incomplete {
            problems.splice(0..0, no_group);
            RunResult::Incomplete(problems.join(" "))
        } else {
            no_group.map_or(RunResult::Done, RunResult::NoGroup)
        })
    }

    /// The read that a run starts from. When the live heads are not the ones
    /// that were announced for the second time in a row, waiting does not
    /// help: Hyprland has a monitor that this process holds off. A release
    /// makes the next run see it.
    fn read_outputs(&mut self) -> Option<(u64, Snapshot, bool)> {
        let run_gen = self.shared.generation();
        let read = self.shared.coherent(&self.outputs);
        let unannounced = matches!(read, Err(Unread::Unannounced));
        let again = std::mem::replace(&mut self.unannounced, unannounced);
        if unannounced && again {
            self.unannounced = false;
            let why = "a monitor is connected that was not announced";
            let released = self.release(&Release::Forget, why, &Snapshot::default(), run_gen);
            self.missed_plug |= released != Released::NotDone;
        }
        read.ok()
    }

    /// Reads the outputs again within a run and plans with that.
    fn plan_again(&mut self, run_gen: u64) -> Result<(Snapshot, Target), Stop> {
        let read = self.shared.coherent(&self.outputs);
        let (_, snap, lid) = read.map_err(|_| Stop::Abandoned)?;
        self.check(run_gen)?;
        let target = compute_target(&self.cfg, &snap, lid);
        self.report(&target, run_gen)?;
        Ok((snap, target))
    }

    /// Makes the compositor forget the layouts of this process. `snap` has the
    /// heads of this run.
    fn release(&mut self, how: &Release, why: &str, snap: &Snapshot, run_gen: u64) -> Released {
        debug!("releasing what the compositor holds ({how:?}): {why}");
        // Also if it is not done to the end: it may be forgotten already.
        self.sent_layout = None;
        let released = self.outputs.release(how, run_gen);
        if released == Released::NotDone {
            return released;
        }
        self.disturb_focus();
        if *how == Release::Forget {
            self.held.forgotten = true;
        } else {
            self.held = Held::default();
            if released != Released::Clear {
                self.held.add(snap, false);
            }
            self.held.unconfirmed = released == Released::Unconfirmed;
        }
        released
    }

    fn check(&self, run_gen: u64) -> Result<(), Stop> {
        if self.shared.generation() == run_gen {
            Ok(())
        } else {
            Err(Stop::Abandoned)
        }
    }

    /// Notifies, which can block for a moment. Returns the whole text.
    fn notify(&self, summary: &str, body: &str, run_gen: u64) -> Result<String, Stop> {
        let text = format!("{summary}: {body}");
        warn!("{text}");
        self.notifier.notify(summary, body);
        self.check(run_gen)?;
        Ok(text)
    }

    /// Tells what is wrong with the target.
    fn report(&mut self, target: &Target, run_gen: u64) -> Result<(), Stop> {
        for warning in &target.warnings {
            warn!("{warning}");
        }
        match &target.unknown_set {
            None => self.dedup.clear(),
            Some(set) => {
                if self.dedup.should_send(set) {
                    let body = no_group_hint(set);
                    self.notify("No group for this monitor set", &body, run_gen)?;
                }
            }
        }
        Ok(())
    }

    /// Phase 2: sends the stages, and stops at the first one that is not
    /// verified. `Verified` when there is nothing to send.
    fn apply_layout(
        &mut self,
        snap: &Snapshot,
        target: &Target,
        run_gen: u64,
    ) -> Result<ApplyOutcome, Stop> {
        debug!("target: {}", heads_text(&target.heads));
        let mut stages = layout_stages(snap, &target.heads);
        // Hyprland forgets a layout when the client that set it is gone, so a
        // layout that an earlier process left is sent again, once. Without a
        // group, its own rules must not come later and undo the panel policy.
        let must_hold = if target.matched.is_some() {
            self.sent_layout.as_ref() != Some(&target.heads)
        } else {
            let off = |h: &HeadInfo| target.heads.get(&h.connector) == Some(&HeadTarget::Disabled);
            let mut panels = snap.heads.iter().filter(|h| is_internal(h, &self.cfg));
            // An earlier process can have turned the panel off.
            let not_held = self.stays && self.held.is_empty() && panels.any(off);
            self.held.unconfirmed || not_held
        };
        if stages.is_empty() && must_hold && enabled(&target.heads).next().is_some() {
            stages.push(target.heads.clone());
        }
        if stages.is_empty() {
            return Ok(ApplyOutcome::Verified);
        }
        self.sent_layout = None;
        // Without a group, only what must change is set and held.
        let shown = (self.stays && target.matched.is_none()).then_some(snap);
        for (i, stage) in stages.iter().enumerate() {
            let number = format!("stage {} of {}", i + 1, stages.len());
            debug!("{number}: {}", heads_text(stage));
            let start = Instant::now();
            let outcome = self.outputs.apply(stage, shown, run_gen);
            debug!(
                "{number}: {} after {} ms",
                outcome_name(&outcome),
                start.elapsed().as_millis()
            );
            if outcome != ApplyOutcome::Stale {
                self.held.add(snap, target.matched.is_some());
                self.disturb_focus();
            }
            self.check(run_gen)?;
            if outcome != ApplyOutcome::Verified {
                return Ok(outcome);
            }
        }
        // Without a group, not every setting was sent.
        self.sent_layout = target.matched.is_some().then(|| target.heads.clone());
        Ok(ApplyOutcome::Verified)
    }

    /// Phase 3: waits until the compositor lists every head that `heads`
    /// enables. `false` when it does not in time.
    fn wait_ready(&self, heads: &HeadsTarget, run_gen: u64) -> Result<bool, Stop> {
        let timeout = Duration::from_millis(self.cfg.settings.ready_timeout_ms);
        let deadline = Instant::now() + timeout;
        loop {
            let monitors = self.ws.monitors()?;
            self.check(run_gen)?;
            if enabled(heads).all(|c| monitors.iter().any(|m| m.enabled && m.connector == c)) {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            thread::sleep(left.min(READY_POLL));
        }
    }

    /// Phases 5 and 6: moves the workspaces, then puts a listed workspace on
    /// every monitor and the focus back where it was. Returns the problem, if
    /// there was one.
    fn place(&mut self, target: &Target, run_gen: u64) -> Result<Option<String>, Stop> {
        let mut failures = Vec::new();

        let state = self.ws.workspace_state()?;
        self.check(run_gen)?;
        self.run_actions(&move_actions(target, &state), run_gen, &mut failures)?;
        // What the compositor chose, in case the monitor from before is gone.
        let chosen = state.focused_monitor;

        let state = self.ws.workspace_state()?;
        self.check(run_gen)?;
        let focus = match &self.focus {
            None => None,
            Some(Focus { connector, key, .. }) => {
                let monitors = self.ws.monitors()?;
                self.check(run_gen)?;
                // Two monitors without a serial can have the same key: the
                // one on the old connector comes first.
                monitors
                    .into_iter()
                    .filter(|m| m.enabled && m.key == *key)
                    .min_by_key(|m| m.connector != *connector)
                    .map(|m| m.connector)
            }
        };
        let focus = focus.or(chosen);
        let actions = show_actions(target, &state, focus.as_deref());
        self.run_actions(&actions, run_gen, &mut failures)?;

        // Every failure is in the log; this has to fit on one line.
        let body = match failures.as_slice() {
            [] => return Ok(None),
            [only] => format!("{only}."),
            [first, rest @ ..] => format!("{first} (and {} more).", rest.len()),
        };
        self.notify("Workspaces not placed", &body, run_gen)
            .map(Some)
    }

    fn disturb_focus(&mut self) {
        if let Some(focus) = &mut self.focus {
            focus.disturbed = true;
        }
    }

    /// Runs every action, also after one failed.
    fn run_actions(
        &mut self,
        actions: &[WsAction],
        run_gen: u64,
        failures: &mut Vec<String>,
    ) -> Result<(), Stop> {
        for action in actions {
            self.disturb_focus();
            if let Err(e) = self.ws.run(action) {
                warn!("{e:#}");
                failures.push(format!("{e:#}"));
            }
            self.check(run_gen)?;
        }
        Ok(())
    }

    /// Runs until something is broken for good, and returns that error.
    /// Every [`DaemonEvent::Explicit`] gets an answer.
    pub fn run_loop(
        &mut self,
        rx: Receiver<DaemonEvent>,
        config_path: &Path,
    ) -> anyhow::Result<()> {
        let mut pending = Pending::default();
        let ended = self.serve(&rx, config_path, &mut pending);
        if let Err(e) = &ended {
            let answer = Err(format!("the daemon stopped: {e:#}"));
            pending.answer(&answer);
            for event in rx.try_iter() {
                if let DaemonEvent::Explicit(reply) = event {
                    let _ = reply.send(answer.clone());
                }
            }
        }
        ended
    }

    fn serve(
        &mut self,
        rx: &Receiver<DaemonEvent>,
        config_path: &Path,
        pending: &mut Pending,
    ) -> anyhow::Result<()> {
        self.run(Reason::Startup, pending)?;
        loop {
            let Some(event) = pending.next_event(rx)? else {
                self.run_pending(config_path, pending)?;
                continue;
            };
            debug!("event: {event:?}");
            match event {
                // The lid state is read from `shared` during the run: a value
                // from the queue may be old.
                DaemonEvent::Topology | DaemonEvent::Lid(_) | DaemonEvent::Resume => {
                    pending.add(Reason::Topology);
                    pending.schedule(self.debounce());
                }
                DaemonEvent::HyprReloaded => {
                    self.run(Reason::HyprReloaded, pending)?;
                }
                DaemonEvent::Sighup => {
                    self.reload_config(config_path, None, pending)?;
                }
                DaemonEvent::Explicit(reply) => {
                    // Before the run, so that it is answered if the run fails.
                    pending.waiters.push(reply);
                    self.run(Reason::Explicit, pending)?;
                }
                DaemonEvent::Fatal(text) => bail!(text),
            }
        }
    }

    /// The debounce expired. An `Explicit` that is still waiting is answered
    /// now, whatever happens.
    fn run_pending(&mut self, config_path: &Path, pending: &mut Pending) -> anyhow::Result<()> {
        pending.times = None;
        let reason = pending.reason.take();
        let result = if std::mem::take(&mut pending.sighup) {
            self.reload_config(config_path, reason, pending)?
        } else if let Some(reason) = reason {
            self.run(reason, pending)?
        } else {
            return Ok(());
        };
        if result == RunResult::Abandoned {
            pending.answer(&Err(
                "the monitors keep changing; the daemon will try again".to_owned(),
            ));
        }
        Ok(())
    }

    /// Runs once. An abandoned run stays pending; an incomplete one does not.
    fn run(&mut self, reason: Reason, pending: &mut Pending) -> anyhow::Result<RunResult> {
        let result = self.run_once(reason)?;
        match &result {
            RunResult::Done if reason.moves() => pending.answer(&Ok(())),
            RunResult::NoGroup(text) | RunResult::Incomplete(text) if reason.moves() => {
                pending.answer(&Err(text.clone()));
            }
            RunResult::Done | RunResult::NoGroup(_) | RunResult::Incomplete(_) => {}
            RunResult::Abandoned => self.retry_later(Some(reason), pending),
        }
        Ok(result)
    }

    /// Reads the config again and runs with what changed, and with `also`. A
    /// config with errors is not used. When the heads cannot be read, the old
    /// config stays until the next try, so that no run hides the change.
    fn reload_config(
        &mut self,
        path: &Path,
        also: Option<Reason>,
        pending: &mut Pending,
    ) -> anyhow::Result<RunResult> {
        let cfg = config::load(path).unwrap_or_else(|errors| {
            for e in errors {
                error!("{e}");
            }
            error!("the configuration was not reloaded");
            self.cfg.clone()
        });
        let Some((_, snap, lid)) = self.read_outputs() else {
            pending.sighup = true;
            self.retry_later(also, pending);
            return Ok(RunResult::Abandoned);
        };
        let mut reason = self.sighup_reason(&cfg, &snap, lid);
        if let Some(also) = also {
            reason = reason.stronger(also);
        }
        self.cfg = cfg;
        self.run(reason, pending)
    }

    /// Keeps `reason`, and a plug that nobody announced, for the next run.
    fn retry_later(&mut self, reason: Option<Reason>, pending: &mut Pending) {
        let plug = std::mem::take(&mut self.missed_plug).then_some(Reason::Topology);
        for reason in reason.into_iter().chain(plug) {
            pending.add(reason);
        }
        pending.schedule(self.debounce().max(MIN_RETRY));
    }

    fn debounce(&self) -> Duration {
        Duration::from_millis(self.cfg.settings.debounce_ms)
    }
}

/// What to do about monitors without a group.
fn no_group_hint(set: &str) -> String {
    format!("{set}. Run: workspace-rs save <name>")
}

/// Without the monitors that a mismatch carries.
fn outcome_name(outcome: &ApplyOutcome) -> &'static str {
    match outcome {
        ApplyOutcome::Verified => "Verified",
        ApplyOutcome::Mismatch(_) => "Mismatch",
        ApplyOutcome::Timeout => "Timeout",
        ApplyOutcome::Cancelled => "Cancelled",
        ApplyOutcome::Failed => "Failed",
        ApplyOutcome::Stale => "Stale",
    }
}

/// The log line of a run.
fn headline(reason: Reason, target: &Target) -> String {
    match &target.group_name {
        Some(name) => format!("applying: {reason:?}, group {name:?}"),
        None => format!("applying: {reason:?}, no group matches"),
    }
}

/// What [`Daemon::last_applied`] holds after a run with this target.
fn applied(cfg: &Config, target: &Target) -> Option<(String, Group, HeadsTarget)> {
    let group = &cfg.groups[target.matched.as_ref()?.group];
    Some((group.name.clone(), group.clone(), target.heads.clone()))
}

/// The connectors that `heads` enables.
fn enabled(heads: &HeadsTarget) -> impl Iterator<Item = &str> {
    heads
        .iter()
        .filter(|(_, t)| t.is_on())
        .map(|(connector, _)| connector.as_str())
}

/// What the loop still has to do.
#[derive(Default)]
struct Pending {
    /// The run to do when the debounce expires.
    reason: Option<Reason>,
    /// The config must be read again before that run.
    sighup: bool,
    /// `Explicit` requests without an answer.
    waiters: Vec<Sender<Result<(), String>>>,
    /// When the debounce expires, and when the run starts even if events keep
    /// coming.
    times: Option<(Instant, Instant)>,
}

impl Pending {
    fn add(&mut self, reason: Reason) {
        self.reason = Some(self.reason.map_or(reason, |r| r.stronger(reason)));
    }

    /// Starts the wait, or starts it again.
    fn schedule(&mut self, wait: Duration) {
        let now = Instant::now();
        let latest = self
            .times
            .map_or_else(|| now + wait * MAX_DEBOUNCES, |(_, latest)| latest);
        self.times = Some((now + wait, latest));
    }

    /// The next event, or `None` when it is time for the pending run. Events
    /// already in the queue come first, but not past the latest time.
    fn next_event(&self, rx: &Receiver<DaemonEvent>) -> anyhow::Result<Option<DaemonEvent>> {
        const GONE: &str = "every event source is gone";
        let Some((due, latest)) = self.times else {
            return rx.recv().map(Some).context(GONE);
        };
        let now = Instant::now();
        if now >= latest {
            return Ok(None);
        }
        match rx.recv_timeout(due.saturating_duration_since(now)) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!(GONE),
        }
    }

    fn answer(&mut self, answer: &Result<(), String>) {
        for reply in self.waiters.drain(..) {
            // The client may have gone away.
            let _ = reply.send(answer.clone());
        }
    }
}

#[cfg(test)]
mod held_tests;
#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::mpsc::{self, TryRecvError};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread::JoinHandle;

    use super::*;
    use crate::config::parse;
    use crate::model::{Mode, Transform};
    use crate::plan::{HeadTarget, RuleSpec, WsState};
    use crate::workspace::IpcMonitor;

    const LAPTOP: &str = "Lenovo Group Limited 0x40A9";
    const HOME_DELL: &str = "Dell Inc. DELL S2722DC ABC1234";
    const HOME_LG: &str = "LG Electronics M2280D 0x01010101";
    const SAMSUNG: &str = "Samsung Electric Company C27 X";
    const NO_GROUP: &str = "No group for this monitor set";
    const NO_LAYOUT: &str = "Monitor layout not applied";
    const NOT_PLACED: &str = "Workspaces not placed";
    const NOT_READY: &str = "Not every monitor was ready in time, so workspaces were not moved.";
    /// Upper bound for anything that must happen; other work can load the
    /// machine.
    const LONG: Duration = Duration::from_secs(20);
    const DEBOUNCE: Duration = Duration::from_millis(200);

    /// The spec's home desk, and the same desk with the lid closed. With no
    /// ready timeout the readiness check reads the monitors exactly once.
    const CONFIG: &str = r#"
[monitors]
laptop    = "Lenovo Group Limited 0x40A9"
home-dell = "Dell Inc. DELL S2722DC ABC1234"
home-lg   = "LG Electronics M2280D 0x01010101"

[settings]
debounce_ms = 200
ready_timeout_ms = 0

[[group]]
name = "home"
  [[group.output]]
  monitor    = "home-dell"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "home-lg"
  position   = [-1080, 0]
  transform  = 90
  workspaces = [4, 5]
  [[group.output]]
  monitor    = "laptop"
  position   = [320, 1440]

[[group]]
name = "home-lid"
  [[group.output]]
  monitor    = "home-dell"
  position   = [0, 0]
  workspaces = [1, 2]
  [[group.output]]
  monitor    = "home-lg"
  position   = [2560, 0]
  workspaces = [4]

[[group]]
name = "dell-only"
  [[group.output]]
  monitor    = "home-dell"
  position   = [0, 0]
  workspaces = [1, 2, 3]

[[group]]
name = "laptop-only"
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 0]
"#;

    fn cfg() -> Config {
        parse(CONFIG).unwrap()
    }

    /// `CONFIG` with the first `from` replaced.
    fn edited(from: &str, to: &str) -> String {
        let text = CONFIG.replacen(from, to, 1);
        assert_ne!(text, CONFIG, "{from:?} is not in the config");
        text
    }

    fn cfg_with(from: &str, to: &str) -> Config {
        parse(&edited(from, to)).unwrap()
    }

    fn mode(width: i32, height: i32, refresh_mhz: i32) -> Mode {
        Mode {
            width,
            height,
            refresh_mhz,
            preferred: true,
        }
    }

    fn head(connector: &str, key: &str, mode: Mode) -> HeadInfo {
        HeadInfo {
            connector: connector.into(),
            key: key.into(),
            enabled: true,
            current_mode: Some(mode),
            modes: vec![mode],
            position: (0, 0),
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    fn off(mut h: HeadInfo) -> HeadInfo {
        h.enabled = false;
        h.current_mode = None;
        h
    }

    fn laptop() -> HeadInfo {
        head("eDP-1", LAPTOP, mode(1920, 1200, 60001))
    }

    fn home_dell() -> HeadInfo {
        head("DP-2", HOME_DELL, mode(2560, 1440, 59951))
    }

    fn home_lg() -> HeadInfo {
        head("DP-3", HOME_LG, mode(1920, 1080, 60000))
    }

    /// Everything on at (0, 0): the layout has to be applied.
    fn home_snap() -> Snapshot {
        Snapshot::new(vec![laptop(), home_dell(), home_lg()])
    }

    fn home_target() -> HeadsTarget {
        compute_target(&cfg(), &home_snap(), false).heads
    }

    /// The home desk as the config wants it.
    fn settled_home_snap() -> Snapshot {
        with_layout(home_snap(), &home_target())
    }

    /// Only the panel is on. With the lid closed this needs two stages.
    fn panel_only_lid_closed_snap() -> Snapshot {
        Snapshot::new(vec![laptop(), off(home_dell())])
    }

    fn unknown_snap() -> Snapshot {
        Snapshot::new(vec![
            laptop(),
            head("HDMI-A-1", SAMSUNG, mode(2560, 1440, 59951)),
        ])
    }

    fn with_layout(mut snap: Snapshot, heads: &HeadsTarget) -> Snapshot {
        for h in &mut snap.heads {
            match &heads[&h.connector] {
                HeadTarget::Disabled => *h = off(h.clone()),
                HeadTarget::AsIs { .. } => assert!(h.enabled),
                HeadTarget::Enabled {
                    mode,
                    position,
                    scale,
                    transform,
                } => {
                    h.enabled = true;
                    h.current_mode = Some(*mode);
                    h.position = *position;
                    h.scale = *scale;
                    h.transform = *transform;
                }
            }
        }
        snap
    }

    /// Workspaces 1, 2 and 4 exist, all on the panel, which has the focus.
    fn all_on_the_panel() -> WsState {
        WsState {
            workspaces: [1, 2, 4].map(|id| (id, "eDP-1".to_owned())).into(),
            visible: [("eDP-1", 1), ("DP-2", 7), ("DP-3", 8)]
                .map(|(c, id)| (c.to_owned(), id))
                .into(),
            focused_monitor: Some("eDP-1".to_owned()),
        }
    }

    fn move_to(workspace: u32, connector: &str) -> WsAction {
        WsAction::Move {
            workspace,
            connector: connector.into(),
        }
    }

    fn show(workspace: u32, connector: &str) -> WsAction {
        WsAction::Show {
            workspace,
            connector: connector.into(),
        }
    }

    fn focus(connector: &str) -> WsAction {
        WsAction::FocusMonitor {
            connector: connector.into(),
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Snapshot,
        Release(Release),
        Apply(HeadsTarget),
        Monitors,
        State,
        SetRules(Vec<RuleSpec>, bool),
        Run(WsAction),
        Notify(String, String),
    }

    /// Which calls a hook or a failure is for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum On {
        Any,
        Snapshot,
        Release,
        Apply,
        Monitors,
        State,
        SetRules,
        Run,
        Notify,
    }

    impl Call {
        fn on(&self) -> On {
            match self {
                Call::Snapshot => On::Snapshot,
                Call::Release(_) => On::Release,
                Call::Apply(_) => On::Apply,
                Call::Monitors => On::Monitors,
                Call::State => On::State,
                Call::SetRules(..) => On::SetRules,
                Call::Run(_) => On::Run,
                Call::Notify(..) => On::Notify,
            }
        }
    }

    type Hook = Box<dyn FnMut(&mut World) + Send>;

    /// A pretend session behind the three fakes. It logs every call in one
    /// list, and a verified apply, a move and a show change its state.
    struct World {
        live: Snapshot,
        ws: WsState,
        /// Outcomes of the next applies; `Verified` when there are no more.
        outcomes: VecDeque<ApplyOutcome>,
        shared: Shared,
        calls: Vec<(Instant, Call)>,
        counts: HashMap<On, usize>,
        /// Run once, during the nth call (from 1) of that kind.
        hooks: Vec<(On, usize, Hook)>,
        /// These calls fail: `(kind, nth)`.
        failing: Vec<(On, usize)>,
        /// While true, every snapshot fails.
        unreadable: bool,
        /// While true, the snapshots have heads that were not announced.
        unannounced: bool,
        /// What the monitors show after a [`Release::Reset`]; `None`: the same
        /// as before.
        own_layout: Option<Snapshot>,
        /// The `shown` of each apply.
        shown: Vec<Option<Snapshot>>,
        /// No monitor is listed as enabled.
        not_ready: bool,
        /// This connector is not listed as enabled.
        late: Option<&'static str>,
        sent_after_stale: usize,
    }

    impl World {
        /// Logs the call, runs its hooks, and says whether it must fail.
        fn enter(&mut self, call: Call) -> bool {
            let on = call.on();
            self.calls.push((Instant::now(), call));
            let mut fails = false;
            for kind in [On::Any, on] {
                let count = self.counts.entry(kind).or_default();
                *count += 1;
                let nth = *count;
                let hooks = std::mem::take(&mut self.hooks);
                for (k, n, mut hook) in hooks {
                    if (k, n) == (kind, nth) {
                        hook(self);
                    } else {
                        self.hooks.push((k, n, hook));
                    }
                }
                fails |= self.failing.contains(&(kind, nth));
            }
            fails
        }
    }

    /// `FakeOutputs`, `FakeWs` and `FakeNotifier` in one.
    #[derive(Clone)]
    struct Fake(Arc<Mutex<World>>);

    impl Fake {
        fn world(&self) -> MutexGuard<'_, World> {
            self.0.lock().unwrap()
        }

        fn calls(&self) -> Vec<Call> {
            self.world().calls.iter().map(|(_, c)| c.clone()).collect()
        }

        fn count(&self, on: On) -> usize {
            self.world().counts.get(&on).copied().unwrap_or(0)
        }

        /// When the calls of this kind came.
        fn times(&self, on: On) -> Vec<Instant> {
            let world = self.world();
            let calls = world.calls.iter().filter(|(_, c)| c.on() == on);
            calls.map(|(t, _)| *t).collect()
        }

        fn applied(&self) -> Vec<HeadsTarget> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::Apply(heads) => Some(heads),
                    _ => None,
                })
                .collect()
        }

        fn releases(&self) -> Vec<Release> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::Release(how) => Some(how),
                    _ => None,
                })
                .collect()
        }

        fn rules_set(&self) -> Vec<Vec<RuleSpec>> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::SetRules(rules, _) => Some(rules),
                    _ => None,
                })
                .collect()
        }

        /// The `after_reload` value of each `set_rules`.
        fn reload_flags(&self) -> Vec<bool> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::SetRules(_, after_reload) => Some(after_reload),
                    _ => None,
                })
                .collect()
        }

        fn actions(&self) -> Vec<WsAction> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::Run(action) => Some(action),
                    _ => None,
                })
                .collect()
        }

        fn notes(&self) -> Vec<(String, String)> {
            let calls = self.calls().into_iter();
            calls
                .filter_map(|c| match c {
                    Call::Notify(summary, body) => Some((summary, body)),
                    _ => None,
                })
                .collect()
        }

        fn count_summary(&self, summary: &str) -> usize {
            self.notes().iter().filter(|(s, _)| s == summary).count()
        }

        fn sent_after_stale(&self) -> usize {
            self.world().sent_after_stale
        }

        fn hook(&self, on: On, nth: usize, hook: impl FnMut(&mut World) + Send + 'static) {
            self.world().hooks.push((on, nth, Box::new(hook)));
        }

        /// The state changes while the nth call of this kind runs.
        fn bump_during(&self, on: On, nth: usize) {
            self.hook(on, nth, |w| {
                w.shared.bump();
            });
        }

        fn reload_during(&self, on: On, nth: usize) {
            self.hook(on, nth, |w| {
                w.shared.note_reload();
            });
        }

        fn fail(&self, on: On, nth: usize) {
            self.world().failing.push((on, nth));
        }

        /// Forgets the calls so far, so that the next run can be looked at.
        fn reset_log(&self) {
            let mut world = self.world();
            world.calls.clear();
            world.counts.clear();
        }
    }

    impl Outputs for Fake {
        fn snapshot(&self) -> Result<Snapshot, Unread> {
            let mut world = self.world();
            let fails = world.enter(Call::Snapshot);
            if fails || world.unreadable {
                Err(Unread::Unsettled)
            } else if world.unannounced {
                Err(Unread::Unannounced)
            } else {
                Ok(world.live.clone())
            }
        }

        fn release(&self, how: &Release, run_gen: u64) -> Released {
            let mut world = self.world();
            let stale = world.shared.generation() != run_gen;
            let fails = world.enter(Call::Release(how.clone()));
            if stale || fails {
                return Released::NotDone;
            }
            if let (Release::Reset(_), Some(own)) = (how, world.own_layout.clone()) {
                world.live = own;
            }
            Released::Clear
        }

        fn apply(
            &self,
            heads: &HeadsTarget,
            shown: Option<&Snapshot>,
            run_gen: u64,
        ) -> ApplyOutcome {
            let mut world = self.world();
            let stale = world.shared.generation() != run_gen;
            world.shown.push(shown.cloned());
            world.enter(Call::Apply(heads.clone()));
            if stale {
                world.sent_after_stale += 1;
                return ApplyOutcome::Stale;
            }
            let outcome = world.outcomes.pop_front();
            let outcome = outcome.unwrap_or(ApplyOutcome::Verified);
            if outcome == ApplyOutcome::Verified {
                world.live = with_layout(world.live.clone(), heads);
            }
            outcome
        }
    }

    impl WorkspaceBackend for Fake {
        fn monitors(&self) -> anyhow::Result<Vec<IpcMonitor>> {
            let mut world = self.world();
            if world.enter(Call::Monitors) {
                bail!("no monitors");
            }
            let ready = !world.not_ready;
            let heads = world.live.heads.iter();
            Ok(heads
                .map(|h| IpcMonitor {
                    connector: h.connector.clone(),
                    key: h.key.clone(),
                    enabled: h.enabled && ready && world.late != Some(h.connector.as_str()),
                })
                .collect())
        }

        fn workspace_state(&self) -> anyhow::Result<WsState> {
            let mut world = self.world();
            if world.enter(Call::State) {
                bail!("no workspaces");
            }
            Ok(world.ws.clone())
        }

        fn set_rules(&self, rules: &[RuleSpec], after_reload: bool) -> anyhow::Result<()> {
            if self
                .world()
                .enter(Call::SetRules(rules.to_vec(), after_reload))
            {
                bail!("no rules");
            }
            Ok(())
        }

        fn run(&self, action: &WsAction) -> anyhow::Result<()> {
            let mut world = self.world();
            if world.enter(Call::Run(action.clone())) {
                bail!("{action:?} failed");
            }
            match action.clone() {
                WsAction::Move {
                    workspace,
                    connector,
                } => {
                    let id = i64::from(workspace);
                    world.ws.workspaces.retain(|(w, _)| *w != id);
                    world.ws.workspaces.push((id, connector));
                }
                WsAction::Show {
                    workspace,
                    connector,
                } => {
                    // As in Hyprland, the monitor gets the focus as well.
                    world.ws.focused_monitor = Some(connector.clone());
                    world.ws.visible.insert(connector, workspace.into());
                }
                WsAction::FocusMonitor { connector } => {
                    world.ws.focused_monitor = Some(connector);
                }
            }
            Ok(())
        }

        fn owned_rules(&self) -> anyhow::Result<Vec<(String, bool)>> {
            unreachable!("only the status command reads them")
        }
    }

    impl Notifier for Fake {
        fn notify(&self, summary: &str, body: &str) {
            self.world()
                .enter(Call::Notify(summary.to_owned(), body.to_owned()));
        }
    }

    type FakeDaemon = Daemon<Fake, Fake, Fake>;

    fn daemon_with(cfg: Config, live: Snapshot, outcomes: Vec<ApplyOutcome>) -> FakeDaemon {
        let shared = Shared::default();
        let fake = Fake(Arc::new(Mutex::new(World {
            live,
            ws: all_on_the_panel(),
            outcomes: outcomes.into(),
            shared: shared.clone(),
            calls: Vec::new(),
            counts: HashMap::new(),
            hooks: Vec::new(),
            failing: Vec::new(),
            unreadable: false,
            unannounced: false,
            own_layout: None,
            shown: Vec::new(),
            not_ready: false,
            late: None,
            sent_after_stale: 0,
        })));
        Daemon::new(cfg, fake.clone(), fake.clone(), fake, shared)
    }

    fn daemon(live: Snapshot, outcomes: Vec<ApplyOutcome>) -> FakeDaemon {
        daemon_with(cfg(), live, outcomes)
    }

    /// A daemon with one finished startup run, and an empty log.
    fn started(live: Snapshot) -> FakeDaemon {
        let mut d = daemon(live, vec![]);
        done(&mut d, Reason::Startup);
        d.ws.reset_log();
        d
    }

    #[track_caller]
    fn done(d: &mut FakeDaemon, reason: Reason) {
        assert_eq!(d.run_once(reason).unwrap(), RunResult::Done);
    }

    /// Runs on monitors without a group, and returns the text.
    #[track_caller]
    fn no_group(d: &mut FakeDaemon, reason: Reason) -> String {
        match d.run_once(reason).unwrap() {
            RunResult::NoGroup(text) => text,
            other => panic!("{other:?}"),
        }
    }

    /// Runs, and returns the text of the `Incomplete`.
    #[track_caller]
    fn incomplete(d: &mut FakeDaemon, reason: Reason) -> String {
        match d.run_once(reason).unwrap() {
            RunResult::Incomplete(text) => text,
            other => panic!("{other:?}"),
        }
    }

    #[track_caller]
    fn abandoned(d: &mut FakeDaemon, reason: Reason) {
        assert_eq!(d.run_once(reason).unwrap(), RunResult::Abandoned);
    }

    // --- reasons ---

    #[test]
    fn reasons_choose_the_phases() {
        for reason in [Reason::Startup, Reason::Topology, Reason::Explicit] {
            assert!(reason.layout() && reason.moves(), "{reason:?}");
        }
        assert!(Reason::HyprReloaded.layout() && !Reason::HyprReloaded.moves());
        for (layout, moves) in [(false, false), (true, false), (true, true)] {
            let reason = Reason::Sighup { layout, moves };
            assert_eq!((reason.layout(), reason.moves()), (layout, moves));
        }
    }

    #[test]
    fn stronger_reason_covers_both() {
        let rules_only = Reason::Sighup {
            layout: false,
            moves: false,
        };
        let by_strength = [rules_only, Reason::HyprReloaded, Reason::Topology];
        for (i, a) in by_strength.into_iter().enumerate() {
            for (j, b) in by_strength.into_iter().enumerate() {
                assert_eq!(a.stronger(b), by_strength[i.max(j)]);
            }
        }
    }

    #[test]
    fn headline_names_the_group() {
        let line = |snap, reason| headline(reason, &compute_target(&cfg(), &snap, false));
        assert_eq!(
            line(home_snap(), Reason::Startup),
            "applying: Startup, group \"home\""
        );
        assert_eq!(
            line(unknown_snap(), Reason::Explicit),
            "applying: Explicit, no group matches"
        );
    }

    // --- run_once ---

    #[test]
    fn startup_applies_layout_rules_and_moves() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Verified]);
        done(&mut d, Reason::Startup);
        assert_eq!(d.outputs.applied(), [home_target()]);
        assert_eq!(d.ws.rules_set().last().unwrap().len(), 5);
        // Moves in placement order, then shows, then the focus.
        assert_eq!(
            d.ws.actions(),
            [
                move_to(1, "DP-2"),
                move_to(2, "DP-2"),
                move_to(4, "DP-3"),
                show(1, "DP-2"),
                show(4, "DP-3"),
                focus("eDP-1"),
            ]
        );
        assert!(d.notifier.notes().is_empty());
    }

    #[test]
    fn matching_layout_is_still_sent_once_per_process() {
        let outcomes = vec![ApplyOutcome::Verified, ApplyOutcome::Mismatch(home_snap())];
        let mut d = daemon(settled_home_snap(), outcomes);
        done(&mut d, Reason::Startup);
        assert_eq!(d.outputs.applied(), [home_target()]);
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 1);
        // A tweaked layout is sent again, and does not verify.
        d.outputs.world().live = home_snap();
        incomplete(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 2);
        // The layout is right again, but was not seen verified since.
        d.outputs.world().live = settled_home_snap();
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 3);
        done(&mut d, Reason::HyprReloaded);
        assert_eq!(d.outputs.applied().len(), 3);
    }

    #[test]
    fn half_applied_layout_is_sent_again_even_if_it_looks_right() {
        let mut d = started(home_snap());
        // Two stages; the second one is lost to an unplug.
        d.shared.set_lid(true);
        d.outputs.world().live = panel_only_lid_closed_snap();
        d.outputs.bump_during(On::Apply, 1);
        abandoned(&mut d, Reason::Topology);
        // The first layout is back, by itself.
        d.shared.set_lid(false);
        d.outputs.world().live = settled_home_snap();
        d.outputs.reset_log();
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied(), [home_target()]);
    }

    #[test]
    fn rules_only_run_does_not_touch_the_sent_layout() {
        let mut d = started(home_snap());
        d.outputs.world().live = home_snap();
        let rules_only = Reason::Sighup {
            layout: false,
            moves: false,
        };
        done(&mut d, rules_only);
        assert!(d.outputs.applied().is_empty());
        d.outputs.world().live = settled_home_snap();
        done(&mut d, Reason::Topology);
        assert!(d.outputs.applied().is_empty());
    }

    #[test]
    fn no_match_never_forces_a_layout() {
        let mut d = daemon(unknown_snap(), vec![]);
        no_group(&mut d, Reason::Startup);
        assert!(d.outputs.applied().is_empty());
    }

    #[test]
    fn nothing_can_be_lit_skips_layout_and_retires_rules() {
        let mut dell = off(home_dell());
        dell.modes.clear();
        let mut d = daemon(Snapshot::new(vec![dell]), vec![]);
        done(&mut d, Reason::Topology);
        assert!(d.outputs.applied().is_empty());
        assert_eq!(d.ws.rules_set(), [vec![]]);
        assert_eq!(d.notifier.count_summary(NO_GROUP), 0);
    }

    #[test]
    fn topology_during_readiness_abandons_run() {
        let cfg = cfg_with("ready_timeout_ms = 0", "ready_timeout_ms = 60000");
        let mut d = daemon_with(cfg, home_snap(), vec![ApplyOutcome::Verified]);
        d.ws.world().not_ready = true;
        d.ws.bump_during(On::Monitors, 1);
        abandoned(&mut d, Reason::Topology);
        assert_eq!(d.ws.count(On::Monitors), 1);
        assert!(d.ws.rules_set().is_empty());
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn readiness_is_polled_until_every_head_is_listed() {
        let cfg = cfg_with("ready_timeout_ms = 0", "ready_timeout_ms = 60000");
        let mut d = daemon_with(cfg, home_snap(), vec![]);
        d.ws.world().not_ready = true;
        d.ws.hook(On::Monitors, 3, |w| w.not_ready = false);
        done(&mut d, Reason::Topology);
        let polls = &d.ws.times(On::Monitors)[..3];
        assert!(polls.windows(2).all(|w| w[1] - w[0] >= READY_POLL));
        assert!(!d.ws.actions().is_empty());
    }

    #[test]
    fn readiness_timeout_skips_moves_but_sets_rules() {
        let cfg = cfg_with("ready_timeout_ms = 0", "ready_timeout_ms = 250");
        let mut d = daemon_with(cfg, home_snap(), vec![]);
        d.ws.world().not_ready = true;
        let start = Instant::now();
        let text = incomplete(&mut d, Reason::Topology);
        assert_eq!(text, NOT_READY);
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(d.ws.count(On::Monitors) <= 4);
        assert_eq!(d.ws.rules_set().len(), 1);
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn one_monitor_that_is_not_ready_skips_the_moves() {
        for late in ["DP-2", "DP-3", "eDP-1"] {
            let mut d = daemon(home_snap(), vec![]);
            d.ws.world().late = Some(late);
            assert_eq!(incomplete(&mut d, Reason::Topology), NOT_READY, "{late}");
            assert!(d.ws.actions().is_empty(), "{late}");
        }
    }

    #[test]
    fn topology_during_move_loop_stops_moves() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.bump_during(On::Run, 1);
        abandoned(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions(), [move_to(1, "DP-2")]);
    }

    #[test]
    fn lid_closed_with_only_the_panel_on_needs_two_stages() {
        let mut d = daemon(panel_only_lid_closed_snap(), vec![]);
        d.shared.set_lid(true);
        done(&mut d, Reason::Topology);
        let stages = d.outputs.applied();
        let on: Vec<Vec<&str>> = stages.iter().map(|s| enabled(s).collect()).collect();
        assert_eq!(on, [vec!["DP-2", "eDP-1"], vec!["DP-2"]]);
    }

    #[test]
    fn unplug_between_stages_never_sends_stage_b() {
        let outcomes = vec![ApplyOutcome::Verified, ApplyOutcome::Stale];
        let mut d = daemon(panel_only_lid_closed_snap(), outcomes);
        d.outputs.bump_during(On::Apply, 1);
        d.shared.set_lid(true);
        abandoned(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 1);
        assert_eq!(d.outputs.sent_after_stale(), 0);
        assert!(d.ws.rules_set().is_empty());
    }

    #[test]
    fn stage_b_failure_keeps_both_heads_and_forgets_the_layout() {
        for outcome in [
            ApplyOutcome::Failed,
            ApplyOutcome::Timeout,
            ApplyOutcome::Mismatch(home_snap()),
        ] {
            let outcomes = vec![ApplyOutcome::Verified, outcome.clone()];
            let mut d = daemon(panel_only_lid_closed_snap(), outcomes);
            d.shared.set_lid(true);
            incomplete(&mut d, Reason::Topology);
            assert_eq!(d.outputs.applied().len(), 2, "{outcome:?}");
            assert_eq!(d.sent_layout, None, "{outcome:?}");
            assert!(d.outputs.world().live.heads.iter().all(|h| h.enabled));
            assert_eq!(d.ws.rules_set().len(), 1);
            assert!(d.ws.actions().is_empty(), "{outcome:?}");
        }
    }

    #[test]
    fn stale_apply_abandons_the_run() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Stale]);
        abandoned(&mut d, Reason::Topology);
        assert!(d.ws.rules_set().is_empty());
        assert!(d.notifier.notes().is_empty());
    }

    #[test]
    fn stage_a_failure_keeps_panel_and_still_sets_rules() {
        let mut d = daemon(panel_only_lid_closed_snap(), vec![ApplyOutcome::Failed]);
        d.shared.set_lid(true);
        incomplete(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 1);
        assert_eq!(d.ws.rules_set().len(), 1);
        assert!(d.ws.actions().is_empty());
        assert_eq!(d.notifier.count_summary(NO_LAYOUT), 1);
    }

    #[test]
    fn layout_problem_skips_moves_even_when_the_monitors_are_ready() {
        for outcome in [
            ApplyOutcome::Failed,
            ApplyOutcome::Timeout,
            ApplyOutcome::Mismatch(home_snap()),
        ] {
            let mut d = daemon(home_snap(), vec![outcome.clone()]);
            let text = incomplete(&mut d, Reason::Topology);
            assert_eq!(d.outputs.applied().len(), 1, "{outcome:?}");
            assert_eq!(d.ws.rules_set().len(), 1, "{outcome:?}");
            assert!(d.ws.actions().is_empty(), "{outcome:?}");
            let notes = d.notifier.notes();
            assert_eq!(notes.len(), 1, "{outcome:?}");
            assert_eq!(notes[0].0, NO_LAYOUT);
            assert!(notes[0].1.starts_with("home: "), "{}", notes[0].1);
            assert_eq!(text, format!("{NO_LAYOUT}: {}", notes[0].1));
        }
    }

    #[test]
    fn cancelled_layout_restarts_from_a_fresh_snapshot() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Cancelled]);
        // Meanwhile the user turned the panel off by hand.
        d.outputs.hook(On::Apply, 1, |w| {
            w.live = Snapshot::new(vec![off(laptop()), home_dell(), home_lg()]);
        });
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.count(On::Snapshot), 2);
        assert_eq!(d.outputs.applied().len(), 2);
        assert_eq!(d.ws.actions().len(), 6);
        assert!(d.notifier.notes().is_empty());
    }

    #[test]
    fn restart_plans_again_from_what_the_monitors_show_now() {
        // An unknown set with the lid closed: the Samsung keeps its live
        // state, and only the panel changes.
        let cancelled = || {
            let d = daemon(unknown_snap(), vec![ApplyOutcome::Cancelled]);
            d.shared.set_lid(true);
            d
        };
        let mut d = cancelled();
        d.outputs.hook(On::Apply, 1, |w| {
            for h in &mut w.live.heads {
                h.position = (700, 0);
            }
        });
        no_group(&mut d, Reason::Topology);
        let sent = d.outputs.applied();
        assert_eq!(sent.len(), 2);
        assert!(matches!(
            sent[1]["HDMI-A-1"],
            HeadTarget::Enabled {
                position: (700, 0),
                ..
            }
        ));
        // Somebody else turned the panel off: nothing is left to send.
        let mut d = cancelled();
        d.outputs.hook(On::Apply, 1, |w| {
            for h in &mut w.live.heads {
                if h.connector == "eDP-1" {
                    *h = off(h.clone());
                }
            }
        });
        no_group(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 1);
        assert!(d.notifier.count_summary(NO_LAYOUT) == 0);
    }

    #[test]
    fn exhausted_cancellations_skip_moves_but_set_rules() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Cancelled; 10]);
        let text = incomplete(&mut d, Reason::Topology);
        assert!(text.contains("cancelled it every time"), "{text}");
        assert_eq!(d.outputs.applied().len(), 4);
        assert_eq!(d.ws.rules_set().len(), 1);
        assert!(d.ws.actions().is_empty());
        assert_eq!(d.notifier.count_summary(NO_LAYOUT), 1);
    }

    #[test]
    fn layout_and_readiness_problems_are_both_told() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Failed]);
        d.ws.world().not_ready = true;
        let text = incomplete(&mut d, Reason::Topology);
        assert!(text.starts_with(NO_LAYOUT), "{text}");
        assert!(text.ends_with(NOT_READY), "{text}");
    }

    #[test]
    fn run_without_moves_can_be_incomplete() {
        let mut d = started(home_snap());
        d.ws.world().not_ready = true;
        let text = incomplete(&mut d, Reason::HyprReloaded);
        assert_eq!(text, NOT_READY);
        // What the last good run applied still counts.
        assert_eq!(d.last_applied.as_ref().unwrap().0, "home");
    }

    #[test]
    fn losing_every_usable_monitor_in_a_restart_is_incomplete() {
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Cancelled]);
        d.outputs.hook(On::Apply, 1, |w| {
            for h in &mut w.live.heads {
                *h = off(h.clone());
                h.modes.clear();
            }
        });
        let text = incomplete(&mut d, Reason::Topology);
        assert!(text.contains("can be turned on"), "{text}");
        assert_eq!(d.outputs.applied().len(), 1);
        assert_eq!(d.ws.rules_set(), [vec![]]);
        assert_eq!(d.notifier.count_summary(NO_LAYOUT), 1);
    }

    #[test]
    fn unreadable_heads_abandon_the_run() {
        let mut d = daemon(home_snap(), vec![]);
        d.outputs.fail(On::Snapshot, 1);
        abandoned(&mut d, Reason::Topology);
        assert_eq!(d.ws.calls(), [Call::Snapshot]);
        // The same for the read after a cancelled apply.
        let mut d = daemon(home_snap(), vec![ApplyOutcome::Cancelled]);
        d.outputs.fail(On::Snapshot, 2);
        abandoned(&mut d, Reason::Topology);
        assert!(d.ws.rules_set().is_empty());
    }

    #[test]
    fn no_match_clears_rules_and_notifies_once() {
        let mut d = daemon(unknown_snap(), vec![]);
        no_group(&mut d, Reason::Topology);
        let text = no_group(&mut d, Reason::Topology);
        assert_eq!(d.ws.rules_set(), [vec![], vec![]]);
        let expected = format!("no group for: {LAPTOP} + {SAMSUNG}. Run: workspace-rs save <name>");
        assert_eq!(text, expected);
        let body = format!("{LAPTOP} + {SAMSUNG}. Run: workspace-rs save <name>");
        assert_eq!(d.notifier.notes(), [(NO_GROUP.to_owned(), body)]);
    }

    #[test]
    fn unknown_then_matched_then_unknown_notifies_twice() {
        let mut d = daemon(unknown_snap(), vec![]);
        no_group(&mut d, Reason::Topology);
        d.outputs.world().live = home_snap();
        done(&mut d, Reason::Topology);
        d.outputs.world().live = unknown_snap();
        no_group(&mut d, Reason::Topology);
        assert_eq!(d.notifier.count_summary(NO_GROUP), 2);
    }

    #[test]
    fn topology_during_first_workspace_read_abandons_before_layout() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.bump_during(On::State, 1);
        abandoned(&mut d, Reason::Topology);
        assert!(d.outputs.applied().is_empty());
        // No notification about a monitor set that is gone, either.
        let mut d = daemon(unknown_snap(), vec![]);
        d.ws.bump_during(On::State, 1);
        abandoned(&mut d, Reason::Topology);
        assert!(d.notifier.notes().is_empty());
        no_group(&mut d, Reason::Topology);
        assert_eq!(d.notifier.count_summary(NO_GROUP), 1);
    }

    #[test]
    fn bump_during_phase5_or_phase6_reads_blocks_next_command() {
        // The nth read in a run: State 1 is the one before the layout, and
        // Monitors 1 is the readiness check.
        for (on, nth, actions) in [(On::State, 2, 0), (On::State, 3, 3), (On::Monitors, 2, 3)] {
            let mut d = daemon(home_snap(), vec![]);
            d.ws.bump_during(on, nth);
            abandoned(&mut d, Reason::Topology);
            assert_eq!(d.ws.actions().len(), actions, "{on:?} {nth}");
            assert_eq!(d.ws.calls().last().unwrap().on(), on);
        }
    }

    /// For each scenario: whichever call the change comes during, that call
    /// is the last one of the run, and the run is abandoned.
    #[test]
    fn nothing_is_called_after_the_generation_moved() {
        type Scenario = (&'static str, Reason, fn() -> FakeDaemon);
        let scenarios: [Scenario; 10] = [
            ("home", Reason::Startup, || daemon(home_snap(), vec![])),
            ("two stages", Reason::Topology, || {
                let d = daemon(panel_only_lid_closed_snap(), vec![]);
                d.shared.set_lid(true);
                d
            }),
            ("failed layout", Reason::Topology, || {
                daemon(home_snap(), vec![ApplyOutcome::Failed])
            }),
            ("cancelled layout", Reason::Topology, || {
                daemon(home_snap(), vec![ApplyOutcome::Cancelled; 10])
            }),
            ("unknown set", Reason::Topology, || {
                daemon(unknown_snap(), vec![])
            }),
            ("unknown set with a layout", Reason::Topology, || {
                let d = daemon(unknown_snap(), vec![]);
                d.shared.set_lid(true);
                d
            }),
            ("reload", Reason::HyprReloaded, || {
                daemon(home_snap(), vec![])
            }),
            ("rules only", sighup(false, false), || {
                daemon(home_snap(), vec![])
            }),
            ("late monitors", Reason::Topology, || {
                let cfg = cfg_with("ready_timeout_ms = 0", "ready_timeout_ms = 60000");
                let d = daemon_with(cfg, home_snap(), vec![]);
                d.ws.world().not_ready = true;
                d.ws.hook(On::Monitors, 2, |w| w.not_ready = false);
                d
            }),
            ("failing moves", Reason::Topology, || {
                let d = daemon(home_snap(), vec![]);
                for nth in 1..=6 {
                    d.ws.fail(On::Run, nth);
                }
                d
            }),
        ];
        for (name, reason, make) in scenarios {
            let mut d = make();
            assert_ne!(d.run_once(reason).unwrap(), RunResult::Abandoned);
            let calls = d.ws.calls();
            assert!(calls.len() >= 3, "{name}: {calls:?}");
            for i in 1..=calls.len() {
                let mut d = make();
                d.ws.bump_during(On::Any, i);
                abandoned(&mut d, reason);
                assert_eq!(d.ws.calls(), calls[..i], "{name}, call {i}");
                assert_eq!(d.last_applied, None, "{name}, call {i}");
            }
        }
    }

    #[test]
    fn focus_returns_to_the_same_monitor_on_its_new_connector() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
        // At the focus lookup the LG is on DP-2. (A real change of connector
        // moves the generation as well.)
        d.ws.hook(On::Monitors, 2, |w| {
            for h in &mut w.live.heads {
                match h.connector.as_str() {
                    "DP-3" => h.key = "another monitor".to_owned(),
                    "DP-2" => h.key = HOME_LG.to_owned(),
                    _ => {}
                }
            }
        });
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().last(), Some(&focus("DP-2")));
    }

    #[test]
    fn focus_prefers_the_old_connector_among_twins() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
        d.ws.hook(On::Monitors, 2, |w| {
            for h in &mut w.live.heads {
                h.key = HOME_LG.to_owned();
            }
        });
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().last(), Some(&focus("DP-3")));
    }

    #[test]
    fn focus_follows_the_compositor_when_its_monitor_is_gone() {
        // The lid closes: the focused panel goes dark, and the compositor
        // focuses the LG. The moves and the shows must not change that.
        let mut d = daemon(home_snap(), vec![]);
        d.shared.set_lid(true);
        d.outputs.hook(On::Apply, 1, |w| {
            w.ws.focused_monitor = Some("DP-3".to_owned());
        });
        d.ws.hook(On::Run, 1, |w| {
            w.ws.focused_monitor = Some("DP-2".to_owned());
        });
        done(&mut d, Reason::Topology);
        let actions = d.ws.actions();
        assert!(actions.contains(&show(1, "DP-2")));
        assert_eq!(actions.last(), Some(&focus("DP-3")));
    }

    #[test]
    fn focus_survives_abandoned_runs() {
        let focused = |d: &FakeDaemon| d.ws.world().ws.focused_monitor.clone();
        let mut d = daemon(home_snap(), vec![]);
        // Run 4 is the first show, which takes the focus along.
        d.ws.bump_during(On::Run, 4);
        abandoned(&mut d, Reason::Topology);
        assert_eq!(focused(&d).as_deref(), Some("DP-2"));
        // A second abandoned run and a reload run change nothing.
        d.ws.reset_log();
        d.ws.bump_during(On::State, 2);
        abandoned(&mut d, Reason::Topology);
        done(&mut d, Reason::HyprReloaded);
        done(&mut d, Reason::Topology);
        assert_eq!(focused(&d).as_deref(), Some("eDP-1"));
        // That is over: the user's new focus counts from now on.
        d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().last(), Some(&focus("DP-3")));
    }

    #[test]
    fn abandoned_run_keeps_the_focus_only_if_it_sent_something() {
        // The layout is right and was sent before, unless a case changes it.
        for (what, live, outcome, on, nth, expected) in [
            (
                "nothing sent",
                settled_home_snap(),
                None,
                On::State,
                2,
                "DP-3",
            ),
            (
                "a move sent",
                settled_home_snap(),
                None,
                On::Run,
                1,
                "eDP-1",
            ),
            ("a layout sent", home_snap(), None, On::Apply, 1, "eDP-1"),
            (
                "a layout not sent",
                home_snap(),
                Some(ApplyOutcome::Stale),
                On::Apply,
                1,
                "DP-3",
            ),
        ] {
            let mut d = started(home_snap());
            d.outputs.world().live = live;
            d.outputs.world().outcomes.extend(outcome);
            d.ws.world().ws = all_on_the_panel();
            d.ws.bump_during(on, nth);
            abandoned(&mut d, Reason::Topology);
            d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
            done(&mut d, Reason::Topology);
            assert_eq!(d.ws.actions().last(), Some(&focus(expected)), "{what}");
        }
    }

    #[test]
    fn incomplete_run_forgets_the_focus() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.bump_during(On::Run, 4);
        abandoned(&mut d, Reason::Topology);
        d.ws.world().not_ready = true;
        incomplete(&mut d, Reason::Topology);
        d.ws.world().not_ready = false;
        d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().last(), Some(&focus("DP-3")));
    }

    #[test]
    fn focus_from_an_abandoned_reload_run_does_not_stay_for_ever() {
        for (next, expected) in [
            // Its layout may have moved the focus.
            (None, "eDP-1"),
            // The repeated run ends the matter.
            (Some(Reason::HyprReloaded), "DP-3"),
        ] {
            let mut d = daemon(home_snap(), vec![]);
            d.outputs.bump_during(On::Apply, 1);
            abandoned(&mut d, Reason::HyprReloaded);
            if let Some(reason) = next {
                done(&mut d, reason);
            }
            d.ws.world().ws.focused_monitor = Some("DP-3".to_owned());
            done(&mut d, Reason::Topology);
            assert_eq!(d.ws.actions().last(), Some(&focus(expected)));
        }
    }

    #[test]
    fn focus_is_the_one_from_before_the_layout() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.hook(On::Apply, 1, |w| {
            w.ws.focused_monitor = Some("DP-2".to_owned());
        });
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().last(), Some(&focus("eDP-1")));
    }

    #[test]
    fn failed_actions_do_not_stop_the_others_and_notify_once() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.fail(On::Run, 1);
        d.ws.fail(On::Run, 4);
        let text = incomplete(&mut d, Reason::Topology);
        assert_eq!(d.ws.actions().len(), 6);
        let notes = d.notifier.notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, NOT_PLACED);
        assert_eq!(text, format!("{NOT_PLACED}: {}", notes[0].1));
        assert!(text.contains("Move"), "{text}");
        assert!(text.ends_with(" failed (and 1 more)."), "{text}");
        assert_eq!(text.lines().count(), 1);

        // One failed show is enough, and one failure has no count.
        let mut d = daemon(home_snap(), vec![]);
        d.ws.fail(On::Run, 5);
        let text = incomplete(&mut d, Reason::Topology);
        assert!(text.contains("Show"), "{text}");
        assert!(text.ends_with(" failed."), "{text}");
    }

    #[test]
    fn reload_reapplies_rules_without_moves() {
        let mut d = started(home_snap());
        d.shared.note_reload();
        // Hyprland went back to its own layout.
        d.outputs.world().live = home_snap();
        done(&mut d, Reason::HyprReloaded);
        assert_eq!(d.outputs.applied(), [home_target()]);
        assert!(d.ws.actions().is_empty());
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.reload_flags(), [true, false]);
    }

    #[test]
    fn abandoned_reload_run_keeps_flag_for_next_run() {
        let mut d = daemon(home_snap(), vec![]);
        d.shared.note_reload();
        d.ws.bump_during(On::State, 1);
        abandoned(&mut d, Reason::HyprReloaded);
        assert!(d.ws.rules_set().is_empty());
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.reload_flags(), [true]);
    }

    #[test]
    fn reload_during_layout_is_seen_at_that_runs_phase4() {
        let mut d = daemon(home_snap(), vec![]);
        d.outputs.reload_during(On::Apply, 1);
        done(&mut d, Reason::Topology);
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.reload_flags(), [true, false]);
    }

    #[test]
    fn reload_during_set_rules_stays_pending() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.reload_during(On::SetRules, 1);
        for _ in 0..3 {
            done(&mut d, Reason::Topology);
        }
        assert_eq!(d.ws.reload_flags(), [false, true, false]);
    }

    #[test]
    fn run_abandoned_after_set_rules_has_covered_the_reload() {
        let mut d = daemon(home_snap(), vec![]);
        d.shared.note_reload();
        d.ws.bump_during(On::SetRules, 1);
        abandoned(&mut d, Reason::Topology);
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.reload_flags(), [true, false]);
    }

    #[test]
    fn failed_set_rules_keeps_flag() {
        let mut d = daemon(home_snap(), vec![]);
        d.shared.note_reload();
        d.ws.fail(On::SetRules, 1);
        assert!(d.run_once(Reason::Topology).is_err());
        assert_eq!(d.reloads_seen, 0);
        assert_eq!(d.last_applied, None);
        done(&mut d, Reason::Topology);
        assert_eq!(d.ws.reload_flags(), [true, true]);
    }

    #[test]
    fn backend_connection_error_ends_run_with_error() {
        for (on, nth) in [
            (On::State, 1),
            (On::State, 2),
            (On::State, 3),
            (On::Monitors, 1),
            (On::Monitors, 2),
        ] {
            let mut d = daemon(home_snap(), vec![]);
            d.ws.fail(on, nth);
            assert!(d.run_once(Reason::Topology).is_err(), "{on:?} {nth}");
            assert_eq!(d.ws.calls().last().unwrap().on(), on);
        }
    }

    // --- sighup_reason ---

    /// Starts on the home desk, changes the config, and runs with the reason
    /// that gives. The user has moved a monitor by hand in between.
    fn sighup_after_tweak(new_cfg: Config) -> (Reason, FakeDaemon) {
        let mut d = started(home_snap());
        d.outputs.world().live = home_snap();
        let reason = d.sighup_reason(&new_cfg, &home_snap(), false);
        d.cfg = new_cfg;
        done(&mut d, reason);
        assert_eq!(d.ws.rules_set().len(), 1);
        (reason, d)
    }

    fn sighup(layout: bool, moves: bool) -> Reason {
        Reason::Sighup { layout, moves }
    }

    // --- held settings ---

    fn reset() -> Release {
        Release::Reset(["eDP-1".to_owned()].into())
    }

    fn samsung() -> HeadInfo {
        head("DP-2", SAMSUNG, mode(2560, 1440, 59951))
    }

    /// The panel and a monitor without a group on the connector where the one
    /// from home was.
    fn swapped_snap() -> Snapshot {
        Snapshot::new(vec![laptop(), samsung()])
    }

    /// The calls that change the layout, in order.
    fn layout_calls(d: &FakeDaemon) -> Vec<On> {
        let calls = d.outputs.calls().into_iter().map(|c| c.on());
        calls
            .filter(|on| matches!(on, On::Release | On::Apply | On::Snapshot))
            .collect()
    }

    #[test]
    fn unplugged_or_swapped_monitor_forgets_before_the_next_group() {
        // The Dell alone has a group; the LG is unplugged, or moved.
        let alone = Snapshot::new(vec![home_dell()]);
        let mut moved = home_snap();
        let lg = moved.heads.iter_mut().find(|h| h.key == HOME_LG);
        lg.unwrap().connector = "DP-4".into();
        for next in [alone, Snapshot::new(moved.heads)] {
            let mut d = started(home_snap());
            d.outputs.world().live = next.clone();
            done(&mut d, Reason::Topology);
            assert_eq!(layout_calls(&d), [On::Snapshot, On::Release, On::Apply]);
            assert_eq!(d.outputs.releases(), [Release::Forget]);
            let target = compute_target(&d.cfg, &next, false).heads;
            assert_eq!(d.outputs.applied(), [target]);
            assert_eq!(d.outputs.world().shown, [None, None]);
            // What is held now is right.
            d.outputs.reset_log();
            done(&mut d, Reason::Topology);
            assert_eq!(layout_calls(&d), [On::Snapshot]);
        }
    }

    #[test]
    fn same_monitors_are_never_released() {
        let mut d = started(home_snap());
        for lid in [true, false, false] {
            // Only the group changes: with the lid closed, the other one.
            d.shared.set_lid(lid);
            done(&mut d, Reason::Topology);
        }
        d.cfg = cfg_with("position   = [320, 1440]", "position   = [300, 1440]");
        done(&mut d, sighup(true, false));
        assert_eq!(d.outputs.applied().len(), 3);
        assert!(d.outputs.releases().is_empty());
    }

    #[test]
    fn unknown_set_after_a_group_is_reset_and_read_again() {
        let mut d = started(home_snap());
        d.outputs.world().live = swapped_snap();
        // By its own rules, the compositor has the panel elsewhere.
        let mut own = swapped_snap();
        own.heads.iter_mut().for_each(|h| h.position.0 += 100);
        d.outputs.world().own_layout = Some(own);
        no_group(&mut d, Reason::Topology);
        assert_eq!(layout_calls(&d), [On::Snapshot, On::Release, On::Snapshot]);
        assert_eq!(d.outputs.releases(), [reset()]);
        assert_eq!(d.notifier.count_summary(NO_GROUP), 1);
        // Nothing is held, so the next runs only look.
        d.outputs.reset_log();
        for reason in [Reason::Topology, Reason::HyprReloaded, Reason::Explicit] {
            no_group(&mut d, reason);
        }
        assert_eq!(layout_calls(&d), [On::Snapshot; 3]);
    }

    #[test]
    fn panel_change_without_a_group_resets_once_and_holds_only_the_panel() {
        let mut d = daemon(swapped_snap(), vec![]);
        d.shared.set_lid(true);
        no_group(&mut d, Reason::Startup);
        assert_eq!(
            layout_calls(&d),
            [On::Snapshot, On::Release, On::Snapshot, On::Apply]
        );
        assert_eq!(d.outputs.releases(), [reset()]);
        // What a head shows is not held.
        assert_eq!(d.outputs.world().shown, [Some(swapped_snap())]);
        d.outputs.reset_log();
        no_group(&mut d, Reason::Topology);
        assert_eq!(layout_calls(&d), [On::Snapshot]);
    }

    #[test]
    fn runs_without_a_layout_release_nothing() {
        let mut d = started(home_snap());
        d.outputs.world().live = swapped_snap();
        no_group(&mut d, sighup(false, false));
        assert!(d.outputs.releases().is_empty());
        // The next one with a layout does.
        no_group(&mut d, sighup(true, false));
        assert_eq!(d.outputs.releases(), [reset()]);
    }

    #[test]
    fn run_releases_at_most_once_even_if_it_restarts() {
        let mut d = started(home_snap());
        d.outputs.world().live = Snapshot::new(vec![home_dell()]);
        d.outputs.world().outcomes = vec![ApplyOutcome::Cancelled; 4].into();
        incomplete(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied().len(), 4);
        assert_eq!(d.outputs.releases(), [Release::Forget]);
    }

    #[test]
    fn change_during_a_release_abandons_the_run() {
        for (next, how) in [
            (Snapshot::new(vec![home_dell()]), Release::Forget),
            (swapped_snap(), reset()),
        ] {
            let mut d = started(home_snap());
            d.outputs.world().live = next;
            d.outputs.bump_during(On::Release, 1);
            abandoned(&mut d, Reason::Topology);
            assert_eq!(layout_calls(&d), [On::Snapshot, On::Release]);
            assert!(d.ws.rules_set().is_empty());
            assert_eq!(d.outputs.releases(), [how]);
        }
    }

    #[test]
    fn release_that_is_not_done_is_tried_again() {
        let mut d = started(home_snap());
        d.outputs.world().live = swapped_snap();
        d.outputs.fail(On::Release, 1);
        abandoned(&mut d, Reason::Topology);
        no_group(&mut d, Reason::Topology);
        assert_eq!(d.outputs.releases(), [reset(), reset()]);
    }

    #[test]
    fn layout_is_sent_again_after_an_abandoned_release() {
        let mut d = started(home_snap());
        let settled = d.outputs.world().live.clone();
        d.outputs.world().live = Snapshot::new(vec![home_dell()]);
        d.outputs.bump_during(On::Release, 1);
        abandoned(&mut d, Reason::Topology);
        // Everything is back and looks right, but nothing is held any more.
        d.outputs.world().live = settled;
        d.outputs.reset_log();
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.applied(), [home_target()]);
        assert!(d.outputs.releases().is_empty());
    }

    #[test]
    fn unannounced_heads_are_released_every_second_time_at_most() {
        let mut d = started(home_snap());
        d.outputs.world().unannounced = true;
        for n in 1..=7 {
            abandoned(&mut d, Reason::Topology);
            assert_eq!(d.outputs.releases().len(), n / 2, "run {n}");
        }
        assert!(d.outputs.releases().iter().all(|r| *r == Release::Forget));
        // Then the monitors can be read again, and get their layout.
        d.outputs.world().unannounced = false;
        d.outputs.reset_log();
        done(&mut d, Reason::Topology);
        assert_eq!(layout_calls(&d), [On::Snapshot, On::Apply]);
        assert_eq!(d.outputs.applied(), [home_target()]);
    }

    #[test]
    fn what_is_forgotten_is_not_released_again_for_a_group() {
        let mut d = started(home_snap());
        d.outputs.world().unannounced = true;
        abandoned(&mut d, Reason::Topology);
        abandoned(&mut d, Reason::Topology);
        d.outputs.world().unannounced = false;
        // A monitor that was configured is gone as well.
        d.outputs.world().live = Snapshot::new(vec![home_dell()]);
        done(&mut d, Reason::Topology);
        assert_eq!(d.outputs.releases(), [Release::Forget]);
        assert_eq!(d.outputs.applied().len(), 1);
    }

    #[test]
    fn only_two_unannounced_reads_in_a_row_count() {
        let mut d = started(home_snap());
        let mut run = |unannounced: bool, unreadable: bool| {
            d.outputs.world().unannounced = unannounced;
            d.outputs.world().unreadable = unreadable;
            let result = d.run_once(Reason::Topology).unwrap();
            assert_eq!(result == RunResult::Abandoned, unannounced || unreadable);
            d.outputs.releases().len()
        };
        for _ in 0..3 {
            assert_eq!(run(true, false), 0);
            assert_eq!(run(false, true), 0);
            assert_eq!(run(true, false), 0);
            assert_eq!(run(false, false), 0);
        }
        // A read during a change counts for nothing.
        assert_eq!(run(true, false), 0);
        d.outputs.reset_log();
        d.outputs.world().unannounced = true;
        d.outputs.bump_during(On::Snapshot, 1);
        abandoned(&mut d, Reason::Topology);
        assert!(d.outputs.releases().is_empty());
    }

    #[test]
    fn no_monitor_at_all_changes_nothing() {
        let mut d = started(home_snap());
        d.outputs.world().live = Snapshot::default();
        for reason in [Reason::Topology, Reason::Explicit, Reason::HyprReloaded] {
            done(&mut d, reason);
        }
        assert_eq!(
            d.outputs.calls(),
            [Call::Snapshot, Call::Snapshot, Call::Snapshot]
        );
    }

    #[test]
    fn sighup_unchanged_group_keeps_manual_layout() {
        let settings_only = cfg_with("debounce_ms = 200", "debounce_ms = 300");
        let other_group = cfg_with("position   = [2560, 0]", "position   = [2560, 100]");
        for new_cfg in [cfg(), settings_only, other_group] {
            let (reason, d) = sighup_after_tweak(new_cfg);
            assert_eq!(reason, sighup(false, false));
            assert!(d.outputs.applied().is_empty());
            assert!(d.ws.actions().is_empty());
        }
    }

    #[test]
    fn sighup_leaves_a_monitor_that_was_turned_off_by_hand() {
        let mut d = started(home_snap());
        for h in &mut d.outputs.world().live.heads {
            if h.connector == "DP-3" {
                *h = off(h.clone());
            }
        }
        d.ws.world().ws = all_on_the_panel();
        let by_hand = d.outputs.world().live.clone();
        for _ in 0..2 {
            let reason = d.sighup_reason(&cfg(), &by_hand, false);
            assert_eq!(reason, sighup(false, false));
            done(&mut d, reason);
        }
        assert_eq!(d.ws.rules_set().len(), 2);
        assert!(d.outputs.applied().is_empty());
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn runs_without_moves_never_make_sighup_move_workspaces() {
        fn refused(d: &FakeDaemon) {
            let mut world = d.ws.world();
            world.live = home_snap();
            world.outcomes = [ApplyOutcome::Failed].into();
        }
        fn not_ready(d: &FakeDaemon) {
            d.ws.world().not_ready = true;
        }
        type Break = fn(&FakeDaemon);
        let edited_cfg = cfg_with("[0, 0]", "[0, 50]");
        for (what, break_it, new_cfg, reason) in [
            ("refused", refused as Break, cfg(), Reason::HyprReloaded),
            ("not ready", not_ready, cfg(), Reason::HyprReloaded),
            (
                "sighup, refused",
                refused,
                edited_cfg.clone(),
                sighup(true, false),
            ),
            (
                "sighup, not ready",
                not_ready,
                edited_cfg,
                sighup(true, false),
            ),
        ] {
            let mut d = started(home_snap());
            // The user moves the workspaces by hand.
            d.ws.world().ws = all_on_the_panel();
            d.cfg = new_cfg.clone();
            break_it(&d);
            incomplete(&mut d, reason);
            // The layout has to be tried again, but no workspace moves.
            let next = d.sighup_reason(&new_cfg, &home_snap(), false);
            assert_eq!(next, sighup(true, false), "{what}");
            d.ws.world().not_ready = false;
            done(&mut d, Reason::HyprReloaded);
            // The user changes the layout by hand.
            d.outputs.world().live = home_snap();
            d.ws.reset_log();
            let next = d.sighup_reason(&new_cfg, &home_snap(), false);
            assert_eq!(next, sighup(false, false), "{what}");
            done(&mut d, next);
            assert!(d.outputs.applied().is_empty(), "{what}");
            assert!(d.ws.actions().is_empty(), "{what}");
        }
    }

    #[test]
    fn sighup_retries_a_failed_reload_layout_without_a_group() {
        let mut d = daemon(unknown_snap(), vec![]);
        d.shared.set_lid(true);
        no_group(&mut d, Reason::Startup);
        // The reload turned the panel on, and it cannot be turned off.
        d.outputs.world().live = unknown_snap();
        d.outputs.world().outcomes = [ApplyOutcome::Failed].into();
        incomplete(&mut d, Reason::HyprReloaded);
        let reason = d.sighup_reason(&cfg(), &unknown_snap(), true);
        assert_eq!(reason, sighup(true, false));
        // A run that only sets the rules does not settle it.
        no_group(&mut d, sighup(false, false));
        assert_eq!(d.sighup_reason(&cfg(), &unknown_snap(), true), reason);
        no_group(&mut d, reason);
        assert_eq!(d.outputs.applied().len(), 3);
        let reason = d.sighup_reason(&cfg(), &unknown_snap(), true);
        assert_eq!(reason, sighup(false, false));
    }

    #[test]
    fn reload_run_does_not_hide_moves_that_failed() {
        let mut d = daemon(home_snap(), vec![]);
        d.ws.fail(On::Run, 1);
        incomplete(&mut d, Reason::Topology);
        done(&mut d, Reason::HyprReloaded);
        let reason = d.sighup_reason(&cfg(), &home_snap(), false);
        assert_eq!(reason, sighup(true, true));
        done(&mut d, reason);
        let reason = d.sighup_reason(&cfg(), &home_snap(), false);
        assert_eq!(reason, sighup(false, false));
    }

    #[test]
    fn sighup_changed_position_reapplies_layout_without_moves() {
        let (reason, d) = sighup_after_tweak(cfg_with("[0, 0]", "[0, 50]"));
        assert_eq!(reason, sighup(true, false));
        assert_eq!(d.outputs.applied().len(), 1);
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn sighup_workspace_list_edit_reapplies_layout_without_moves() {
        let (reason, d) = sighup_after_tweak(cfg_with("[1, 2, 3]", "[1, 2]"));
        assert_eq!(reason, sighup(true, false));
        assert_eq!(d.outputs.applied(), [home_target()]);
        assert_eq!(d.ws.rules_set()[0].len(), 4);
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn sighup_alias_swap_reapplies_layout_without_moves() {
        let swapped = CONFIG
            .replacen(HOME_DELL, "swap", 1)
            .replacen(HOME_LG, HOME_DELL, 1)
            .replacen("swap", HOME_LG, 1);
        let (reason, d) = sighup_after_tweak(parse(&swapped).unwrap());
        assert_eq!(reason, sighup(true, false));
        assert_eq!(d.outputs.applied().len(), 1);
        assert!(d.ws.actions().is_empty());
    }

    #[test]
    fn sighup_with_another_group_moves_workspaces() {
        // Renamed, no longer matching, and matching again.
        let mut d = started(home_snap());
        let renamed = cfg_with("name = \"home\"", "name = \"desk\"");
        let reason = d.sighup_reason(&renamed, &home_snap(), false);
        assert_eq!(reason, sighup(true, true));
        let broken = cfg_with(HOME_DELL, "some other monitor");
        let reason = d.sighup_reason(&broken, &home_snap(), false);
        assert_eq!(reason, sighup(true, true));
        d.cfg = broken.clone();
        no_group(&mut d, reason);
        assert_eq!(d.last_applied, None);
        let reason = d.sighup_reason(&broken, &home_snap(), false);
        assert_eq!(reason, sighup(false, false));
        let reason = d.sighup_reason(&cfg(), &home_snap(), false);
        assert_eq!(reason, sighup(true, true));
    }

    #[test]
    fn sighup_after_an_incomplete_run_does_everything_again() {
        // A layout, a move, and a set without a group (its panel stays on).
        let layout = started(home_snap());
        layout.outputs.world().live = home_snap();
        let outcomes = [ApplyOutcome::Failed].into();
        layout.outputs.world().outcomes = outcomes;
        let moves = started(home_snap());
        moves.ws.world().ws = all_on_the_panel();
        moves.ws.fail(On::Run, 1);
        let no_group = daemon(unknown_snap(), vec![ApplyOutcome::Failed]);
        no_group.shared.set_lid(true);
        for (mut d, lid) in [(layout, false), (moves, false), (no_group, true)] {
            let snap = d.outputs.world().live.clone();
            let text = incomplete(&mut d, Reason::Topology);
            assert_eq!(text.starts_with("no group for: "), lid, "{text}");
            assert_eq!(d.last_applied, None);
            assert_eq!(d.sighup_reason(&cfg(), &snap, lid), sighup(true, true));
            // An abandoned run does not change that; one that is done does.
            d.ws.reset_log();
            d.ws.world().failing.clear();
            d.ws.bump_during(On::State, 1);
            abandoned(&mut d, Reason::Topology);
            assert_eq!(d.sighup_reason(&cfg(), &snap, lid), sighup(true, true));
            assert!(matches!(
                d.run_once(Reason::Topology).unwrap(),
                RunResult::Done | RunResult::NoGroup(_)
            ));
            assert_eq!(d.sighup_reason(&cfg(), &snap, lid), sighup(false, false));
        }
    }

    #[test]
    fn sighup_reason_uses_the_given_lid() {
        let d = started(home_snap());
        let reason = d.sighup_reason(&cfg(), &home_snap(), true);
        assert_eq!(reason, sighup(true, true));
    }

    // --- run_loop ---

    /// `run_loop` on its own thread.
    struct Running {
        tx: Sender<DaemonEvent>,
        fake: Fake,
        thread: JoinHandle<(FakeDaemon, anyhow::Result<()>)>,
        config: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Running {
        /// `queued` is in the queue before the loop starts.
        fn start(mut d: FakeDaemon, queued: Vec<DaemonEvent>) -> Running {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("config.toml");
            std::fs::write(&config, CONFIG).unwrap();
            let (tx, rx) = mpsc::channel();
            for event in queued {
                tx.send(event).unwrap();
            }
            let fake = d.ws.clone();
            let path = config.clone();
            let thread = thread::spawn(move || {
                let ended = d.run_loop(rx, &path);
                (d, ended)
            });
            Running {
                tx,
                fake,
                thread,
                config,
                _dir: dir,
            }
        }

        fn send(&self, event: DaemonEvent) {
            self.tx.send(event).unwrap();
        }

        fn explicit(&self) -> Receiver<Result<(), String>> {
            let (reply, answer) = mpsc::channel();
            self.send(DaemonEvent::Explicit(reply));
            answer
        }

        #[track_caller]
        fn wait_until(&self, what: &str, test: impl Fn(&Fake) -> bool) {
            let deadline = Instant::now() + LONG;
            while !test(&self.fake) {
                assert!(Instant::now() < deadline, "not in time: {what}");
                assert!(!self.thread.is_finished(), "the loop ended: {what}");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Waits until `n` runs got to the rules.
        #[track_caller]
        fn wait_rules(&self, n: usize) {
            self.wait_until("rules", |f| f.count(On::SetRules) >= n);
        }

        /// Ends the loop, which must still be running.
        fn stop(self) -> FakeDaemon {
            self.send(DaemonEvent::Fatal("end of test".to_owned()));
            let (d, ended) = self.thread.join().unwrap();
            assert_eq!(ended.unwrap_err().to_string(), "end of test");
            d
        }

        /// The error that ended the loop.
        fn error(self) -> String {
            format!("{:#}", self.thread.join().unwrap().1.unwrap_err())
        }
    }

    /// Long enough for a wrong extra run to show up.
    fn settle() {
        thread::sleep(DEBOUNCE * 3);
    }

    #[test]
    fn loop_debounces_fast_replug_into_one_run() {
        // Other work can delay the second event; then it is not a fast replug.
        for _ in 0..50 {
            let r = Running::start(daemon(home_snap(), vec![]), vec![]);
            r.wait_until("startup", |f| f.actions().len() == 6);
            r.fake.world().ws = all_on_the_panel();
            let first = Instant::now();
            r.send(DaemonEvent::Topology);
            thread::sleep(Duration::from_millis(10));
            let second = Instant::now();
            r.send(DaemonEvent::Topology);
            if first.elapsed() > DEBOUNCE / 2 {
                r.stop();
                continue;
            }
            r.wait_rules(2);
            settle();
            let d = r.stop();
            assert_eq!(d.ws.count(On::SetRules), 2);
            assert!(d.ws.times(On::Snapshot)[1] >= second + DEBOUNCE);
            // Phases 4 to 6 ran although the monitors did not change.
            assert_eq!(d.outputs.applied().len(), 1);
            assert_eq!(d.ws.actions().len(), 12);
            return;
        }
        panic!("the machine is too slow for this test");
    }

    #[test]
    fn queued_lid_events_do_not_override_shared_lid() {
        let d = daemon(home_snap(), vec![]);
        d.shared.set_lid(true);
        let queued = [false, true, false].map(DaemonEvent::Lid).into();
        let r = Running::start(d, queued);
        r.wait_rules(2);
        settle();
        let d = r.stop();
        assert_eq!(d.ws.count(On::SetRules), 2);
        let (name, _, heads) = d.last_applied.unwrap();
        assert_eq!(name, "home-lid");
        assert_eq!(heads["eDP-1"], HeadTarget::Disabled);
    }

    #[test]
    fn loop_does_everything_after_it_released_an_unannounced_head() {
        for event in [DaemonEvent::Sighup, DaemonEvent::HyprReloaded] {
            let r = Running::start(daemon(home_snap(), vec![]), vec![]);
            r.wait_until("startup", |f| f.actions().len() == 6);
            r.fake.reset_log();
            r.fake.world().ws = all_on_the_panel();
            r.fake.world().unannounced = true;
            r.fake.hook(On::Release, 1, |w| w.unannounced = false);
            // Neither reason alone would move a workspace.
            r.send(event);
            r.wait_until("the moves", |f| f.actions().len() == 6);
            settle();
            let d = r.stop();
            assert_eq!(d.outputs.releases(), [Release::Forget]);
            assert_eq!(d.outputs.applied(), [home_target()]);
            assert_eq!(d.ws.count(On::SetRules), 1);
        }
    }

    #[test]
    fn resume_triggers_a_run() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![DaemonEvent::Resume]);
        r.wait_rules(2);
        r.stop();
    }

    #[test]
    fn explicit_event_replies_with_result() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        let answer = r.explicit();
        assert_eq!(answer.recv_timeout(LONG), Ok(Ok(())));
        assert_eq!(r.fake.count(On::SetRules), 2);
        settle();
        assert_eq!(r.stop().ws.count(On::SetRules), 2);
    }

    #[test]
    fn incomplete_explicit_replies_with_the_problem_and_is_not_repeated() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.world().live = home_snap();
        r.fake.world().outcomes = [ApplyOutcome::Failed].into();
        let answer = r.explicit();
        let text = answer.recv_timeout(LONG).unwrap().unwrap_err();
        assert!(text.starts_with(NO_LAYOUT), "{text}");
        settle();
        let d = r.stop();
        assert_eq!(d.ws.count(On::SetRules), 2);
        assert_eq!(d.outputs.applied().len(), 2);
    }

    #[test]
    fn incomplete_run_is_not_repeated() {
        for event in [DaemonEvent::Topology, DaemonEvent::HyprReloaded] {
            let d = daemon(home_snap(), vec![]);
            d.ws.world().not_ready = true;
            let r = Running::start(d, vec![event]);
            r.wait_rules(2);
            settle();
            assert_eq!(r.stop().ws.count(On::SetRules), 2);
        }
    }

    #[test]
    fn explicit_without_a_group_gets_an_error() {
        let r = Running::start(daemon(unknown_snap(), vec![]), vec![]);
        let text = r.explicit().recv_timeout(LONG).unwrap().unwrap_err();
        let expected = format!("no group for: {LAPTOP} + {SAMSUNG}. Run: workspace-rs save <name>");
        assert_eq!(text, expected);
        // For the daemon that run is over.
        settle();
        let d = r.stop();
        assert_eq!(d.ws.count(On::SetRules), 2);
        assert_eq!(d.notifier.count_summary(NO_GROUP), 1);
    }

    #[test]
    fn done_reload_run_does_not_answer_a_waiting_explicit() {
        let d = daemon(home_snap(), vec![]);
        d.ws.fail(On::Snapshot, 2);
        // The reload run is done; the repeated run for the request is not.
        d.ws.hook(On::SetRules, 2, |w| w.not_ready = true);
        let (reply, answer) = mpsc::channel();
        let queued = vec![DaemonEvent::Explicit(reply), DaemonEvent::HyprReloaded];
        let r = Running::start(d, queued);
        assert_eq!(answer.recv_timeout(LONG), Ok(Err(NOT_READY.to_owned())));
        assert_eq!(r.stop().ws.count(On::SetRules), 3);
    }

    #[test]
    fn incomplete_reload_run_does_not_answer_a_waiting_explicit() {
        let d = daemon(home_snap(), vec![]);
        // The first run for the request cannot read the heads. The reload run
        // that follows finds the monitors not ready.
        d.ws.fail(On::Snapshot, 2);
        d.ws.hook(On::Snapshot, 2, |w| w.not_ready = true);
        d.ws.hook(On::SetRules, 2, |w| w.not_ready = false);
        let (reply, answer) = mpsc::channel();
        let queued = vec![DaemonEvent::Explicit(reply), DaemonEvent::HyprReloaded];
        let r = Running::start(d, queued);
        assert_eq!(answer.recv_timeout(LONG), Ok(Ok(())));
        assert_eq!(r.stop().ws.count(On::SetRules), 3);
    }

    #[test]
    fn abandoned_explicit_is_answered_after_the_next_run() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.fail(On::Snapshot, 2);
        let answer = r.explicit();
        assert_eq!(answer.recv_timeout(LONG), Ok(Ok(())));
        let d = r.stop();
        assert_eq!(d.ws.count(On::SetRules), 2);
        let reads = d.ws.times(On::Snapshot);
        assert!(reads[2] - reads[1] >= DEBOUNCE);
    }

    #[test]
    fn explicit_abandoned_twice_gets_an_error_and_is_still_retried() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.fail(On::Snapshot, 2);
        r.fake.fail(On::Snapshot, 3);
        let answer = r.explicit();
        let text = answer.recv_timeout(LONG).unwrap().unwrap_err();
        assert!(text.contains("try again"), "{text}");
        r.wait_rules(2);
        assert_eq!(answer.try_recv(), Err(TryRecvError::Disconnected));
        r.stop();
    }

    #[test]
    fn explicit_whose_run_fails_gets_the_error() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.fail(On::State, 4);
        let answer = r.explicit();
        let text = answer.recv_timeout(LONG).unwrap().unwrap_err();
        assert!(text.contains("no workspaces"), "{text}");
        assert_eq!(r.error(), "no workspaces");
    }

    #[test]
    fn every_explicit_is_answered_when_the_loop_ends() {
        // This one waits for the debounce.
        let cfg = cfg_with("debounce_ms = 200", "debounce_ms = 600000");
        let r = Running::start(daemon_with(cfg, home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.world().unreadable = true;
        let waiting = r.explicit();
        r.send(DaemonEvent::Fatal("the socket closed".to_owned()));
        assert_eq!(r.error(), "the socket closed");
        let text = waiting.try_recv().unwrap().unwrap_err();
        assert!(text.contains("the socket closed"), "{text}");

        // This one is in the queue behind the event that ends the loop.
        let (reply, queued) = mpsc::channel();
        let events = vec![
            DaemonEvent::Fatal("gone".to_owned()),
            DaemonEvent::Explicit(reply),
        ];
        let r = Running::start(daemon(home_snap(), vec![]), events);
        assert_eq!(r.error(), "gone");
        let text = queued.try_recv().unwrap().unwrap_err();
        assert!(text.contains("gone"), "{text}");
    }

    #[test]
    fn startup_error_ends_the_loop() {
        let d = daemon(home_snap(), vec![]);
        d.ws.fail(On::State, 1);
        assert_eq!(Running::start(d, vec![]).error(), "no workspaces");
    }

    #[test]
    fn loop_ends_when_every_sender_is_gone() {
        let mut d = daemon(home_snap(), vec![]);
        let (tx, rx) = mpsc::channel();
        drop(tx);
        assert!(d.run_loop(rx, Path::new("/nonexistent")).is_err());
        // The same while a run is pending.
        let mut d = daemon(home_snap(), vec![]);
        d.outputs.world().unreadable = true;
        let (tx, rx) = mpsc::channel();
        drop(tx);
        assert!(d.run_loop(rx, Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn abandoned_startup_is_repeated_without_an_event() {
        let d = daemon(home_snap(), vec![]);
        d.ws.bump_during(On::State, 1);
        let r = Running::start(d, vec![]);
        r.wait_until("moves", |f| f.actions().len() == 6);
        let d = r.stop();
        let reads = d.ws.times(On::Snapshot);
        assert!(reads[1] - reads[0] >= DEBOUNCE);
    }

    #[test]
    fn unreadable_heads_are_retried_at_the_debounce_pace() {
        for (debounce_ms, pace) in [(300, DEBOUNCE), (0, MIN_RETRY)] {
            let cfg = cfg_with("debounce_ms = 200", &format!("debounce_ms = {debounce_ms}"));
            let d = daemon_with(cfg, home_snap(), vec![]);
            d.outputs.world().unreadable = true;
            let r = Running::start(d, vec![]);
            r.wait_until("retries", |f| f.count(On::Snapshot) >= 4);
            r.fake.world().unreadable = false;
            r.wait_rules(1);
            settle();
            let d = r.stop();
            assert_eq!(d.ws.count(On::SetRules), 1);
            let reads = d.ws.times(On::Snapshot);
            assert!(reads.windows(2).all(|w| w[1] - w[0] >= pace));
        }
    }

    #[test]
    fn abandoned_topology_run_stays_pending() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.bump_during(On::Snapshot, 2);
        r.fake.bump_during(On::SetRules, 2);
        r.send(DaemonEvent::Topology);
        // Abandoned at the read, then at the rules, then done.
        r.wait_rules(3);
        settle();
        let d = r.stop();
        assert_eq!(d.ws.count(On::Snapshot), 4);
        assert_eq!(d.ws.count(On::SetRules), 3);
    }

    #[test]
    fn reload_runs_at_once_and_keeps_the_pending_topology_run() {
        let d = daemon(home_snap(), vec![]);
        d.ws.hook(On::Run, 6, |w| {
            w.ws = all_on_the_panel();
            w.shared.note_reload();
        });
        let queued = vec![DaemonEvent::Topology, DaemonEvent::HyprReloaded];
        let r = Running::start(d, queued);
        r.wait_until("moves", |f| f.actions().len() == 12);
        settle();
        let d = r.stop();
        assert_eq!(d.ws.reload_flags(), [false, true, false]);
    }

    #[test]
    fn abandoned_reload_run_is_repeated_without_moves() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_until("startup", |f| f.actions().len() == 6);
        // The user moved a workspace; no topology event follows.
        r.fake.world().ws = all_on_the_panel();
        r.fake.world().shared.note_reload();
        r.fake.fail(On::Snapshot, 2);
        r.send(DaemonEvent::HyprReloaded);
        r.wait_rules(2);
        settle();
        let d = r.stop();
        assert_eq!(d.ws.reload_flags(), [false, true]);
        assert_eq!(d.ws.actions().len(), 6);
    }

    #[test]
    fn endless_topology_events_do_not_stop_the_runs() {
        let cfg = cfg_with("debounce_ms = 200", "debounce_ms = 100");
        let r = Running::start(daemon_with(cfg, home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        let start = Instant::now();
        while r.fake.count(On::SetRules) < 3 {
            assert!(start.elapsed() < LONG);
            r.send(DaemonEvent::Topology);
            thread::sleep(Duration::from_millis(2));
        }
        r.stop();
    }

    #[test]
    fn events_waiting_in_the_queue_push_the_debounce() {
        // The debounce expires during the reload run. The event that came
        // meanwhile is read before the pending run starts.
        let d = daemon(home_snap(), vec![]);
        let later = Arc::new(Mutex::new(None::<Sender<DaemonEvent>>));
        let sender = later.clone();
        d.ws.hook(On::SetRules, 2, move |_| {
            let tx = sender.lock().unwrap().take().unwrap();
            tx.send(DaemonEvent::Topology).unwrap();
            thread::sleep(DEBOUNCE * 2);
        });
        // Holds the loop until the sender is there.
        let world = d.ws.clone();
        let hold = world.world();
        let queued = vec![DaemonEvent::Topology, DaemonEvent::HyprReloaded];
        let r = Running::start(d, queued);
        *later.lock().unwrap() = Some(r.tx.clone());
        drop(hold);
        r.wait_rules(3);
        settle();
        let d = r.stop();
        assert_eq!(d.ws.count(On::SetRules), 3);
        let rules = d.ws.times(On::SetRules);
        assert!(rules[2] - rules[1] >= DEBOUNCE * 3);
    }

    #[test]
    fn huge_waits_do_not_overflow() {
        let mut cfg = cfg();
        cfg.settings.debounce_ms = u64::MAX;
        cfg.settings.ready_timeout_ms = u64::MAX;
        let d = daemon_with(cfg, home_snap(), vec![]);
        let r = Running::start(d, vec![DaemonEvent::Topology]);
        let answer = r.explicit();
        assert_eq!(answer.recv_timeout(LONG), Ok(Ok(())));
        r.stop();
    }

    #[test]
    fn sighup_reads_the_config_again() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_until("startup", |f| f.actions().len() == 6);
        r.fake.world().ws = all_on_the_panel();
        std::fs::write(&r.config, edited("[0, 0]", "[0, 50]")).unwrap();
        r.send(DaemonEvent::Sighup);
        r.wait_rules(2);
        // A broken file changes nothing, but the rules are still set.
        std::fs::write(&r.config, "[[group]]\nname = 1\n").unwrap();
        r.send(DaemonEvent::Sighup);
        r.wait_rules(3);
        let d = r.stop();
        assert_eq!(d.cfg.groups[0].outputs[0].position, (0, 50));
        assert_eq!(d.outputs.applied().len(), 2);
        assert_eq!(d.ws.actions().len(), 6);
    }

    #[test]
    fn sighup_with_unreadable_heads_is_repeated() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_until("startup", |f| f.actions().len() == 6);
        r.fake.world().ws = all_on_the_panel();
        std::fs::write(&r.config, edited("\"home\"", "\"desk\"")).unwrap();
        // The heads cannot be read when the signal comes, but can for the
        // reload that follows. That run must not hide the new group.
        r.fake.fail(On::Snapshot, 2);
        r.send(DaemonEvent::Sighup);
        r.send(DaemonEvent::HyprReloaded);
        r.wait_until("moves", |f| f.actions().len() == 12);
        settle();
        let d = r.stop();
        assert_eq!(d.last_applied.unwrap().0, "desk");
        assert_eq!(d.ws.count(On::SetRules), 3);
    }

    #[test]
    fn sighup_retries_do_not_spin_without_a_debounce() {
        let cfg = cfg_with("debounce_ms = 200", "debounce_ms = 0");
        let r = Running::start(daemon_with(cfg, home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.world().unreadable = true;
        r.send(DaemonEvent::Sighup);
        r.wait_until("retries", |f| f.count(On::Snapshot) >= 5);
        let d = r.stop();
        let reads = d.ws.times(On::Snapshot);
        assert!(reads[1..].windows(2).all(|w| w[1] - w[0] >= MIN_RETRY));
    }

    #[test]
    fn retried_sighup_reads_the_config_only_once_more() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_rules(1);
        r.fake.fail(On::Snapshot, 2);
        r.send(DaemonEvent::Sighup);
        r.wait_rules(2);
        // Nobody asked for this edit to be read.
        std::fs::write(&r.config, edited("[0, 0]", "[0, 50]")).unwrap();
        r.send(DaemonEvent::Topology);
        r.wait_rules(3);
        assert_eq!(r.stop().cfg.groups[0].outputs[0].position, (0, 0));
    }

    #[test]
    fn abandoned_sighup_run_still_moves_later() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_until("startup", |f| f.actions().len() == 6);
        r.fake.world().ws = all_on_the_panel();
        std::fs::write(&r.config, edited("\"home\"", "\"desk\"")).unwrap();
        // Snapshot 2 gives the reason, snapshot 3 is the run's own.
        r.fake.fail(On::Snapshot, 3);
        r.send(DaemonEvent::Sighup);
        r.send(DaemonEvent::HyprReloaded);
        r.wait_until("moves", |f| f.actions().len() == 12);
        r.stop();
    }

    #[test]
    fn sighup_retry_keeps_the_pending_topology_run() {
        let r = Running::start(daemon(home_snap(), vec![]), vec![]);
        r.wait_until("startup", |f| f.actions().len() == 6);
        r.fake.world().ws = all_on_the_panel();
        // The config is the same, so only the topology event asks for moves.
        r.fake.fail(On::Snapshot, 2);
        r.fake.fail(On::Snapshot, 3);
        r.send(DaemonEvent::Topology);
        r.send(DaemonEvent::Sighup);
        r.wait_until("moves", |f| f.actions().len() == 12);
        settle();
        assert_eq!(r.stop().ws.count(On::SetRules), 2);
    }
}
