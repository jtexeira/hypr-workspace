//! The Lua code sent to Hyprland. Pure: these functions only build text.
//!
//! Every script is a single line, and every interpolated string goes through
//! [`lua_str`].

use std::fmt::Write;

use crate::plan::{RuleSpec, WsAction};

/// `s` as a double-quoted Lua literal. A control byte other than a newline or
/// a carriage return becomes `\ddd`, always three digits: with fewer, a digit
/// that follows would be read as part of the escape.
pub fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\{:03}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What to write after `desc:` for a monitor key: the key without commas,
/// trimmed, because Hyprland removes commas from the descriptions it matches
/// and trims the text after `desc:`. `None` when nothing is left: an empty
/// `desc:` matches the first monitor, whichever that is.
pub fn desc_value(key: &str) -> Option<String> {
    let value = key.replace(',', "");
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Makes `rules` the only enabled handles in `__workspace_rs.rules`. Creates
/// the table when it is missing (first start, or after a reload).
///
/// Handles are disabled before any is enabled or created, so that at most
/// one per workspace is enabled: `hl.workspace_rule` merges into an enabled
/// rule for the same workspace instead of making a new one. No handle is
/// dropped while its rule exists. Specs without a [`desc_value`] are left out.
///
/// `set_enabled` is called only on a handle in the other state: every call
/// makes Hyprland re-evaluate its monitor rules, even one that changes
/// nothing. So a script for rules that are already in place does nothing. This
/// needs each workspace at most once in `rules`, which the config check
/// guarantees.
pub fn rules_script(rules: &[RuleSpec]) -> String {
    let rules: Vec<(&RuleSpec, String, String)> = rules
        .iter()
        .filter_map(|r| Some((r, lua_str(&r.lua_key()), desc_value(&r.monitor_key)?)))
        .collect();

    let mut s = String::from(
        "__workspace_rs = __workspace_rs or { rules = {} } \
         local rules = __workspace_rs.rules local wanted = {",
    );
    for (_, key, _) in &rules {
        let _ = write!(s, " [{key}] = true,");
    }
    if s.ends_with(',') {
        s.pop();
    }
    // `enable(id, key)`: table keys start with `<workspace>|` (`id`), see
    // `RuleSpec::lua_key`. Returns nil when there is no handle, or when its
    // rule is gone (`is_enabled` answers nil); the rule is created then.
    s.push_str(
        " } for k, h in pairs(rules) do \
         if not wanted[k] and h:is_enabled() then h:set_enabled(false) end end \
         local function enable(id, key) for k, h in pairs(rules) do \
         if k ~= key and k:sub(1, #id) == id and h:is_enabled() then h:set_enabled(false) end end \
         local h = rules[key] local on = h and h:is_enabled() \
         if on == false then h:set_enabled(true) on = true end return on end",
    );
    for (rule, key, desc) in &rules {
        let _ = write!(
            s,
            " if not enable({}, {key}) then rules[{key}] = \
             hl.workspace_rule({{ workspace = {}, monitor = {}, default = {} }}) end",
            lua_str(&format!("{}|", rule.workspace)),
            lua_str(&rule.workspace.to_string()),
            lua_str(&format!("desc:{desc}")),
            rule.default,
        );
    }
    s
}

/// Disables every enabled handle that an earlier process or apply left in the
/// table, and keeps the table. Does nothing when there is no table.
pub fn disable_script() -> String {
    "if type(__workspace_rs) == \"table\" and type(__workspace_rs.rules) == \"table\" then \
     for _, h in pairs(__workspace_rs.rules) do \
     if h:is_enabled() then h:set_enabled(false) end end end"
        .to_string()
}

/// Returns `owned <count>`, then one `<lua_key>\t<true|false|nil>` line per
/// handle, sorted. Its value can only be read with `repl`.
pub fn owned_rules_script() -> String {
    r#"local out = {} if type(__workspace_rs) == "table" and type(__workspace_rs.rules) == "table" then for k, h in pairs(__workspace_rs.rules) do out[#out + 1] = k .. "\t" .. tostring(h:is_enabled()) end end table.sort(out) return "owned " .. #out .. (#out > 0 and "\n" or "") .. table.concat(out, "\n")"#
        .to_string()
}

/// The dispatch for one action. Hyprland has no form that shows a workspace
/// without moving the focus there, so `Show` focuses the workspace.
pub fn action_script(action: &WsAction) -> String {
    let id = |workspace: &u32| lua_str(&workspace.to_string());
    let dispatcher = match action {
        WsAction::Move {
            workspace,
            connector,
        } => format!(
            "workspace.move({{ workspace = {}, monitor = {} }})",
            id(workspace),
            lua_str(connector)
        ),
        WsAction::Show { workspace, .. } => format!("focus({{ workspace = {} }})", id(workspace)),
        WsAction::FocusMonitor { connector } => {
            format!("focus({{ monitor = {} }})", lua_str(connector))
        }
    };
    format!("hl.dispatch(hl.dsp.{dispatcher})")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELL: &str = "Dell Inc. DELL S2722DC ABC1234";

    fn spec(workspace: u32, key: &str, default: bool) -> RuleSpec {
        RuleSpec {
            workspace,
            monitor_key: key.into(),
            default,
        }
    }

    #[test]
    fn lua_str_escapes() {
        assert_eq!(lua_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        assert_eq!(lua_str("\r\t\0\u{7f}"), "\"\\r\\009\\000\\127\"");
        // Three digits, so that a digit after the byte is not read as part of it.
        assert_eq!(lua_str("\u{1}23"), "\"\\00123\"");
        assert_eq!(lua_str("Écran 漢 ]] --"), "\"Écran 漢 ]] --\"");
        assert_eq!(lua_str(""), "\"\"");
    }

    #[test]
    fn desc_value_rejects_keys_that_become_empty() {
        assert_eq!(desc_value(""), None);
        assert_eq!(desc_value(" "), None);
        assert_eq!(desc_value(" , "), None);
        assert_eq!(
            desc_value("Foo Co., Ltd. X1 123").as_deref(),
            Some("Foo Co. Ltd. X1 123")
        );
        assert_eq!(desc_value(", Foo X1 ").as_deref(), Some("Foo X1"));
    }

    #[test]
    fn rules_script_disables_then_enables() {
        let s = rules_script(&[spec(1, DELL, true)]);
        assert!(s.starts_with("__workspace_rs = __workspace_rs or { rules = {} }"));
        let dis = s.find("set_enabled(false)").unwrap();
        let add = s
            .find("hl.workspace_rule({ workspace = \"1\", monitor = \"desc:Dell Inc. DELL S2722DC ABC1234\", default = true })")
            .unwrap();
        assert!(dis < add);
        assert!(s.contains("\"1|desc:Dell Inc. DELL S2722DC ABC1234|true\""));
    }

    #[test]
    fn rules_script_full_text() {
        assert_eq!(
            rules_script(&[spec(12, "A B", false)]),
            concat!(
                r#"__workspace_rs = __workspace_rs or { rules = {} } "#,
                r#"local rules = __workspace_rs.rules "#,
                r#"local wanted = { ["12|desc:A B|false"] = true } "#,
                r#"for k, h in pairs(rules) do if not wanted[k] and h:is_enabled() then h:set_enabled(false) end end "#,
                r#"local function enable(id, key) for k, h in pairs(rules) do "#,
                r#"if k ~= key and k:sub(1, #id) == id and h:is_enabled() then h:set_enabled(false) end end "#,
                r#"local h = rules[key] local on = h and h:is_enabled() "#,
                r#"if on == false then h:set_enabled(true) on = true end return on end "#,
                r#"if not enable("12|", "12|desc:A B|false") then rules["12|desc:A B|false"] = "#,
                r#"hl.workspace_rule({ workspace = "12", monitor = "desc:A B", default = false }) end"#,
            )
        );
    }

    #[test]
    fn empty_rules_script_only_disables() {
        let s = rules_script(&[]);
        assert!(s.contains("set_enabled(false)"));
        assert!(!s.contains("hl.workspace_rule") && !s.contains("if not enable("));
    }

    #[test]
    fn rules_script_has_preamble_and_no_validity_check_or_repl() {
        let s = rules_script(&[spec(1, DELL, true)]);
        assert!(s.starts_with("__workspace_rs = __workspace_rs or { rules = {} }"));
        assert!(!s.contains("repl") && !s.contains("is_enabled() == nil"));
        assert!(!s.contains("detached"));
    }

    #[test]
    fn disable_script_is_nil_guarded_and_keeps_table() {
        assert_eq!(
            disable_script(),
            "if type(__workspace_rs) == \"table\" and type(__workspace_rs.rules) == \"table\" then for _, h in pairs(__workspace_rs.rules) do if h:is_enabled() then h:set_enabled(false) end end end"
        );
    }

    #[test]
    fn desc_value_strips_commas_but_lua_key_keeps_them() {
        let r = spec(2, "Foo Co., Ltd. X1 123", false);
        let s = rules_script(std::slice::from_ref(&r));
        assert!(s.contains("monitor = \"desc:Foo Co. Ltd. X1 123\", default = false"));
        assert!(s.contains(&lua_str(&r.lua_key())));
        assert_eq!(r.lua_key(), "2|desc:Foo Co., Ltd. X1 123|false");
    }

    #[test]
    fn rules_script_skips_empty_desc_values() {
        assert_eq!(
            rules_script(&[spec(4, " ", true), spec(1, DELL, true)]),
            rules_script(&[spec(1, DELL, true)])
        );
    }

    #[test]
    fn rules_script_escapes_the_monitor_key() {
        let s = rules_script(&[spec(1, "A\" }) os.exit() --\n\\", true)]);
        assert!(!s.contains('\n'));
        assert!(s.contains(r#"monitor = "desc:A\" }) os.exit() --\n\\", default = true"#));
        // Every other use is the table key, escaped the same way.
        assert_eq!(s.matches("os.exit").count(), 4);
        assert_eq!(s.matches(r#"A\" }) os.exit() --\n\\"#).count(), 4);
    }

    #[test]
    fn action_scripts_use_the_recorded_forms() {
        let connector = "eDP-1".to_string();
        let (c, workspace) = (|| connector.clone(), 99);
        assert_eq!(
            action_script(&WsAction::Move {
                workspace,
                connector: c()
            }),
            r#"hl.dispatch(hl.dsp.workspace.move({ workspace = "99", monitor = "eDP-1" }))"#
        );
        assert_eq!(
            action_script(&WsAction::Show {
                workspace,
                connector: c()
            }),
            r#"hl.dispatch(hl.dsp.focus({ workspace = "99" }))"#
        );
        assert_eq!(
            action_script(&WsAction::FocusMonitor { connector: c() }),
            r#"hl.dispatch(hl.dsp.focus({ monitor = "eDP-1" }))"#
        );
        assert_eq!(
            action_script(&WsAction::Move {
                workspace,
                connector: "a\"b".into()
            }),
            r#"hl.dispatch(hl.dsp.workspace.move({ workspace = "99", monitor = "a\"b" }))"#
        );
        assert_eq!(
            action_script(&WsAction::FocusMonitor {
                connector: "a\"b".into()
            }),
            r#"hl.dispatch(hl.dsp.focus({ monitor = "a\"b" }))"#
        );
    }
}
