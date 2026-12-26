//! `save`: turns the live state into a config group, and checks that the
//! group would win and give that state back. Pure: reads nothing itself.

use std::collections::BTreeSet;
use std::fmt::Write;

use crate::config::{self, Config, Group, Pattern};
use crate::matcher::{effective_set, select};
use crate::model::{HeadInfo, Mode, Snapshot, Transform, TransformValue};
use crate::plan::{compute_target, fallback_mode, head_matches, HeadTarget, WsState};
use crate::scale::{saved_text, scale_text};

/// A group for the connected monitors, checked against the config it is for.
#[derive(Debug, Clone, PartialEq)]
pub struct Captured {
    /// `(alias, key)` of each monitor the config has no exact alias for.
    pub new_aliases: Vec<(String, String)>,
    pub group: Group,
    /// The `[[group]]` block, without the aliases.
    pub toml: String,
    /// What the group may not give back as it is now.
    pub warnings: Vec<String>,
}

impl Captured {
    /// What to add to an existing config file, with a comment on where each
    /// part goes.
    pub fn additions(&self) -> String {
        let mut s = String::new();
        if !self.new_aliases.is_empty() {
            s.push_str(
                "# Add these lines inside [monitors] (add that section if it is missing):\n",
            );
            s.push_str(&alias_lines(&self.new_aliases));
            s.push('\n');
        }
        s.push_str("# Append this group:\n");
        s.push_str(&self.toml);
        s
    }

    /// A whole config file, for when there is none yet.
    pub fn new_file(&self) -> String {
        format!(
            "[monitors]\n{}\n{}",
            alias_lines(&self.new_aliases),
            self.toml
        )
    }
}

/// One `name = "key"` line per alias. A name is quoted if TOML needs it.
fn alias_lines(aliases: &[(String, String)]) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut s = String::new();
    for (name, key) in aliases {
        if !name.is_empty() && name.chars().all(bare) {
            s.push_str(name);
        } else {
            s.push_str(&toml_str(name));
        }
        let _ = writeln!(s, " = {}", toml_str(key));
    }
    s
}

/// Captures the effective set as a new group called `name`: every monitor in
/// it, disabled ones too, with its live settings and the workspaces it has.
/// Aliases are exact, so that the group outranks every group that matches
/// these monitors by regex.
///
/// The text is parsed again and tried against `cfg` plus the group. An error
/// says why the group cannot be used: its name or its monitors are taken,
/// another group would win, or it would not give the live state back.
pub fn capture(
    cfg: &Config,
    snap: &Snapshot,
    lid_closed: bool,
    ws: &WsState,
    name: &str,
) -> Result<Captured, String> {
    if name.is_empty() {
        return Err("the group needs a name".into());
    }
    if cfg.groups.iter().any(|g| g.name == name) {
        return Err(format!("the config already has a group {name:?}"));
    }
    let heads = effective_set(snap, cfg, lid_closed);
    if !heads.iter().any(|h| h.enabled) {
        return Err("no connected monitor is enabled".into());
    }
    for (i, h) in heads.iter().enumerate() {
        if let Some(twin) = heads[..i].iter().find(|t| t.key == h.key) {
            return Err(format!(
                "{} and {} are identical monitors ({}), and exact aliases cannot tell them apart",
                twin.connector, h.connector, h.key
            ));
        }
    }

    let mut warnings = Vec::new();
    for h in heads.iter().filter(|h| h.enabled) {
        if h.modes.is_empty() {
            return Err(format!(
                "{} is on but offers no mode, so a group could not turn it on",
                h.connector
            ));
        }
        if live_mode(h).is_none() {
            warnings.push(format!(
                "{} is in a mode that it does not list, which a config cannot name. The group \
                 has its preferred mode instead: if that has another size, the positions are \
                 wrong when the group is applied",
                h.connector
            ));
        }
    }

    let mut new_aliases = Vec::new();
    // (alias, key), in the order of `heads`.
    let mut aliases = Vec::new();
    for h in &heads {
        let alias = exact_alias(cfg, &h.key).unwrap_or_else(|| {
            let alias = free_alias(cfg, &new_aliases);
            new_aliases.push((alias.clone(), h.key.clone()));
            alias
        });
        aliases.push((alias, h.key.clone()));
    }
    if let Some(g) = (cfg.groups.iter()).find(|g| {
        sorted(g.outputs.iter().map(|o| &o.monitor)) == sorted(aliases.iter().map(|a| &a.0))
    }) {
        return Err(format!(
            "group {:?} is already for exactly these monitors",
            g.name
        ));
    }

    let mut toml = format!("[[group]]\nname = {}\n", toml_str(name));
    for (h, (alias, _)) in heads.iter().zip(&aliases) {
        push_output(&mut toml, h, alias, &workspaces_on(ws, &h.connector));
    }

    // From here on, use what a reader of the text gets.
    let text = format!("[monitors]\n{}\n{toml}", alias_lines(&aliases));
    let mut read = config::parse(&text).map_err(|errors| {
        let errors: Vec<String> = errors.iter().map(|e| e.message.clone()).collect();
        format!(
            "the config cannot describe this layout: {}",
            errors.join("; ")
        )
    })?;
    let group = read.groups.remove(0);
    let mut merged = cfg.clone();
    for (alias, _) in &new_aliases {
        if let Some(a) = read.monitors.remove(alias) {
            merged.monitors.insert(alias.clone(), a);
        }
    }
    merged.groups.push(group.clone());
    check(&merged, snap, &heads, lid_closed)?;

    Ok(Captured {
        new_aliases,
        group,
        toml,
        warnings,
    })
}

/// The last group of `merged` wins for `heads`, each head gets the output it
/// was captured in, and the layout is the live one.
fn check(
    merged: &Config,
    snap: &Snapshot,
    heads: &[&HeadInfo],
    lid_closed: bool,
) -> Result<(), String> {
    let captured = merged.groups.len() - 1;
    let name = &merged.groups[captured].name;
    let won = select(merged, &effective_set(snap, merged, lid_closed))
        .ok_or_else(|| format!("group {name:?} would not match these monitors"))?;
    if won.group != captured {
        return Err(format!(
            "group {:?} would win over {name:?} for these monitors",
            merged.groups[won.group].name
        ));
    }
    let same = won.assignment.len() == heads.len()
        && (won.assignment.iter().zip(heads).enumerate())
            .all(|(i, ((output, connector), h))| *output == i && *connector == h.connector);
    if !same {
        return Err(format!("group {name:?} would swap these monitors"));
    }

    let target = compute_target(merged, snap, lid_closed);
    for h in heads {
        let keeps = match target.heads.get(&h.connector) {
            // Another mode than the live one, which a warning says.
            Some(HeadTarget::Enabled { .. }) if live_mode(h).is_none() => h.enabled,
            Some(t) => head_matches(h, t),
            None => false,
        };
        if !keeps {
            return Err(format!(
                "the config cannot describe the current state of {}{}",
                h.connector,
                live_mode(h).map_or(String::new(), |m| format!(" (mode {})", m.text()))
            ));
        }
    }
    Ok(())
}

fn sorted<'a>(names: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let mut names: Vec<&String> = names.collect();
    names.sort();
    names
}

/// The first alias, by name, that is exactly `key`.
fn exact_alias(cfg: &Config, key: &str) -> Option<String> {
    cfg.monitors
        .iter()
        .find(|(_, a)| matches!(&a.pattern, Pattern::Exact(s) if s == key))
        .map(|(name, _)| name.clone())
}

/// `monitor-N` with the lowest N that neither the config nor `new` uses.
fn free_alias(cfg: &Config, new: &[(String, String)]) -> String {
    (1u32..)
        .map(|n| format!("monitor-{n}"))
        .find(|a| !cfg.monitors.contains_key(a) && !new.iter().any(|(b, _)| a == b))
        .unwrap_or_default()
}

/// The numbered workspaces on `connector`: the visible one, then the others
/// in order. Numbers the config does not take are left out.
fn workspaces_on(ws: &WsState, connector: &str) -> Vec<i64> {
    let here: BTreeSet<i64> = ws
        .workspaces
        .iter()
        .filter(|(id, c)| c == connector && (1..=i64::from(i32::MAX)).contains(id))
        .map(|&(id, _)| id)
        .collect();
    let visible = ws.visible.get(connector).filter(|id| here.contains(id));
    visible
        .into_iter()
        .chain(here.iter().filter(|id| Some(*id) != visible))
        .copied()
        .collect()
}

/// Appends the `[[group.output]]` block of `h`.
fn push_output(s: &mut String, h: &HeadInfo, alias: &str, workspaces: &[i64]) {
    // Writing to a `String` cannot fail.
    let _ = writeln!(s, "  [[group.output]]\n  monitor = {}", toml_str(alias));
    if !h.enabled {
        s.push_str("  enabled = false\n");
        return;
    }
    let live = live_mode(h);
    let mode = match live {
        Some(m)
            if h.modes
                .iter()
                .find(|m| m.preferred)
                .is_some_and(|p| same_mode(p, &m)) =>
        {
            "preferred".to_string()
        }
        Some(m) => m.text(),
        None => {
            let _ = writeln!(
                s,
                "  # {}: its current mode is not one it lists, so this is only its preferred one",
                h.connector.escape_debug()
            );
            "preferred".to_string()
        }
    };
    // For the mode that the group will set.
    let scale = match live.or_else(|| fallback_mode(h)) {
        Some(m) => saved_text(h.scale, &m),
        None => scale_text(h.scale),
    };
    let (x, y) = h.position;
    let transform = match transform_value(h.transform) {
        TransformValue::Int(n) => n.to_string(),
        TransformValue::Str(t) => toml_str(t),
    };
    let _ = writeln!(
        s,
        "  mode = {}\n  position = [{x}, {y}]\n  scale = {scale}\n  transform = {transform}",
        toml_str(&mode),
    );
    if !workspaces.is_empty() {
        let _ = writeln!(s, "  workspaces = {workspaces:?}");
    }
}

/// The current mode, if the head also offers it: a config can only choose
/// among the offered ones.
fn live_mode(h: &HeadInfo) -> Option<Mode> {
    h.current_mode
        .filter(|c| h.modes.iter().any(|m| same_mode(m, c)))
}

/// Not by the `preferred` flag: a head can offer the same mode twice, and
/// reports the copy without the flag after an apply (findings, spike 3).
fn same_mode(a: &Mode, b: &Mode) -> bool {
    (a.width, a.height, a.refresh_mhz) == (b.width, b.height, b.refresh_mhz)
}

/// The config value for `t`, the inverse of [`Transform::from_config`].
pub(crate) fn transform_value(t: Transform) -> TransformValue<'static> {
    match t {
        Transform::Normal => TransformValue::Int(0),
        Transform::R90 => TransformValue::Int(90),
        Transform::R180 => TransformValue::Int(180),
        Transform::R270 => TransformValue::Int(270),
        Transform::Flipped => TransformValue::Str("flipped"),
        Transform::Flipped90 => TransformValue::Str("flipped-90"),
        Transform::Flipped180 => TransformValue::Str("flipped-180"),
        Transform::Flipped270 => TransformValue::Str("flipped-270"),
    }
}

/// `s` as a one-line TOML string. Every control character is escaped, so the
/// text is safe to print on a terminal.
fn toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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

    /// The spec's Config example, without its comments.
    const SPEC: &str = r#"[monitors]
laptop      = "Lenovo Group Limited 0x40A9"
home-dell   = "Dell Inc. DELL S2722DC ABC1234"
home-lg     = "LG Electronics M2280D 0x01010101"
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "home"
  [[group.output]]
  monitor    = "home-dell"
  mode       = "preferred"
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
        parse(SPEC).unwrap()
    }

    fn no_cfg() -> Config {
        parse("").unwrap()
    }

    fn mode(width: i32, height: i32, refresh_mhz: i32) -> Mode {
        Mode {
            width,
            height,
            refresh_mhz,
            preferred: false,
        }
    }

    /// An enabled head at `x`, on the first of its modes, which it prefers.
    fn head(connector: &str, key: &str, x: i32) -> HeadInfo {
        let preferred = Mode {
            preferred: true,
            ..mode(1920, 1080, 60000)
        };
        HeadInfo {
            connector: connector.into(),
            key: key.into(),
            enabled: true,
            current_mode: Some(preferred),
            modes: vec![preferred, mode(1280, 720, 60000)],
            position: (x, 0),
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    /// As a disabled head is reported.
    fn off(mut h: HeadInfo) -> HeadInfo {
        h.enabled = false;
        h.current_mode = None;
        h.position = (0, 0);
        h
    }

    fn laptop() -> HeadInfo {
        head("eDP-1", LAPTOP, 0)
    }

    fn unknown_desk_snap() -> Snapshot {
        Snapshot::new(vec![laptop(), head("HDMI-A-1", SAMSUNG, 1920)])
    }

    fn home_snap() -> Snapshot {
        Snapshot::new(vec![
            laptop(),
            head("DP-2", HOME_DELL, 1920),
            head("DP-3", HOME_LG, 3840),
        ])
    }

    fn ws_with(workspaces: &[(i64, &str)]) -> WsState {
        WsState {
            workspaces: workspaces
                .iter()
                .map(|&(id, c)| (id, c.to_string()))
                .collect(),
            ..WsState::default()
        }
    }

    fn empty_ws() -> WsState {
        WsState::default()
    }

    /// Puts what was captured where the printed comments say, and parses it.
    fn paste(text: &str, c: &Captured) -> Config {
        let aliases = alias_lines(&c.new_aliases);
        let text = text.replacen("[monitors]\n", &format!("[monitors]\n{aliases}"), 1);
        let text = format!("{text}\n{}", c.toml);
        parse(&text).unwrap_or_else(|e| panic!("{e:?}\n{text}"))
    }

    /// Captures `snap` without a config, reads the printed file back and
    /// checks that applying it to `snap` changes nothing.
    fn assert_gives_live_state_back(snap: &Snapshot) -> Captured {
        let c = capture(&no_cfg(), snap, false, &empty_ws(), "g").unwrap();
        let cfg = parse(&c.new_file()).unwrap_or_else(|e| panic!("{e:?}\n{}", c.new_file()));
        let target = compute_target(&cfg, snap, false);
        assert_eq!(target.group_name.as_deref(), Some("g"));
        assert_eq!(target.warnings, Vec::<String>::new());
        for h in &snap.heads {
            let t = &target.heads[&h.connector];
            assert!(head_matches(h, t), "{h:?}\n{t:?}\n{}", c.toml);
        }
        c
    }

    #[test]
    fn capture_new_desk_proposes_alias_and_wins() {
        let ws = ws_with(&[(1, "HDMI-A-1"), (2, "HDMI-A-1")]);
        let c = capture(&spec_cfg(), &unknown_desk_snap(), false, &ws, "desk-4").unwrap();
        assert_eq!(
            c.new_aliases,
            vec![("monitor-1".to_string(), SAMSUNG.to_string())]
        );
        assert!(c.toml.contains("name = \"desk-4\""), "{}", c.toml);
        assert!(c.toml.contains("workspaces = [1, 2]"), "{}", c.toml);
        // The laptop has an alias already.
        let used: Vec<&str> = c.group.outputs.iter().map(|o| o.monitor.as_str()).collect();
        assert_eq!(used, ["monitor-1", "laptop"]);
    }

    #[test]
    fn captured_toml_parses_back() {
        let ws = ws_with(&[(2, "HDMI-A-1"), (7, "eDP-1")]);
        let snap = unknown_desk_snap();
        let c = capture(&spec_cfg(), &snap, false, &ws, "desk-4").unwrap();
        let cfg = paste(SPEC, &c);
        let m = select(&cfg, &effective_set(&snap, &cfg, false)).unwrap();
        assert_eq!(cfg.groups[m.group], c.group);
        assert_eq!(m.group, 2);
        assert_eq!(
            m.assignment,
            [(0, "HDMI-A-1".to_string()), (1, "eDP-1".to_string())]
        );
    }

    #[test]
    fn printed_text_with_a_config() {
        let ws = ws_with(&[(1, "HDMI-A-1")]);
        let c = capture(&spec_cfg(), &unknown_desk_snap(), false, &ws, "desk-4").unwrap();
        let group = r#"[[group]]
name = "desk-4"
  [[group.output]]
  monitor = "monitor-1"
  mode = "preferred"
  position = [1920, 0]
  scale = 1.0
  transform = 0
  workspaces = [1]
  [[group.output]]
  monitor = "laptop"
  mode = "preferred"
  position = [0, 0]
  scale = 1.0
  transform = 0
"#;
        assert_eq!(c.toml, group);
        assert_eq!(
            c.additions(),
            format!(
                "# Add these lines inside [monitors] (add that section if it is missing):\n\
                 monitor-1 = \"Samsung Electric Company C27 X\"\n\n\
                 # Append this group:\n{group}"
            )
        );
        // With an alias for every monitor there is nothing to add to [monitors].
        let known = Snapshot::new(vec![laptop()]);
        let c = capture(&spec_cfg(), &known, false, &empty_ws(), "alone").unwrap();
        assert!(c
            .additions()
            .starts_with("# Append this group:\n[[group]]\n"));
    }

    #[test]
    fn capture_without_a_config_gives_a_whole_file() {
        let ws = ws_with(&[(3, "eDP-1")]);
        let c = capture(&no_cfg(), &unknown_desk_snap(), false, &ws, "first").unwrap();
        let file = c.new_file();
        assert!(file.starts_with("[monitors]\nmonitor-1 = "), "{file}");
        let cfg = parse(&file).unwrap();
        assert_eq!(cfg.groups, [c.group]);
        assert_eq!(cfg.monitors.len(), 2);
    }

    #[test]
    fn capture_includes_disabled_head() {
        let mut snap = home_snap();
        snap.heads[1] = off(snap.heads[1].clone());
        assert_eq!(snap.heads[1].connector, "DP-3");
        // Hyprland keeps no workspace there; one from a race is left out.
        let ws = ws_with(&[(4, "DP-3"), (1, "DP-2")]);
        let cfg = parse("[monitors]\nlg = \"LG Electronics M2280D 0x01010101\"\n").unwrap();
        let c = capture(&cfg, &snap, false, &ws, "no-lg").unwrap();
        let lg = c.group.outputs.iter().find(|o| o.monitor == "lg").unwrap();
        assert!(!lg.enabled);
        assert!(lg.workspaces.is_empty());
        assert!(
            c.toml
                .contains("  monitor = \"lg\"\n  enabled = false\n  [[group.output]]\n"),
            "{}",
            c.toml
        );
    }

    #[test]
    fn capture_with_lid_closed_omits_panel() {
        let mut snap = unknown_desk_snap();
        snap.heads[1] = off(laptop());
        let c = capture(&spec_cfg(), &snap, true, &empty_ws(), "shut").unwrap();
        assert_eq!(c.group.outputs.len(), 1);
        assert_eq!(c.group.outputs[0].monitor, "monitor-1");
        // Alone, the panel is captured although the lid is closed.
        let alone = Snapshot::new(vec![laptop()]);
        let c = capture(&spec_cfg(), &alone, true, &empty_ws(), "alone").unwrap();
        assert_eq!(c.group.outputs[0].monitor, "laptop");
    }

    #[test]
    fn capture_rejects_duplicate_alias_set() {
        let err = capture(&spec_cfg(), &home_snap(), false, &empty_ws(), "home-2").unwrap_err();
        assert!(err.contains("\"home\""), "{err}");
    }

    #[test]
    fn a_group_that_lists_one_monitor_twice_is_no_duplicate() {
        let mut cfg = spec_cfg();
        cfg.groups.truncate(1);
        cfg.groups[0].outputs.truncate(2);
        cfg.groups[0].outputs[1].monitor = "home-dell".into();
        let snap = Snapshot::new(vec![laptop(), head("DP-2", HOME_DELL, 1920)]);
        assert!(capture(&cfg, &snap, false, &empty_ws(), "desk").is_ok());
    }

    #[test]
    fn capture_rejects_a_name_in_use() {
        let snap = unknown_desk_snap();
        let err = capture(&spec_cfg(), &snap, false, &empty_ws(), "hot-desk").unwrap_err();
        assert!(err.contains("\"hot-desk\""), "{err}");
        assert!(capture(&spec_cfg(), &snap, false, &empty_ws(), "").is_err());
    }

    #[test]
    fn capture_names_the_group_that_would_win() {
        // The same monitor under two names: "old" does not have the captured
        // group's aliases, but matches as well and comes first.
        let cfg = parse(
            "[monitors]\na = \"Lenovo Group Limited 0x40A9\"\nb = \"Lenovo Group Limited 0x40A9\"\n\
             [[group]]\nname = \"old\"\n[[group.output]]\nmonitor = \"b\"\nposition = [0, 0]\n",
        )
        .unwrap();
        let snap = Snapshot::new(vec![laptop()]);
        let err = capture(&cfg, &snap, false, &empty_ws(), "new").unwrap_err();
        assert!(err.contains("\"old\""), "{err}");
    }

    #[test]
    fn capture_beats_existing_regex_group() {
        let snap = Snapshot::new(vec![laptop(), head("DP-5", OFFICE_DELL, 1920)]);
        let old = spec_cfg();
        let m = select(&old, &effective_set(&snap, &old, false)).unwrap();
        assert_eq!(old.groups[m.group].name, "hot-desk");

        let c = capture(&old, &snap, false, &empty_ws(), "desk-7").unwrap();
        assert_eq!(
            c.new_aliases,
            vec![("monitor-1".to_string(), OFFICE_DELL.to_string())]
        );
        let new = paste(SPEC, &c);
        let m = select(&new, &effective_set(&snap, &new, false)).unwrap();
        assert_eq!(new.groups[m.group].name, "desk-7");
    }

    #[test]
    fn capture_rejects_identical_twins() {
        let snap = Snapshot::new(vec![
            laptop(),
            head("DP-5", OFFICE_DELL, 1920),
            head("DP-6", OFFICE_DELL, 3840),
        ]);
        let err = capture(&spec_cfg(), &snap, false, &empty_ws(), "twins").unwrap_err();
        assert!(err.contains("identical"), "{err}");
        assert!(err.contains("DP-5") && err.contains("DP-6"), "{err}");
    }

    #[test]
    fn capture_needs_a_monitor_that_is_on() {
        for snap in [Snapshot::default(), Snapshot::new(vec![off(laptop())])] {
            assert!(capture(&spec_cfg(), &snap, false, &empty_ws(), "x").is_err());
        }
    }

    #[test]
    fn new_aliases_take_the_first_free_numbers() {
        let cfg = parse("[monitors]\nmonitor-1 = \"A\"\nmonitor-3 = { regex = 'B' }\n").unwrap();
        let c = capture(&cfg, &unknown_desk_snap(), false, &empty_ws(), "x").unwrap();
        let names: Vec<&str> = c.new_aliases.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["monitor-2", "monitor-4"]);
    }

    #[test]
    fn workspaces_start_with_the_visible_one() {
        let mut ws = ws_with(&[
            (9, "eDP-1"),
            (2, "eDP-1"),
            (5, "eDP-1"),
            (-98, "eDP-1"),
            (i64::from(i32::MAX) + 1, "eDP-1"),
            (3, "HDMI-A-1"),
            (1, "HDMI-A-1"),
        ]);
        ws.visible.insert("eDP-1".into(), 5);
        // A special workspace, and one that is listed elsewhere.
        ws.visible.insert("HDMI-A-1".into(), -98);
        let lists = |ws: &WsState| {
            let c = capture(&no_cfg(), &unknown_desk_snap(), false, ws, "x").unwrap();
            c.group
                .outputs
                .into_iter()
                .map(|o| o.workspaces)
                .collect::<Vec<_>>()
        };
        assert_eq!(lists(&ws), [vec![1, 3], vec![5, 2, 9]]);
        ws.visible.insert("HDMI-A-1".into(), 5);
        assert_eq!(lists(&ws), [vec![1, 3], vec![5, 2, 9]]);
    }

    #[test]
    fn every_transform_reads_back() {
        for t in [
            Transform::Normal,
            Transform::R90,
            Transform::R180,
            Transform::R270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            assert_eq!(Transform::from_config(transform_value(t)), Some(t));
            let mut h = laptop();
            h.transform = t;
            let c = assert_gives_live_state_back(&Snapshot::new(vec![h]));
            assert_eq!(c.group.outputs[0].transform, t);
        }
    }

    #[test]
    fn scales_print_as_the_user_would_write_them() {
        for (live, printed) in [
            (1.0, "1.0"),
            (1.6015625, "1.6"),
            (1.25, "1.25"),
            (1.5, "1.5"),
            (2.0, "2.0"),
            // 4/3 and 16/15 as wl_fixed.
            (1.33203125, "1.3333"),
            (1.06640625, "1.0667"),
            // On no 1/120 step.
            (1.50390625, "1.50390625"),
        ] {
            assert_eq!(scale_text(live), printed);
            // All of them divide this mode.
            let mut h = running(vec![mode(1920, 1200, 60000)], 0);
            h.scale = live;
            assert_gives_live_state_back(&Snapshot::new(vec![h]));
        }
    }

    #[test]
    fn an_unknown_mode_gets_a_scale_that_fits_the_preferred_one() {
        // 1366x768 does not divide by 1.25.
        let mut h = laptop();
        h.modes.truncate(1);
        h.modes[0].width = 1366;
        h.modes[0].height = 768;
        h.current_mode = None;
        h.scale = 1.25;
        let snap = Snapshot::new(vec![h]);
        let c = capture(&no_cfg(), &snap, false, &empty_ws(), "g").unwrap();
        let target = compute_target(&parse(&c.new_file()).unwrap(), &snap, false);
        assert_eq!(target.warnings, Vec::<String>::new(), "{}", c.toml);
    }

    #[test]
    fn positions_can_be_negative() {
        let mut h = laptop();
        h.position = (-1080, -7);
        assert_gives_live_state_back(&Snapshot::new(vec![h]));
    }

    /// A laptop that offers `modes` and runs `modes[current]`.
    fn running(modes: Vec<Mode>, current: usize) -> HeadInfo {
        HeadInfo {
            current_mode: Some(modes[current]),
            modes,
            ..laptop()
        }
    }

    #[test]
    fn modes_resolve_to_the_live_one() {
        let preferred = Mode {
            preferred: true,
            ..mode(1920, 1200, 60001)
        };
        let modes = vec![
            preferred,
            mode(1920, 1200, 59954),
            mode(1920, 1200, 59951),
            mode(1920, 1200, 48000),
            mode(1280, 720, 143_900),
        ];
        let printed = [
            "preferred",
            "1920x1200@59.954",
            "1920x1200@59.951",
            "1920x1200@48.00",
            "1280x720@143.90",
        ];
        for (i, text) in printed.iter().enumerate() {
            let c = assert_gives_live_state_back(&Snapshot::new(vec![running(modes.clone(), i)]));
            assert!(c.toml.contains(&format!("mode = \"{text}\"")), "{}", c.toml);
        }
    }

    #[test]
    fn a_copy_of_the_preferred_mode_counts_as_preferred() {
        // DP-4 after an apply: the same mode, without the flag.
        let preferred = Mode {
            preferred: true,
            ..mode(1920, 1080, 60000)
        };
        let h = running(vec![preferred, mode(1920, 1080, 60000)], 1);
        let c = assert_gives_live_state_back(&Snapshot::new(vec![h]));
        assert!(c.toml.contains("mode = \"preferred\""), "{}", c.toml);
    }

    #[test]
    fn without_a_preferred_mode_the_live_one_is_named() {
        let h = running(vec![mode(1920, 1080, 60000), mode(1280, 720, 60000)], 1);
        let c = assert_gives_live_state_back(&Snapshot::new(vec![h]));
        assert!(c.toml.contains("mode = \"1280x720@60.00\""), "{}", c.toml);
    }

    #[test]
    fn an_unknown_mode_is_captured_as_preferred_with_a_comment() {
        // Hyprland reports no mode for one that is not in the list.
        for current in [None, Some(mode(1234, 777, 12345))] {
            let mut h = laptop();
            h.current_mode = current;
            let snap = Snapshot::new(vec![h]);
            let c = capture(&no_cfg(), &snap, false, &empty_ws(), "x").unwrap();
            assert!(c.toml.contains("  # eDP-1: "), "{}", c.toml);
            assert_eq!(c.warnings.len(), 1);
            assert!(c.warnings[0].contains("eDP-1"), "{:?}", c.warnings);
            assert!(c.warnings[0].contains("positions"), "{:?}", c.warnings);
            assert!(c.toml.contains("mode = \"preferred\""), "{}", c.toml);
            assert!(parse(&c.new_file()).is_ok());
        }
    }

    #[test]
    fn a_monitor_that_is_on_and_offers_no_mode_is_refused() {
        let mut h = head("DP-1", SAMSUNG, 1920);
        h.modes.clear();
        for current in [None, h.current_mode] {
            h.current_mode = current;
            let snap = Snapshot::new(vec![laptop(), h.clone()]);
            let err = capture(&no_cfg(), &snap, false, &empty_ws(), "x").unwrap_err();
            assert!(
                err.contains("DP-1") && err.contains("offers no mode"),
                "{err}"
            );
        }
        // Off, it needs none.
        let snap = Snapshot::new(vec![laptop(), off(h)]);
        let c = capture(&no_cfg(), &snap, false, &empty_ws(), "x").unwrap();
        assert_eq!(c.warnings, Vec::<String>::new());
    }

    #[test]
    fn a_mode_the_config_cannot_name_is_refused() {
        // No refresh rate reported, and another mode of that size has one.
        let h = running(vec![mode(1920, 1080, 60000), mode(1920, 1080, 0)], 1);
        let snap = Snapshot::new(vec![h]);
        let err = capture(&no_cfg(), &snap, false, &empty_ws(), "x").unwrap_err();
        assert!(err.contains("eDP-1"), "{err}");
        // Alone at its size it can be named.
        let h = running(vec![mode(1280, 720, 60000), mode(1920, 1080, 0)], 1);
        assert_gives_live_state_back(&Snapshot::new(vec![h]));
    }

    #[test]
    fn odd_strings_read_back() {
        for odd in [
            "quote \" and 'single' and \\ backslash \\u0041",
            "line\nbreak\r\ttab \u{8}\u{c}",
            "control \u{0}\u{1}\u{1f}\u{7f}\u{85}\u{2028}",
            "ünïcode 日本 \u{1f600} # not a comment",
            "\"\"\" ''' ]]",
            " ",
        ] {
            let snap = Snapshot::new(vec![head("DP-1", odd, 0)]);
            let c = capture(&no_cfg(), &snap, false, &empty_ws(), odd).unwrap();
            assert_eq!(c.new_aliases[0].1, odd);
            let cfg = parse(&c.new_file()).unwrap_or_else(|e| panic!("{e:?}\n{}", c.new_file()));
            assert_eq!(cfg.groups[0].name, odd);
            assert!(cfg.monitors["monitor-1"].pattern.matches(odd));
            assert_eq!(c.toml.lines().count(), 8, "{}", c.toml);
        }
    }

    #[test]
    fn an_alias_with_an_odd_name_is_used() {
        let cfg = parse("[monitors]\n\"my \\\"own\\\" panel\" = \"Lenovo Group Limited 0x40A9\"\n");
        let snap = Snapshot::new(vec![laptop()]);
        let c = capture(&cfg.unwrap(), &snap, false, &empty_ws(), "x").unwrap();
        assert!(c.new_aliases.is_empty());
        assert_eq!(c.group.outputs[0].monitor, "my \"own\" panel");
    }
}
