//! Planning: the target state of every connected head, the layout stages
//! that reach it, the workspace rules, and the workspace moves and shows.
//! Pure: nothing here logs; warnings are returned in [`Target::warnings`].

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{Alias, Config, Group, ModeSpec, Pattern};
use crate::matcher::{effective_set, is_internal, select, Match};
use crate::model::{HeadInfo, Mode, Snapshot, Transform};
use crate::scale::{self, scale_text};

/// A configured refresh matches an offered one this close (inclusive).
const REFRESH_TOLERANCE_MHZ: i64 = 500;

/// What one head should look like after the apply.
#[derive(Clone, PartialEq, Debug)]
pub enum HeadTarget {
    Enabled {
        mode: Mode,
        position: (i32, i32),
        scale: f64,
        transform: Transform,
    },
    /// On, and left as it is: a head without a group that shows what it should
    /// ([`leave_shown`]), or that is in a mode it does not list, so that no
    /// other variant can say what it shows. `corner` is the
    /// x of its left edge and the y of its bottom edge, estimated from its
    /// fallback mode.
    AsIs {
        corner: (i32, i32),
    },
    Disabled,
}

impl HeadTarget {
    pub fn is_on(&self) -> bool {
        !matches!(self, HeadTarget::Disabled)
    }
}

/// Connector → target, for every connected head.
pub type HeadsTarget = BTreeMap<String, HeadTarget>;

/// One workspace rule: `workspace` on the monitor whose key is `monitor_key`.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Ord, PartialOrd)]
pub struct RuleSpec {
    pub workspace: u32,
    pub monitor_key: String,
    pub default: bool,
}

impl RuleSpec {
    /// The key of this rule's handle in `__workspace_rs.rules`:
    /// `workspace|desc:<monitor key>|default`, with the key unchanged.
    pub fn lua_key(&self) -> String {
        format!(
            "{}|desc:{}|{}",
            self.workspace, self.monitor_key, self.default
        )
    }
}

/// The result of planning one apply.
#[derive(Clone, PartialEq, Debug)]
pub struct Target {
    /// Every connected head.
    pub heads: HeadsTarget,
    pub matched: Option<Match>,
    pub group_name: Option<String>,
    /// On no match: the effective set's keys, sorted, joined by `" + "`.
    pub unknown_set: Option<String>,
    /// One per listed workspace of each output enabled in the target, in
    /// output (file) order then list order; `default` only on each output's
    /// first.
    pub rules: Vec<RuleSpec>,
    /// `(workspace, connector)` for every listed workspace, in rule order.
    pub placement: Vec<(u32, String)>,
    /// Connector → its listed workspaces in config order (outputs that list
    /// none have no entry).
    pub lists: BTreeMap<String, Vec<u32>>,
    pub warnings: Vec<String>,
}

/// Target state for the snapshot and lid (spec Apply sequence step 1, Lid,
/// Rule ownership). With a match, each assigned head gets its output's
/// settings and the panels the lid policy dropped are disabled. Without
/// one, external heads keep their live state and the panel policy applies.
/// A head that is off now and is turned on without a group's settings goes
/// below the others (see `place_below`).
/// The target never leaves every head disabled while a connected head
/// offers a mode; when none does, [`layout_stages`] skips the layout.
pub fn compute_target(cfg: &Config, snap: &Snapshot, lid_closed: bool) -> Target {
    let effective = effective_set(snap, cfg, lid_closed);
    let in_set: BTreeSet<&str> = effective.iter().map(|h| h.connector.as_str()).collect();
    let matched = select(cfg, &effective);

    let mut t = Target {
        heads: HeadsTarget::new(),
        matched: None,
        group_name: None,
        unknown_set: None,
        rules: Vec::new(),
        placement: Vec::new(),
        lists: BTreeMap::new(),
        warnings: Vec::new(),
    };
    // Heads turned on without a group's settings, in connector order.
    let mut unplaced: Vec<String> = Vec::new();

    match &matched {
        Some(m) => {
            let group = &cfg.groups[m.group];
            t.group_name = Some(group.name.clone());
            if !m.tied_with.is_empty() {
                t.warnings.push(tie_warning(cfg, m));
            }
            if m.ambiguous {
                t.warnings.push(ambiguity_warning(cfg, group, &effective));
            }
            for (output, connector) in &m.assignment {
                let out = &group.outputs[*output];
                let Some(head) = snap.heads.iter().find(|h| &h.connector == connector) else {
                    continue;
                };
                let target = if out.enabled {
                    let mode = resolve_mode(&out.mode, head, &out.monitor, &mut t.warnings);
                    let scale = mode.map_or(out.scale, |mode| {
                        resolve_scale(out.scale, &mode, head, &out.monitor, &mut t.warnings)
                    });
                    enabled_or_warn(head, mode, &mut t.warnings, |mode| HeadTarget::Enabled {
                        mode,
                        position: out.position,
                        scale,
                        transform: out.transform,
                    })
                } else {
                    HeadTarget::Disabled
                };
                // Rules follow the resolved target: an output that cannot be
                // lit (no mode offered) places nothing.
                let lit = target.is_on();
                t.heads.insert(connector.clone(), target);
                if lit && !out.workspaces.is_empty() {
                    for (i, &workspace) in out.workspaces.iter().enumerate() {
                        t.rules.push(RuleSpec {
                            workspace,
                            monitor_key: head.key.clone(),
                            default: i == 0,
                        });
                        t.placement.push((workspace, connector.clone()));
                    }
                    t.lists.insert(connector.clone(), out.workspaces.clone());
                }
            }
            // Heads outside the effective set: panels off by the lid policy.
            for h in &snap.heads {
                t.heads
                    .entry(h.connector.clone())
                    .or_insert(HeadTarget::Disabled);
            }
        }
        None => {
            let mut keys: Vec<&str> = effective.iter().map(|h| h.key.as_str()).collect();
            keys.sort_unstable();
            let set = keys.join(" + ");
            t.warnings.push(format!("no group for: {set}"));
            t.unknown_set = Some(set);
            for h in &snap.heads {
                let target = if !in_set.contains(h.connector.as_str()) {
                    // Panel off: lid closed and an external head connected.
                    HeadTarget::Disabled
                } else if runs_unlisted_mode(h) {
                    as_is(h)
                } else if is_internal(h, cfg) {
                    let target = panel_on(h, &mut t.warnings);
                    if !h.enabled && target.is_on() {
                        unplaced.push(h.connector.clone());
                    }
                    target
                } else {
                    live_state(h, &mut t.warnings)
                };
                t.heads.insert(h.connector.clone(), target);
            }
        }
    }

    keep_one_enabled(cfg, snap, &mut t, &mut unplaced);
    // Last: these positions depend on every other target.
    place_below(&mut t.heads, &unplaced);
    t.matched = matched;
    t
}

/// Never zero outputs (target): if no head would be enabled, turn the
/// built-in panels on, or failing that the first head that can be. The
/// warnings of a head that is kept on (an unknown current mode) go into
/// the target; those of a head that cannot be lit were already given. A
/// kept head that is off now is added to `unplaced`.
fn keep_one_enabled(cfg: &Config, snap: &Snapshot, t: &mut Target, unplaced: &mut Vec<String>) {
    if snap.heads.is_empty() || t.heads.values().any(HeadTarget::is_on) {
        return;
    }
    let mut kept = Vec::new();
    let mut try_on = |h: &HeadInfo, t: &mut Target| {
        let mut warnings = Vec::new();
        let target = if t.unknown_set.is_some() && runs_unlisted_mode(h) {
            as_is(h)
        } else {
            panel_on(h, &mut warnings)
        };
        let lit = target.is_on();
        if lit {
            t.heads.insert(h.connector.clone(), target);
            t.warnings.append(&mut warnings);
            kept.push(h.connector.clone());
            if !h.enabled {
                unplaced.push(h.connector.clone());
            }
        }
        lit
    };
    let mut any = false;
    for h in snap.heads.iter().filter(|h| is_internal(h, cfg)) {
        any |= try_on(h, t);
    }
    if !any {
        for h in &snap.heads {
            if try_on(h, t) {
                break;
            }
        }
    }
    if kept.is_empty() {
        t.warnings
            .push("no head would be enabled and none offers a mode".to_string());
    } else {
        t.warnings.push(format!(
            "no head would be enabled; keeping {} on",
            kept.join(", ")
        ));
    }
}

/// Positions each `unplaced` head, in order, below every enabled head that
/// has a place: at the smallest x and the largest bottom edge among them,
/// or at (0, 0) when there is none. Once a head is placed, the next one
/// goes below it too. Applied to the target's own result nothing moves,
/// because a head that is on keeps its live position.
fn place_below(heads: &mut HeadsTarget, unplaced: &[String]) {
    for (i, connector) in unplaced.iter().enumerate() {
        let corner = heads
            .iter()
            .filter(|(c, _)| !unplaced[i..].contains(c))
            .filter_map(|(_, t)| left_and_bottom(t))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            .unwrap_or((0, 0));
        if let Some(HeadTarget::Enabled { position, .. }) = heads.get_mut(connector) {
            *position = corner;
        }
    }
}

/// The x of a target's left edge and the y of its bottom edge.
fn left_and_bottom(t: &HeadTarget) -> Option<(i32, i32)> {
    let (mode, (x, y), scale, transform) = match t {
        HeadTarget::Disabled => return None,
        HeadTarget::AsIs { corner } => return Some(*corner),
        HeadTarget::Enabled {
            mode,
            position,
            scale,
            transform,
        } => (mode, position, scale, transform),
    };
    let height = match transform {
        Transform::R90 | Transform::R270 | Transform::Flipped90 | Transform::Flipped270 => {
            mode.width
        }
        Transform::Normal | Transform::R180 | Transform::Flipped | Transform::Flipped180 => {
            mode.height
        }
    };
    Some((*x, y.saturating_add(logical_length(height, *scale))))
}

/// `pixels / scale`, rounded up. Hyprland keeps a scale that gives whole
/// logical pixels, so a whole result is used as it is. Otherwise the scale
/// is first taken to the nearest 1/120, where Hyprland looks for one: a live
/// scale comes rounded to 1/256 (see [`scale::TOLERANCE`]), and dividing by
/// 1.6015625 instead of 1.6 gives a length that is too short, so the next
/// head would overlap.
fn logical_length(pixels: i32, scale: f64) -> i32 {
    let exact = f64::from(pixels) / scale;
    if exact == exact.round() {
        return exact as i32;
    }
    let steps = ((scale * 120.0).round() as u64).max(1);
    let pixels = u64::try_from(pixels).unwrap_or(0);
    i32::try_from((pixels * 120).div_ceil(steps)).unwrap_or(i32::MAX)
}

/// On, in a mode that is not in the head's list (or before it has one).
fn runs_unlisted_mode(h: &HeadInfo) -> bool {
    h.enabled && h.current_mode.is_none()
}

/// `heads`, but a head that is on and shows its target in `live` is left as it
/// is.
pub fn leave_shown(heads: &HeadsTarget, live: &Snapshot) -> HeadsTarget {
    let mut heads = heads.clone();
    for h in live.heads.iter().filter(|h| h.enabled) {
        if let Some(t) = heads.get_mut(&h.connector).filter(|t| head_matches(h, t)) {
            *t = as_is(h);
        }
    }
    heads
}

fn as_is(h: &HeadInfo) -> HeadTarget {
    let shown = at_live_settings(h, fallback_mode(h), &mut Vec::new());
    HeadTarget::AsIs {
        corner: left_and_bottom(&shown).unwrap_or(h.position),
    }
}

/// The head as it is now. An enabled head without a current mode (for
/// example, it runs a mode missing from its list) uses its fallback mode,
/// with a warning.
fn live_state(h: &HeadInfo, warnings: &mut Vec<String>) -> HeadTarget {
    if !h.enabled {
        return HeadTarget::Disabled;
    }
    let mode = match h.current_mode {
        Some(m) => Some(m),
        None => {
            let fallback = fallback_mode(h);
            if let Some(m) = fallback {
                warnings.push(format!(
                    "{}: current mode is unknown; using {}",
                    h.connector,
                    m.text()
                ));
            }
            fallback
        }
    };
    at_live_settings(h, mode, warnings)
}

/// The panel switched on: its live state if it is on, otherwise its
/// preferred mode at its reported scale and transform. The position of a
/// panel that is off now means nothing (Hyprland reports (0, 0)); the
/// caller sets it with [`place_below`].
///
/// Known limit: the scale and transform of a panel re-enabled here (unknown
/// set, never-zero) are the compositor's defaults for a disabled head
/// (scale 1, no transform), not the ones it had when it was last on.
fn panel_on(h: &HeadInfo, warnings: &mut Vec<String>) -> HeadTarget {
    if h.enabled {
        live_state(h, warnings)
    } else {
        at_live_settings(h, fallback_mode(h), warnings)
    }
}

fn at_live_settings(h: &HeadInfo, mode: Option<Mode>, warnings: &mut Vec<String>) -> HeadTarget {
    enabled_or_warn(h, mode, warnings, |mode| HeadTarget::Enabled {
        mode,
        position: h.position,
        scale: h.scale,
        transform: h.transform,
    })
}

/// `make(mode)`, or `Disabled` plus a warning when the head offers no mode.
fn enabled_or_warn(
    h: &HeadInfo,
    mode: Option<Mode>,
    warnings: &mut Vec<String>,
    make: impl FnOnce(Mode) -> HeadTarget,
) -> HeadTarget {
    match mode {
        Some(mode) => make(mode),
        None => {
            warnings.push(format!(
                "{} offers no mode; it cannot be enabled",
                h.connector
            ));
            HeadTarget::Disabled
        }
    }
}

/// The head's preferred mode, else its current mode, else the first mode
/// it offers.
pub(crate) fn fallback_mode(h: &HeadInfo) -> Option<Mode> {
    h.modes
        .iter()
        .copied()
        .find(|m| m.preferred)
        .or(h.current_mode)
        .or_else(|| h.modes.first().copied())
}

/// `Preferred` → the fallback mode. `Exact` → an offered mode of that size
/// whose refresh is within 500 mHz of the given one (closest wins, then the
/// higher refresh); without a refresh, the highest at that size. Nothing
/// offered → the fallback mode and a warning naming the configured mode.
fn resolve_mode(
    spec: &ModeSpec,
    head: &HeadInfo,
    alias: &str,
    warnings: &mut Vec<String>,
) -> Option<Mode> {
    let ModeSpec::Exact {
        width,
        height,
        refresh_mhz,
    } = *spec
    else {
        return fallback_mode(head);
    };
    let sized = head
        .modes
        .iter()
        .copied()
        .filter(|m| m.width == width && m.height == height);
    let found = match refresh_mhz {
        Some(r) => sized
            .filter_map(|m| {
                let diff = (i64::from(m.refresh_mhz) - i64::from(r)).abs();
                (diff <= REFRESH_TOLERANCE_MHZ).then_some((diff, m))
            })
            .min_by_key(|&(diff, m)| (diff, std::cmp::Reverse(m.refresh_mhz)))
            .map(|(_, m)| m),
        None => sized.max_by_key(|m| m.refresh_mhz),
    };
    if found.is_some() {
        return found;
    }
    let fallback = fallback_mode(head);
    let using = fallback.map_or_else(|| "nothing".to_string(), |m| m.text());
    warnings.push(format!(
        "{alias} on {}: mode {} is not offered; using {using}",
        head.connector,
        mode_spec_text(spec)
    ));
    fallback
}

/// The scale Hyprland will use for `asked`, with a warning if that is another
/// one. When it finds none, `asked` is kept: what it uses then is not known.
fn resolve_scale(
    asked: f64,
    mode: &Mode,
    head: &HeadInfo,
    alias: &str,
    warnings: &mut Vec<String>,
) -> f64 {
    let found = scale::nearest_valid(asked, mode);
    let used = found.unwrap_or(asked);
    if found.is_some() && (used - asked).abs() <= scale::TOLERANCE {
        return used;
    }
    let then = if found.is_some() {
        format!("using {}, the nearest valid one", scale_text(used))
    } else {
        "no valid one is near, so Hyprland will choose one".to_string()
    };
    warnings.push(format!(
        "{alias} on {}: scale {asked} does not divide {}x{} into whole numbers; {then}",
        head.connector, mode.width, mode.height
    ));
    used
}

/// A mode as written in the config (`"preferred"`, `"WxH"`, `"WxH@R"`).
fn mode_spec_text(spec: &ModeSpec) -> String {
    match *spec {
        ModeSpec::Preferred => "preferred".to_string(),
        ModeSpec::Exact {
            width,
            height,
            refresh_mhz: None,
        } => format!("{width}x{height}"),
        ModeSpec::Exact {
            width,
            height,
            refresh_mhz: Some(r),
        } => format!("{width}x{height}@{}", hz_text(r)),
    }
}

/// The targets, for the log, on one line.
pub fn heads_text(heads: &HeadsTarget) -> String {
    let texts: Vec<_> = heads
        .iter()
        .map(|(connector, t)| format!("{connector}: {}", head_text(t)))
        .collect();
    texts.join("; ")
}

fn head_text(t: &HeadTarget) -> String {
    match t {
        HeadTarget::Disabled => "off".to_owned(),
        HeadTarget::AsIs { .. } => "on as it is".to_owned(),
        HeadTarget::Enabled {
            mode,
            position: (x, y),
            scale,
            transform,
        } => format!(
            "{} at [{x}, {y}], scale {scale}, {transform:?}",
            mode.text()
        ),
    }
}

/// What keeps `snap` from showing `heads`, for the log, on one line.
pub fn differences(snap: &Snapshot, heads: &HeadsTarget) -> String {
    let gone = heads
        .keys()
        .filter(|c| !snap.heads.iter().any(|h| &h.connector == *c))
        .map(|c| format!("{c} is gone"));
    let wrong = snap.heads.iter().filter_map(|h| {
        let wanted = match heads.get(&h.connector) {
            Some(t) if head_matches(h, t) => return None,
            Some(t) => head_text(t),
            None => "no target".to_owned(),
        };
        let shown = match h.current_mode {
            _ if !h.enabled => "off".to_owned(),
            None => "on without a known mode".to_owned(),
            Some(mode) => head_text(&HeadTarget::Enabled {
                mode,
                position: h.position,
                scale: h.scale,
                transform: h.transform,
            }),
        };
        Some(format!("{} shows {shown}; wanted {wanted}", h.connector))
    });
    gone.chain(wrong).collect::<Vec<_>>().join(" | ")
}

/// mHz as Hz without trailing zeros: 144000 → `144`, 59950 → `59.95`.
fn hz_text(mhz: i32) -> String {
    let (whole, frac) = (mhz / 1000, (mhz % 1000).abs());
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{frac:03}")
            .trim_end_matches('0')
            .to_string()
    }
}

/// An alias as the user wrote it: exact strings quoted, regex aliases by
/// their source (never the anchored pattern).
fn alias_text(name: &str, alias: Option<&Alias>) -> String {
    match alias.map(|a| &a.pattern) {
        Some(Pattern::Exact(s)) => format!("{name} = \"{s}\""),
        Some(Pattern::Regex { source, .. }) => format!("{name} = {{ regex = '{source}' }}"),
        None => name.to_string(),
    }
}

fn tie_warning(cfg: &Config, m: &Match) -> String {
    let names: Vec<String> = std::iter::once(m.group)
        .chain(m.tied_with.iter().copied())
        .map(|i| format!("\"{}\"", cfg.groups[i].name))
        .collect();
    format!(
        "groups {} match with the same specificity; using \"{}\", the first in file order",
        names.join(", "),
        cfg.groups[m.group].name
    )
}

/// Names the group's aliases that match more than one head of the set (the
/// ones that let identical monitors swap).
fn ambiguity_warning(cfg: &Config, group: &Group, effective: &[&HeadInfo]) -> String {
    let mut seen = BTreeSet::new();
    let mut loose = Vec::new();
    let mut all = Vec::new();
    for out in &group.outputs {
        if !seen.insert(out.monitor.as_str()) {
            continue;
        }
        let alias = cfg.monitors.get(&out.monitor);
        let text = alias_text(&out.monitor, alias);
        let hits = alias.map_or(0, |a| {
            effective
                .iter()
                .filter(|h| a.pattern.matches(&h.key))
                .count()
        });
        if hits > 1 {
            loose.push(text.clone());
        }
        all.push(text);
    }
    let named = if loose.is_empty() { all } else { loose };
    format!(
        "group \"{}\": more than one assignment fits, so identical monitors may swap \
         places between plug-ins (exact aliases pin them): {}",
        group.name,
        named.join(", ")
    )
}

/// The head already shows the target: same enabled state and, unless it is
/// off or left as it is, the same mode size and refresh, position, transform, and a
/// scale within 1/256.
pub fn head_matches(head: &HeadInfo, t: &HeadTarget) -> bool {
    match t {
        HeadTarget::Disabled => !head.enabled,
        HeadTarget::AsIs { .. } => head.enabled,
        HeadTarget::Enabled {
            mode,
            position,
            scale,
            transform,
        } => {
            head.enabled
                && head.current_mode.is_some_and(|c| {
                    c.width == mode.width
                        && c.height == mode.height
                        && c.refresh_mhz == mode.refresh_mhz
                })
                && head.position == *position
                && head.transform == *transform
                && (head.scale - scale).abs() <= scale::TOLERANCE
        }
    }
}

/// The configurations to apply, in order (spec Apply sequence step 2):
/// none when every head already matches; otherwise the full target, after
/// a stage A when no head is enabled both now and in the target. Stage A
/// enables the target's enabled heads and keeps every other head as it is
/// now. When nothing is enabled now, stage A equals the target and is not
/// sent twice. A target that enables no head (only when no connected head
/// offers a mode) is never applied: the layout is skipped.
///
/// Known limit: stage A keeps a head "as it is now" only as far as a
/// `HeadTarget` can say it. An enabled head without a current mode (for
/// example on a mode missing from its list) gets its fallback mode, and an
/// enabled head that offers no mode is disabled. This function has no
/// warnings channel, so it gives no warning for either; `compute_target`
/// warns for the heads it keeps at their live state.
pub fn layout_stages(snap: &Snapshot, target: &HeadsTarget) -> Vec<HeadsTarget> {
    if !target.values().any(HeadTarget::is_on) {
        return Vec::new();
    }
    let settled = snap
        .heads
        .iter()
        .all(|h| target.get(&h.connector).is_some_and(|t| head_matches(h, t)));
    if settled {
        return Vec::new();
    }
    let stays_on = snap
        .heads
        .iter()
        .any(|h| h.enabled && target.get(&h.connector).is_some_and(HeadTarget::is_on));
    if stays_on {
        return vec![target.clone()];
    }
    let mut stage_a = target.clone();
    // No warnings channel here (see the known limit above).
    let mut unreported = Vec::new();
    for h in &snap.heads {
        if !target.get(&h.connector).is_some_and(HeadTarget::is_on) {
            stage_a.insert(h.connector.clone(), live_state(h, &mut unreported));
        }
    }
    if stage_a == *target {
        vec![stage_a]
    } else {
        vec![stage_a, target.clone()]
    }
}

/// Hyprland's workspaces as read over IPC. The backend drops workspaces
/// without an id; ids ≤ 0 (special, named) are ignored here as well.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct WsState {
    /// `(id, connector)` of every workspace.
    pub workspaces: Vec<(i64, String)>,
    /// Connector → id of the workspace it shows.
    pub visible: BTreeMap<String, i64>,
    pub focused_monitor: Option<String>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum WsAction {
    Move { workspace: u32, connector: String },
    Show { workspace: u32, connector: String },
    FocusMonitor { connector: String },
}

/// Phase 5, from the state read after the layout: move each placed
/// workspace that exists on another connector, in placement order.
/// Workspaces that do not exist yet are left to their rules.
pub fn move_actions(target: &Target, ws: &WsState) -> Vec<WsAction> {
    target
        .placement
        .iter()
        .filter_map(|(workspace, connector)| {
            let (_, on) = ws
                .workspaces
                .iter()
                .find(|(id, _)| *id > 0 && *id == i64::from(*workspace))?;
            (on != connector).then(|| WsAction::Move {
                workspace: *workspace,
                connector: connector.clone(),
            })
        })
        .collect()
}

/// Phase 6, from the state re-read after the moves: show the first listed
/// workspace on each connector (in connector order) whose visible
/// workspace is numbered and not in its list; then focus `focus_connector`
/// if it is enabled in the target.
pub fn show_actions(
    target: &Target,
    ws_after_moves: &WsState,
    focus_connector: Option<&str>,
) -> Vec<WsAction> {
    let mut actions = Vec::new();
    for (connector, list) in &target.lists {
        let Some(&first) = list.first() else {
            continue;
        };
        let Some(&visible) = ws_after_moves.visible.get(connector) else {
            continue;
        };
        if visible > 0 && !list.iter().any(|&w| i64::from(w) == visible) {
            actions.push(WsAction::Show {
                workspace: first,
                connector: connector.clone(),
            });
        }
    }
    if let Some(c) = focus_connector {
        if target.heads.get(c).is_some_and(HeadTarget::is_on) {
            actions.push(WsAction::FocusMonitor {
                connector: c.to_string(),
            });
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    const LAPTOP: &str = "Lenovo Group Limited 0x40A9";
    const HOME_DELL: &str = "Dell Inc. DELL S2722DC ABC1234";
    const HOME_LG: &str = "LG Electronics M2280D 0x01010101";
    const OFFICE_DELL: &str = "Dell Inc. DELL P2425HE 6DQV004";
    const SAMSUNG: &str = "Samsung Electric Company C27 X";

    /// The spec's Config example, verbatim.
    const SPEC_EXAMPLE: &str = r#"[monitors]
# alias = "make model serial" (same string as Hyprland's desc:, no connector)
laptop      = "Lenovo Group Limited 0x40A9"
home-dell   = "Dell Inc. DELL S2722DC ABC1234"
home-lg     = "LG Electronics M2280D 0x01010101"
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "home"
  [[group.output]]
  monitor    = "home-dell"
  mode       = "preferred"        # or "2560x1440@59.95"
  position   = [0, 0]
  scale      = 1.0                # optional, default 1.0
  transform  = 0                  # 0, 90, 180, 270, flipped, flipped-90, flipped-180, flipped-270; optional
  workspaces = [1, 2, 3]          # optional; first one is the monitor's default
  [[group.output]]
  monitor    = "home-lg"
  position   = [-1080, 0]
  transform  = 90
  workspaces = [4, 5]
  [[group.output]]
  monitor    = "laptop"
  position   = [320, 1440]

[[group]]
name = "hot-desk"
  [[group.output]]
  monitor    = "office-dell"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 1080]
"#;

    fn spec_cfg() -> Config {
        parse(SPEC_EXAMPLE).unwrap()
    }

    /// The spec example with home-dell's `mode` replaced by `mode`.
    fn cfg_with_mode(mode: &str) -> Config {
        let text = SPEC_EXAMPLE.replacen(
            "mode       = \"preferred\"",
            &format!("mode       = \"{mode}\""),
            1,
        );
        assert_ne!(text, SPEC_EXAMPLE);
        parse(&text).unwrap()
    }

    /// The spec example plus a group with the office Dell alone.
    fn solo_office_cfg() -> Config {
        parse(&format!(
            "{SPEC_EXAMPLE}\n[[group]]\nname = \"solo-office\"\n\
             [[group.output]]\nmonitor = \"office-dell\"\nposition = [0, 0]\n\
             workspaces = [1, 2]\n"
        ))
        .unwrap()
    }

    /// The laptop alone in the mode `(width, height)`, with `scale` asked for.
    /// Returns the planned scale and the warnings.
    fn planned_scale(asked: &str, (width, height): (i32, i32)) -> (f64, Vec<String>) {
        let cfg = parse(&format!(
            "[monitors]\npanel = \"{LAPTOP}\"\n[[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"panel\"\nposition = [0, 0]\nscale = {asked}\n"
        ));
        let snap = Snapshot::new(vec![head(
            "eDP-1",
            LAPTOP,
            vec![mode(width, height, 60000)],
        )]);
        let t = compute_target(&cfg.unwrap(), &snap, false);
        let HeadTarget::Enabled { scale, .. } = t.heads["eDP-1"] else {
            panic!("{t:?}")
        };
        (scale, t.warnings)
    }

    #[test]
    fn a_scale_hyprland_would_change_is_planned_as_hyprland_shows_it() {
        // The live case of spike 6.
        let (scale, warnings) = planned_scale("1.3", (1920, 1080));
        assert_eq!(scale, 160.0 / 120.0);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        for part in ["panel on eDP-1", "scale 1.3 ", "1920x1080", "1.3333"] {
            assert!(warnings[0].contains(part), "{part} in {warnings:?}");
        }
        // As Hyprland reports it, so the apply verifies.
        let mut live = head("eDP-1", LAPTOP, vec![mode(1920, 1080, 60000)]);
        live.scale = 1.33203125;
        let target = HeadTarget::Enabled {
            mode: live.current_mode.unwrap(),
            position: (0, 0),
            scale,
            transform: Transform::Normal,
        };
        assert!(head_matches(&live, &target));
    }

    #[test]
    fn a_valid_or_rounded_scale_gives_no_warning() {
        for (asked, used) in [
            ("1", 1.0),
            ("1.25", 1.25),
            ("1.6", 1.6),
            ("1.3333", 160.0 / 120.0),
            ("1.33", 160.0 / 120.0),
            ("1.33203125", 160.0 / 120.0),
        ] {
            let planned = planned_scale(asked, (1920, 1080));
            assert_eq!(planned, (used, vec![]), "{asked}");
        }
    }

    #[test]
    fn a_scale_with_no_valid_one_near_is_kept_with_a_warning() {
        let (scale, warnings) = planned_scale("5", (1366, 768));
        assert_eq!(scale, 5.0);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        for part in ["panel on eDP-1", "scale 5 ", "1366x768"] {
            assert!(warnings[0].contains(part), "{part} in {warnings:?}");
        }
    }

    #[test]
    fn differences_names_only_the_heads_that_are_wrong() {
        let on = |connector: &str| head(connector, connector, vec![mode(1920, 1080, 59950)]);
        let target = |x| HeadTarget::Enabled {
            mode: mode(1920, 1080, 59950),
            position: (x, 0),
            scale: 1.5,
            transform: Transform::R90,
        };
        let mut good = on("A");
        good.scale = 1.5;
        good.transform = Transform::R90;
        let mut modeless = on("E");
        modeless.current_mode = None;
        let snap = Snapshot {
            heads: vec![good, on("B"), off(on("C")), on("D"), modeless],
        };
        let heads = HeadsTarget::from([
            ("A".into(), target(0)),
            ("B".into(), HeadTarget::Disabled),
            ("C".into(), target(-10)),
            ("E".into(), HeadTarget::Disabled),
            ("F".into(), target(0)),
        ]);
        let on = "1920x1080@59.95 at [0, 0], scale 1, Normal";
        assert_eq!(
            differences(&snap, &heads),
            format!(
                "F is gone | B shows {on}; wanted off | \
                 C shows off; wanted 1920x1080@59.95 at [-10, 0], scale 1.5, R90 | \
                 D shows {on}; wanted no target | E shows on without a known mode; wanted off"
            )
        );
    }

    /// A mode the head marks as preferred (fixture heads have one each).
    fn mode(width: i32, height: i32, refresh_mhz: i32) -> Mode {
        Mode {
            width,
            height,
            refresh_mhz,
            preferred: true,
        }
    }

    /// A mode the head offers but does not prefer.
    fn other(width: i32, height: i32, refresh_mhz: i32) -> Mode {
        Mode {
            preferred: false,
            ..mode(width, height, refresh_mhz)
        }
    }

    /// An enabled head at (0, 0), scale 1, normal transform, running its
    /// preferred mode.
    fn head(connector: &str, key: &str, modes: Vec<Mode>) -> HeadInfo {
        HeadInfo {
            connector: connector.into(),
            key: key.into(),
            enabled: true,
            current_mode: modes.iter().copied().find(|m| m.preferred),
            modes,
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
        head(
            "eDP-1",
            LAPTOP,
            vec![mode(1920, 1200, 60001), other(1920, 1200, 48000)],
        )
    }

    fn home_dell() -> HeadInfo {
        // Offers only 59951 at 2560x1440.
        head(
            "DP-2",
            HOME_DELL,
            vec![
                mode(2560, 1440, 59951),
                other(1920, 1080, 60000),
                other(1920, 1080, 50000),
            ],
        )
    }

    fn home_lg() -> HeadInfo {
        head("DP-3", HOME_LG, vec![mode(1920, 1080, 60000)])
    }

    fn home_snap() -> Snapshot {
        Snapshot::new(vec![laptop(), home_dell(), home_lg()])
    }

    /// eDP-1 + the office Dell on DP-1, both enabled.
    fn hotdesk_snap() -> Snapshot {
        Snapshot::new(vec![
            laptop(),
            head("DP-1", OFFICE_DELL, vec![mode(1920, 1080, 60000)]),
        ])
    }

    /// eDP-1 + a Samsung on HDMI-A-1 at (100, 0), scale 1.25.
    fn snap_with_unknown() -> Snapshot {
        let mut samsung = head("HDMI-A-1", SAMSUNG, vec![mode(2560, 1440, 59951)]);
        samsung.position = (100, 0);
        samsung.scale = 1.25;
        Snapshot::new(vec![laptop(), samsung])
    }

    /// eDP-1 enabled; DP-2 connected but disabled, with an unknown key.
    fn snap_lid_external_disabled() -> Snapshot {
        Snapshot::new(vec![
            laptop(),
            off(head(
                "DP-2",
                "Acme Unknown 1",
                vec![mode(1920, 1080, 60000)],
            )),
        ])
    }

    /// eDP-1 on, DP-2 (home Dell) off.
    fn snap_panel_only_enabled_with_external() -> Snapshot {
        Snapshot::new(vec![laptop(), off(home_dell())])
    }

    fn home_target() -> Target {
        compute_target(&spec_cfg(), &home_snap(), false)
    }

    /// The head's live state, built independently of the code under test.
    fn live_target(s: &Snapshot, connector: &str) -> HeadTarget {
        let h = s.heads.iter().find(|h| h.connector == connector).unwrap();
        if h.enabled {
            HeadTarget::Enabled {
                mode: h.current_mode.unwrap(),
                position: h.position,
                scale: h.scale,
                transform: h.transform,
            }
        } else {
            HeadTarget::Disabled
        }
    }

    fn enabled_at(x: i32, y: i32) -> HeadTarget {
        HeadTarget::Enabled {
            mode: mode(2560, 1440, 59951),
            position: (x, y),
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    fn btree<V, const N: usize>(items: [(&str, V); N]) -> BTreeMap<String, V> {
        items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn mode_of(t: &HeadTarget) -> Mode {
        match t {
            HeadTarget::Enabled { mode, .. } => *mode,
            other => panic!("expected a target with a mode: {other:?}"),
        }
    }

    fn has_warning_with(t: &Target, needle: &str) -> bool {
        t.warnings.iter().any(|w| w.contains(needle))
    }

    // ---- compute_target -------------------------------------------------

    #[test]
    fn home_group_targets_and_rules() {
        let t = compute_target(&spec_cfg(), &home_snap(), false);
        assert_eq!(t.group_name.as_deref(), Some("home"));
        assert_eq!(
            t.heads["DP-3"],
            HeadTarget::Enabled {
                mode: mode(1920, 1080, 60000),
                position: (-1080, 0),
                scale: 1.0,
                transform: Transform::R90
            }
        );
        assert_eq!(
            t.rules[0],
            RuleSpec {
                workspace: 1,
                monitor_key: HOME_DELL.into(),
                default: true
            }
        );
        assert_eq!(
            t.rules[1],
            RuleSpec {
                workspace: 2,
                monitor_key: HOME_DELL.into(),
                default: false
            }
        );
        // The rest of the target, in output file order.
        assert_eq!(t.heads.len(), 3);
        assert_eq!(
            t.heads["DP-2"],
            HeadTarget::Enabled {
                mode: mode(2560, 1440, 59951),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::Normal
            }
        );
        assert_eq!(
            t.heads["eDP-1"],
            HeadTarget::Enabled {
                mode: mode(1920, 1200, 60001),
                position: (320, 1440),
                scale: 1.0,
                transform: Transform::Normal
            }
        );
        let rule = |workspace, key: &str, default| RuleSpec {
            workspace,
            monitor_key: key.into(),
            default,
        };
        assert_eq!(
            t.rules,
            vec![
                rule(1, HOME_DELL, true),
                rule(2, HOME_DELL, false),
                rule(3, HOME_DELL, false),
                rule(4, HOME_LG, true),
                rule(5, HOME_LG, false),
            ]
        );
        assert_eq!(
            t.placement,
            vec![
                (1, "DP-2".to_string()),
                (2, "DP-2".to_string()),
                (3, "DP-2".to_string()),
                (4, "DP-3".to_string()),
                (5, "DP-3".to_string()),
            ]
        );
        assert_eq!(
            t.lists,
            btree([("DP-2", vec![1, 2, 3]), ("DP-3", vec![4, 5])])
        );
        assert_eq!(t.matched.as_ref().map(|m| m.group), Some(0));
        assert_eq!(t.unknown_set, None);
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    }

    #[test]
    fn lid_closed_panel_disabled_in_same_target() {
        // eDP-1 + office dell; hot-desk needs laptop → no match with lid closed
        let s = hotdesk_snap();
        let t = compute_target(&spec_cfg(), &s, true);
        assert_eq!(t.heads["eDP-1"], HeadTarget::Disabled);
        assert!(t.rules.is_empty());
        assert_eq!(t.heads["DP-1"], live_target(&s, "DP-1"));
        assert_eq!(t.unknown_set.as_deref(), Some(OFFICE_DELL));
        // Lid open: hot-desk matches.
        let open = compute_target(&spec_cfg(), &s, false);
        assert_eq!(open.group_name.as_deref(), Some("hot-desk"));
        assert!(matches!(open.heads["eDP-1"], HeadTarget::Enabled { .. }));
    }

    #[test]
    fn head_without_modes_gets_no_rules() {
        // A head that offers no mode cannot be lit, so nothing is placed on it.
        let mut lg = home_lg();
        lg.modes.clear();
        lg.current_mode = None;
        let s = Snapshot::new(vec![laptop(), home_dell(), lg]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(t.group_name.as_deref(), Some("home"));
        assert_eq!(t.heads["DP-3"], HeadTarget::Disabled);
        assert!(
            has_warning_with(&t, "DP-3 offers no mode"),
            "{:?}",
            t.warnings
        );
        assert!(t.rules.iter().all(|r| r.monitor_key != HOME_LG));
        assert!(t.placement.iter().all(|(_, c)| c != "DP-3"));
        assert_eq!(t.lists, btree([("DP-2", vec![1, 2, 3])]));
    }

    #[test]
    fn lid_closed_match_disables_dropped_panel() {
        let t = compute_target(&solo_office_cfg(), &hotdesk_snap(), true);
        assert_eq!(t.group_name.as_deref(), Some("solo-office"));
        assert_eq!(t.heads.len(), 2);
        assert_eq!(t.heads["eDP-1"], HeadTarget::Disabled);
        assert!(matches!(
            t.heads["DP-1"],
            HeadTarget::Enabled {
                position: (0, 0),
                ..
            }
        ));
        assert_eq!(t.rules.len(), 2);
        assert!(t.rules.iter().all(|r| r.monitor_key == OFFICE_DELL));
    }

    #[test]
    fn matched_group_can_disable_panel_with_lid_open() {
        let c = parse(&format!(
            "{SPEC_EXAMPLE}\n[[group]]\nname = \"panel-off\"\n\
             [[group.output]]\nmonitor = \"home-dell\"\nposition = [0, 0]\n\
             workspaces = [1]\n\
             [[group.output]]\nmonitor = \"laptop\"\nenabled = false\n\
             position = [0, 1440]\n"
        ))
        .unwrap();
        let s = Snapshot::new(vec![laptop(), home_dell()]);
        let t = compute_target(&c, &s, false);
        assert_eq!(t.group_name.as_deref(), Some("panel-off"));
        assert_eq!(t.heads["eDP-1"], HeadTarget::Disabled);
        assert_eq!(t.rules.len(), 1);
        assert_eq!(t.lists, btree([("DP-2", vec![1])]));
    }

    #[test]
    fn no_match_keeps_externals_live_and_warns() {
        let s = snap_with_unknown(); // eDP-1 + Samsung on HDMI-A-1 at (100,0)
        let t = compute_target(&spec_cfg(), &s, false);
        assert!(t.matched.is_none());
        assert_eq!(t.heads["HDMI-A-1"], live_target(&s, "HDMI-A-1"));
        assert!(t.warnings.iter().any(|w| w.starts_with("no group for: ")));
        // Exact text, panel on by policy, nothing to place.
        let set = format!("{LAPTOP} + {SAMSUNG}");
        assert_eq!(t.unknown_set.as_deref(), Some(set.as_str()));
        assert_eq!(t.warnings, vec![format!("no group for: {set}")]);
        assert_eq!(t.heads["eDP-1"], live_target(&s, "eDP-1"));
        assert_eq!(t.group_name, None);
        assert!(t.rules.is_empty() && t.placement.is_empty() && t.lists.is_empty());
    }

    #[test]
    fn unknown_set_sorts_keys_not_connectors() {
        // Connector order DP-1, HDMI-A-1, eDP-1 gives Zeta, Samsung, Lenovo.
        let s = Snapshot::new(vec![
            laptop(),
            head("HDMI-A-1", SAMSUNG, vec![mode(1920, 1080, 60000)]),
            head("DP-1", "Zeta Z1", vec![mode(1920, 1080, 60000)]),
        ]);
        let t = compute_target(&spec_cfg(), &s, false);
        let set = format!("{LAPTOP} + {SAMSUNG} + Zeta Z1");
        assert_eq!(t.unknown_set.as_deref(), Some(set.as_str()));
    }

    #[test]
    fn never_zero_outputs_keeps_panel_on() {
        let s = snap_lid_external_disabled(); // eDP-1 enabled, DP-2 connected but disabled, unknown → no match
        let t = compute_target(&spec_cfg(), &s, true);
        assert!(matches!(t.heads["eDP-1"], HeadTarget::Enabled { .. }));
        assert!(!t.warnings.is_empty());
        assert_eq!(t.heads["eDP-1"], live_target(&s, "eDP-1"));
        assert_eq!(t.heads["DP-2"], HeadTarget::Disabled);
        assert!(
            has_warning_with(&t, "no head would be enabled"),
            "{:?}",
            t.warnings
        );
        // The lid-closed set leaves the panel out of the unknown set.
        assert_eq!(t.unknown_set.as_deref(), Some("Acme Unknown 1"));
    }

    #[test]
    fn never_zero_reenables_disabled_panel_at_preferred_mode() {
        let mut panel = off(laptop());
        panel.position = (5, 6);
        panel.scale = 1.5;
        panel.transform = Transform::R180;
        let s = Snapshot::new(vec![
            panel,
            off(head(
                "DP-2",
                "Acme Unknown 1",
                vec![mode(1920, 1080, 60000)],
            )),
        ]);
        let t = compute_target(&spec_cfg(), &s, true);
        assert_eq!(
            t.heads["eDP-1"],
            HeadTarget::Enabled {
                mode: mode(1920, 1200, 60001),
                // The reported (5, 6) means nothing while the head is off.
                position: (0, 0),
                scale: 1.5,
                transform: Transform::R180
            }
        );
        assert!(has_warning_with(&t, "no head would be enabled"));
    }

    #[test]
    fn lid_closed_panel_only_turns_panel_on() {
        // Only the panel, switched off by hand: no group matches it alone,
        // and the panel policy turns it on (no never-zero warning needed).
        let s = Snapshot::new(vec![off(laptop())]);
        let t = compute_target(&spec_cfg(), &s, true);
        assert!(t.matched.is_none());
        assert_eq!(mode_of(&t.heads["eDP-1"]), mode(1920, 1200, 60001));
        assert_eq!(t.warnings, vec![format!("no group for: {LAPTOP}")]);
    }

    #[test]
    fn unavailable_mode_falls_back_to_preferred() {
        // group asks "2560x1440@144"; head offers only 2560x1440@59951 (preferred)
        let t = compute_target(&cfg_with_mode("2560x1440@144"), &home_snap(), false);
        assert!(
            matches!(&t.heads["DP-2"], HeadTarget::Enabled { mode, .. } if mode.refresh_mhz == 59951)
        );
        assert!(t.warnings.iter().any(|w| w.contains("2560x1440@144")));
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    }

    #[test]
    fn exact_mode_within_500_mhz_needs_no_warning() {
        // The spec's own example: "59.95" is 59950 mHz, the head has 59951.
        let t = compute_target(&cfg_with_mode("2560x1440@59.95"), &home_snap(), false);
        assert_eq!(mode_of(&t.heads["DP-2"]), mode(2560, 1440, 59951));
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
        // A non-preferred mode is picked as offered.
        let t = compute_target(&cfg_with_mode("1920x1080@50"), &home_snap(), false);
        assert_eq!(mode_of(&t.heads["DP-2"]), other(1920, 1080, 50000));
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    }

    #[test]
    fn exact_mode_resolution_rules() {
        let fast = || {
            let mut dell = home_dell();
            dell.modes = vec![
                mode(2560, 1440, 59951),
                other(2560, 1440, 144000),
                other(2560, 1440, 143856),
                other(2560, 1440, 120000),
                other(1920, 1080, 59500),
                other(1920, 1080, 60500),
            ];
            Snapshot::new(vec![laptop(), dell, home_lg()])
        };
        let pick = |m: &str| {
            let t = compute_target(&cfg_with_mode(m), &fast(), false);
            (mode_of(&t.heads["DP-2"]).refresh_mhz, t.warnings)
        };
        // Closest wins.
        assert_eq!(pick("2560x1440@143.9"), (143856, vec![]));
        assert_eq!(pick("2560x1440@143.99"), (144000, vec![]));
        // No refresh: highest at that size.
        assert_eq!(pick("2560x1440"), (144000, vec![]));
        // 500 mHz is inside the tolerance, 501 is not.
        assert_eq!(pick("2560x1440@144.5"), (144000, vec![]));
        let (r, w) = pick("2560x1440@144.501");
        assert_eq!(r, 59951);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("2560x1440@144.501"), "{w:?}");
        // Equally close: the higher refresh.
        assert_eq!(pick("1920x1080@60").0, 60500);
        // No mode of that size: preferred, with a warning.
        let (r, w) = pick("3840x2160");
        assert_eq!(r, 59951);
        assert!(w[0].contains("3840x2160"), "{w:?}");
    }

    #[test]
    fn mode_spec_renders_like_config() {
        let exact = |r| ModeSpec::Exact {
            width: 2560,
            height: 1440,
            refresh_mhz: r,
        };
        assert_eq!(mode_spec_text(&exact(Some(144000))), "2560x1440@144");
        assert_eq!(mode_spec_text(&exact(Some(59950))), "2560x1440@59.95");
        assert_eq!(mode_spec_text(&exact(Some(59951))), "2560x1440@59.951");
        assert_eq!(mode_spec_text(&exact(Some(1))), "2560x1440@0.001");
        assert_eq!(mode_spec_text(&exact(None)), "2560x1440");
        assert_eq!(mode_spec_text(&ModeSpec::Preferred), "preferred");
    }

    #[test]
    fn ambiguous_assignment_warns_naming_regex_source() {
        let c = parse(
            r#"[monitors]
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "twin"
  [[group.output]]
  monitor    = "office-dell"
  position   = [0, 0]
  workspaces = [1]
  [[group.output]]
  monitor    = "office-dell"
  position   = [1920, 0]
  workspaces = [2]
"#,
        )
        .unwrap();
        let s = Snapshot::new(vec![
            head(
                "DP-2",
                "Dell Inc. DELL P2425HE B",
                vec![mode(1920, 1080, 60000)],
            ),
            head(
                "DP-1",
                "Dell Inc. DELL P2425HE A",
                vec![mode(1920, 1080, 60000)],
            ),
        ]);
        let t = compute_target(&c, &s, false);
        assert_eq!(t.group_name.as_deref(), Some("twin"));
        assert!(t.matched.as_ref().unwrap().ambiguous);
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
        let w = &t.warnings[0];
        assert!(w.contains("\"twin\""), "{w}");
        assert!(w.contains("office-dell"), "{w}");
        assert!(w.contains(r"'Dell Inc\. DELL P2425HE .*'"), "{w}");
        assert!(!w.contains("^(?:"), "{w}");
        // Deterministic: the matcher's first assignment.
        assert!(matches!(
            t.heads["DP-1"],
            HeadTarget::Enabled {
                position: (0, 0),
                ..
            }
        ));
        assert!(matches!(
            t.heads["DP-2"],
            HeadTarget::Enabled {
                position: (1920, 0),
                ..
            }
        ));
    }

    #[test]
    fn equal_specificity_tie_warns_naming_groups() {
        let c = parse(
            r#"[monitors]
laptop = "Lenovo Group Limited 0x40A9"
any-a  = { regex = '.*' }
any-b  = { regex = '.*' }

[[group]]
name = "first"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "any-a"
  position = [0, 0]

[[group]]
name = "second"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "any-b"
  position = [0, 0]
"#,
        )
        .unwrap();
        let t = compute_target(&c, &snap_with_unknown(), false);
        assert_eq!(t.group_name.as_deref(), Some("first"));
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
        let w = &t.warnings[0];
        assert!(w.contains("\"first\"") && w.contains("\"second\""), "{w}");
        assert!(!w.contains("^(?:"), "{w}");
    }

    #[test]
    fn lua_key_keeps_monitor_key() {
        let r = RuleSpec {
            workspace: 2,
            monitor_key: "Foo Co., Ltd. X1 123".into(),
            default: false,
        };
        assert_eq!(r.lua_key(), "2|desc:Foo Co., Ltd. X1 123|false");
        let r = RuleSpec {
            workspace: 1,
            monitor_key: HOME_DELL.into(),
            default: true,
        };
        assert_eq!(r.lua_key(), "1|desc:Dell Inc. DELL S2722DC ABC1234|true");
    }

    // ---- head_matches / layout_stages -----------------------------------

    #[test]
    fn head_matches_compares_every_field() {
        let h = home_dell();
        let t = |scale: f64| HeadTarget::Enabled {
            mode: mode(2560, 1440, 59951),
            position: (0, 0),
            scale,
            transform: Transform::Normal,
        };
        assert!(head_matches(&h, &t(1.0)));
        assert!(head_matches(&h, &t(1.0009)));
        assert!(head_matches(&h, &t(0.9991)));
        assert!(!head_matches(&h, &t(1.005)));
        assert!(!head_matches(&h, &t(0.995)));
        // wl_fixed carries scale in 1/256 steps: 1.6 comes back as 1.6015625.
        let mut fixed = h.clone();
        fixed.scale = 1.6015625;
        assert!(head_matches(&fixed, &t(1.6)));
        assert!(!head_matches(&fixed, &t(1.61)));
        assert!(!head_matches(&h, &HeadTarget::Disabled));
        assert!(head_matches(&off(h.clone()), &HeadTarget::Disabled));
        assert!(!head_matches(&off(h.clone()), &t(1.0)));
        let as_is = HeadTarget::AsIs { corner: (0, 0) };
        assert!(head_matches(&h, &as_is));
        assert!(!head_matches(&off(h.clone()), &as_is));
        // The preferred flag is not part of the comparison.
        let not_pref = HeadTarget::Enabled {
            mode: other(2560, 1440, 59951),
            position: (0, 0),
            scale: 1.0,
            transform: Transform::Normal,
        };
        assert!(head_matches(&h, &not_pref));
        // Each other field matters.
        let wrong = [
            HeadTarget::Enabled {
                mode: mode(1920, 1440, 59951),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::Normal,
            },
            HeadTarget::Enabled {
                mode: mode(2560, 1080, 59951),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::Normal,
            },
            HeadTarget::Enabled {
                mode: other(1920, 1080, 60000),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::Normal,
            },
            HeadTarget::Enabled {
                mode: mode(2560, 1440, 60000),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::Normal,
            },
            HeadTarget::Enabled {
                mode: mode(2560, 1440, 59951),
                position: (0, 1),
                scale: 1.0,
                transform: Transform::Normal,
            },
            HeadTarget::Enabled {
                mode: mode(2560, 1440, 59951),
                position: (0, 0),
                scale: 1.0,
                transform: Transform::R90,
            },
        ];
        for w in &wrong {
            assert!(!head_matches(&h, w), "{w:?}");
        }
        // Enabled without a current mode never matches an enabled target.
        let mut no_mode = h.clone();
        no_mode.current_mode = None;
        assert!(!head_matches(&no_mode, &t(1.0)));
    }

    #[test]
    fn two_stages_when_no_head_stays_enabled() {
        let s = snap_panel_only_enabled_with_external(); // eDP-1 on, DP-2 off
        let full = btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(0, 0))]);
        let stages = layout_stages(&s, &full);
        assert_eq!(stages.len(), 2);
        assert!(matches!(stages[0]["eDP-1"], HeadTarget::Enabled { .. }));
        assert_eq!(stages[0]["DP-2"], enabled_at(0, 0));
        assert_eq!(stages[1], full);
        // Stage A keeps the panel exactly at its live state.
        assert_eq!(stages[0]["eDP-1"], live_target(&s, "eDP-1"));
        assert_eq!(stages[0].len(), 2);
    }

    #[test]
    fn no_stage_when_layout_already_correct() {
        let s = snap_with_unknown();
        let same = btree([
            ("eDP-1", live_target(&s, "eDP-1")),
            ("HDMI-A-1", live_target(&s, "HDMI-A-1")),
        ]);
        assert!(layout_stages(&s, &same).is_empty());
        // The target of a no-match run over a settled layout is a no-op too.
        let t = compute_target(&spec_cfg(), &s, false);
        assert!(layout_stages(&s, &t.heads).is_empty());
    }

    #[test]
    fn single_stage_when_a_head_stays_enabled() {
        let s = snap_with_unknown();
        let full = btree([
            ("eDP-1", HeadTarget::Disabled),
            ("HDMI-A-1", enabled_at(0, 0)),
        ]);
        assert_eq!(layout_stages(&s, &full), vec![full.clone()]);
        // Home: every head stays enabled, only positions change.
        let t = home_target();
        assert_eq!(layout_stages(&home_snap(), &t.heads), vec![t.heads.clone()]);
    }

    #[test]
    fn nothing_enabled_now_needs_one_stage() {
        // Stage A would equal the full target, so it is sent once.
        let s = Snapshot::new(vec![off(laptop()), off(home_dell())]);
        let full = btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(0, 0))]);
        assert_eq!(layout_stages(&s, &full), vec![full.clone()]);
    }

    #[test]
    fn head_missing_from_target_is_not_skipped() {
        // Task 7 rejects such a target; layout_stages must not hide it.
        let s = snap_with_unknown();
        let partial = btree([("HDMI-A-1", live_target(&s, "HDMI-A-1"))]);
        assert_eq!(layout_stages(&s, &partial), vec![partial.clone()]);
    }

    // ---- workspace actions ----------------------------------------------

    #[test]
    fn moves_from_state_after_layout() {
        let ws = WsState {
            workspaces: vec![(1, "DP-3".into()), (7, "DP-2".into())],
            visible: btree([("DP-2", 7), ("DP-3", 1)]),
            focused_monitor: Some("DP-3".into()),
        };
        assert_eq!(
            move_actions(&home_target(), &ws),
            vec![WsAction::Move {
                workspace: 1,
                connector: "DP-2".into()
            }]
        );
    }

    #[test]
    fn moves_follow_placement_order() {
        let ws = WsState {
            workspaces: vec![
                (5, "eDP-1".into()),
                (2, "DP-3".into()),
                (4, "DP-3".into()),
                (1, "eDP-1".into()),
            ],
            visible: BTreeMap::new(),
            focused_monitor: None,
        };
        let mv = |workspace, c: &str| WsAction::Move {
            workspace,
            connector: c.into(),
        };
        assert_eq!(
            move_actions(&home_target(), &ws),
            vec![mv(1, "DP-2"), mv(2, "DP-2"), mv(5, "DP-3")]
        );
    }

    #[test]
    fn shows_from_state_after_moves() {
        // after the move Hyprland shows 1 on DP-2 and DP-3 fell back to 7's neighbour 8
        let after = WsState {
            workspaces: vec![(1, "DP-2".into()), (7, "DP-2".into()), (8, "DP-3".into())],
            visible: btree([("DP-2", 1), ("DP-3", 8)]),
            focused_monitor: Some("DP-2".into()),
        };
        assert_eq!(
            show_actions(&home_target(), &after, Some("DP-3")),
            vec![
                WsAction::Show {
                    workspace: 4,
                    connector: "DP-3".into()
                }, // no redundant Show 1 on DP-2
                WsAction::FocusMonitor {
                    connector: "DP-3".into()
                },
            ]
        );
    }

    #[test]
    fn listed_but_not_first_workspace_is_not_reshown() {
        let after = WsState {
            workspaces: vec![(2, "DP-2".into()), (5, "DP-3".into())],
            visible: btree([("DP-2", 2), ("DP-3", 5)]),
            focused_monitor: None,
        };
        assert_eq!(show_actions(&home_target(), &after, None), vec![]);
    }

    #[test]
    fn shows_in_connector_order() {
        let after = WsState {
            workspaces: vec![(7, "DP-2".into()), (8, "DP-3".into())],
            visible: btree([("DP-3", 8), ("DP-2", 7)]),
            focused_monitor: None,
        };
        assert_eq!(
            show_actions(&home_target(), &after, None),
            vec![
                WsAction::Show {
                    workspace: 1,
                    connector: "DP-2".into()
                },
                WsAction::Show {
                    workspace: 4,
                    connector: "DP-3".into()
                },
            ]
        );
    }

    #[test]
    fn focus_only_on_a_connector_enabled_in_the_target() {
        let after = WsState {
            workspaces: vec![(1, "DP-1".into())],
            visible: btree([("DP-1", 1)]),
            focused_monitor: None,
        };
        // Lid closed, solo-office: eDP-1 is disabled in the target.
        let t = compute_target(&solo_office_cfg(), &hotdesk_snap(), true);
        assert_eq!(show_actions(&t, &after, Some("eDP-1")), vec![]);
        assert_eq!(show_actions(&t, &after, Some("HDMI-A-9")), vec![]);
        assert_eq!(
            show_actions(&t, &after, Some("DP-1")),
            vec![WsAction::FocusMonitor {
                connector: "DP-1".into()
            }]
        );
        // No match: no lists, so focus is the only action.
        let t = compute_target(&spec_cfg(), &snap_with_unknown(), false);
        assert_eq!(
            show_actions(&t, &after, Some("HDMI-A-1")),
            vec![WsAction::FocusMonitor {
                connector: "HDMI-A-1".into()
            }]
        );
    }

    #[test]
    fn missing_workspace_gets_rule_but_no_move() {
        let t = home_target();
        assert!(t.rules.contains(&RuleSpec {
            workspace: 5,
            monitor_key: HOME_LG.into(),
            default: false
        }));
        let ws = WsState {
            workspaces: vec![(1, "DP-2".into()), (4, "DP-3".into())],
            visible: btree([("DP-2", 1), ("DP-3", 4)]),
            focused_monitor: None,
        };
        assert_eq!(move_actions(&t, &ws), vec![]);
        assert_eq!(show_actions(&t, &ws, None), vec![]);
    }

    #[test]
    fn special_and_named_workspaces_are_ignored() {
        // A special workspace (-98) is what DP-2 reports as visible, and a
        // named one (-1337) sits on DP-3.
        let ws = WsState {
            workspaces: vec![
                (1, "DP-2".into()),
                (4, "DP-3".into()),
                (-98, "DP-2".into()),
                (-1337, "DP-3".into()),
                (0, "DP-3".into()),
            ],
            visible: btree([("DP-2", -98), ("DP-3", 4)]),
            focused_monitor: Some("DP-2".into()),
        };
        let t = home_target();
        assert_eq!(move_actions(&t, &ws), vec![]);
        // The special workspace on DP-2 does not trigger Show on DP-2.
        assert_eq!(show_actions(&t, &ws, None), vec![]);
        // Nor does a monitor with no visible entry (an id-less workspace).
        let mut no_entry = ws.clone();
        no_entry.visible.remove("DP-2");
        assert_eq!(show_actions(&t, &no_entry, None), vec![]);
    }

    // ---- fix round 1 ----------------------------------------------------

    #[test]
    fn output_scale_comes_from_the_config() {
        let text = SPEC_EXAMPLE.replacen("scale      = 1.0", "scale      = 1.25", 1);
        assert_ne!(text, SPEC_EXAMPLE);
        let t = compute_target(&parse(&text).unwrap(), &home_snap(), false);
        assert!(
            matches!(t.heads["DP-2"], HeadTarget::Enabled { scale, .. } if scale == 1.25),
            "{:?}",
            t.heads["DP-2"]
        );
    }

    #[test]
    fn no_match_keeps_the_running_mode_not_the_preferred_one() {
        let mut samsung = head(
            "HDMI-A-1",
            SAMSUNG,
            vec![mode(2560, 1440, 59951), other(1920, 1080, 60000)],
        );
        samsung.current_mode = Some(other(1920, 1080, 60000));
        let s = Snapshot::new(vec![laptop(), samsung]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(mode_of(&t.heads["HDMI-A-1"]), other(1920, 1080, 60000));
        assert_eq!(t.heads["HDMI-A-1"], live_target(&s, "HDMI-A-1"));
    }

    #[test]
    fn head_in_an_unlisted_mode_is_left_as_it_is_without_a_group() {
        let mut samsung = head("HDMI-A-1", SAMSUNG, vec![mode(2560, 1440, 59951)]);
        samsung.current_mode = None;
        samsung.position = (100, 50);
        let mut panel = laptop();
        let on = Snapshot::new(vec![panel.clone(), samsung.clone()]);
        let t = compute_target(&spec_cfg(), &on, false);
        let as_is = HeadTarget::AsIs {
            corner: (100, 1490),
        };
        assert_eq!(t.heads["HDMI-A-1"], as_is);
        assert!(layout_stages(&on, &t.heads).is_empty());
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);

        // A panel that is turned on goes below it.
        let shut = Snapshot::new(vec![off(panel.clone()), samsung.clone()]);
        let t = compute_target(&spec_cfg(), &shut, false);
        assert_eq!(position_of(&t, "eDP-1"), (100, 1490));
        assert_eq!(
            layout_stages(&shut, &t.heads),
            std::slice::from_ref(&t.heads)
        );

        // Off is still off, and a panel in such a mode follows the lid.
        let mut dark = samsung.clone();
        dark.enabled = false;
        panel.current_mode = None;
        let s = Snapshot::new(vec![panel.clone(), dark]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert!(t.heads["eDP-1"].is_on());
        assert_eq!(t.heads["HDMI-A-1"], HeadTarget::Disabled);
        let s = Snapshot::new(vec![panel, samsung.clone()]);
        let t = compute_target(&spec_cfg(), &s, true);
        assert_eq!(t.heads["eDP-1"], HeadTarget::Disabled);

        // It lists no mode at all.
        samsung.modes.clear();
        let s = Snapshot::new(vec![laptop(), samsung]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(t.heads["HDMI-A-1"], HeadTarget::AsIs { corner: (100, 50) });
    }

    #[test]
    fn head_in_an_unlisted_mode_gets_its_mode_from_a_group() {
        let mut lg = home_lg();
        lg.current_mode = None;
        let s = Snapshot::new(vec![laptop(), home_dell(), lg]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(t.group_name.as_deref(), Some("home"));
        assert!(matches!(t.heads["DP-3"], HeadTarget::Enabled { .. }));
        assert_eq!(layout_stages(&s, &t.heads).len(), 1);

        // Also when it stays on only because nothing else can be lit.
        let c = parse(
            "[monitors]\na = \"Acme 1\"\nb = \"Acme 2\"\n[[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"b\"\nenabled = false\n",
        )
        .unwrap();
        let mut kept = head("DP-2", "Acme 2", vec![mode(1920, 1080, 60000)]);
        kept.current_mode = None;
        let s = Snapshot::new(vec![off(head("DP-1", "Acme 1", vec![])), kept]);
        let t = compute_target(&c, &s, false);
        assert_eq!(t.group_name.as_deref(), Some("g"));
        assert_eq!(mode_of(&t.heads["DP-2"]), mode(1920, 1080, 60000));
    }

    /// `[monitors]` with a panel alias on a non-eDP connector.
    fn internal_alias_cfg() -> Config {
        let text = SPEC_EXAMPLE.replacen(
            "office-dell = ",
            "panel       = { desc = \"Acme Panel 1\", internal = true }\noffice-dell = ",
            1,
        );
        assert_ne!(text, SPEC_EXAMPLE);
        parse(&text).unwrap()
    }

    #[test]
    fn internal_alias_panel_follows_panel_policy_on_no_match() {
        // Lid open, no match: the panel (DP-5, internal by alias) is turned
        // on although it is off; an external would keep its live state.
        let c = internal_alias_cfg();
        let s = Snapshot::new(vec![
            off(head("DP-5", "Acme Panel 1", vec![mode(1920, 1200, 60000)])),
            head("HDMI-A-1", SAMSUNG, vec![mode(2560, 1440, 59951)]),
        ]);
        let t = compute_target(&c, &s, false);
        assert!(t.matched.is_none());
        assert_eq!(mode_of(&t.heads["DP-5"]), mode(1920, 1200, 60000));
    }

    #[test]
    fn never_zero_turns_on_an_internal_alias_panel() {
        // Lid closed, DP-1 (unknown external) disabled: the panel on DP-5 is
        // dropped by the lid policy, then kept on by never-zero. DP-1 comes
        // first in connector order, so it must not be the one picked.
        let c = internal_alias_cfg();
        let s = Snapshot::new(vec![
            off(head("DP-5", "Acme Panel 1", vec![mode(1920, 1200, 60000)])),
            off(head(
                "DP-1",
                "Acme Unknown 1",
                vec![mode(1920, 1080, 60000)],
            )),
        ]);
        let t = compute_target(&c, &s, true);
        assert_eq!(t.heads["DP-1"], HeadTarget::Disabled);
        assert_eq!(mode_of(&t.heads["DP-5"]), mode(1920, 1200, 60000));
        assert!(has_warning_with(&t, "keeping DP-5 on"), "{:?}", t.warnings);
    }

    #[test]
    fn never_zero_without_a_panel_turns_on_the_first_head() {
        let s = Snapshot::new(vec![
            off(head(
                "DP-2",
                "Acme Unknown 2",
                vec![mode(1920, 1080, 60000)],
            )),
            off(head(
                "DP-1",
                "Acme Unknown 1",
                vec![mode(2560, 1440, 59951)],
            )),
        ]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(mode_of(&t.heads["DP-1"]), mode(2560, 1440, 59951));
        assert_eq!(t.heads["DP-2"], HeadTarget::Disabled);
        assert!(has_warning_with(&t, "keeping DP-1 on"), "{:?}", t.warnings);
    }

    #[test]
    fn fallback_mode_order_is_preferred_current_first() {
        // Preferred beats current and list order (preferred is listed second).
        let mut dell = home_dell();
        dell.modes = vec![other(1920, 1080, 60000), mode(2560, 1440, 59951)];
        dell.current_mode = Some(other(1920, 1080, 60000));
        // No preferred: current beats list order (current is listed second).
        let mut lg = home_lg();
        lg.modes = vec![other(1280, 720, 60000), other(1920, 1080, 60000)];
        lg.current_mode = Some(other(1920, 1080, 60000));
        let t = compute_target(&spec_cfg(), &Snapshot::new(vec![laptop(), dell, lg]), false);
        assert_eq!(mode_of(&t.heads["DP-2"]), mode(2560, 1440, 59951));
        assert_eq!(mode_of(&t.heads["DP-3"]), other(1920, 1080, 60000));
        // Neither preferred nor current: the first offered mode.
        let mut panel = off(laptop());
        panel.modes = vec![other(1280, 800, 60000), other(1920, 1200, 60001)];
        let t = compute_target(&spec_cfg(), &Snapshot::new(vec![panel]), false);
        assert_eq!(mode_of(&t.heads["eDP-1"]), other(1280, 800, 60000));
    }

    #[test]
    fn ambiguity_warning_names_only_the_loose_aliases() {
        let c = parse(
            r#"[monitors]
laptop      = "Lenovo Group Limited 0x40A9"
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "twin-desk"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "office-dell"
  position = [0, 0]
  [[group.output]]
  monitor  = "office-dell"
  position = [1920, 0]
"#,
        )
        .unwrap();
        let s = Snapshot::new(vec![
            laptop(),
            head(
                "DP-1",
                "Dell Inc. DELL P2425HE A",
                vec![mode(1920, 1080, 60000)],
            ),
            head(
                "DP-2",
                "Dell Inc. DELL P2425HE B",
                vec![mode(1920, 1080, 60000)],
            ),
        ]);
        let t = compute_target(&c, &s, false);
        assert!(t.matched.as_ref().unwrap().ambiguous);
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
        let w = &t.warnings[0];
        assert!(w.contains("office-dell"), "{w}");
        assert!(!w.contains("laptop"), "{w}");
    }

    #[test]
    fn no_stage_when_the_target_enables_nothing() {
        // The only head is off and offers no mode: the target cannot light
        // it, and a configuration with nothing enabled is never sent.
        let s = Snapshot::new(vec![off(head("DP-1", "Acme Unknown 1", vec![]))]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert_eq!(t.heads["DP-1"], HeadTarget::Disabled);
        assert!(layout_stages(&s, &t.heads).is_empty());
        let all_off = btree([
            ("eDP-1", HeadTarget::Disabled),
            ("DP-2", HeadTarget::Disabled),
        ]);
        assert!(layout_stages(&snap_panel_only_enabled_with_external(), &all_off).is_empty());
    }

    // ---- fix round 2 ----------------------------------------------------

    #[test]
    fn never_zero_leaves_a_panel_in_an_unlisted_mode_as_it_is() {
        // Lid closed, eDP-1 on but running a mode missing from its list,
        // unknown external off: never-zero keeps eDP-1 on.
        let mut panel = laptop();
        panel.current_mode = None;
        let s = Snapshot::new(vec![
            panel,
            off(head(
                "DP-2",
                "Acme Unknown 1",
                vec![mode(1920, 1080, 60000)],
            )),
        ]);
        let t = compute_target(&spec_cfg(), &s, true);
        assert!(matches!(t.heads["eDP-1"], HeadTarget::AsIs { .. }));
        assert!(layout_stages(&s, &t.heads).is_empty());
        assert!(has_warning_with(&t, "keeping eDP-1 on"), "{:?}", t.warnings);
    }

    #[test]
    fn enabled_panel_keeps_its_running_mode_on_no_match() {
        let mut panel = laptop();
        panel.current_mode = Some(other(1920, 1200, 48000));
        let s = Snapshot::new(vec![
            panel,
            head("HDMI-A-1", SAMSUNG, vec![mode(2560, 1440, 59951)]),
        ]);
        let t = compute_target(&spec_cfg(), &s, false);
        assert!(t.matched.is_none());
        assert_eq!(mode_of(&t.heads["eDP-1"]), other(1920, 1200, 48000));
        assert_eq!(t.heads["eDP-1"], live_target(&s, "eDP-1"));
    }

    // ---- re-enabled panel placement -------------------------------------

    /// An enabled external with an unknown key.
    fn external(connector: &str, w: i32, h: i32, position: (i32, i32)) -> HeadInfo {
        let mut e = head(
            connector,
            &format!("Acme {connector}"),
            vec![mode(w, h, 60000)],
        );
        e.position = position;
        e
    }

    fn position_of(t: &Target, connector: &str) -> (i32, i32) {
        match &t.heads[connector] {
            HeadTarget::Enabled { position, .. } => *position,
            other => panic!("{connector} has no position: {other:?}"),
        }
    }

    /// The snapshot after `t` is applied: enabled heads take their target,
    /// disabled ones report (0, 0), as Hyprland does.
    fn applied(s: &Snapshot, t: &Target) -> Snapshot {
        let heads = s.heads.iter().cloned().map(|mut h| {
            match &t.heads[&h.connector] {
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
                HeadTarget::AsIs { .. } => assert!(h.enabled),
                HeadTarget::Disabled => {
                    h = off(h);
                    h.position = (0, 0);
                }
            }
            h
        });
        Snapshot::new(heads.collect())
    }

    /// No two enabled heads share a point. Edges are exact (not rounded), at
    /// the scale Hyprland uses: the reported one when it gives whole logical
    /// pixels, else the nearest 1/120.
    fn assert_no_overlap(t: &Target) {
        let rects: Vec<(&String, [f64; 4])> = t
            .heads
            .iter()
            .filter_map(|(c, h)| match h {
                HeadTarget::Enabled {
                    mode,
                    position: (x, y),
                    scale,
                    transform,
                } => {
                    let whole = |px: i32| (f64::from(px) / scale).fract() == 0.0;
                    let scale = if whole(mode.width) && whole(mode.height) {
                        *scale
                    } else {
                        (scale * 120.0).round() / 120.0
                    };
                    let (w, h) = match transform {
                        Transform::R90
                        | Transform::R270
                        | Transform::Flipped90
                        | Transform::Flipped270 => (mode.height, mode.width),
                        _ => (mode.width, mode.height),
                    };
                    let (x, y) = (f64::from(*x), f64::from(*y));
                    let (w, h) = (f64::from(w) / scale, f64::from(h) / scale);
                    Some((c, [x, y, x + w, y + h]))
                }
                HeadTarget::AsIs { .. } | HeadTarget::Disabled => None,
            })
            .collect();
        for (i, (ca, a)) in rects.iter().enumerate() {
            for (cb, b) in &rects[i + 1..] {
                let (dx, dy) = (
                    a[2].min(b[2]) - a[0].max(b[0]),
                    a[3].min(b[3]) - a[1].max(b[1]),
                );
                assert!(dx <= 1e-6 || dy <= 1e-6, "{ca} {a:?} overlaps {cb} {b:?}");
            }
        }
    }

    /// Plans `s` with no matching group and checks what holds for every
    /// placement: no overlap, and a second run changes nothing.
    fn plan_settled(c: &Config, s: &Snapshot, lid_closed: bool) -> Target {
        let t = compute_target(c, s, lid_closed);
        assert!(t.matched.is_none());
        assert_no_overlap(&t);
        let after = applied(s, &t);
        let again = compute_target(c, &after, lid_closed);
        assert_eq!(again.heads, t.heads);
        assert!(layout_stages(&after, &again.heads).is_empty());
        t
    }

    /// The panel's position after the lid opens on `externals`.
    fn panel_beside(externals: Vec<HeadInfo>) -> (i32, i32) {
        let mut heads = externals;
        heads.push(off(laptop()));
        let s = Snapshot::new(heads);
        let t = plan_settled(&spec_cfg(), &s, false);
        for h in s.heads.iter().filter(|h| h.enabled) {
            assert_eq!(t.heads[&h.connector], live_target(&s, &h.connector));
        }
        position_of(&t, "eDP-1")
    }

    #[test]
    fn reenabled_panel_goes_below_the_external() {
        let e = external("DP-1", 2560, 1440, (0, 0));
        assert_eq!(panel_beside(vec![e]), (0, 1440));
    }

    #[test]
    fn reenabled_panel_goes_below_a_rotated_external() {
        for (transform, bottom) in [
            (Transform::Normal, 1080),
            (Transform::R90, 1920),
            (Transform::R180, 1080),
            (Transform::R270, 1920),
            (Transform::Flipped, 1080),
            (Transform::Flipped90, 1920),
            (Transform::Flipped180, 1080),
            (Transform::Flipped270, 1920),
        ] {
            let mut e = external("DP-1", 1920, 1080, (0, 0));
            e.transform = transform;
            assert_eq!(panel_beside(vec![e]), (0, bottom), "{transform:?}");
        }
    }

    #[test]
    fn reenabled_panel_goes_below_a_scaled_external() {
        for (scale, bottom) in [
            (1.5, 960),
            // 1.6 as wl_fixed reports it: Hyprland's height is 900, and
            // 1440 / 1.6015625 would round up to 900 as well.
            (1.6015625, 900),
            // 4/3 as reported: 1080 exactly, not 1082 (1440 / 1.33203125).
            (1.33203125, 1080),
            // 5/3 as reported is larger than 5/3: 1440 / 1.66796875 rounds
            // up to 864, which is exact.
            (1.66796875, 864),
            // Not a whole number of pixels: 1440 / 1.7 = 847.06.
            (1.69921875, 848),
        ] {
            let mut e = external("DP-1", 2560, 1440, (0, 0));
            e.scale = scale;
            assert_eq!(panel_beside(vec![e]), (0, bottom), "scale {scale}");
        }
        // Tall enough for the wl_fixed error to pass a whole pixel: 2560 high
        // at 1.6 is 1600, where 2560 / 1.6015625 gives 1599.
        let mut e = external("DP-1", 2560, 1440, (0, 0));
        e.scale = 1.6015625;
        e.transform = Transform::R90;
        assert_eq!(panel_beside(vec![e]), (0, 1600));
    }

    #[test]
    fn whole_pixel_scale_between_120ths_is_kept() {
        // Hyprland keeps a scale that gives whole logical pixels, even when
        // it is halfway between two 1/120 steps, as these are.
        for (w, h, scale, bottom) in [
            (1920, 1080, 0.9375, 1152),
            (1680, 1050, 1.3125, 800),
            (3200, 2000, 1.5625, 1280),
        ] {
            let mut e = external("DP-1", w, h, (0, 0));
            e.scale = scale;
            assert_eq!(panel_beside(vec![e]), (0, bottom), "scale {scale}");
        }
    }

    #[test]
    fn reenabled_panel_aligns_with_the_leftmost_external() {
        let e = external("DP-1", 1920, 1080, (-1920, -200));
        assert_eq!(panel_beside(vec![e]), (-1920, 880));
        // The leftmost and the lowest need not be the same head.
        let left = external("DP-1", 1920, 1080, (-1920, 0));
        let right = external("DP-2", 2560, 1440, (0, 0));
        assert_eq!(panel_beside(vec![left, right]), (-1920, 1440));
    }

    #[test]
    fn reenabled_panel_clears_the_lowest_of_two_externals() {
        let tall = external("DP-1", 2560, 1440, (0, 0));
        let short = external("DP-2", 1920, 1080, (2560, 0));
        assert_eq!(panel_beside(vec![tall.clone(), short]), (0, 1440));
        // The shorter one reaches lower.
        let low = external("DP-2", 1920, 1080, (2560, 500));
        assert_eq!(panel_beside(vec![tall, low]), (0, 1580));
    }

    #[test]
    fn reenabled_lone_panel_goes_to_the_origin() {
        let mut panel = off(laptop());
        panel.position = (5, 6);
        let s = Snapshot::new(vec![panel]);
        let t = plan_settled(&spec_cfg(), &s, false);
        assert_eq!(position_of(&t, "eDP-1"), (0, 0));
        // An external that stays off does not count.
        assert_eq!(
            panel_beside(vec![off(external("DP-1", 2560, 1440, (0, 0)))]),
            (0, 0)
        );
    }

    #[test]
    fn enabled_panel_keeps_its_live_position() {
        let mut panel = laptop();
        panel.position = (320, 1440);
        let s = Snapshot::new(vec![panel, external("DP-1", 2560, 1440, (0, 0))]);
        let t = plan_settled(&spec_cfg(), &s, false);
        assert_eq!(position_of(&t, "eDP-1"), (320, 1440));
    }

    #[test]
    fn never_zero_keeps_an_enabled_panel_in_place() {
        // Lid closed and the only external off: the panel stays on, and
        // because it is on already it does not move.
        let mut panel = laptop();
        panel.position = (320, 1440);
        let s = Snapshot::new(vec![panel, off(external("DP-1", 2560, 1440, (0, 0)))]);
        let t = plan_settled(&spec_cfg(), &s, true);
        assert!(has_warning_with(&t, "keeping eDP-1 on"), "{:?}", t.warnings);
        assert_eq!(position_of(&t, "eDP-1"), (320, 1440));
    }

    #[test]
    fn two_reenabled_panels_stack() {
        let c = internal_alias_cfg();
        let second = || off(head("DP-5", "Acme Panel 1", vec![mode(1920, 1100, 60000)]));
        // Lid open: both below the external, in connector order.
        let s = Snapshot::new(vec![
            off(laptop()),
            second(),
            external("HDMI-A-1", 2560, 1440, (-100, 0)),
        ]);
        let t = plan_settled(&c, &s, false);
        assert_eq!(position_of(&t, "DP-5"), (-100, 1440));
        assert_eq!(position_of(&t, "eDP-1"), (-100, 2540));
        // Never-zero, with the external off: from the origin.
        let s = Snapshot::new(vec![
            off(laptop()),
            second(),
            off(external("HDMI-A-1", 2560, 1440, (0, 0))),
        ]);
        let t = compute_target(&c, &s, true);
        assert_no_overlap(&t);
        assert_eq!(position_of(&t, "DP-5"), (0, 0));
        assert_eq!(position_of(&t, "eDP-1"), (0, 1100));
        assert_eq!(compute_target(&c, &applied(&s, &t), true).heads, t.heads);
        // One panel on already: it stays, the other goes below it.
        let mut on = laptop();
        on.position = (40, 30);
        let s = Snapshot::new(vec![on, second()]);
        let t = plan_settled(&c, &s, false);
        assert_eq!(position_of(&t, "eDP-1"), (40, 30));
        assert_eq!(position_of(&t, "DP-5"), (40, 1230));
    }

    #[test]
    fn never_zero_external_ignores_its_reported_position() {
        let mut e = off(external("DP-1", 1920, 1080, (0, 0)));
        e.position = (700, 80);
        let s = Snapshot::new(vec![e]);
        let t = plan_settled(&spec_cfg(), &s, false);
        assert_eq!(position_of(&t, "DP-1"), (0, 0));
    }
}
