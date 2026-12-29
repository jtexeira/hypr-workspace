//! The output thread and fresh reads against [`super::fake`].

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::fake::{eventually, head, other, Asked, Fake, OnApply};
use super::{connectors, lock, read_heads_via, spawn_on, OutputHandle, Point};
use crate::events::{ApplyOutcome, DaemonEvent, Outputs, Release, Released, Shared, Unread};
use crate::model::Snapshot;
use crate::plan::{HeadTarget, HeadsTarget};

/// For everything that must succeed: enough even on a starved machine.
const LONG: Duration = Duration::from_secs(30);
/// Only for waits that are meant to run out. Nothing that has to succeed may
/// depend on it.
const SHORT: Duration = Duration::from_millis(400);

struct Rig {
    fake: Fake,
    shared: Shared,
    events: Receiver<DaemonEvent>,
    out: OutputHandle,
}

/// A laptop panel at x = 0 and an external at x = 1920.
fn rig(timeout: Duration) -> Rig {
    rig_on(
        Fake::start(vec![head("eDP-1", 0), head("DP-2", 1920)]),
        timeout,
    )
}

fn rig_on(fake: Fake, timeout: Duration) -> Rig {
    rig_with(fake, timeout, LONG)
}

/// `connect` is the time for a connection that replaces another.
fn rig_with(fake: Fake, timeout: Duration, connect: Duration) -> Rig {
    let shared = Shared::default();
    let (tx, events) = mpsc::channel();
    let out = spawn_on(&fake, shared.clone(), tx, timeout, connect);
    Rig {
        fake,
        shared,
        events,
        out,
    }
}

impl Rig {
    fn topology_events(&self) -> usize {
        self.events
            .try_iter()
            .inspect(|e| assert!(matches!(e, DaemonEvent::Topology), "{e:?}"))
            .count()
    }

    fn fatal(&self) -> String {
        loop {
            match self.events.recv_timeout(LONG).expect("no Fatal event") {
                DaemonEvent::Fatal(why) => return why,
                DaemonEvent::Topology => {}
                other => panic!("{other:?}"),
            }
        }
    }

    fn snap(&self) -> Snapshot {
        self.out.snapshot().expect("snapshot")
    }

    fn x_of(&self, connector: &str) -> i32 {
        let snap = self.snap();
        let h = snap.heads.iter().find(|h| h.connector == connector);
        h.unwrap().position.0
    }

    fn release_now(&self, how: Release) -> Released {
        self.out.release(&how, self.shared.generation())
    }

    fn apply_now(&self, heads: &HeadsTarget) -> ApplyOutcome {
        self.out.apply(heads, None, self.shared.generation())
    }
}

fn live(snap: &Snapshot) -> HeadsTarget {
    let target = |h: &crate::model::HeadInfo| match h.current_mode {
        Some(mode) if h.enabled => HeadTarget::Enabled {
            mode,
            position: h.position,
            scale: h.scale,
            transform: h.transform,
        },
        _ => HeadTarget::Disabled,
    };
    let entry = |h: &crate::model::HeadInfo| (h.connector.clone(), target(h));
    snap.heads.iter().map(entry).collect()
}

/// The live state with `connector` at `x`.
fn moved(snap: &Snapshot, connector: &str, x: i32) -> HeadsTarget {
    let mut t = live(snap);
    let Some(HeadTarget::Enabled { position, .. }) = t.get_mut(connector) else {
        panic!("{connector} is not enabled")
    };
    position.0 = x;
    t
}

#[test]
fn spawn_returns_with_the_first_state_known() {
    let r = rig(LONG);
    // The heads of the first state are no events: the startup run covers them.
    assert_eq!(r.shared.generation(), 0);
    assert_eq!(r.topology_events(), 0);
    let (gen, snap, lid) = r.shared.coherent(&r.out).unwrap();
    assert_eq!((gen, lid), (0, false));
    assert_eq!(
        connectors(&snap),
        BTreeSet::from(["DP-2".to_string(), "eDP-1".to_string()])
    );
    assert_eq!(snap.heads[0].key, "Make Model of DP-2");
    // Reads are not topology events, and their connections are closed.
    assert_eq!(r.shared.generation(), 0);
    assert_eq!(r.topology_events(), 0);
    eventually("the read's connection closes", || {
        r.fake.open_connections() == 1
    });
}

#[test]
fn head_right_after_the_first_done_is_an_event() {
    let fake = Fake::start_with_late_head(vec![head("eDP-1", 0)], Some(head("DP-3", 1920)));
    let r = rig_on(fake, LONG);
    let event = r.events.recv_timeout(LONG);
    assert!(matches!(event, Ok(DaemonEvent::Topology)), "{event:?}");
    eventually("the head set is complete", || r.out.snapshot().is_ok());
    assert_eq!(r.topology_events(), 0);
    assert_eq!(r.shared.generation(), 1);
}

#[test]
fn applied_state_is_verified_and_visible_in_the_next_snapshot() {
    let r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 1930);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    assert_eq!(r.x_of("DP-2"), 1930);
    // A second one works too: the first left nothing behind.
    let target = moved(&r.snap(), "DP-2", 1940);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    let one = ["create", "apply", "destroy"];
    eventually("both configurations are destroyed", || {
        r.fake.log() == [one, one].concat()
    });
    assert_eq!(r.fake.foreign_configurations(), 0);
}

#[test]
fn disabling_one_head_is_verified() {
    let r = rig(LONG);
    let mut target = live(&r.snap());
    target.insert("eDP-1".into(), HeadTarget::Disabled);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    assert_eq!(r.fake.heads()[0].current, None);
}

#[test]
fn generation_moving_while_the_configuration_is_built_disables_nothing() {
    let r = rig(LONG);
    let before = r.fake.heads();
    let mut target = moved(&r.snap(), "eDP-1", 50);
    target.insert("DP-2".into(), HeadTarget::Disabled);
    let shared = r.shared.clone();
    r.out.hook.set(Point::BetweenChecks, move || {
        shared.bump();
    });
    assert_eq!(r.apply_now(&target), ApplyOutcome::Stale);
    eventually("the configuration is destroyed", || {
        r.fake.log().contains(&"destroy")
    });
    // Hyprland acts on `disable_head` without waiting for `apply`.
    assert_eq!(r.fake.log(), ["create", "destroy"]);
    assert_eq!(r.fake.heads(), before);
    // The same target goes through with the new generation.
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
}

#[test]
fn unplug_already_on_the_socket_makes_the_apply_stale() {
    let r = rig(LONG);
    let target = live(&r.snap());
    let fake = r.fake.clone();
    r.out
        .hook
        .set(Point::Start, move || fake.unplug("DP-2", true));
    assert_eq!(r.apply_now(&target), ApplyOutcome::Stale);
    assert!(!r.fake.log().contains(&"create"));
}

#[test]
fn request_that_waited_too_long_is_not_sent() {
    let mut r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 1930);
    // The caller gives up after twice this and 1 s more, so the answer has
    // about 3 s to arrive.
    let start_within = Duration::from_secs(2);
    r.out.timeout = start_within;
    r.out
        .hook
        .set(Point::Start, move || thread::sleep(start_within));
    assert_eq!(r.apply_now(&target), ApplyOutcome::Failed);
    assert_eq!(r.fake.log(), [""; 0]);
}

#[test]
fn snapshot_shows_changes_the_persistent_binding_never_hears_of() {
    let r = rig(LONG);
    r.fake.move_silently("DP-2", 77);
    assert_eq!(r.x_of("DP-2"), 77);
}

#[test]
fn read_with_other_connectors_than_the_persistent_binding_is_rejected() {
    // The read is ahead: the output thread has not heard of DP-3 yet.
    let r = rig(LONG);
    r.fake.plug_silently(head("DP-3", 0));
    assert_eq!(r.out.snapshot(), Err(Unread::Unannounced));
    assert_eq!(r.shared.coherent(&r.out), Err(Unread::Unannounced));
}

#[test]
fn wrong_generation_is_stale_and_sends_nothing() {
    let r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 1930);
    let gen = r.shared.bump();
    assert_eq!(r.out.apply(&target, None, gen - 1), ApplyOutcome::Stale);
    // A lid change after the run started.
    r.shared.set_lid(true);
    assert_eq!(r.out.apply(&target, None, gen), ApplyOutcome::Stale);
    assert_eq!(r.x_of("DP-2"), 1920);
    assert_eq!(r.fake.log(), [""; 0]);
}

#[test]
fn racing_generation_never_applies_a_stale_configuration() {
    // The bump lands anywhere: before the first check, between the two, or
    // after the configuration was sent. Whatever it hits, `Stale` means that
    // nothing was applied, and a half-built configuration is destroyed.
    let r = rig(LONG);
    let target = live(&r.snap());
    let mut applied = 0;
    for n in 0..300 {
        let gen = r.shared.generation();
        let outcome = thread::scope(|s| {
            s.spawn(|| {
                (0..n * 20).for_each(|_| std::hint::spin_loop());
                r.shared.bump()
            });
            r.out.apply(&target, None, gen)
        });
        match outcome {
            ApplyOutcome::Verified => applied += 1,
            other => assert_eq!(other, ApplyOutcome::Stale),
        }
    }
    let count = |what| r.fake.log().iter().filter(|l| **l == what).count();
    eventually("every configuration is destroyed", || {
        count("create") == count("destroy")
    });
    assert_eq!(count("apply"), applied);
}

#[test]
fn refused_targets_send_nothing() {
    let r = rig(LONG);
    let snap = r.snap();
    let off: HeadsTarget = live(&snap)
        .into_keys()
        .map(|c| (c, HeadTarget::Disabled))
        .collect();
    assert_eq!(r.apply_now(&off), ApplyOutcome::Failed);
    let mut missing = live(&snap);
    missing.remove("eDP-1");
    assert_eq!(r.apply_now(&missing), ApplyOutcome::Failed);
    let mut odd_mode = live(&snap);
    let Some(HeadTarget::Enabled { mode, .. }) = odd_mode.get_mut("DP-2") else {
        panic!()
    };
    mode.width = 1234;
    assert_eq!(r.apply_now(&odd_mode), ApplyOutcome::Failed);
    assert_eq!(r.fake.log(), [""; 0]);
}

#[test]
fn compositor_answers_map_to_outcomes() {
    let r = rig(LONG);
    let before = r.snap();
    let target = moved(&before, "DP-2", 1930);
    for (on_apply, want) in [
        (OnApply::Fail, ApplyOutcome::Failed),
        (OnApply::Cancel, ApplyOutcome::Cancelled),
        (OnApply::Lie, ApplyOutcome::Mismatch(before.clone())),
    ] {
        r.fake.set_on_apply(on_apply);
        assert_eq!(r.apply_now(&target), want, "{on_apply:?}");
    }
}

#[test]
fn missing_result_falls_back_to_a_read() {
    // The thread waits `SHORT` for a result; reads get `LONG`.
    let mut r = rig(SHORT);
    r.out.timeout = LONG;
    let target = moved(&r.snap(), "DP-2", 1930);
    r.fake.set_on_apply(OnApply::Ignore);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Timeout);
    r.fake.set_on_apply(OnApply::Mute);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    // The thread is ready for the next one.
    r.fake.set_on_apply(OnApply::Succeed);
    let back = moved(&r.snap(), "DP-2", 1920);
    assert_eq!(r.apply_now(&back), ApplyOutcome::Verified);
    let one = ["create", "apply", "destroy"];
    eventually("every configuration is destroyed", || {
        r.fake.log() == [one, one, one].concat()
    });
}

#[test]
fn unanswered_read_is_none_or_timeout() {
    let mut r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 1930);
    r.fake.answer_next(0);
    r.out.timeout = SHORT;
    let start = Instant::now();
    assert_eq!(r.out.snapshot(), Err(Unread::Unsettled));
    assert!(start.elapsed() >= SHORT);
    assert!(start.elapsed() < LONG);
    // Applied, but the read that would check it gets no answer. Only the
    // read is cut short.
    r.out.timeout = LONG;
    let read = Arc::clone(&r.out.read);
    r.out.read = Arc::new(move |_| read(SHORT));
    assert_eq!(r.apply_now(&target), ApplyOutcome::Timeout);
}

#[test]
fn generation_moves_while_a_read_hangs() {
    let mut r = rig(LONG);
    let (started, start) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let read = Arc::clone(&r.out.read);
    let gates = Mutex::new((started, released));
    r.out.read = Arc::new(move |t| {
        let (started, released) = &*lock(&gates);
        started.send(())?;
        released.recv()?;
        read(t)
    });
    let gen = r.shared.generation();
    let (shared, out) = (&r.shared, &r.out);
    thread::scope(|s| {
        let read = s.spawn(|| shared.coherent(out));
        start.recv_timeout(LONG).unwrap();
        r.fake.plug(head("DP-3", 0));
        eventually("the generation moves", || r.shared.generation() == gen + 1);
        assert!(!read.is_finished());
        release.send(()).unwrap();
        assert_eq!(read.join().unwrap(), Err(Unread::Unsettled));
    });
}

#[test]
fn topology_during_an_apply_moves_the_generation_not_the_outcome() {
    let r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 1930);
    r.topology_events();
    r.fake.set_on_apply(OnApply::Ignore);
    let gen = r.shared.generation();
    thread::scope(|s| {
        let apply = s.spawn(|| r.out.apply(&target, None, gen));
        eventually("the apply is sent", || r.fake.log().contains(&"apply"));
        r.fake.plug(head("DP-3", 0));
        eventually("the generation moves", || r.shared.generation() == gen + 1);
        assert!(!apply.is_finished());
        r.fake.cancel_unanswered();
        assert_eq!(apply.join().unwrap(), ApplyOutcome::Cancelled);
    });
    assert_eq!(r.topology_events(), 1);
}

#[test]
fn pending_topology_blocks_snapshot_and_apply_until_done() {
    let r = rig(LONG);
    let target = live(&r.snap());
    r.fake.unplug("DP-2", true);
    eventually("the generation moves", || r.shared.generation() == 1);
    assert_eq!(r.out.snapshot(), Err(Unread::Unsettled));
    // The generation is current, but the head set is incomplete.
    assert_eq!(r.out.apply(&target, None, 1), ApplyOutcome::Stale);
    assert_eq!(r.shared.coherent(&r.out), Err(Unread::Unsettled));
    r.fake.done();
    eventually("the head set is complete", || r.out.snapshot().is_ok());
    assert_eq!(connectors(&r.snap()), BTreeSet::from(["eDP-1".to_string()]));
}

#[test]
fn replugged_head_with_reused_ids_can_be_configured() {
    let r = rig(LONG);
    let before = r.fake.live_objects();
    for n in 1..=4 {
        r.fake.unplug("DP-2", n % 2 == 0);
        r.fake.done();
        // Head and both modes are released, so their ids are free again.
        eventually("the old objects are released", || {
            r.fake.live_objects() == before - 3
        });
        r.fake.plug(head("DP-2", 1920));
        r.fake.done();
        eventually("the head set is complete", || {
            r.shared.generation() == 2 * n && r.out.snapshot().is_ok()
        });
        let target = moved(&r.snap(), "DP-2", 1920 + n as i32);
        assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    }
    assert_eq!(r.fake.live_objects(), before);
}

#[test]
fn lost_connection_is_fatal_and_calls_return_promptly() {
    let r = rig(LONG);
    let target = live(&r.snap());
    r.fake.hang_up();
    r.fatal();
    let start = Instant::now();
    assert_eq!(r.out.snapshot(), Err(Unread::Unsettled));
    assert_eq!(r.apply_now(&target), ApplyOutcome::Failed);
    assert!(start.elapsed() < LONG / 2);
}

#[test]
fn connection_lost_while_an_apply_waits_ends_it() {
    let r = rig(LONG);
    let target = live(&r.snap());
    r.fake.set_on_apply(OnApply::Ignore);
    // Waiting for the result in vain would end in a read, and that shows the
    // target: `Verified`, not `Failed`.
    thread::scope(|s| {
        let apply = s.spawn(|| r.out.apply(&target, None, r.shared.generation()));
        eventually("the apply is sent", || r.fake.log().contains(&"apply"));
        r.fake.hang_up();
        assert_eq!(apply.join().unwrap(), ApplyOutcome::Failed);
    });
    r.fatal();
}

/// Runs an apply that the hook cuts short and holds the view's lock
/// meanwhile. The thread needs that lock to mark the connection as lost, so
/// the caller must stay blocked until the lock is free: once `apply` has
/// returned, the view says lost.
fn assert_lost_is_set_before_the_caller_returns(r: &Rig) {
    let target = live(&r.snap());
    let (out, gen) = (&r.out, r.shared.generation());
    thread::scope(|s| {
        let view = lock(&out.view);
        let apply = s.spawn(|| out.apply(&target, None, gen));
        thread::sleep(SHORT);
        let early = apply.is_finished();
        drop(view);
        assert_eq!(apply.join().unwrap(), ApplyOutcome::Failed);
        assert!(!early, "the caller returned before the view said lost");
    });
    assert!(lock(&out.view).lost);
    assert_eq!(out.snapshot(), Err(Unread::Unsettled));
}

#[test]
fn lost_is_set_before_a_waiting_apply_returns() {
    let r = rig(LONG);
    let target = live(&r.snap());
    r.fake.set_on_apply(OnApply::Ignore);
    let (out, gen) = (&r.out, r.shared.generation());
    thread::scope(|s| {
        let apply = s.spawn(|| out.apply(&target, None, gen));
        eventually("the apply is sent", || r.fake.log().contains(&"apply"));
        // The `done` that follows an apply needs the lock as well.
        thread::sleep(SHORT);
        let view = lock(&out.view);
        r.fake.hang_up();
        thread::sleep(SHORT);
        let early = apply.is_finished();
        drop(view);
        assert_eq!(apply.join().unwrap(), ApplyOutcome::Failed);
        assert!(!early, "the caller returned before the view said lost");
    });
    assert!(lock(&out.view).lost);
}

#[test]
fn lost_is_set_before_a_starting_apply_returns() {
    // Lost before anything of the request was looked at.
    let r = rig(LONG);
    let fake = r.fake.clone();
    r.out.hook.set(Point::Start, move || fake.hang_up());
    assert_lost_is_set_before_the_caller_returns(&r);
    r.fatal();
}

#[test]
fn panic_in_the_thread_is_fatal() {
    let r = rig(LONG);
    r.out.hook.set(Point::Start, || panic!("on purpose"));
    assert_lost_is_set_before_the_caller_returns(&r);
    assert!(r.fatal().contains("panicked"));
}

#[test]
fn view_is_pending_before_the_generation_moves() {
    let r = rig(LONG);
    let gen = r.shared.generation();
    let view = lock(&r.out.view);
    r.fake.plug(head("DP-3", 0));
    // The thread waits for the lock to mark the view as pending; until then
    // nobody may see the new generation.
    thread::sleep(SHORT);
    let early = r.shared.generation();
    drop(view);
    assert_eq!(early, gen);
    eventually("the generation moves", || r.shared.generation() == gen + 1);
}

#[test]
fn finished_manager_is_fatal() {
    let r = rig(LONG);
    r.fake.finish_manager();
    assert!(r.fatal().contains("output manager"));
    assert_eq!(r.out.snapshot(), Err(Unread::Unsettled));
}

#[test]
fn dropping_the_handle_ends_the_thread_quietly() {
    let r = rig(LONG);
    r.topology_events();
    drop(r.out);
    // `eventually` gives up before an idle thread would wake by itself.
    eventually("the connection closes", || r.fake.open_connections() == 0);
    // The thread dropped its sender without a Fatal event.
    let end = r.events.recv_timeout(LONG);
    assert!(
        matches!(end, Err(RecvTimeoutError::Disconnected)),
        "{end:?}"
    );
}

#[test]
fn idle_thread_answers_at_once() {
    // Rules out a lost wake-up. The thread would sleep for `IDLE_WAIT`, which
    // is longer than a request stays valid here, so the request would not be
    // sent. Each position is new, so that only its own apply can verify it.
    let r = rig(LONG);
    assert!(super::IDLE_WAIT > LONG);
    let snap = r.snap();
    for n in 1..=50 {
        let target = moved(&snap, "DP-2", 1920 + n);
        assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    }
}

#[test]
fn read_reports_a_missing_manager_and_a_failed_or_hanging_connect() {
    let fake = Fake::start(vec![head("eDP-1", 0)]);
    fake.hide_manager();
    let e = read_heads_via(fake.connect(), LONG).unwrap_err();
    assert!(format!("{e:#}").contains("does not offer"), "{e:#}");

    let e = read_heads_via(Arc::new(|| anyhow::bail!("no socket")), LONG).unwrap_err();
    assert!(format!("{e:#}").contains("no socket"), "{e:#}");

    // `connect` hangs until the test lets it go.
    let (hold, held) = UnixStream::pair().unwrap();
    let hang = move || {
        let _ = std::io::Read::read(&mut &held, &mut [0]);
        anyhow::bail!("released")
    };
    let start = Instant::now();
    let e = read_heads_via(Arc::new(hang), SHORT).unwrap_err();
    assert!(format!("{e:#}").contains("in time"), "{e:#}");
    assert!(start.elapsed() < LONG / 2);
    drop(hold);
}

// --- release ---

/// The panel is eDP-1.
fn reset() -> Release {
    Release::Reset(["eDP-1".to_owned()].into())
}

fn both() -> [Release; 2] {
    [Release::Forget, reset()]
}

/// Both heads off their own places, and held there.
fn held_rig() -> Rig {
    let r = rig(LONG);
    let mut target = moved(&r.snap(), "DP-2", 1930);
    target.extend(moved(&r.snap(), "eDP-1", 50).remove_entry("eDP-1"));
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    assert_eq!(r.fake.held(), ["DP-2", "eDP-1"]);
    r.fake.take_history();
    r.fake.take_configurations();
    r
}

fn places(r: &Rig) -> (i32, i32) {
    (r.x_of("eDP-1"), r.x_of("DP-2"))
}

#[test]
fn forgotten_settings_stay_until_the_rules_are_worked_out() {
    let r = held_rig();
    let gen = r.shared.generation();
    assert_eq!(r.release_now(Release::Forget), Released::Clear);
    assert_eq!(r.fake.held(), [""; 0]);
    assert_eq!(places(&r), (50, 1930));
    assert!(r.fake.take_history().is_empty());
    // No event, and the generation of the run is still good for an apply.
    assert_eq!(r.shared.generation(), gen);
    assert_eq!(r.topology_events(), 0);
    let target = moved(&r.snap(), "DP-2", 1940);
    assert_eq!(r.out.apply(&target, None, gen), ApplyOutcome::Verified);
    assert_eq!(r.fake.held(), ["DP-2", "eDP-1"]);
    eventually("the other connections are closed", || {
        r.fake.open_connections() == 1
    });
    // The new connection reports what comes and goes.
    r.fake.unplug("DP-2", true);
    r.fake.done();
    eventually("the event", || r.shared.generation() == gen + 1);
}

#[test]
fn reset_brings_back_the_compositors_own_rules_and_holds_nothing() {
    let r = held_rig();
    let gen = r.shared.generation();
    assert_eq!(r.release_now(reset()), Released::Clear);
    assert_eq!(r.fake.held(), [""; 0]);
    assert_eq!(places(&r), (0, 1920));
    assert_eq!(r.shared.generation(), gen);
    assert_eq!(r.topology_events(), 0);
    eventually("the other connections are closed", || {
        r.fake.open_connections() == 1
    });
}

#[test]
fn reset_keeps_one_head_on_and_leaves_the_rest_to_the_rules() {
    let named =
        |names: &[&str]| -> BTreeSet<String> { names.iter().map(|n| n.to_string()).collect() };
    let bare = |names: &[&str]| -> BTreeMap<String, Asked> {
        named(names).into_iter().map(|n| (n, Asked::Bare)).collect()
    };
    // The panels, the heads that the rules turn off, the heads that the reset
    // names, and what comes of it.
    type Case<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str], Released);
    let cases: [Case; 8] = [
        (&["eDP-1"], &[], &["DP-2"], Released::Clear),
        (&["eDP-1"], &["eDP-1"], &["DP-2"], Released::KeptOn),
        (&["eDP-1"], &["DP-2"], &["DP-2"], Released::Clear),
        (&["eDP-1"], &["DP-2", "eDP-1"], &["DP-2"], Released::KeptOn),
        // The other one is the panel.
        (&["DP-2"], &["DP-2"], &["eDP-1"], Released::KeptOn),
        // No panel.
        (&[], &[], &["DP-2"], Released::Clear),
        (&[], &["DP-2", "eDP-1"], &["DP-2"], Released::KeptOn),
        // Only panels.
        (
            &["DP-2", "eDP-1"],
            &[],
            &["DP-2", "eDP-1"],
            Released::KeptOn,
        ),
    ];
    for (panels, off, asked, released) in cases {
        let r = held_rig();
        for name in off {
            r.fake.set_rule(name, false, 0);
        }
        r.fake.take_history();
        let how = Release::Reset(named(panels));
        assert_eq!(r.release_now(how), released, "{panels:?}, {off:?}");
        assert_eq!(r.fake.take_configurations(), [bare(asked)]);
        let held = if released == Released::KeptOn {
            asked
        } else {
            &[]
        };
        assert_eq!(r.fake.held(), held);
        // At no time is every head off.
        r.fake.evaluate();
        for heads in r.fake.take_history() {
            assert!(heads.iter().any(|h| h.current.is_some()), "{heads:?}");
        }
        eventually("the other connections are closed", || {
            r.fake.open_connections() == 1
        });
    }
}

#[test]
fn reset_with_every_head_off_only_forgets() {
    let mut off = head("eDP-1", 0);
    off.current = None;
    let r = rig_on(Fake::start(vec![off]), LONG);
    assert_eq!(r.release_now(reset()), Released::Clear);
    assert!(r.fake.take_configurations().is_empty());
}

#[test]
fn reset_without_a_result_is_unconfirmed_and_keeps_its_hold() {
    let no_result = [
        OnApply::Mute,
        OnApply::Fail,
        OnApply::Cancel,
        OnApply::Ignore,
        OnApply::Blank,
    ];
    for on_apply in no_result {
        let r = rig(SHORT);
        r.fake.set_on_apply(on_apply);
        assert_eq!(
            r.release_now(reset()),
            Released::Unconfirmed,
            "{on_apply:?}"
        );
        let saved = matches!(on_apply, OnApply::Mute | OnApply::Blank);
        assert_eq!(r.fake.held().len(), usize::from(saved), "{on_apply:?}");
    }
}

/// On a still screen Hyprland draws no frame, and without one it neither
/// changes the outputs nor sends a result.
#[test]
fn apply_on_a_still_screen_asks_for_a_frame() {
    let r = rig(LONG);
    r.fake.set_on_apply(OnApply::Still);
    let target = moved(&r.snap(), "DP-2", 2500);
    assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
    assert_eq!((r.x_of("DP-2"), r.fake.redraws()), (2500, 1));
}

#[test]
fn reset_on_a_still_screen_asks_for_a_frame() {
    let r = held_rig();
    let before = r.fake.redraws();
    r.fake.set_on_apply(OnApply::Still);
    assert_eq!(r.release_now(reset()), Released::Clear);
    assert_eq!(r.fake.redraws(), before + 1);
}

/// Runs `ask` while the compositor keeps sending events that wake the thread.
fn among_other_events<T>(r: &Rig, ask: impl FnOnce() -> T) -> T {
    let (over, fake) = (AtomicBool::new(false), &r.fake);
    thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::SeqCst) {
                fake.done();
                thread::sleep(Duration::from_millis(2));
            }
        });
        let answer = ask();
        over.store(true, Ordering::SeqCst);
        answer
    })
}

/// A frame that comes before the compositor has the configuration is lost.
#[test]
fn the_frame_is_asked_for_after_the_compositor_took_the_configuration() {
    let r = rig(LONG);
    let target = moved(&r.snap(), "DP-2", 2500);
    r.fake.set_on_apply(OnApply::Still);
    r.fake.take_requests_late(Duration::from_millis(20));
    assert_eq!(
        among_other_events(&r, || r.apply_now(&target)),
        ApplyOutcome::Verified
    );
    assert_eq!(r.fake.redraws(), 1);
}

#[test]
fn a_frame_is_asked_for_only_once() {
    // Runs out, but the compositor has to take the configuration before that.
    let r = rig(Duration::from_secs(3));
    let target = moved(&r.snap(), "DP-2", 2500);
    r.fake.set_on_apply(OnApply::Blank);
    let applied = among_other_events(&r, || r.apply_now(&target));
    assert_eq!((applied, r.fake.redraws()), (ApplyOutcome::Timeout, 1));
    let released = among_other_events(&r, || r.release_now(reset()));
    assert_eq!((released, r.fake.redraws()), (Released::Unconfirmed, 2));
}

#[test]
fn refused_apply_asks_for_no_frame() {
    let r = rig(LONG);
    let target = live(&r.snap());
    let gen = r.shared.bump();
    assert_eq!(r.out.apply(&target, None, gen - 1), ApplyOutcome::Stale);
    assert_eq!(r.fake.redraws(), 0);
}

#[test]
fn stale_release_does_nothing() {
    let r = held_rig();
    let gen = r.shared.bump();
    let connections = r.fake.connections();
    for how in both() {
        assert_eq!(r.out.release(&how, gen - 1), Released::NotDone);
    }
    r.fake.unplug("eDP-1", true);
    eventually("the generation moves", || r.shared.generation() == gen + 1);
    // Current, but the head set is incomplete.
    assert_eq!(r.release_now(Release::Forget), Released::NotDone);
    assert_eq!(r.fake.connections(), connections);
    assert_eq!(r.fake.held(), ["DP-2", "eDP-1"]);
}

#[test]
fn head_change_while_disconnected_is_an_event() {
    type Change = fn(&Fake);
    let changes: [Change; 4] = [
        |f| f.unplug("DP-2", true),
        |f| f.plug(head("DP-3", 0)),
        |f| {
            f.unplug("DP-2", true);
            f.plug(other("DP-2", 1920));
        },
        // The same monitor again: only what watched meanwhile can tell.
        |f| {
            f.unplug("DP-2", true);
            f.plug(head("DP-2", 1920));
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        for how in both() {
            let r = held_rig();
            let gen = r.shared.generation();
            let fake = r.fake.clone();
            r.out.hook.set(Point::Disconnected, move || {
                change(&fake);
                fake.done();
            });
            // Forgotten either way, but not reset.
            let done = match how {
                Release::Forget => Released::Clear,
                Release::Reset(_) => Released::NotDone,
            };
            assert_eq!(r.out.release(&how, gen), done);
            assert_eq!(r.shared.generation(), gen + 1, "change {n}, {how:?}");
            assert_eq!(r.topology_events(), 1);
            assert!(r.fake.take_configurations().is_empty());
            // The run cannot apply any more, and the next one can.
            let target = live(&r.snap());
            assert_eq!(r.out.apply(&target, None, gen), ApplyOutcome::Stale);
            assert_eq!(r.apply_now(&target), ApplyOutcome::Verified);
        }
    }
}

#[test]
fn head_change_during_the_reset_is_an_event() {
    let r = held_rig();
    let gen = r.shared.generation();
    let fake = r.fake.clone();
    r.out.hook.set(Point::Resetting, move || {
        fake.plug(head("DP-3", 0));
        fake.done();
    });
    assert_eq!(r.out.release(&reset(), gen), Released::Clear);
    assert!(r.shared.generation() > gen);
    assert!(r.topology_events() > 0);
    assert_eq!(r.fake.held(), [""; 0]);
    assert!(r.out.snapshot().is_ok());
}

#[test]
fn unannounced_head_is_an_event_of_the_release() {
    let r = rig(LONG);
    r.fake.plug_silently(head("DP-3", 0));
    assert_eq!(r.out.snapshot(), Err(Unread::Unannounced));
    let gen = r.shared.generation();
    assert_eq!(r.release_now(Release::Forget), Released::Clear);
    assert_eq!(r.shared.generation(), gen + 1);
    assert_eq!(r.topology_events(), 1);
    assert_eq!(connectors(&r.snap()).len(), 3);
}

#[test]
fn compositor_that_ends_or_hangs_during_a_release_is_fatal() {
    // Closes everything.
    let r = rig(LONG);
    let fake = r.fake.clone();
    r.out.hook.set(Point::Resetting, move || fake.hang_up());
    let start = Instant::now();
    assert_eq!(r.release_now(reset()), Released::NotDone);
    r.fatal();
    assert_eq!(r.out.snapshot(), Err(Unread::Unsettled));
    assert!(start.elapsed() < LONG / 2);

    // Accepts the new connection, but never answers it.
    let heads = vec![head("eDP-1", 0), head("DP-2", 1920)];
    let r = rig_with(Fake::start(heads), LONG, Duration::from_secs(3));
    let fake = r.fake.clone();
    r.out
        .hook
        .set(Point::Disconnected, move || fake.answer_next(0));
    let start = Instant::now();
    assert_eq!(r.release_now(Release::Forget), Released::NotDone);
    assert!(r.fatal().contains("again"));
    assert!(start.elapsed() < LONG / 2);
}

#[test]
fn old_connection_is_closed_before_the_next_one_opens() {
    let r = held_rig();
    let (fake, view) = (r.fake.clone(), Arc::clone(&r.out.view));
    let connections = fake.connections();
    r.out.hook.set(Point::Disconnected, move || {
        // Only the one that watches the monitors is left.
        eventually("the old connection closes", || fake.open_connections() == 1);
        assert_eq!(fake.connections(), connections + 1);
        // Nobody may trust a read now.
        assert!(!lock(&view).settled());
    });
    assert_eq!(r.release_now(Release::Forget), Released::Clear);
    assert!(r.out.snapshot().is_ok());
}

#[test]
fn dropping_the_handle_after_a_release_ends_the_thread_quietly() {
    let r = held_rig();
    assert_eq!(r.release_now(reset()), Released::Clear);
    drop(r.out);
    eventually("the connection closes", || r.fake.open_connections() == 0);
    let end = r.events.recv_timeout(LONG);
    assert!(
        matches!(end, Err(RecvTimeoutError::Disconnected)),
        "{end:?}"
    );
}
