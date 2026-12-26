//! Declarations shared by the threads and the daemon loop: the event queue's
//! items, the outcome of an apply, the [`Outputs`] trait and the [`Shared`]
//! generation counter.

use std::collections::BTreeSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::model::Snapshot;
use crate::plan::HeadsTarget;

/// What the threads send to the daemon loop.
#[derive(Debug)]
pub enum DaemonEvent {
    /// A head was created or finished.
    Topology,
    /// The lid changed; `true` is closed. The state itself is in [`Shared`].
    Lid(bool),
    /// The system woke up.
    Resume,
    /// Hyprland reloaded its configuration.
    HyprReloaded,
    Sighup,
    /// An `apply` asked for by the user, with the channel for its result.
    Explicit(Sender<Result<(), String>>),
    /// A thread cannot go on; the daemon must exit.
    Fatal(String),
}

/// How one apply ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyOutcome {
    /// A fresh read shows every head as asked.
    Verified,
    /// The compositor reported success, but a fresh read shows this instead.
    Mismatch(Snapshot),
    /// No result in time (and the target is not live), or the read that
    /// checks the result failed.
    Timeout,
    Cancelled,
    /// The compositor refused the configuration, or none was sent: the
    /// request was refused or the connection is lost.
    Failed,
    /// The head set, the lid or the power state changed since the run
    /// started; nothing was applied.
    Stale,
}

/// Why there is no snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// The head set is changing, or the read failed.
    Unsettled,
    /// Nothing is changing, but the heads are not the ones the compositor has
    /// announced to this process. Hyprland does not announce a monitor that
    /// this process holds off when it is plugged in again.
    Unannounced,
}

/// How [`Outputs::release`] makes the compositor forget what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Release {
    /// Only forget it. The outputs stay as they are until the next apply.
    Forget,
    /// Forget it and go back to the compositor's own rules, but never with
    /// every head off. Has the connectors of the built-in panels.
    Reset(BTreeSet<String>),
}

/// What came of a [`Release`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// Nothing is held any more.
    Clear,
    /// The compositor's own rules are back, except that what is on is held on,
    /// without settings: without that, every head could be off.
    KeptOn,
    /// The compositor did not say that its own rules are back, so they can
    /// come at any time. What was on is held on, without settings.
    Unconfirmed,
    /// Not done to the end: the state changed, or the connection is lost.
    NotDone,
}

/// The outputs as the daemon sees them.
pub trait Outputs {
    /// Reads the live state of every head. Blocks for a bounded time.
    fn snapshot(&self) -> Result<Snapshot, Unread>;
    /// Applies `heads` if the generation is still `run_gen`, and checks the
    /// result. Blocks for a bounded time.
    ///
    /// The compositor holds the settings that a head gets, for as long as this
    /// process runs. With `shown`, a head that already shows its target there
    /// gets none and is only kept on; the check then asks no more of it.
    fn apply(&self, heads: &HeadsTarget, shown: Option<&Snapshot>, run_gen: u64) -> ApplyOutcome;
    /// Makes the compositor forget the settings it holds for this process, if
    /// the generation is still `run_gen`. Blocks for a bounded time. A head
    /// change meanwhile moves the generation as always; the release itself
    /// does not.
    fn release(&self, how: &Release, run_gen: u64) -> Released;
}

#[derive(Default)]
struct SharedState {
    generation: u64,
    lid_closed: bool,
    reloads: u64,
}

/// The generation counter and the state that must change together with it.
///
/// Writers update their own state, call [`Shared::bump`] or
/// [`Shared::set_lid`], and only then send their event. No method calls out
/// while it holds the lock.
#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<SharedState>>);

impl Shared {
    /// Every critical section is a few plain assignments, so the state is
    /// valid even if a thread panicked while it held the lock.
    fn lock(&self) -> MutexGuard<'_, SharedState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn lid_closed(&self) -> bool {
        self.lock().lid_closed
    }

    /// Counts a compositor reload and returns the new count. Does not bump
    /// the generation.
    pub fn note_reload(&self) -> u64 {
        let mut s = self.lock();
        s.reloads += 1;
        s.reloads
    }

    pub fn reloads(&self) -> u64 {
        self.lock().reloads
    }

    /// Starts a new generation and returns it.
    pub fn bump(&self) -> u64 {
        let mut s = self.lock();
        s.generation += 1;
        s.generation
    }

    /// Stores the lid state and starts a new generation in one step.
    pub fn set_lid(&self, closed: bool) -> u64 {
        let mut s = self.lock();
        s.lid_closed = closed;
        s.generation += 1;
        s.generation
    }

    /// A snapshot and the lid state that belong to one generation. The lock is
    /// not held during the read, so the generation can move; then there is no
    /// snapshot, whatever the read gave.
    pub fn coherent<O: Outputs>(&self, outputs: &O) -> Result<(u64, Snapshot, bool), Unread> {
        let (before, lid) = {
            let s = self.lock();
            (s.generation, s.lid_closed)
        };
        let read = outputs.snapshot();
        if self.generation() != before {
            return Err(Unread::Unsettled);
        }
        read.map(|snap| (before, snap, lid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// `snapshot()` runs `during` (a writer racing the read), then returns `snap`.
    struct FakeOutputs<F: Fn()> {
        during: F,
        snap: Result<Snapshot, Unread>,
    }

    impl<F: Fn()> Outputs for FakeOutputs<F> {
        fn snapshot(&self) -> Result<Snapshot, Unread> {
            (self.during)();
            self.snap.clone()
        }
        fn apply(&self, _: &HeadsTarget, _: Option<&Snapshot>, _: u64) -> ApplyOutcome {
            unreachable!()
        }
        fn release(&self, _: &Release, _: u64) -> Released {
            unreachable!()
        }
    }

    #[test]
    fn set_lid_updates_lid_and_generation_together() {
        let sh = Shared::default();
        assert!(!sh.lid_closed());
        assert_eq!(sh.set_lid(true), 1);
        assert!(sh.lid_closed());
        assert_eq!(sh.generation(), 1);
        assert_eq!(sh.set_lid(false), 2);
        assert!(!sh.lid_closed());
    }

    #[test]
    fn bump_and_reload_count_separately_across_clones() {
        let sh = Shared::default();
        let other = sh.clone();
        assert_eq!(other.bump(), 1);
        assert_eq!(sh.generation(), 1);
        assert_eq!(other.note_reload(), 1);
        assert_eq!(other.note_reload(), 2);
        assert_eq!(sh.reloads(), 2);
        assert_eq!(sh.generation(), 1);
    }

    #[test]
    fn coherent_rejects_pending_or_moving_state() {
        let sh = Shared::default();
        let raced = Cell::new(false);
        let mut racing = FakeOutputs {
            during: || {
                if !raced.replace(true) {
                    sh.set_lid(true);
                }
            },
            snap: Ok(Snapshot::default()),
        };
        assert_eq!(sh.coherent(&racing), Err(Unread::Unsettled));
        // The writer is done: the next read is stable and sees its lid.
        assert_eq!(
            sh.coherent(&racing),
            Ok((1, Snapshot::default(), sh.lid_closed()))
        );
        assert!(sh.lid_closed());

        // A read during a change says nothing about what was announced.
        racing.snap = Err(Unread::Unannounced);
        raced.set(false);
        assert_eq!(sh.coherent(&racing), Err(Unread::Unsettled));
        assert_eq!(sh.coherent(&racing), Err(Unread::Unannounced));
    }
}
