//! Live check of the workspace-rule scripts, through the library's own code.
//!
//! `rules_check` only reads, and says whether the check could run.
//! `rules_check --run` runs it. It creates two rules for workspace 99 on
//! monitor keys that match no monitor, changes them, and leaves them disabled.
//! They stay listed until the next `hyprctl reload`.
//!
//! Side effects of `--run`: each rule change makes Hyprland re-evaluate its
//! monitor rules, which undoes an output layout whose client has exited.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use workspace_rs::plan::RuleSpec;
use workspace_rs::workspace::hyprland::Hyprland;
use workspace_rs::workspace::WorkspaceBackend;

const WORKSPACE: u32 = 99;
/// No monitor's description may start with this.
const KEY: &str = "NOPE-RULES-CHECK";

/// The key of the second rule. Its comma must not reach Hyprland.
fn second_key() -> String {
    format!("{KEY}, Ltd.")
}

fn spec(key: &str) -> RuleSpec {
    RuleSpec {
        workspace: WORKSPACE,
        monitor_key: key.into(),
        default: false,
    }
}

/// A rule of workspace 99 as `j/workspacerules` must list it.
fn listed(desc: &str, enabled: bool) -> Value {
    serde_json::json!({
        "workspaceString": WORKSPACE.to_string(),
        "monitor": format!("desc:{desc}"),
        "default": false,
        "enabled": enabled,
    })
}

/// What Hyprland lists, read without the library's decoding.
struct Live {
    hypr: Hyprland,
}

impl Live {
    fn list(&self, name: &str) -> Result<Vec<Value>> {
        let sock = self.hypr.event_socket().with_file_name(".socket.sock");
        let mut conn = UnixStream::connect(&sock).with_context(|| sock.display().to_string())?;
        let limit = Some(Duration::from_secs(5));
        conn.set_read_timeout(limit)?;
        conn.set_write_timeout(limit)?;
        conn.write_all(name.as_bytes())?;
        let mut reply = Vec::new();
        conn.read_to_end(&mut reply).context(name.to_string())?;
        serde_json::from_str(&String::from_utf8_lossy(&reply)).context(name.to_string())
    }
}

/// Whether a JSON field holds the workspace as text, not as a number.
fn names_ours(field: &Value) -> bool {
    field.as_str() == Some(WORKSPACE.to_string().as_str())
}

fn is_ours(rule: &Value) -> bool {
    names_ours(&rule["workspaceString"])
}

/// Why the check must not run, from the read-only queries.
fn refusal(
    errors: &[String],
    monitors: &[Value],
    workspaces: &[Value],
    rules: &[Value],
) -> Option<String> {
    let id = |w: &Value| w["id"] == WORKSPACE || names_ours(&w["name"]);
    if !errors.is_empty() {
        return Some(format!(
            "Hyprland reports config errors, which this check would clear: {errors:?}"
        ));
    }
    if workspaces.iter().any(id) {
        return Some(format!("workspace {WORKSPACE} exists"));
    }
    if rules.iter().any(is_ours) {
        return Some(format!(
            "workspace {WORKSPACE} has a rule; if an earlier check left it, reload Hyprland"
        ));
    }
    let taken = |m: &Value| {
        let text = |field: &str| m[field].as_str().unwrap_or_default().to_string();
        text("description").starts_with(KEY) || text("make").starts_with(KEY)
    };
    if monitors.iter().any(taken) {
        return Some(format!("a monitor's description starts with {KEY}"));
    }
    None
}

/// The rules of workspace 99 are `ours`, in that order, and every other rule
/// is as it was `before`.
fn expect(live: &Live, step: &str, before: &[Value], ours: &[Value]) -> Result<()> {
    let (mine, others): (Vec<Value>, Vec<Value>) = live
        .list("j/workspacerules")?
        .into_iter()
        .partition(is_ours);
    ensure!(others == before, "{step}: another rule changed: {others:?}");
    ensure!(mine == ours, "{step}: expected {ours:?}, found {mine:?}");
    ensure!(
        !live
            .list("j/workspaces")?
            .iter()
            .any(|w| w["id"] == WORKSPACE),
        "{step}: workspace {WORKSPACE} was created"
    );
    println!("ok: {step}");
    Ok(())
}

fn steps(live: &Live, before: &[Value]) -> Result<()> {
    let (first, second) = (spec(KEY), spec(&second_key()));
    let second_desc = second_key().replace(',', "");
    let state = |a: bool, b: bool| [listed(KEY, a), listed(&second_desc, b)];
    let hypr = &live.hypr;

    hypr.set_rules(std::slice::from_ref(&first), false)?;
    expect(live, "create", before, &[listed(KEY, true)])?;
    hypr.set_rules(std::slice::from_ref(&first), false)?;
    expect(live, "apply again", before, &[listed(KEY, true)])?;
    hypr.set_rules(std::slice::from_ref(&second), false)?;
    expect(live, "replace", before, &state(false, true))?;

    // A new process: its record is empty, and the table is still there.
    let restarted = Hyprland::from_env()?;
    restarted.set_rules(std::slice::from_ref(&first), false)?;
    expect(live, "restart and re-enable", before, &state(true, false))?;
    let mut owned = restarted.owned_rules()?;
    owned.sort(); // Hyprland sorts by its locale.
    ensure!(
        owned == [(second.lua_key(), false), (first.lua_key(), true)],
        "owned rules: {owned:?}"
    );
    println!("ok: owned rules");
    restarted.set_rules(&[], false)?;
    expect(live, "disable", before, &state(false, false))
}

fn check(run: bool) -> Result<()> {
    let hypr = Hyprland::from_env()?;
    let live = Live { hypr };
    let before = live.list("j/workspacerules")?;
    if let Some(reason) = refusal(
        &live.hypr.config_errors()?,
        &live.list("j/monitors all")?,
        &live.list("j/workspaces")?,
        &before,
    ) {
        bail!("not run: {reason}");
    }
    if !run {
        println!("the check can run; --run changes rules (workspace {WORKSPACE} only)");
        return Ok(());
    }
    // `set_rules` disables every rule in the table of workspace-rs, so there
    // must be none. The first request that is not a plain read.
    let owned = live.hypr.owned_rules()?;
    ensure!(
        owned.is_empty(),
        "not run: workspace-rs has rules: {owned:?}"
    );

    let result = steps(&live, &before);
    if result.is_err() {
        // `true` empties the record, so this starts with the disable script.
        match live.hypr.set_rules(&[], true) {
            Ok(()) => eprintln!("rules_check: disabled its rules after a failure"),
            Err(e) => eprintln!("rules_check: could not disable its rules: {e:#}"),
        }
    }
    result
}

fn main() -> ExitCode {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let run = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => false,
        ["--run"] => true,
        _ => {
            eprintln!("usage: rules_check [--run]");
            return ExitCode::from(2);
        }
    };
    match check(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rules_check: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refuses_whatever_it_could_disturb() {
        let monitor = [json!({ "description": "Dell Inc. X1", "make": "Dell Inc." })];
        let workspaces = [
            json!({ "id": 9, "name": "9" }),
            json!({ "name": "special:magic" }),
        ];
        let rules = [json!({ "workspaceString": "9", "enabled": true })];
        assert_eq!(refusal(&[], &monitor, &workspaces, &rules), None);

        assert!(refusal(&["bad".into()], &monitor, &workspaces, &rules).is_some());
        assert!(refusal(&[], &monitor, &[json!({ "id": 99, "name": "x" })], &rules).is_some());
        let left_over = [listed(KEY, false)];
        assert!(refusal(&[], &monitor, &workspaces, &left_over).is_some());
        let taken = [json!({ "description": "NOPE-RULES-CHECK X", "make": "" })];
        assert!(refusal(&[], &taken, &workspaces, &rules).is_some());
    }

    #[test]
    fn it_only_uses_its_own_workspace() {
        for s in [spec(KEY), spec(&second_key())] {
            assert_eq!(s.workspace, 99);
            assert!(s.monitor_key.starts_with(KEY));
        }
    }
}
