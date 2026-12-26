//! The text `status` prints. Pure: `main` reads the state.

use std::fmt::Write;

use crate::config::{Config, Pattern};
use crate::matcher::specificity;
use crate::model::{HeadInfo, Mode, Snapshot, Transform, TransformValue};
use crate::plan::{compute_target, head_matches, HeadTarget, Target, WsState};
use crate::save::transform_value;
use crate::scale::scale_text;

/// The connected heads and the lid.
pub fn heads(snap: &Snapshot, lid_closed: bool) -> String {
    let mut s = format!("Lid: {}\n", if lid_closed { "closed" } else { "open" });
    s.push_str("Monitors:\n");
    if snap.heads.is_empty() {
        s.push_str("  none\n");
    }
    for h in &snap.heads {
        let _ = writeln!(s, "  {}: {}", clean(&h.connector), clean(&h.key));
        let _ = writeln!(s, "    {}", live(h));
    }
    s
}

/// What the config wants for this state, next to what is there. `ws` is
/// `None` when Hyprland could not be asked.
pub fn plan(cfg: &Config, snap: &Snapshot, lid_closed: bool, ws: Option<&WsState>) -> String {
    let target = compute_target(cfg, snap, lid_closed);
    let mut s = String::new();
    group(&mut s, cfg, &target);
    for w in &target.warnings {
        let _ = writeln!(s, "  warning: {}", clean(w));
    }

    s.push_str("Layout:\n");
    for h in &snap.heads {
        let Some(t) = target.heads.get(&h.connector) else {
            continue;
        };
        let state = if head_matches(h, t) {
            "as planned".to_string()
        } else {
            format!("differs, planned {}", planned(t))
        };
        let _ = writeln!(s, "  {}: {state}", clean(&h.connector));
    }

    if target.placement.is_empty() {
        return s;
    }
    s.push_str("Workspaces:\n");
    for (id, connector) in &target.placement {
        let state = match ws {
            None => "unknown".to_string(),
            Some(ws) => match ws.workspaces.iter().find(|(w, _)| *w == i64::from(*id)) {
                None => "does not exist yet".to_string(),
                Some((_, on)) if on == connector => "as planned".to_string(),
                Some((_, on)) => format!("differs, is on {}", clean(on)),
            },
        };
        let _ = writeln!(s, "  {id} on {}: {state}", clean(connector));
    }
    s
}

/// The rules this tool owns in Hyprland, as `owned_rules` returns them.
pub fn rules(owned: &[(String, bool)]) -> String {
    let mut s = String::from("Workspace rules made by workspace-rs:\n");
    if owned.is_empty() {
        s.push_str("  none\n");
    }
    for (key, enabled) in owned {
        let state = if *enabled { "enabled " } else { "disabled" };
        let _ = writeln!(s, "  {state} {}", clean(key));
    }
    s
}

/// Hyprland's config errors, read before the rules were.
pub fn config_errors(errors: &[String]) -> String {
    let mut s = String::from(
        "Hyprland config errors (this command has emptied the list that \
         `hyprctl configerrors` reports):\n",
    );
    if errors.is_empty() {
        s.push_str("  none\n");
    }
    for e in errors {
        let _ = writeln!(s, "  {}", clean(e));
    }
    s
}

fn group(s: &mut String, cfg: &Config, target: &Target) {
    let Some(m) = &target.matched else {
        s.push_str("Group: none (`workspace-rs save <name>` prints one for these monitors)\n");
        return;
    };
    let group = &cfg.groups[m.group];
    let (exact, regex) = specificity(cfg, group);
    let _ = writeln!(
        s,
        "Group: {} (specificity: {exact} exact, {regex} regex)",
        clean(&group.name)
    );
    for (output, connector) in &m.assignment {
        let alias = &group.outputs[*output].monitor;
        let by = match cfg.monitors.get(alias).map(|a| &a.pattern) {
            // As the user wrote it, not the anchored form.
            Some(Pattern::Regex { source, .. }) => format!(", by regex {source}"),
            _ => String::new(),
        };
        let _ = writeln!(
            s,
            "  {} is {}{}",
            clean(connector),
            clean(alias),
            clean(&by)
        );
    }
}

fn live(h: &HeadInfo) -> String {
    if !h.enabled {
        return "off".to_string();
    }
    let mode = h
        .current_mode
        .as_ref()
        .map_or("unknown mode".into(), Mode::text);
    settings(&mode, h.position, h.scale, h.transform)
}

fn planned(t: &HeadTarget) -> String {
    match t {
        HeadTarget::Disabled => "off".to_string(),
        HeadTarget::AsIs { .. } => "on as it is".to_string(),
        HeadTarget::Enabled {
            mode,
            position,
            scale,
            transform,
        } => settings(&mode.text(), *position, *scale, *transform),
    }
}

fn settings(mode: &str, (x, y): (i32, i32), scale: f64, transform: Transform) -> String {
    let transform = match transform_value(transform) {
        TransformValue::Int(n) => n.to_string(),
        TransformValue::Str(t) => t.to_string(),
    };
    format!(
        "{mode} at [{x}, {y}], scale {}, transform {transform}",
        scale_text(scale)
    )
}

/// Without control characters: names come from the monitors' own data and
/// must not reach the terminal as commands.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    const CONFIG: &str = r#"[monitors]
laptop = "Lenovo Group Limited 0x40A9"
office = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "hot-desk"
  [[group.output]]
  monitor = "office"
  position = [0, 0]
  transform = "flipped-90"
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor = "laptop"
  position = [0, 1920]
  scale = 1.6
"#;

    fn head(connector: &str, key: &str, position: (i32, i32)) -> HeadInfo {
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh_mhz: 59950,
            preferred: true,
        };
        HeadInfo {
            connector: connector.into(),
            key: key.into(),
            enabled: true,
            current_mode: Some(mode),
            modes: vec![mode],
            position,
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    fn snap() -> Snapshot {
        let mut panel = head("eDP-1", "Lenovo Group Limited 0x40A9", (0, 1920));
        panel.scale = 1.6015625;
        Snapshot::new(vec![
            panel,
            head("DP-5", "Dell Inc. DELL P2425HE 6DQV004", (0, 0)),
        ])
    }

    fn ws() -> WsState {
        WsState {
            workspaces: vec![(1, "DP-5".into()), (2, "eDP-1".into())],
            ..WsState::default()
        }
    }

    #[test]
    fn heads_lists_every_monitor() {
        let mut snap = snap();
        assert_eq!(
            heads(&snap, false),
            "Lid: open\n\
             Monitors:\n  \
               DP-5: Dell Inc. DELL P2425HE 6DQV004\n    \
                 1920x1080@59.95 at [0, 0], scale 1.0, transform 0\n  \
               eDP-1: Lenovo Group Limited 0x40A9\n    \
                 1920x1080@59.95 at [0, 1920], scale 1.6, transform 0\n"
        );
        snap.heads[1].enabled = false;
        snap.heads[0].current_mode = None;
        let text = heads(&snap, true);
        assert!(text.starts_with("Lid: closed\n"), "{text}");
        assert!(text.contains("0x40A9\n    off\n"), "{text}");
        assert!(text.contains("    unknown mode at [0, 0]"), "{text}");
        assert!(heads(&Snapshot::default(), false).ends_with("  none\n"));
    }

    #[test]
    fn plan_compares_with_the_live_state() {
        let cfg = parse(CONFIG).unwrap();
        assert_eq!(
            plan(&cfg, &snap(), false, Some(&ws())),
            "Group: hot-desk (specificity: 1 exact, 23 regex)\n  \
               DP-5 is office, by regex Dell Inc\\. DELL P2425HE .*\n  \
               eDP-1 is laptop\n\
             Layout:\n  \
               DP-5: differs, planned 1920x1080@59.95 at [0, 0], scale 1.0, transform flipped-90\n  \
               eDP-1: as planned\n\
             Workspaces:\n  \
               1 on DP-5: as planned\n  \
               2 on DP-5: differs, is on eDP-1\n  \
               3 on DP-5: does not exist yet\n"
        );
        let blind = plan(&cfg, &snap(), false, None);
        assert!(blind.contains("  1 on DP-5: unknown\n"), "{blind}");
        // The panel is off by the lid policy, and no group is left.
        let shut = plan(&cfg, &snap(), true, Some(&ws()));
        assert!(shut.contains("eDP-1: differs, planned off\n"), "{shut}");
    }

    #[test]
    fn plan_says_when_no_group_matches() {
        let cfg = parse("").unwrap();
        let text = plan(&cfg, &snap(), false, Some(&ws()));
        assert!(text.starts_with("Group: none"), "{text}");
        assert!(text.contains("warning: no group for: "), "{text}");
        assert!(!text.contains("Workspaces:"), "{text}");
    }

    #[test]
    fn plan_warns_about_ties_and_swaps() {
        let twins = Snapshot::new(vec![
            head("DP-5", "Dell Inc. DELL P2425HE A", (0, 0)),
            head("DP-6", "Dell Inc. DELL P2425HE B", (1920, 0)),
        ]);
        let two = "[[group.output]]\nmonitor = \"x\"\nposition = [0, 0]\n\
                   [[group.output]]\nmonitor = \"x\"\nposition = [1920, 0]\n";
        let cfg = parse(&format!(
            "[monitors]\nx = {{ regex = 'Dell .*' }}\ny = {{ regex = 'Dell .*' }}\n\
             [[group]]\nname = \"first\"\n{two}[[group]]\nname = \"second\"\n{}",
            two.replace('x', "y")
        ))
        .unwrap();
        let text = plan(&cfg, &twins, false, None);
        assert_eq!(text.matches("  warning: ").count(), 2, "{text}");
        assert!(text.contains("\"second\""), "{text}");
    }

    #[test]
    fn rules_shows_key_and_state() {
        assert_eq!(
            rules(&[
                ("1|desc:X|true".into(), true),
                ("2|desc:X|false".into(), false)
            ]),
            "Workspace rules made by workspace-rs:\n  \
               enabled  1|desc:X|true\n  \
               disabled 2|desc:X|false\n"
        );
        assert!(rules(&[]).ends_with("  none\n"));
    }

    #[test]
    fn control_characters_do_not_reach_the_terminal() {
        let snap = Snapshot::new(vec![head("DP-1", "Evil \u{1b}[2J\n", (0, 0))]);
        let text = heads(&snap, false) + &plan(&parse("").unwrap(), &snap, false, None);
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(
            text.contains("DP-1: Evil \u{fffd}[2J\u{fffd}\n"),
            "{text:?}"
        );
    }
}
