//! Runs the generated Lua in a real interpreter, against a stand-in for
//! Hyprland's `hl.workspace_rule` that records every call. Needs `lua` or
//! `luajit` in `PATH`. Without one the tests print `SKIPPED` and pass, having
//! checked nothing; only `cargo test -- --nocapture` shows that line.

use std::process::Command;

use workspace_rs::plan::RuleSpec;
use workspace_rs::workspace::lua::{disable_script, lua_str, owned_rules_script, rules_script};

/// Behaves as Hyprland 0.57: a new rule merges into an enabled one for the
/// same workspace, and a handle whose rule is gone (`expire`) answers `nil`
/// and ignores `set_enabled`.
const MOCK: &str = r#"
local rules, calls = {}, {}
local function name(r) return r.workspace .. "@" .. r.monitor end
hl = {}
function hl.workspace_rule(t)
  calls[#calls + 1] = "new " .. name(t)
  for _, r in ipairs(rules) do
    if r.on and r.workspace == t.workspace then calls[#calls + 1] = "MERGED"; return r.handle end
  end
  local r = { workspace = t.workspace, monitor = t.monitor, on = true, handle = {} }
  function r.handle:is_enabled() if r.gone then return nil end return r.on end
  function r.handle:set_enabled(on)
    calls[#calls + 1] = (on and "on " or "off ") .. name(r)
    if not r.gone then r.on = on end
  end
  rules[#rules + 1] = r
  return r.handle
end
function expire() for _, r in ipairs(rules) do r.gone, r.on = true, false end end
-- Loads code the way Hyprland's eval does.
local function eval(code)
  local load = loadstring or load
  return (load("return " .. code .. ";") or assert(load(code)))()
end
function step(code)
  calls = {}
  local result = eval(code)
  local on = {}
  for _, r in ipairs(rules) do if r.on then on[#on + 1] = name(r) end end
  io.write(table.concat(calls, ", "), " => ", table.concat(on, ", "))
  if type(result) == "string" then io.write(" ", (result:gsub("\n", "/"))) end
  io.write("\n")
end
"#;

/// Runs the scripts in one Lua state. For each: the calls it made, `=>`, the
/// rules enabled afterwards, and what it returned. `None` without a Lua.
fn play(scripts: &[String]) -> Option<Vec<String>> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("steps.lua");
    let mut code = MOCK.to_string();
    for s in scripts {
        code += &format!("step({})\n", lua_str(s));
    }
    std::fs::write(&file, code).unwrap();
    for lua in ["lua", "luajit"] {
        let Ok(out) = Command::new(lua).arg(&file).output() else {
            continue;
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        return Some(text.lines().map(|l| l.trim().to_string()).collect());
    }
    eprintln!("SKIPPED: neither lua nor luajit is installed");
    None
}

fn check(steps: &[(String, &str)]) {
    let scripts: Vec<String> = steps.iter().map(|(s, _)| s.clone()).collect();
    if let Some(got) = play(&scripts) {
        let want: Vec<&str> = steps.iter().map(|(_, w)| *w).collect();
        assert_eq!(got, want);
    }
}

fn rules(specs: &[(u32, &str)]) -> String {
    let specs: Vec<RuleSpec> = specs
        .iter()
        .map(|&(workspace, key)| RuleSpec {
            workspace,
            monitor_key: key.into(),
            default: false,
        })
        .collect();
    rules_script(&specs)
}

#[test]
fn an_apply_that_changes_no_rule_makes_no_call() {
    let ab = rules(&[(1, "A"), (10, "B")]);
    check(&[
        (
            ab.clone(),
            "new 1@desc:A, new 10@desc:B => 1@desc:A, 10@desc:B",
        ),
        (ab.clone(), "=> 1@desc:A, 10@desc:B"),
        (ab, "=> 1@desc:A, 10@desc:B"),
        (rules(&[(10, "B")]), "off 1@desc:A => 10@desc:B"),
        (rules(&[]), "off 10@desc:B =>"),
        (rules(&[]), "=>"),
    ]);
}

#[test]
fn only_the_rules_that_change_are_touched() {
    let first = rules(&[(1, "A"), (10, "B")]);
    let moved = rules(&[(1, "B"), (10, "B")]);
    check(&[
        (
            first.clone(),
            "new 1@desc:A, new 10@desc:B => 1@desc:A, 10@desc:B",
        ),
        (
            moved.clone(),
            "off 1@desc:A, new 1@desc:B => 10@desc:B, 1@desc:B",
        ),
        (first, "off 1@desc:B, on 1@desc:A => 1@desc:A, 10@desc:B"),
        (moved, "off 1@desc:A, on 1@desc:B => 10@desc:B, 1@desc:B"),
    ]);
}

/// The config check rules this out, but the script must still leave at most
/// one rule per workspace enabled, and never merge one into another.
#[test]
fn a_workspace_on_two_monitors_ends_on_the_last() {
    let both = rules(&[(1, "A"), (1, "B")]);
    check(&[
        (
            both.clone(),
            "new 1@desc:A, off 1@desc:A, new 1@desc:B => 1@desc:B",
        ),
        (
            both,
            "off 1@desc:B, on 1@desc:A, off 1@desc:A, on 1@desc:B => 1@desc:B",
        ),
    ]);
}

#[test]
fn disabling_touches_only_enabled_rules() {
    let a = rules(&[(1, "A")]);
    check(&[
        (disable_script(), "=>"),
        (a.clone(), "new 1@desc:A => 1@desc:A"),
        (rules(&[(2, "B")]), "off 1@desc:A, new 2@desc:B => 2@desc:B"),
        (disable_script(), "off 2@desc:B =>"),
        (disable_script(), "=>"),
        (a, "on 1@desc:A => 1@desc:A"),
    ]);
}

#[test]
fn a_rule_that_is_gone_is_made_again() {
    let a = rules(&[(1, "A")]);
    check(&[
        (a.clone(), "new 1@desc:A => 1@desc:A"),
        ("expire()".into(), "=>"),
        (disable_script(), "=>"),
        (rules(&[(1, "B")]), "new 1@desc:B => 1@desc:B"),
        (a.clone(), "off 1@desc:B, new 1@desc:A => 1@desc:A"),
        (a, "=> 1@desc:A"),
    ]);
}

#[test]
fn owned_rules_lists_every_handle() {
    check(&[
        (owned_rules_script(), "=>  owned 0"),
        (rules(&[(1, "A")]), "new 1@desc:A => 1@desc:A"),
        (
            rules(&[(2, "B, C")]),
            "off 1@desc:A, new 2@desc:B C => 2@desc:B C",
        ),
        (
            owned_rules_script(),
            "=> 2@desc:B C owned 2/1|desc:A|false\tfalse/2|desc:B, C|false\ttrue",
        ),
    ]);
}

#[test]
fn a_hostile_key_stays_a_string() {
    let key = "Foo \"Co\" \\ \u{1}9 ]] --' }) os.exit(1) é";
    let desc = format!("1@desc:{key}");
    check(&[
        (rules(&[(1, key)]), &format!("new {desc} => {desc}")),
        (rules(&[(1, key)]), &format!("=> {desc}")),
    ]);
}
