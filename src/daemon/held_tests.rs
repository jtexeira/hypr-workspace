//! The daemon on the real output thread and the fake compositor: what the
//! compositor holds for this process, and when it must not.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::{Daemon, Reason, RunResult};
use crate::config;
use crate::events::{DaemonEvent, Outputs, Shared, Unread};
use crate::notify::Notifier;
use crate::output::fake::{eventually, fallback, head, other, Asked, Fake, FakeHead, OnApply};
use crate::output::{spawn_on, OutputHandle};
use crate::plan::{RuleSpec, WsAction, WsState};
use crate::workspace::{IpcMonitor, WorkspaceBackend};

/// For everything that must succeed: enough even on a starved machine.
const LONG: Duration = Duration::from_secs(30);

const MONITORS: &str = r#"
[monitors]
panel  = "Make Model of eDP-1"
home   = "Make Model of DP-2"
office = "Make Other on DP-2"

[settings]
debounce_ms = 100
ready_timeout_ms = 0
"#;

const HOME: &str = r#"
[[group]]
name = "home"
  [[group.output]]
  monitor = "home"
  position = [500, 0]
  workspaces = [1]
  [[group.output]]
  monitor = "panel"
  position = [2420, 0]
"#;

const OFFICE: &str = r#"
[[group]]
name = "office"
  [[group.output]]
  monitor = "office"
  position = [700, 0]
  [[group.output]]
  monitor = "panel"
  position = [2620, 0]
"#;

const LAPTOP: &str = r#"
[[group]]
name = "laptop"
  [[group.output]]
  monitor = "panel"
  position = [0, 0]
"#;

/// The panel stays on and the monitor at home stays off.
const HOME_OFF: &str = r#"
[[group]]
name = "home-off"
  [[group.output]]
  monitor = "home"
  enabled = false
  [[group.output]]
  monitor = "panel"
  position = [0, 0]
"#;

/// With the lid closed.
const HOME_SHUT: &str = r#"
[[group]]
name = "home-shut"
  [[group.output]]
  monitor = "home"
  position = [500, 0]
"#;

/// Hyprland's IPC and the notifications.
#[derive(Clone)]
struct Session {
    fake: Fake,
    rules: Arc<Mutex<Vec<RuleSpec>>>,
    notes: Arc<Mutex<Vec<String>>>,
}

impl WorkspaceBackend for Session {
    fn monitors(&self) -> anyhow::Result<Vec<IpcMonitor>> {
        let monitor = |h: FakeHead| IpcMonitor {
            key: format!("Make {}", h.model),
            enabled: h.current.is_some(),
            connector: h.name,
        };
        Ok(self.fake.heads().into_iter().map(monitor).collect())
    }

    fn workspace_state(&self) -> anyhow::Result<WsState> {
        Ok(WsState::default())
    }

    /// Any change makes Hyprland work out its monitor rules again (spike 5).
    fn set_rules(&self, rules: &[RuleSpec], _: bool) -> anyhow::Result<()> {
        let mut now = self.rules.lock().unwrap();
        if *now != rules {
            *now = rules.to_vec();
            self.fake.evaluate();
        }
        Ok(())
    }

    fn run(&self, _: &WsAction) -> anyhow::Result<()> {
        Ok(())
    }

    fn owned_rules(&self) -> anyhow::Result<Vec<(String, bool)>> {
        unreachable!()
    }
}

impl Notifier for Session {
    fn notify(&self, summary: &str, _: &str) {
        self.notes.lock().unwrap().push(summary.to_owned());
    }
}

struct Rig {
    fake: Fake,
    shared: Shared,
    session: Session,
    daemon: Daemon<OutputHandle, Session, Session>,
    tx: Sender<DaemonEvent>,
    events: Receiver<DaemonEvent>,
}

/// The panel at 0 and an external at 1920, by the compositor's own rules.
fn at_home() -> Vec<FakeHead> {
    vec![head("eDP-1", 0), head("DP-2", 1920)]
}

fn rig(groups: &[&str], heads: Vec<FakeHead>) -> Rig {
    rig_with(groups, heads, LONG)
}

/// `result`: how long the compositor may take for a read or a result.
fn rig_with(groups: &[&str], heads: Vec<FakeHead>, result: Duration) -> Rig {
    let fake = Fake::start(heads);
    let shared = Shared::default();
    let (tx, events) = mpsc::channel();
    let outputs = spawn_on(&fake, shared.clone(), tx.clone(), result, LONG);
    let session = Session {
        fake: fake.clone(),
        rules: Arc::default(),
        notes: Arc::default(),
    };
    let cfg = config::parse(&(MONITORS.to_owned() + &groups.concat())).unwrap();
    let daemon = Daemon::new(
        cfg,
        outputs,
        session.clone(),
        session.clone(),
        shared.clone(),
    );
    Rig {
        fake,
        shared,
        session,
        daemon,
        tx,
        events,
    }
}

impl Rig {
    #[track_caller]
    fn done(&mut self, reason: Reason) {
        assert_eq!(self.daemon.run_once(reason).unwrap(), RunResult::Done);
    }

    #[track_caller]
    fn no_group(&mut self, reason: Reason) {
        let got = self.daemon.run_once(reason).unwrap();
        assert!(matches!(got, RunResult::NoGroup(_)), "{got:?}");
    }

    #[track_caller]
    fn abandoned(&mut self) {
        let got = self.daemon.run_once(Reason::Topology).unwrap();
        assert_eq!(got, RunResult::Abandoned);
    }

    fn topology_events(&self) -> usize {
        let events = self.events.try_iter();
        events
            .inspect(|e| assert!(matches!(e, DaemonEvent::Topology), "{e:?}"))
            .count()
    }

    /// Changes the head set and waits until the output thread has seen it.
    fn change(&self, change: impl FnOnce(&Fake)) {
        let before = self.shared.generation();
        change(&self.fake);
        self.fake.done();
        let outputs = &self.daemon.outputs;
        eventually("the change arrives", || {
            self.shared.generation() > before && outputs.snapshot() != Err(Unread::Unsettled)
        });
    }

    fn unplug(&self, name: &str) {
        self.change(|f| f.unplug(name, true));
    }

    fn plug(&self, head: FakeHead) {
        self.change(|f| f.plug(head));
    }

    /// Where a head is; `None`: off.
    #[track_caller]
    fn x_of(&self, name: &str) -> Option<i32> {
        let heads = self.fake.heads();
        let h = heads.iter().find(|h| h.name == name).unwrap();
        h.current.map(|_| h.position.0)
    }

    /// What the configurations since the last call asked for.
    fn asked(&self) -> Vec<Vec<(String, Asked)>> {
        let configurations = self.fake.take_configurations().into_iter();
        configurations.map(|c| c.into_iter().collect()).collect()
    }

    /// The names of the heads that are on.
    fn lit(&self) -> Vec<String> {
        let heads = self.fake.heads().into_iter();
        let on = heads.filter(|h| h.current.is_some());
        on.map(|h| h.name).collect()
    }

    /// Runs again for every reason, with the rules worked out after each run,
    /// and checks that nothing is sent and `lit` stays on.
    #[track_caller]
    fn settled(&mut self, lit: &[&str]) {
        self.fake.evaluate();
        assert_eq!(self.lit(), lit);
        self.asked();
        let connections = self.fake.connections();
        let reasons = [Reason::Topology, Reason::HyprReloaded, Reason::Explicit];
        for reason in reasons {
            self.no_group(reason);
            self.fake.evaluate();
            assert_eq!(self.lit(), lit);
        }
        assert!(self.asked().is_empty());
        // One read each, and no release.
        assert_eq!(self.fake.connections() - connections, reasons.len());
    }

    fn notes(&self) -> usize {
        self.session.notes.lock().unwrap().len()
    }
}

fn asked<const N: usize>(heads: [(&str, Asked); N]) -> Vec<(String, Asked)> {
    let heads: BTreeMap<_, _> = heads.map(|(c, a)| (c.to_owned(), a)).into();
    heads.into_iter().collect()
}

/// The configuration that brings the compositor's own rules back, and keeps
/// `heads` on.
fn reset<const N: usize>(heads: [&str; N]) -> Vec<(String, Asked)> {
    asked(heads.map(|c| (c, Asked::Bare)))
}

// --- another monitor on the same connector ---

#[test]
fn unplugged_monitors_leave_nothing_for_the_next_one() {
    let mut r = rig(&[HOME, LAPTOP], at_home());
    r.done(Reason::Startup);
    assert_eq!(r.fake.held(), ["DP-2", "eDP-1"]);
    r.unplug("DP-2");
    r.done(Reason::Topology);
    assert_eq!(r.fake.held(), ["eDP-1"]);
    // Nobody has a group for it, so it is where the compositor puts it.
    r.plug(other("DP-2", 300));
    assert_eq!(r.x_of("DP-2"), Some(300));
}

#[test]
fn swap_to_another_group_releases_without_a_state_in_between() {
    let mut r = rig(&[HOME, OFFICE], at_home());
    r.done(Reason::Startup);
    // Faster than the debounce. The new monitor starts where the old one was.
    r.unplug("DP-2");
    r.plug(other("DP-2", 300));
    assert_eq!(r.x_of("DP-2"), Some(500));
    r.fake.take_history();
    r.topology_events();
    let generation = r.shared.generation();
    let connections = r.fake.connections();
    r.done(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(2620), Some(700)));
    let positions = |heads: &Vec<FakeHead>| -> Vec<_> {
        let on = |h: &FakeHead| h.current.map(|_| h.position.0);
        heads.iter().map(on).collect()
    };
    let states = r.fake.take_history();
    // One frame for the layout, one for the workspace rules.
    assert!(states.len() <= 2, "{states:?}");
    for state in &states {
        assert_eq!(positions(state), [Some(2620), Some(700)]);
    }
    // The release changes no monitor, so it is no reason for another run.
    assert_eq!(r.shared.generation(), generation);
    assert_eq!(r.topology_events(), 0);
    // The run read twice; the rest is the new connection and what watched
    // the monitors while there was none.
    assert_eq!(r.fake.connections() - connections, 4);
    // Nothing changed since, so the next run has nothing to release or send.
    r.asked();
    r.done(Reason::Topology);
    assert_eq!(r.fake.connections() - connections, 5);
    assert!(r.asked().is_empty());
}

#[test]
fn swap_to_an_unknown_monitor_brings_back_the_compositors_rules() {
    let mut r = rig(&[HOME], at_home());
    r.done(Reason::Startup);
    r.unplug("DP-2");
    r.plug(other("DP-2", 300));
    assert_eq!(r.x_of("DP-2"), Some(500));
    r.asked();
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(300)));
    assert_eq!(r.asked(), [reset(["DP-2"])]);
    assert!(r.fake.held().is_empty());
}

#[test]
fn group_that_is_gone_from_the_config_is_released() {
    let mut r = rig(&[HOME], at_home());
    r.done(Reason::Startup);
    r.daemon.cfg = config::parse(MONITORS).unwrap();
    let sighup = Reason::Sighup {
        layout: true,
        moves: true,
    };
    r.no_group(sighup);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(1920)));
    assert!(r.fake.held().is_empty());
}

// --- monitors without a group ---

#[test]
fn hand_change_without_a_group_survives_runs_and_rule_changes() {
    let mut r = rig(&[HOME], vec![head("eDP-1", 0), other("DP-2", 1920)]);
    r.no_group(Reason::Startup);
    r.fake.set_rule("DP-2", true, 77);
    for reason in [Reason::Explicit, Reason::HyprReloaded, Reason::Topology] {
        r.no_group(reason);
        r.fake.evaluate();
        assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(77)));
    }
    assert!(r.asked().is_empty());
    assert_eq!(r.fake.held(), [""; 0]);
}

#[test]
fn lid_cycle_without_a_group_releases_when_the_panel_must_change() {
    let mut r = rig(&[], at_home());
    r.no_group(Reason::Startup);
    assert!(r.asked().is_empty());

    r.shared.set_lid(true);
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(1920)));
    let shut = asked([("DP-2", Asked::Bare), ("eDP-1", Asked::Off)]);
    assert_eq!(r.asked(), [reset(["DP-2"]), shut]);

    // The panel is held off, and that is what it shows.
    for reason in [Reason::Topology, Reason::HyprReloaded, Reason::Explicit] {
        r.no_group(reason);
        r.fake.evaluate();
        assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(1920)));
    }
    assert!(r.asked().is_empty());
    // The position of the other one is not held.
    r.fake.set_rule("DP-2", true, 77);
    r.no_group(Reason::Explicit);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(77)));
    assert!(r.asked().is_empty());

    r.shared.set_lid(false);
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(77)));
    assert_eq!(r.asked(), [reset(["DP-2"])]);
    assert!(r.fake.held().is_empty());
    r.no_group(Reason::Topology);
    assert!(r.asked().is_empty());
}

/// Only the panel is on in the group, but the user's rules want only the
/// external.
#[test]
fn panel_stays_on_when_the_own_rules_turn_on_the_external_instead() {
    let mut r = rig(&[HOME_OFF], at_home());
    r.done(Reason::Startup);
    r.fake.set_rule("eDP-1", false, 0);
    assert_eq!(r.lit(), ["eDP-1"]);

    r.daemon.cfg = config::parse(MONITORS).unwrap();
    for _ in 0..2 {
        r.no_group(Reason::Topology);
        r.fake.evaluate();
        assert_eq!(r.lit(), ["eDP-1", "DP-2"]);
    }
}

/// The daemon before this one held the panel off, and that ended with it.
#[test]
fn restarted_daemon_holds_the_panel_off_without_a_group() {
    let mut r = rig(&[], at_home());
    r.shared.set_lid(true);
    r.no_group(Reason::Startup);
    assert_eq!(r.lit(), ["DP-2"]);

    let outputs = spawn_on(&r.fake, r.shared.clone(), r.tx.clone(), LONG, LONG);
    let session = r.session.clone();
    let cfg = config::parse(MONITORS).unwrap();
    r.daemon = Daemon::new(cfg, outputs, session.clone(), session, r.shared.clone());
    r.asked();
    r.no_group(Reason::Startup);
    let shut = asked([("DP-2", Asked::Bare), ("eDP-1", Asked::Off)]);
    assert_eq!(r.asked(), [shut]);
    r.fake.evaluate();
    assert_eq!(r.lit(), ["DP-2"]);
    r.no_group(Reason::Topology);
    assert!(r.asked().is_empty());
}

/// With `position = "auto"` in the user's rules, an external moves when the
/// panel goes on or off. That is what those rules want, not a failure.
#[test]
fn head_that_the_own_rules_move_is_no_mismatch() {
    let mut r = rig(&[], at_home());
    r.fake.put_beside("DP-2", "eDP-1");
    r.no_group(Reason::Startup);
    r.shared.set_lid(true);
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(0)));

    r.shared.set_lid(false);
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(1920)));
}

/// The compositor's own rule for this head turns it off.
fn ruled_off(head: FakeHead) -> FakeHead {
    FakeHead {
        current: None,
        ..head
    }
}

#[test]
fn panel_that_the_own_rules_turn_off_stays_on() {
    // At home the group has it on.
    let start = || {
        let mut r = rig(&[HOME], at_home());
        r.done(Reason::Startup);
        r.fake.set_rule("eDP-1", false, 0);
        r
    };

    // Alone.
    let mut r = start();
    r.unplug("DP-2");
    r.no_group(Reason::Topology);
    r.settled(&["eDP-1"]);

    // With an unknown monitor.
    let mut r = start();
    r.unplug("DP-2");
    r.plug(other("DP-2", 300));
    r.no_group(Reason::Topology);
    r.settled(&["eDP-1", "DP-2"]);
    assert_eq!(r.x_of("DP-2"), Some(300));

    // The same monitors without their group.
    let mut r = start();
    r.daemon.cfg = config::parse(MONITORS).unwrap();
    let sighup = Reason::Sighup {
        layout: true,
        moves: true,
    };
    r.no_group(sighup);
    r.settled(&["eDP-1", "DP-2"]);
}

#[test]
fn a_panel_by_alias_that_the_own_rules_turn_off_stays_on() {
    let mut r = rig(&[HOME], vec![head("DP-1", 0), head("DP-2", 1920)]);
    let panel = MONITORS.replace(
        r#"panel  = "Make Model of eDP-1""#,
        r#"panel  = { desc = "Make Model of DP-1", internal = true }"#,
    );
    r.daemon.cfg = config::parse(&(panel.clone() + HOME)).unwrap();
    r.done(Reason::Startup);
    r.fake.set_rule("DP-1", false, 0);
    r.daemon.cfg = config::parse(&panel).unwrap();
    r.no_group(Reason::Topology);
    r.settled(&["DP-1", "DP-2"]);
}

#[test]
fn something_stays_on_whatever_the_own_rules_turn_off() {
    // The rules turn every monitor off that they do not know.
    for panel_rule in [true, false] {
        let mut r = rig(&[HOME_SHUT], at_home());
        r.shared.set_lid(true);
        r.done(Reason::Startup);
        r.fake.set_rule("eDP-1", panel_rule, 0);
        r.unplug("DP-2");
        r.plug(ruled_off(other("DP-2", 300)));
        assert_eq!(r.lit(), ["DP-2"]);
        r.no_group(Reason::Topology);
        r.settled(&["DP-2"]);
    }

    // There is no panel.
    let heads = vec![head("DP-1", 0), head("DP-2", 1920)];
    let mut r = rig(&[HOME_SHUT], heads);
    r.no_group(Reason::Startup);
    r.unplug("DP-1");
    r.done(Reason::Topology);
    r.unplug("DP-2");
    r.plug(ruled_off(other("DP-2", 300)));
    r.no_group(Reason::Topology);
    r.settled(&["DP-2"]);
}

#[test]
fn panel_that_is_kept_on_is_released_when_a_monitor_comes() {
    let mut r = rig(&[HOME], at_home());
    r.done(Reason::Startup);
    r.unplug("DP-2");
    r.no_group(Reason::Topology);
    r.settled(&["eDP-1"]);
    assert_eq!(r.fake.held(), ["eDP-1"]);
    r.shared.set_lid(true);
    r.plug(other("DP-2", 300));
    r.no_group(Reason::Topology);
    r.settled(&["DP-2"]);
    r.shared.set_lid(false);
    r.no_group(Reason::Topology);
    r.settled(&["eDP-1", "DP-2"]);
    assert_eq!(r.fake.held(), [""; 0]);
}

#[test]
fn monitor_that_was_kept_on_leaves_nothing_for_the_next_one() {
    let mut r = rig(&[HOME_SHUT], vec![head("DP-2", 1920)]);
    r.done(Reason::Startup);
    r.fake.set_rule("DP-2", false, 0);
    r.daemon.cfg = config::parse(MONITORS).unwrap();
    r.no_group(Reason::Topology);
    r.settled(&["DP-2"]);
    assert_eq!(r.fake.held(), ["DP-2"]);
    r.unplug("DP-2");
    r.plug(head("DP-1", 0));
    r.plug(ruled_off(FakeHead {
        model: "Third".into(),
        ..head("DP-2", 1920)
    }));
    r.no_group(Reason::Topology);
    // Another one is on, so this one follows the rules.
    r.settled(&["DP-1"]);
    assert_eq!(r.fake.held(), ["DP-1"]);
}

/// Enough for a read on a slow machine, and short enough to wait for.
const SHORT: Duration = Duration::from_secs(2);

fn reset_without_a_result_keeps_the_panel_policy(on_apply: OnApply) {
    let mut r = rig_with(&[HOME_SHUT], at_home(), SHORT);
    r.shared.set_lid(true);
    r.done(Reason::Startup);
    r.unplug("DP-2");
    r.plug(other("DP-2", 300));
    r.asked();
    r.topology_events();

    r.fake.set_on_apply(on_apply);
    // One note for the monitor set, and one for each run.
    for notes in [2, 3] {
        let got = r.daemon.run_once(Reason::Topology).unwrap();
        let RunResult::Incomplete(text) = got else {
            panic!("{got:?}")
        };
        assert!(text.contains("its own layout is back"), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert_eq!(r.notes(), notes);
        let policy = asked([("DP-2", Asked::Bare), ("eDP-1", Asked::Off)]);
        assert_eq!(r.asked(), [reset(["DP-2"]), policy]);
        assert_eq!(r.topology_events(), 0);
    }

    // The screens come back.
    r.fake.set_on_apply(OnApply::Succeed);
    r.fake.evaluate();
    assert_eq!(r.lit(), ["DP-2"]);

    // The next trigger does all of it, and that is enough.
    r.no_group(Reason::Topology);
    assert!(r.asked().contains(&reset(["DP-2"])));
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(300)));
    r.settled(&["DP-2"]);
}

#[test]
fn reset_on_blank_screens_keeps_the_panel_policy() {
    reset_without_a_result_keeps_the_panel_policy(OnApply::Blank);
}

#[test]
fn reset_that_is_ignored_keeps_the_panel_policy() {
    reset_without_a_result_keeps_the_panel_policy(OnApply::Ignore);
}

#[test]
fn group_after_an_unconfirmed_reset_is_applied_and_held() {
    let mut r = rig_with(&[HOME], at_home(), SHORT);
    r.done(Reason::Startup);
    r.unplug("DP-2");
    r.fake.set_on_apply(OnApply::Blank);
    let got = r.daemon.run_once(Reason::Topology).unwrap();
    assert!(matches!(got, RunResult::Incomplete(_)), "{got:?}");
    r.fake.set_on_apply(OnApply::Succeed);
    r.plug(head("DP-2", 1920));
    r.done(Reason::Topology);
    r.fake.evaluate();
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(2420), Some(500)));
    r.asked();
    r.done(Reason::Topology);
    assert!(r.asked().is_empty());
}

#[test]
fn mode_that_is_not_listed_is_left_alone_without_a_group() {
    let odd = Some((1234, 777, 12345));
    let mut unknown = other("DP-2", 300);
    unknown.current = odd;
    let mode = |r: &Rig| {
        let heads = r.fake.heads();
        heads.iter().find(|h| h.name == "DP-2").unwrap().current
    };
    let mut r = rig(&[], vec![head("eDP-1", 0), unknown]);
    r.no_group(Reason::Startup);
    r.settled(&["eDP-1", "DP-2"]);
    assert_eq!((mode(&r), r.fake.held().len()), (odd, 0));

    r.shared.set_lid(true);
    r.no_group(Reason::Topology);
    let shut = asked([("DP-2", Asked::Bare), ("eDP-1", Asked::Off)]);
    assert_eq!(r.asked().last(), Some(&shut));
    r.settled(&["DP-2"]);
    assert_eq!(mode(&r), odd);
}

#[test]
fn group_with_what_is_shown_already_is_held() {
    let mut r = rig(&[], at_home());
    r.shared.set_lid(true);
    r.no_group(Reason::Startup);
    // What `save` gives for it.
    let shown = HOME_SHUT.replace("[500, 0]", "[1920, 0]");
    r.daemon.cfg = config::parse(&(MONITORS.to_owned() + &shown)).unwrap();
    r.done(Reason::Topology);
    r.fake.set_rule("DP-2", true, 77);
    assert_eq!(r.x_of("DP-2"), Some(1920));
}

// --- a monitor that comes back held off ---

/// Leaves DP-2 off, connected and not announced.
fn with_unannounced_head(r: &mut Rig) {
    r.done(Reason::Startup);
    assert_eq!(r.x_of("DP-2"), None);
    r.unplug("DP-2");
    r.topology_events();
    r.fake.plug(head("DP-2", 1920));
    assert_eq!(r.x_of("DP-2"), None);
    assert_eq!(r.daemon.outputs.snapshot(), Err(Unread::Unannounced));
    r.asked();
}

#[test]
fn unannounced_head_is_released_after_two_runs() {
    let mut r = rig(&[HOME_OFF], at_home());
    with_unannounced_head(&mut r);
    let connections = r.fake.connections();
    r.abandoned();
    assert_eq!(r.fake.connections() - connections, 1);
    assert_eq!(r.topology_events(), 0);
    r.abandoned();
    assert_eq!(r.topology_events(), 1);
    r.done(Reason::Topology);
    let layout = asked([("DP-2", Asked::Off), ("eDP-1", Asked::Settings)]);
    assert_eq!(r.asked(), [layout]);
    assert_eq!(r.topology_events(), 0);
}

#[test]
fn unannounced_head_without_a_group_is_turned_on() {
    let mut r = rig(&[HOME_OFF], at_home());
    with_unannounced_head(&mut r);
    r.daemon.cfg = config::parse(MONITORS).unwrap();
    r.abandoned();
    r.abandoned();
    r.no_group(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(0), Some(1920)));
    // The panel was the only one on, so it is kept on.
    assert_eq!(r.fake.held(), ["eDP-1"]);
}

#[test]
fn loop_recovers_from_an_unannounced_head() {
    let mut r = rig(&[HOME_OFF], at_home());
    with_unannounced_head(&mut r);
    // What the loop knows of: the unplug. The run after the recovery is the
    // one that sends a layout.
    r.tx.send(DaemonEvent::Topology).unwrap();
    let Rig {
        fake,
        mut daemon,
        tx,
        events,
        ..
    } = r;
    let ended = thread::spawn(move || daemon.run_loop(events, Path::new("/nonexistent")));
    let layout = asked([("DP-2", Asked::Off), ("eDP-1", Asked::Settings)]);
    let mut sent = Vec::new();
    let sent = Mutex::new(&mut sent);
    eventually("the layout is applied", || {
        let mut sent = sent.lock().unwrap();
        sent.extend(fake.take_configurations());
        !sent.is_empty()
    });
    let sent: Vec<Vec<_>> = std::mem::take(&mut **sent.lock().unwrap())
        .into_iter()
        .map(|c| c.into_iter().collect())
        .collect();
    assert_eq!(sent, [layout]);
    tx.send(DaemonEvent::Fatal("enough".into())).unwrap();
    assert!(ended.join().unwrap().is_err());
}

// --- FALLBACK ---

#[test]
fn panel_comes_on_when_only_fallback_is_left() {
    for groups in [&[HOME_SHUT][..], &[HOME_SHUT, LAPTOP]] {
        let mut r = rig(groups, at_home());
        r.shared.set_lid(true);
        r.done(Reason::Startup);
        assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (None, Some(500)));
        r.change(|f| {
            f.unplug("DP-2", true);
            f.plug(fallback());
        });
        let got = r.daemon.run_once(Reason::Topology).unwrap();
        assert!(!matches!(got, RunResult::Abandoned), "{got:?}");
        assert_eq!(r.x_of("eDP-1"), Some(0));
        // It ends when a monitor is on again, which is no event.
        r.topology_events();
        let generation = r.shared.generation();
        r.fake.unplug("FALLBACK", true);
        r.fake.done();
        assert!(r.daemon.outputs.snapshot().is_ok());
        assert_eq!(r.shared.generation(), generation);
    }
}

#[test]
fn nothing_happens_without_a_monitor() {
    let mut r = rig(&[HOME], vec![fallback()]);
    for reason in [Reason::Startup, Reason::Topology, Reason::Explicit] {
        r.done(reason);
    }
    assert!(r.asked().is_empty());
    assert_eq!(r.notes(), 0);
    // Also when there was a layout before, which the monitor gets back.
    let mut r = rig(&[HOME], at_home());
    r.done(Reason::Startup);
    r.unplug("DP-2");
    r.unplug("eDP-1");
    r.asked();
    r.done(Reason::Topology);
    assert!(r.asked().is_empty());
    assert_eq!((r.notes(), r.session.rules.lock().unwrap().len()), (0, 1));
    r.plug(head("DP-2", 1920));
    r.plug(head("eDP-1", 0));
    r.done(Reason::Topology);
    assert_eq!((r.x_of("eDP-1"), r.x_of("DP-2")), (Some(2420), Some(500)));
}
