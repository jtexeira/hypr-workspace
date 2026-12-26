//! Matching: the effective head set (lid policy), one-to-one assignment of
//! heads to a group's outputs, and ranking when several groups match.
//! Pure: nothing here logs; callers turn `ambiguous` and `tied_with` into
//! warnings.

use crate::config::{Config, Group, Pattern};
use crate::model::{is_internal_connector, HeadInfo, Snapshot};

/// The winning group for an effective set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Index into `Config::groups`.
    pub group: usize,
    /// `(output index, connector)` for every output of the group, in output
    /// (file) order.
    pub assignment: Vec<(usize, String)>,
    /// More than one valid assignment exists for the winning group.
    pub ambiguous: bool,
    /// Other matching groups with the same specificity as the winner,
    /// ascending. The winner is the lowest index among them.
    pub tied_with: Vec<usize>,
}

/// The head is a built-in panel: its connector starts with `eDP` or `LVDS`,
/// or an alias with `internal = true` matches its key.
pub fn is_internal(head: &HeadInfo, cfg: &Config) -> bool {
    is_internal_connector(&head.connector)
        || cfg
            .monitors
            .values()
            .any(|a| a.internal && a.pattern.matches(&head.key))
}

/// Connected heads, enabled or not, sorted by connector, minus the internal
/// panels when the lid is closed and at least one other head is connected.
/// With only internal heads connected nothing is dropped, so the set is
/// never empty while a head is connected.
pub fn effective_set<'a>(snap: &'a Snapshot, cfg: &Config, lid_closed: bool) -> Vec<&'a HeadInfo> {
    let mut heads: Vec<&HeadInfo> = snap.heads.iter().collect();
    heads.sort_by(|a, b| a.connector.cmp(&b.connector));
    if lid_closed && heads.iter().any(|h| !is_internal(h, cfg)) {
        heads.retain(|h| !is_internal(h, cfg));
    }
    heads
}

/// The group that matches `effective` exactly, ranked by [`specificity`],
/// then file order. `None` when no group matches.
pub fn select(cfg: &Config, effective: &[&HeadInfo]) -> Option<Match> {
    let mut heads: Vec<&HeadInfo> = effective.to_vec();
    heads.sort_by(|a, b| a.connector.cmp(&b.connector));

    // (index, specificity, assignment, ambiguous) of every matching group.
    let mut matching = Vec::new();
    for (i, group) in cfg.groups.iter().enumerate() {
        if let Some((assignment, ambiguous)) = assign(cfg, group, &heads) {
            matching.push((i, specificity(cfg, group), assignment, ambiguous));
        }
    }

    let best = matching.iter().map(|m| m.1).max()?;
    let mut top = matching.into_iter().filter(|m| m.1 == best);
    let (group, _, assignment, ambiguous) = top.next()?;
    Some(Match {
        group,
        assignment,
        ambiguous,
        tied_with: top.map(|m| m.0).collect(),
    })
}

/// `(exact alias count, sum of regex min_len)` over the group's outputs.
/// An alias used by two outputs counts twice; an alias missing from
/// `cfg.monitors` counts nothing.
pub fn specificity(cfg: &Config, group: &Group) -> (usize, usize) {
    let mut exact = 0;
    let mut regex = 0;
    for o in &group.outputs {
        match cfg.monitors.get(&o.monitor).map(|a| &a.pattern) {
            Some(Pattern::Exact(_)) => exact += 1,
            Some(Pattern::Regex { min_len, .. }) => regex += min_len,
            None => {}
        }
    }
    (exact, regex)
}

/// The first valid one-to-one assignment of `heads` (sorted by connector) to
/// the group's outputs, and whether a second one exists. Outputs are taken
/// in file order and each tries the unused heads in connector order, so
/// valid permutations come out in lexicographic order of "head for each
/// output". A group with no outputs, a different output count, or an alias
/// missing from `cfg.monitors` never matches.
fn assign(
    cfg: &Config,
    group: &Group,
    heads: &[&HeadInfo],
) -> Option<(Vec<(usize, String)>, bool)> {
    if group.outputs.is_empty() || group.outputs.len() != heads.len() {
        return None;
    }
    let mut patterns = Vec::with_capacity(group.outputs.len());
    for o in &group.outputs {
        patterns.push(&cfg.monitors.get(&o.monitor)?.pattern);
    }

    struct Search<'s> {
        patterns: &'s [&'s Pattern],
        heads: &'s [&'s HeadInfo],
        used: Vec<bool>,
        current: Vec<usize>,
        first: Option<Vec<usize>>,
        found: usize,
    }

    impl Search<'_> {
        /// Stops once two valid assignments are found.
        fn run(&mut self, output: usize) {
            if output == self.patterns.len() {
                if self.first.is_none() {
                    self.first = Some(self.current.clone());
                }
                self.found += 1;
                return;
            }
            for h in 0..self.heads.len() {
                if self.found >= 2 {
                    return;
                }
                if self.used[h] || !self.patterns[output].matches(&self.heads[h].key) {
                    continue;
                }
                self.used[h] = true;
                self.current.push(h);
                self.run(output + 1);
                self.current.pop();
                self.used[h] = false;
            }
        }
    }

    let mut search = Search {
        patterns: &patterns,
        heads,
        used: vec![false; heads.len()],
        current: Vec::with_capacity(heads.len()),
        first: None,
        found: 0,
    };
    search.run(0);
    let first = search.first?;
    let assignment = first
        .iter()
        .enumerate()
        .map(|(o, &h)| (o, heads[h].connector.clone()))
        .collect();
    Some((assignment, search.found > 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;
    use crate::model::Transform;

    const LAPTOP: &str = "Lenovo Group Limited 0x40A9";
    const HOME_DELL: &str = "Dell Inc. DELL S2722DC ABC1234";
    const HOME_LG: &str = "LG Electronics M2280D 0x01010101";

    /// The spec's `[monitors]` table (aliases only).
    const SPEC_MONITORS: &str = r#"[monitors]
laptop      = "Lenovo Group Limited 0x40A9"
home-dell   = "Dell Inc. DELL S2722DC ABC1234"
home-lg     = "LG Electronics M2280D 0x01010101"
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }
"#;

    const HOME_GROUP: &str = r#"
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
"#;

    const HOT_DESK_GROUP: &str = r#"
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

    fn head(connector: &str, key: &str) -> HeadInfo {
        HeadInfo {
            connector: connector.into(),
            key: key.into(),
            enabled: true,
            current_mode: None,
            modes: vec![],
            position: (0, 0),
            scale: 1.0,
            transform: Transform::Normal,
        }
    }

    fn snap(heads: &[(&str, &str)]) -> Snapshot {
        Snapshot::new(heads.iter().map(|(c, k)| head(c, k)).collect())
    }

    fn connectors(heads: Vec<&HeadInfo>) -> Vec<String> {
        heads.iter().map(|h| h.connector.clone()).collect()
    }

    fn all(s: &Snapshot) -> Vec<&HeadInfo> {
        s.heads.iter().collect()
    }

    /// The spec's config example: home (3 outputs), hot-desk (2).
    fn cfg() -> Config {
        parse(&format!("{SPEC_MONITORS}{HOME_GROUP}{HOT_DESK_GROUP}")).unwrap()
    }

    fn home_only_cfg() -> Config {
        parse(&format!("{SPEC_MONITORS}{HOME_GROUP}")).unwrap()
    }

    /// Groups in file order: "any" = laptop + `.*`, "office" = laptop +
    /// office-dell regex, "desk-3" = laptop + an exact P2425HE.
    fn ranked_cfg() -> Config {
        parse(
            r#"[monitors]
laptop      = "Lenovo Group Limited 0x40A9"
any         = { regex = '.*' }
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }
desk-3      = "Dell Inc. DELL P2425HE 6DQV004"

[[group]]
name = "any"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "any"
  position = [0, 0]

[[group]]
name = "office"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "office-dell"
  position = [0, 0]

[[group]]
name = "desk-3"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "desk-3"
  position = [0, 0]
"#,
        )
        .unwrap()
    }

    /// One group, two outputs on the office-dell regex.
    fn twin_cfg() -> Config {
        parse(
            r#"[monitors]
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "twin"
  [[group.output]]
  monitor  = "office-dell"
  position = [0, 0]
  [[group.output]]
  monitor  = "office-dell"
  position = [1920, 0]
"#,
        )
        .unwrap()
    }

    /// Groups 0 and 1 are both laptop + `.*` (two alias names, since the
    /// validator rejects two groups with the same alias set); group 2 is
    /// laptop + office-dell regex.
    fn tie_cfg() -> Config {
        parse(
            r#"[monitors]
laptop      = "Lenovo Group Limited 0x40A9"
any-a       = { regex = '.*' }
any-b       = { regex = '.*' }
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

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

[[group]]
name = "office"
  [[group.output]]
  monitor  = "laptop"
  position = [0, 1080]
  [[group.output]]
  monitor  = "office-dell"
  position = [0, 0]
"#,
        )
        .unwrap()
    }

    fn group_name(m: Option<Match>) -> String {
        let m = m.expect("a group should match");
        ranked_cfg().groups[m.group].name.clone()
    }

    #[test]
    fn lid_closed_with_external_drops_panel() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        assert_eq!(connectors(effective_set(&s, &cfg(), true)), ["DP-2"]);
        assert_eq!(
            connectors(effective_set(&s, &cfg(), false)),
            ["DP-2", "eDP-1"]
        );
    }

    #[test]
    fn lid_closed_panel_only_keeps_panel() {
        let s = snap(&[("eDP-1", LAPTOP)]);
        assert_eq!(connectors(effective_set(&s, &cfg(), true)), ["eDP-1"]);
    }

    #[test]
    fn lid_closed_disabled_external_still_drops_panel() {
        // The set counts connected heads; keeping the panel lit when every
        // external is disabled is the target's job (Task 5), not the set's.
        let mut s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
        s.heads[0].enabled = false; // DP-2
        assert_eq!(connectors(effective_set(&s, &cfg(), true)), ["DP-2"]);
    }

    #[test]
    fn internal_alias_marks_any_connector_as_panel() {
        let c = parse(
            "[monitors]\npanel = { desc = \"Acme Panel 1\", internal = true }\n\
             dell = \"Dell Inc. DELL S2722DC ABC1234\"\n\
             [[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"dell\"\nposition = [0, 0]\n",
        )
        .unwrap();
        let s = snap(&[("DP-5", "Acme Panel 1"), ("DP-2", HOME_DELL)]);
        assert!(is_internal(&s.heads[1], &c)); // DP-5
        assert!(!is_internal(&s.heads[0], &c)); // DP-2
        assert!(is_internal(&head("LVDS-1", "x"), &c));
        assert_eq!(connectors(effective_set(&s, &c, true)), ["DP-2"]);
        assert_eq!(connectors(effective_set(&s, &c, false)), ["DP-2", "DP-5"]);
        // Only internal heads connected: none is dropped.
        let s2 = snap(&[("eDP-1", LAPTOP), ("DP-5", "Acme Panel 1")]);
        assert_eq!(connectors(effective_set(&s2, &c, true)), ["DP-5", "eDP-1"]);
    }

    #[test]
    fn exact_group_beats_regex_beats_catch_all() {
        let s = snap(&[
            ("eDP-1", LAPTOP),
            ("DP-1", "Dell Inc. DELL P2425HE 6DQV004"),
        ]);
        assert_eq!(group_name(select(&ranked_cfg(), &all(&s))), "desk-3");
        let s2 = snap(&[("eDP-1", LAPTOP), ("DP-1", "Dell Inc. DELL P2425HE ZZZ")]);
        assert_eq!(group_name(select(&ranked_cfg(), &all(&s2))), "office");
        let s3 = snap(&[
            ("eDP-1", LAPTOP),
            ("HDMI-A-1", "Samsung Electric Company C27 X"),
        ]);
        assert_eq!(group_name(select(&ranked_cfg(), &all(&s3))), "any");
    }

    #[test]
    fn specificity_counts_exact_aliases_and_regex_min_len() {
        let c = ranked_cfg();
        let specs: Vec<_> = c.groups.iter().map(|g| specificity(&c, g)).collect();
        // `.*` scores 0; `Dell Inc\. DELL P2425HE .*` scores 23 (spec).
        assert_eq!(specs, [(1, 0), (1, 23), (2, 0)]);
    }

    #[test]
    fn specificity_counts_every_output() {
        // The same regex alias on two outputs counts twice.
        let c = twin_cfg();
        assert_eq!(specificity(&c, &c.groups[0]), (0, 46));
    }

    #[test]
    fn count_mismatch_is_no_match() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]); // home group needs 3
        assert!(select(&home_only_cfg(), &all(&s)).is_none());
    }

    #[test]
    fn empty_set_is_no_match() {
        assert!(select(&cfg(), &[]).is_none());
    }

    #[test]
    fn unique_match_is_not_ambiguous_or_tied() {
        let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL), ("DP-3", HOME_LG)]);
        let m = select(&cfg(), &all(&s)).unwrap();
        assert_eq!(
            m,
            Match {
                group: 0,
                assignment: vec![(0, "DP-2".into()), (1, "DP-3".into()), (2, "eDP-1".into())],
                ambiguous: false,
                tied_with: vec![],
            }
        );
    }

    #[test]
    fn ambiguous_assignment_is_deterministic_and_flagged() {
        let s = snap(&[
            ("DP-2", "Dell Inc. DELL P2425HE B"),
            ("DP-1", "Dell Inc. DELL P2425HE A"),
        ]);
        let m = select(&twin_cfg(), &all(&s)).unwrap();
        assert!(m.ambiguous);
        assert_eq!(m.assignment, vec![(0, "DP-1".into()), (1, "DP-2".into())]);
    }

    #[test]
    fn select_sorts_heads_by_connector_itself() {
        // Keys sort the other way round from connectors (DP-1 has B).
        let s = snap(&[
            ("DP-2", "Dell Inc. DELL P2425HE A"),
            ("DP-1", "Dell Inc. DELL P2425HE B"),
        ]);
        let reversed: Vec<&HeadInfo> = s.heads.iter().rev().collect();
        let m = select(&twin_cfg(), &reversed).unwrap();
        assert_eq!(m.assignment, vec![(0, "DP-1".into()), (1, "DP-2".into())]);
    }

    #[test]
    fn extra_unlisted_monitor_is_no_match() {
        // hot-desk covers eDP-1 + DP-1; the Samsung is not in any group.
        let s = snap(&[
            ("eDP-1", LAPTOP),
            ("DP-1", "Dell Inc. DELL P2425HE A"),
            ("HDMI-A-1", "Samsung Electric Company C27 X"),
        ]);
        assert!(select(&cfg(), &all(&s)).is_none());
    }

    #[test]
    fn disabled_output_counts_toward_the_set() {
        let c = parse(&format!(
            "{SPEC_MONITORS}\n[[group]]\nname = \"panel-off\"\n\
             [[group.output]]\nmonitor = \"office-dell\"\nposition = [0, 0]\n\
             workspaces = [1]\n\
             [[group.output]]\nmonitor = \"laptop\"\nenabled = false\n\
             position = [0, 1080]\n"
        ))
        .unwrap();
        assert!(!c.groups[0].outputs[1].enabled);
        assert_eq!(specificity(&c, &c.groups[0]), (1, 23));
        let s = snap(&[("eDP-1", LAPTOP), ("DP-1", "Dell Inc. DELL P2425HE A")]);
        assert_eq!(
            select(&c, &all(&s)),
            Some(Match {
                group: 0,
                assignment: vec![(0, "DP-1".into()), (1, "eDP-1".into())],
                ambiguous: false,
                tied_with: vec![],
            })
        );
    }

    #[test]
    fn ambiguity_comes_from_the_winner_only() {
        // Group 0 pins A and B (24 + 24); group 1 is the same 24-byte
        // regex twice (48) and can assign either way. Group 0 wins the tie.
        let c = parse(
            "[monitors]\nda = { regex = 'Dell Inc\\. DELL P2425HE A' }\n\
             db = { regex = 'Dell Inc\\. DELL P2425HE B' }\n\
             dot = { regex = 'Dell Inc\\. DELL P2425HE .' }\n\
             [[group]]\nname = \"pinned\"\n\
             [[group.output]]\nmonitor = \"da\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"db\"\nposition = [1920, 0]\n\
             [[group]]\nname = \"loose\"\n\
             [[group.output]]\nmonitor = \"dot\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"dot\"\nposition = [1920, 0]\n",
        )
        .unwrap();
        assert_eq!(specificity(&c, &c.groups[0]), (0, 48));
        assert_eq!(specificity(&c, &c.groups[1]), (0, 48));
        let s = snap(&[
            ("DP-1", "Dell Inc. DELL P2425HE A"),
            ("DP-2", "Dell Inc. DELL P2425HE B"),
        ]);
        let m = select(&c, &all(&s)).unwrap();
        assert_eq!(m.group, 0);
        assert_eq!(m.tied_with, vec![1]);
        assert!(!m.ambiguous);
        // The loser really is ambiguous on its own.
        let loose = Config {
            groups: vec![c.groups[1].clone()],
            ..c.clone()
        };
        assert!(select(&loose, &all(&s)).unwrap().ambiguous);
    }

    #[test]
    fn first_valid_permutation_is_lexicographic_over_outputs() {
        // Output 0 takes {B, C}, output 1 {A, C}, output 2 {A, B}. Valid:
        // (B, C, A) and (C, A, B), listed as the head for each output in
        // file order. Lexicographic order over that list puts (B, C, A)
        // first; ordering by the output of each head would pick (C, A, B).
        let c = parse(
            "[monitors]\nbc = { regex = 'kb|kc' }\nac = { regex = 'ka|kc' }\n\
             ab = { regex = 'ka|kb' }\n\
             [[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"bc\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"ac\"\nposition = [1, 0]\n\
             [[group.output]]\nmonitor = \"ab\"\nposition = [2, 0]\n",
        )
        .unwrap();
        let s = snap(&[("DP-1", "ka"), ("DP-2", "kb"), ("DP-3", "kc")]);
        let m = select(&c, &all(&s)).unwrap();
        assert!(m.ambiguous);
        assert_eq!(
            m.assignment,
            vec![(0, "DP-2".into()), (1, "DP-3".into()), (2, "DP-1".into())]
        );
    }

    #[test]
    fn equal_specificity_tie_goes_to_file_order() {
        let c = tie_cfg();
        let s = snap(&[
            ("eDP-1", LAPTOP),
            ("HDMI-A-1", "Samsung Electric Company C27 X"),
        ]);
        let m = select(&c, &all(&s)).unwrap();
        assert_eq!(m.group, 0);
        assert_eq!(m.tied_with, vec![1]);
        assert!(!m.ambiguous);
        // A tie below the winner is not reported.
        let s2 = snap(&[("eDP-1", LAPTOP), ("DP-1", "Dell Inc. DELL P2425HE ZZZ")]);
        let m2 = select(&c, &all(&s2)).unwrap();
        assert_eq!(m2.group, 2);
        assert!(m2.tied_with.is_empty());
    }

    #[test]
    fn unknown_alias_never_matches_and_does_not_panic() {
        // A merged config (Task 11's save) may name an alias that is missing.
        let mut c = ranked_cfg();
        let mut g = c.groups[2].clone();
        g.name = "ghost".into();
        g.outputs[1].monitor = "nope".into();
        c.groups.insert(0, g);
        assert_eq!(specificity(&c, &c.groups[0]), (1, 0));
        let s = snap(&[
            ("eDP-1", LAPTOP),
            ("HDMI-A-1", "Samsung Electric Company C27 X"),
        ]);
        let m = select(&c, &all(&s)).unwrap();
        assert_eq!(m.group, 1); // "any"
        assert!(m.tied_with.is_empty());
    }
}
