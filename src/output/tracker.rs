//! Pure head tracker: `zwlr_output_manager_v1` events (already translated
//! to [`HeadEv`], no Wayland types) in, snapshots and topology flags out.
//!
//! Heads and modes are keyed by their protocol object id. Ids are reused
//! by the compositor after an object is gone, so `New` on a known id starts
//! a fresh head and `Mode` on a known mode id starts a fresh mode.
//! `ModeFinished` removes a mode from its head (and clears the head's
//! current mode if it was that one); it is not a topology event.
//!
//! Values a head never reports get these defaults: `enabled` false,
//! position `(0, 0)`, `scale` 1.0, transform `Normal`, no current mode,
//! empty make/model, no serial. Modes are resolved into [`Mode`] values
//! only at `Done`, because `current_mode` may name a mode whose `size` or
//! `refresh` arrives later in the same batch.
//!
//! Hyprland's `FALLBACK` output is in no snapshot, and its end is no topology
//! event. Its beginning is one, because the name of a head comes after its
//! announcement.
//!
//! An unknown protocol transform never reaches this type: the Wayland side
//! drops it (see `output::transform_event`), so the head keeps its previous
//! transform (`Normal` if it never had one).

use std::collections::{BTreeMap, HashMap};

use crate::model::{self, head_key, HeadInfo, Snapshot, Transform};

/// One output-manager event, with object ids in place of proxies.
#[derive(Debug, Clone, PartialEq)]
pub enum HeadEv {
    New(u32),
    Name(u32, String),
    Make(u32, String),
    Model(u32, String),
    Serial(u32, String),
    Enabled(u32, bool),
    /// `(head, mode id)`
    CurrentMode(u32, u32),
    /// `(head, mode id)`: the head offers this mode.
    Mode(u32 /*head*/, u32 /*mode id*/),
    /// `(mode id, width, height)`
    ModeSize(u32, i32, i32),
    /// `(mode id, refresh in mHz)`
    ModeRefresh(u32, i32),
    /// `(mode id)`
    ModePreferred(u32),
    /// `(mode id)`: the mode is gone; its head stays. Not a topology event.
    ModeFinished(u32 /*mode id*/),
    Position(u32, i32, i32),
    Transform(u32, Transform),
    Scale(u32, f64),
    Finished(u32),
    Done(u32 /*serial*/),
}

/// What one fed event produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Feed {
    Nothing,
    /// A head was created or finished: bump the generation now.
    TopologyNow,
    Done(TrackerOut),
}

/// A complete snapshot, produced on the manager's `done`.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerOut {
    pub snapshot: Snapshot,
    /// A head was created or finished since the previous `Done`.
    pub topology: bool,
    /// The `done` serial (for `create_configuration`).
    pub serial: u32,
}

#[derive(Debug, Clone)]
struct HeadState {
    name: String,
    make: String,
    model: String,
    serial: Option<String>,
    enabled: bool,
    current_mode: Option<u32>,
    modes: Vec<u32>,
    position: (i32, i32),
    scale: Option<f64>,
    transform: Transform,
}

impl Default for HeadState {
    fn default() -> Self {
        HeadState {
            name: String::new(),
            make: String::new(),
            model: String::new(),
            serial: None,
            enabled: false,
            current_mode: None,
            modes: Vec::new(),
            position: (0, 0),
            scale: None,
            transform: Transform::Normal,
        }
    }
}

impl HeadState {
    /// Hyprland lights an output of this name while no monitor is on. It is
    /// not a monitor.
    fn is_fallback(&self) -> bool {
        self.name == "FALLBACK" && self.make.is_empty() && self.model.is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ModeState {
    width: i32,
    height: i32,
    refresh_mhz: i32,
    preferred: bool,
}

/// Collects head and mode events between `done`s.
#[derive(Debug, Default)]
pub struct Tracker {
    heads: BTreeMap<u32, HeadState>,
    modes: HashMap<u32, ModeState>,
    topology: bool,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one event. `New` and `Finished` (but not of `FALLBACK`) return
    /// [`Feed::TopologyNow`], `Done` returns the snapshot, everything else
    /// returns [`Feed::Nothing`]. Events naming an unknown head or mode id
    /// are ignored.
    pub fn feed(&mut self, ev: HeadEv) -> Feed {
        match ev {
            HeadEv::New(id) => {
                if let Some(old) = self.heads.insert(id, HeadState::default()) {
                    self.drop_modes(&old);
                }
                self.topology = true;
                return Feed::TopologyNow;
            }
            HeadEv::Finished(id) => {
                if let Some(old) = self.heads.remove(&id) {
                    self.drop_modes(&old);
                    if old.is_fallback() {
                        return Feed::Nothing;
                    }
                }
                self.topology = true;
                return Feed::TopologyNow;
            }
            HeadEv::Done(serial) => {
                let out = TrackerOut {
                    snapshot: self.snapshot(),
                    topology: self.topology,
                    serial,
                };
                self.topology = false;
                return Feed::Done(out);
            }
            HeadEv::Name(id, v) => self.with_head(id, |h| h.name = v),
            HeadEv::Make(id, v) => self.with_head(id, |h| h.make = v),
            HeadEv::Model(id, v) => self.with_head(id, |h| h.model = v),
            HeadEv::Serial(id, v) => self.with_head(id, |h| h.serial = Some(v)),
            HeadEv::Enabled(id, v) => self.with_head(id, |h| h.enabled = v),
            HeadEv::CurrentMode(id, m) => self.with_head(id, |h| h.current_mode = Some(m)),
            HeadEv::Position(id, x, y) => self.with_head(id, |h| h.position = (x, y)),
            HeadEv::Transform(id, t) => self.with_head(id, |h| h.transform = t),
            HeadEv::Scale(id, s) => self.with_head(id, |h| h.scale = Some(s)),
            HeadEv::Mode(id, m) => {
                if self.heads.contains_key(&id) {
                    for h in self.heads.values_mut() {
                        h.modes.retain(|&x| x != m);
                    }
                    self.modes.insert(m, ModeState::default());
                    self.with_head(id, |h| h.modes.push(m));
                }
            }
            HeadEv::ModeSize(m, w, h) => self.with_mode(m, |s| (s.width, s.height) = (w, h)),
            HeadEv::ModeRefresh(m, r) => self.with_mode(m, |s| s.refresh_mhz = r),
            HeadEv::ModePreferred(m) => self.with_mode(m, |s| s.preferred = true),
            HeadEv::ModeFinished(m) => {
                if self.modes.remove(&m).is_some() {
                    for h in self.heads.values_mut() {
                        h.modes.retain(|&x| x != m);
                        if h.current_mode == Some(m) {
                            h.current_mode = None;
                        }
                    }
                }
            }
        }
        Feed::Nothing
    }

    /// True between a `New`/`Finished` and the next `Done`.
    pub fn pending_topology(&self) -> bool {
        self.topology
    }

    /// The id of the live head named `connector`.
    pub fn head_id(&self, connector: &str) -> Option<u32> {
        self.heads
            .iter()
            .find(|(_, h)| h.name == connector)
            .map(|(&id, _)| id)
    }

    /// The modes head `id` offers, each with its mode id, in the order the
    /// compositor announced them. Empty for an unknown head.
    pub fn head_modes(&self, id: u32) -> Vec<(u32, model::Mode)> {
        let Some(h) = self.heads.get(&id) else {
            return Vec::new();
        };
        h.modes
            .iter()
            .filter_map(|&m| Some((m, self.mode(h, m)?)))
            .collect()
    }

    fn with_head(&mut self, id: u32, f: impl FnOnce(&mut HeadState)) {
        if let Some(h) = self.heads.get_mut(&id) {
            f(h);
        }
    }

    fn with_mode(&mut self, id: u32, f: impl FnOnce(&mut ModeState)) {
        if let Some(m) = self.modes.get_mut(&id) {
            f(m);
        }
    }

    fn drop_modes(&mut self, head: &HeadState) {
        for m in &head.modes {
            self.modes.remove(m);
        }
    }

    fn mode(&self, head: &HeadState, id: u32) -> Option<model::Mode> {
        if !head.modes.contains(&id) {
            return None;
        }
        self.modes.get(&id).map(|m| model::Mode {
            width: m.width,
            height: m.height,
            refresh_mhz: m.refresh_mhz,
            preferred: m.preferred,
        })
    }

    fn snapshot(&self) -> Snapshot {
        let heads = self
            .heads
            .values()
            .filter(|h| !h.is_fallback())
            .map(|h| HeadInfo {
                connector: h.name.clone(),
                key: head_key(&h.make, &h.model, h.serial.as_deref()),
                enabled: h.enabled,
                current_mode: h.current_mode.and_then(|m| self.mode(h, m)),
                modes: h.modes.iter().filter_map(|&m| self.mode(h, m)).collect(),
                position: h.position,
                scale: h.scale.unwrap_or(1.0),
                transform: h.transform,
            })
            .collect();
        Snapshot::new(heads)
    }
}

#[cfg(test)]
mod tests {
    use super::HeadEv::*;
    use super::{Feed, Tracker};
    use crate::model::{Mode, Transform};

    fn feed_all(t: &mut Tracker, evs: Vec<super::HeadEv>) {
        for e in evs {
            assert!(matches!(t.feed(e), Feed::Nothing));
        }
    }

    fn dell(t: &mut Tracker, id: u32) {
        assert!(matches!(t.feed(New(id)), Feed::TopologyNow));
        feed_all(
            t,
            vec![
                Name(id, "DP-2".into()),
                Make(id, "Dell Inc.".into()),
                Model(id, "DELL S2722DC".into()),
                Serial(id, "ABC1234".into()),
                Enabled(id, true),
                Position(id, 0, 0),
                Scale(id, 1.0),
            ],
        );
    }

    fn done(t: &mut Tracker, serial: u32) -> super::TrackerOut {
        match t.feed(Done(serial)) {
            Feed::Done(out) => out,
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn done_emits_snapshot_with_key() {
        let mut t = Tracker::new();
        assert!(matches!(t.feed(New(1)), Feed::TopologyNow));
        assert!(t.pending_topology());
        for e in [
            Name(1, "DP-2".into()),
            Make(1, "Dell Inc.".into()),
            Model(1, "DELL S2722DC".into()),
            Serial(1, "ABC1234".into()),
            Enabled(1, true),
            Position(1, 0, 0),
            Scale(1, 1.0),
        ] {
            assert!(matches!(t.feed(e), Feed::Nothing));
        }
        let Feed::Done(out) = t.feed(Done(7)) else {
            panic!()
        };
        assert!(!t.pending_topology());
        assert_eq!(out.snapshot.heads[0].key, "Dell Inc. DELL S2722DC ABC1234");
        assert!(out.topology);
        assert_eq!(out.serial, 7);
    }

    #[test]
    fn property_change_is_not_topology() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        assert!(done(&mut t, 1).topology);
        assert!(matches!(t.feed(Position(1, 10, 0)), Feed::Nothing));
        assert!(!t.pending_topology());
        let out = done(&mut t, 2);
        assert!(!out.topology);
        assert_eq!(out.serial, 2);
        assert_eq!(out.snapshot.heads[0].position, (10, 0));
    }

    #[test]
    fn finished_then_new_same_connector_is_topology() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        done(&mut t, 1);
        assert!(matches!(t.feed(Finished(1)), Feed::TopologyNow));
        assert!(t.pending_topology());
        dell(&mut t, 2);
        assert!(t.pending_topology());
        let out = done(&mut t, 2);
        assert!(out.topology);
        assert!(!t.pending_topology());
        assert_eq!(out.snapshot.heads.len(), 1);
        assert_eq!(out.snapshot.heads[0].connector, "DP-2");
    }

    #[test]
    fn finished_alone_is_topology_at_done() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        done(&mut t, 1);
        assert!(matches!(t.feed(Finished(1)), Feed::TopologyNow));
        let out = done(&mut t, 2);
        assert!(out.topology);
        assert!(out.snapshot.heads.is_empty());
    }

    #[test]
    fn scale_defaults_to_one_and_other_defaults() {
        let mut t = Tracker::new();
        t.feed(New(3));
        feed_all(&mut t, vec![Name(3, "HDMI-A-1".into())]);
        let h = &done(&mut t, 1).snapshot.heads[0];
        assert_eq!(h.scale, 1.0);
        assert_eq!(h.position, (0, 0));
        assert_eq!(h.transform, Transform::Normal);
        assert!(!h.enabled);
        assert_eq!(h.current_mode, None);
        assert!(h.modes.is_empty());
        assert_eq!(h.key, " ");
    }

    #[test]
    fn missing_serial_gives_key_without_serial() {
        let mut t = Tracker::new();
        t.feed(New(1));
        feed_all(
            &mut t,
            vec![
                Name(1, "eDP-1".into()),
                Make(1, "Lenovo Group Limited".into()),
                Model(1, "0x40A9".into()),
            ],
        );
        let out = done(&mut t, 1);
        assert_eq!(out.snapshot.heads[0].key, "Lenovo Group Limited 0x40A9");
    }

    #[test]
    fn modes_resolve_at_done_even_when_current_mode_comes_first() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        feed_all(
            &mut t,
            vec![
                Mode(1, 10),
                Mode(1, 11),
                CurrentMode(1, 11),
                ModeSize(10, 1920, 1080),
                ModeRefresh(10, 60000),
                ModeSize(11, 2560, 1440),
                ModeRefresh(11, 59951),
                ModePreferred(11),
                Transform(1, Transform::R90),
                Scale(1, 1.25),
            ],
        );
        let h = &done(&mut t, 1).snapshot.heads[0];
        let cur = Mode {
            width: 2560,
            height: 1440,
            refresh_mhz: 59951,
            preferred: true,
        };
        assert_eq!(h.current_mode, Some(cur));
        assert_eq!(
            h.modes,
            vec![
                Mode {
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60000,
                    preferred: false
                },
                cur
            ]
        );
        assert_eq!(h.transform, Transform::R90);
        assert_eq!(h.scale, 1.25);
        assert!(h.enabled);
    }

    #[test]
    fn reused_head_id_after_finished_starts_clean() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        feed_all(
            &mut t,
            vec![
                Mode(1, 10),
                ModeSize(10, 1920, 1080),
                CurrentMode(1, 10),
                Transform(1, Transform::R270),
                Scale(1, 2.0),
                Position(1, 100, 200),
            ],
        );
        done(&mut t, 1);
        assert!(matches!(t.feed(Finished(1)), Feed::TopologyNow));
        assert!(matches!(t.feed(New(1)), Feed::TopologyNow));
        feed_all(&mut t, vec![Name(1, "HDMI-A-1".into())]);
        let h = &done(&mut t, 2).snapshot.heads[0];
        assert_eq!(h.connector, "HDMI-A-1");
        assert_eq!(h.key, " ");
        assert!(!h.enabled);
        assert_eq!(h.current_mode, None);
        assert!(h.modes.is_empty());
        assert_eq!(h.position, (0, 0));
        assert_eq!(h.scale, 1.0);
        assert_eq!(h.transform, Transform::Normal);
    }

    #[test]
    fn new_on_live_id_replaces_head() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        done(&mut t, 1);
        assert!(matches!(t.feed(New(1)), Feed::TopologyNow));
        feed_all(&mut t, vec![Name(1, "DP-3".into())]);
        let out = done(&mut t, 2);
        assert!(out.topology);
        assert_eq!(out.snapshot.heads.len(), 1);
        assert_eq!(out.snapshot.heads[0].connector, "DP-3");
        assert_eq!(out.snapshot.heads[0].key, " ");
    }

    #[test]
    fn reused_mode_id_moves_to_new_head_with_fresh_data() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        feed_all(
            &mut t,
            vec![Mode(1, 10), ModeSize(10, 1920, 1080), ModePreferred(10)],
        );
        t.feed(New(2));
        feed_all(
            &mut t,
            vec![Name(2, "DP-3".into()), Mode(2, 10), ModeSize(10, 800, 600)],
        );
        let out = done(&mut t, 1);
        let dp2 = &out.snapshot.heads[0];
        let dp3 = &out.snapshot.heads[1];
        assert_eq!(dp2.connector, "DP-2");
        assert!(dp2.modes.is_empty());
        assert_eq!(
            dp3.modes,
            vec![Mode {
                width: 800,
                height: 600,
                refresh_mhz: 0,
                preferred: false
            }]
        );
    }

    #[test]
    fn finished_head_drops_its_modes() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        feed_all(&mut t, vec![Mode(1, 10), ModeSize(10, 1920, 1080)]);
        done(&mut t, 1);
        t.feed(Finished(1));
        // A late size for the dropped mode is ignored, and a new head that
        // names a current mode it never announced gets none.
        feed_all(&mut t, vec![ModeSize(10, 1, 1)]);
        t.feed(New(2));
        feed_all(&mut t, vec![Name(2, "DP-2".into()), CurrentMode(2, 10)]);
        let h = &done(&mut t, 2).snapshot.heads[0];
        assert_eq!(h.current_mode, None);
        assert!(h.modes.is_empty());
    }

    #[test]
    fn events_for_unknown_ids_are_ignored() {
        let mut t = Tracker::new();
        feed_all(
            &mut t,
            vec![
                Name(9, "DP-9".into()),
                Make(9, "x".into()),
                Model(9, "y".into()),
                Serial(9, "z".into()),
                Enabled(9, true),
                CurrentMode(9, 1),
                Mode(9, 1),
                ModeSize(1, 1, 1),
                ModeRefresh(1, 1),
                ModePreferred(1),
                Position(9, 1, 1),
                Transform(9, Transform::R90),
                Scale(9, 2.0),
            ],
        );
        assert!(!t.pending_topology());
        let out = done(&mut t, 4);
        assert!(out.snapshot.heads.is_empty());
        assert!(!out.topology);
    }

    #[test]
    fn snapshot_is_sorted_by_connector() {
        let mut t = Tracker::new();
        t.feed(New(1));
        feed_all(&mut t, vec![Name(1, "eDP-1".into())]);
        t.feed(New(2));
        feed_all(&mut t, vec![Name(2, "DP-2".into())]);
        let out = done(&mut t, 1);
        let names: Vec<&str> = out
            .snapshot
            .heads
            .iter()
            .map(|h| h.connector.as_str())
            .collect();
        assert_eq!(names, ["DP-2", "eDP-1"]);
    }

    #[test]
    fn disabled_head_keeps_reporting_disabled() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        done(&mut t, 1);
        feed_all(&mut t, vec![Enabled(1, false)]);
        let out = done(&mut t, 2);
        assert!(!out.topology);
        assert!(!out.snapshot.heads[0].enabled);
    }

    /// What Hyprland lists while no monitor is on.
    fn fallback(t: &mut Tracker, id: u32) {
        t.feed(New(id));
        feed_all(t, vec![Name(id, "FALLBACK".into()), Enabled(id, true)]);
    }

    #[test]
    fn fallback_output_is_in_no_snapshot() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        fallback(&mut t, 2);
        let names = |t: &mut Tracker| -> Vec<String> {
            let heads = done(t, 1).snapshot.heads;
            heads.into_iter().map(|h| h.connector).collect()
        };
        assert_eq!(names(&mut t), ["DP-2"]);
        // Its end is no event; its beginning is, because a head's name comes
        // after its announcement.
        assert!(matches!(t.feed(Finished(2)), Feed::Nothing));
        assert!(!t.pending_topology());
        assert_eq!(names(&mut t), ["DP-2"]);
        // A monitor may have that name.
        fallback(&mut t, 3);
        feed_all(&mut t, vec![Model(3, "X".into())]);
        assert_eq!(names(&mut t), ["DP-2", "FALLBACK"]);
        assert!(matches!(t.feed(Finished(3)), Feed::TopologyNow));
    }

    fn dell_with_two_modes(t: &mut Tracker) {
        dell(t, 1);
        feed_all(
            t,
            vec![
                Mode(1, 10),
                ModeSize(10, 1920, 1080),
                ModeRefresh(10, 60000),
                Mode(1, 11),
                ModeSize(11, 2560, 1440),
                ModeRefresh(11, 59951),
                CurrentMode(1, 11),
            ],
        );
        done(t, 1);
    }

    #[test]
    fn mode_finished_removes_mode_from_list() {
        let mut t = Tracker::new();
        dell_with_two_modes(&mut t);
        assert!(matches!(t.feed(ModeFinished(10)), Feed::Nothing));
        assert!(!t.pending_topology());
        let out = done(&mut t, 2);
        assert!(!out.topology);
        let h = &out.snapshot.heads[0];
        assert_eq!(h.modes.len(), 1);
        assert_eq!((h.modes[0].width, h.modes[0].height), (2560, 1440));
        assert_eq!(h.current_mode.map(|m| m.width), Some(2560));
        // A late size for the finished mode changes nothing.
        feed_all(&mut t, vec![ModeSize(10, 1, 1)]);
        assert_eq!(done(&mut t, 3).snapshot.heads[0].modes.len(), 1);
    }

    #[test]
    fn mode_finished_on_current_mode_clears_it() {
        let mut t = Tracker::new();
        dell_with_two_modes(&mut t);
        assert!(matches!(t.feed(ModeFinished(11)), Feed::Nothing));
        assert!(!t.pending_topology());
        let out = done(&mut t, 2);
        assert!(!out.topology);
        let h = &out.snapshot.heads[0];
        assert_eq!(h.current_mode, None);
        assert_eq!(h.modes.len(), 1);
        assert_eq!((h.modes[0].width, h.modes[0].height), (1920, 1080));
    }

    #[test]
    fn mode_finished_for_unknown_id_is_ignored() {
        let mut t = Tracker::new();
        dell_with_two_modes(&mut t);
        assert!(matches!(t.feed(ModeFinished(99)), Feed::Nothing));
        let mut fresh = Tracker::new();
        assert!(matches!(fresh.feed(ModeFinished(10)), Feed::Nothing));
        assert!(!t.pending_topology());
        let out = done(&mut t, 2);
        assert!(!out.topology);
        let h = &out.snapshot.heads[0];
        assert_eq!(h.modes.len(), 2);
        assert_eq!(h.current_mode.map(|m| m.width), Some(2560));
    }

    #[test]
    fn heads_and_modes_are_found_by_id() {
        let mut t = Tracker::new();
        dell(&mut t, 1);
        feed_all(
            &mut t,
            vec![
                Mode(1, 11),
                ModeSize(11, 2560, 1440),
                ModeRefresh(11, 59951),
                Mode(1, 10),
                ModeSize(10, 1920, 1080),
                ModeRefresh(10, 60000),
                ModePreferred(10),
            ],
        );
        let mode = |width, height, refresh_mhz, preferred| crate::model::Mode {
            width,
            height,
            refresh_mhz,
            preferred,
        };
        assert_eq!(t.head_id("DP-2"), Some(1));
        assert_eq!(t.head_id("DP-3"), None);
        assert_eq!(
            t.head_modes(1),
            [
                (11, mode(2560, 1440, 59951, false)),
                (10, mode(1920, 1080, 60000, true))
            ]
        );
        t.feed(ModeFinished(11));
        assert_eq!(t.head_modes(1), [(10, mode(1920, 1080, 60000, true))]);
        t.feed(Finished(1));
        assert_eq!(t.head_id("DP-2"), None);
        assert!(t.head_modes(1).is_empty());
    }
}
