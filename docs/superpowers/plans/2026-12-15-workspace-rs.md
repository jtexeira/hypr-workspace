# workspace-rs Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Rust daemon that applies a per-monitor-set group (layout over wlr-output-management, workspace rules and placement over Hyprland IPC) at startup, on hotplug, on lid change and on resume, configured by one TOML file.

**Architecture:** Pure core (`config`, `matcher`, `plan`, `save`) computes a target from a head snapshot and lid state. Four I/O threads (Wayland output manager, logind, Hyprland socket2, control socket) feed a daemon loop over an `mpsc` channel; the Wayland and logind threads bump a shared generation counter (behind one mutex with the lid state) the moment a topology event arrives. The daemon runs a phased apply sequence (layout → readiness → rules → moves → visible/focus) against traits so the loop is testable with fakes. The daemon is the only writer: `workspace-rs apply` asks it over a control socket and runs in-process only when no daemon is listening.

**Tech Stack:** Rust ≥ 1.89 (`rust-version`; developed with Fedora's 1.99.1), `wayland-client` 0.31, `wayland-protocols-wlr` 0.3 (`client`), `zbus` 6.6 (async API driven by `zbus::block_on`; 6.x has no blocking API), `toml` 1.2, `serde` 1.0 (`derive`), `serde_json` 1.0, `regex` 1.13, `regex-syntax` 0.8, `signal-hook` 0.4, `log` 0.4, `env_logger` 0.11, `thiserror` 2, `anyhow` 1, `tempfile` 3 (dev).

**Spec:** `docs/superpowers/specs/2026-12-15-hypr-workspace-design.md` (revision 5). Read it before any task; section names below refer to it.

## Global Constraints

- Binary, crate and config dir name: `workspace-rs`. Config path: `$XDG_CONFIG_HOME/workspace-rs/config.toml` (fallback `~/.config/workspace-rs/config.toml`).
- Distro-neutral (user decision 2026-12-15): the tool must build on any Linux with Rust ≥ 1.89 (Arch included) and be packageable later for several package managers. No Fedora- or machine-specific paths in the repo (no `.cargo/config.toml` toolchain pins, no `/usr/share/cargo` registry).
- Local toolchain on this Fedora laptop: rustup's 1.86 comes first in `PATH` and is too old. Every build/test command in this plan is written `cargo <cmd> --locked` and must be run as `RUSTC=/usr/bin/rustc /usr/bin/cargo <cmd> --locked` here (Task 1's first build runs without `--locked` to create `Cargo.lock`).
- Crates from crates.io (user decision 2026-12-15) at the Tech Stack versions or newer compatible ones, recorded in the committed `Cargo.lock`. No git/path dependencies, nothing that downloads at build time, no new dependency outside the Tech Stack list without asking the user. The build must stay vendorable (`cargo vendor` + `--locked`) for later RPM/distro packaging.
- System packages via `dnf` only. `sudo` needs the user: ask for it, never guess a password.
- No async runtime. Threads + `std::sync::mpsc`.
- Never leave zero enabled outputs (spec Lid, Apply sequence step 2).
- Rules the user's own Hyprland config creates are never touched; the tool only manages handles in `__workspace_rs.rules`.
- Commits: run `git pull --ff-only` before each commit (pull before editing if the tree must be clean); no `[skip ci]` (repo has no `.gitlab-ci.yml`); never push. Message style: imperative sentence, as in the existing history; end with `Co-Authored-By: Claude Code <noreply@anthropic.com>`.
- Test snippets name fixture helpers (`snap`, `home_snap`, `spec_cfg`, ...). Each task defines its helpers in its own test module from the data given in the snippet or its comment; the assertions and values are the requirement, the helper code is the implementer's.
- Test commands: one filter per `cargo test` call, or several filters after `--` (libtest accepts multiple), e.g. `cargo test --locked --lib -- config:: model::`.
- Spike steps that change the live Hyprland session (`hyprctl eval`, `reload`, `output create`) run only with the user present and after telling them what will change.

## Review Focus

1. **Two identical monitors on one regex alias in one group** (hot desk with two P2425HE): the daemon must pick the same assignment every time for the same connectors and log one warning, not fail. Test: Task 4 `ambiguous_assignment_is_deterministic_and_flagged`.
2. **A group's `mode` string that the monitor does not offer** (e.g. `2560x1440@144` on a 60 Hz panel): the screen must still light up. Decision: fall back to the head's preferred mode and add a warning. Test: Task 5 `unavailable_mode_falls_back_to_preferred`.
3. **Missing or broken config at daemon start**: the daemon must exit with a message naming the file and line, not panic. Test: Task 3 `missing_file_error_names_path` and `undefined_alias_error_has_line`.
4. **Hyprland gone while the daemon runs** (compositor restart, socket removed): the daemon exits non-zero so systemd and the next `hyprland.start` restart it. Test: Task 10 `backend_connection_error_ends_run_with_error`.
5. **Special and named workspaces** (negative ids, `special:magic`; Hyprland 0.57 JSON may omit `id` for them, so the backend drops entries without an `id` at decode time) on a monitor: never moved, never counted as "visible workspace outside the list". Test: Task 5 `special_and_named_workspaces_are_ignored`.

---

## File map

```
Cargo.toml, Cargo.lock
src/main.rs              CLI dispatch (daemon | save <name> | check | status | apply), -v
src/lib.rs               module declarations
src/model.rs             HeadInfo, Mode, Transform, Snapshot, head_key, is_internal_connector
src/config.rs            TOML model, parsing, validation with line numbers
src/matcher.rs           effective set, assignment, ranking
src/plan.rs              Target, HeadsTarget, RuleSpec, WsState, WsAction, layout stages, workspace actions
src/scale.rs             scales Hyprland keeps for a mode; how a scale is written
src/save.rs              capture group, winner check, TOML rendering
src/output/mod.rs        Wayland thread, OutputHandle (Outputs trait impl), apply + verify
src/output/tracker.rs    pure head tracker: protocol events → snapshots + topology flags
src/output/connect.rs    by_deadline: a socket connect that cannot hang the caller (Wayland, Hyprland IPC)
src/lid.rs               logind LidClosed + PrepareForSleep thread
src/notify.rs            org.freedesktop.Notifications; Notifier trait
src/workspace/mod.rs     WorkspaceBackend trait, IpcMonitor, WsState
src/workspace/lua.rs     Lua script generation (rules script with nil-guard preamble, disable-only script)
src/workspace/hyprland.rs  command socket client, socket2 event thread
src/events.rs            shared declarations: DaemonEvent, ApplyOutcome, Outputs, Shared (Task 7)
src/daemon.rs            Daemon, Reason, loop, debounce, generation checks, apply sequence, held settings
src/daemon/held_tests.rs the daemon on the real output thread and the fake compositor
src/control.rs           instance lock, control socket ($XDG_RUNTIME_DIR/workspace-rs.sock) server and client
tests/hyprland_fake_socket.rs   backend against a fake Unix socket server
examples/probe_output.rs        spike 3 protocol probe (kept as a debug tool)
docs/superpowers/spikes/2026-12-15-findings.md   spike results and decisions
systemd/workspace-rs.service, README.md
```

---

### Task 1: Toolchain, scaffold and vendorable build (spike 6, build half)

**Files:**
- Create: `Cargo.toml`, `src/main.rs`, `src/lib.rs`, `Cargo.lock` (generated)
- Modify: `.gitignore` (ensure `/target` is listed)

**Interfaces:**
- Produces: a crate `workspace_rs` (lib) + binary `workspace-rs`; empty modules declared in `lib.rs` as later tasks add them.

- [ ] **Step 1: Check the toolchain**

Run: `/usr/bin/rustc --version && /usr/bin/cargo --version`
Expected: 1.89 or newer (Fedora ships 1.99.x here). No crate packages are needed: crates come from crates.io.

- [ ] **Step 2: Confirm `/target` is in `.gitignore`** (it is, as `target`); no `.cargo/config.toml` is created.

- [ ] **Step 3: Write `Cargo.toml`**

`[package] name = "workspace-rs"`, `edition = "2021"`, `rust-version = "1.89"`, `license = "MIT"` (matches `LICENSE`), `description = "Monitor groups and workspace placement for Wayland compositors (Hyprland first)"`, `[lib] name = "workspace_rs"`, `[[bin]] name = "workspace-rs"`. Dependencies at these versions as minimums (the Fedora 44 versions, a known-good set): `wayland-client = "0.31.15"`, `wayland-protocols-wlr = { version = "0.3.12", features = ["client"] }`, `zbus = "6.6.0"` (6.x removed `blocking-api`; threads drive the async API with `zbus::block_on`), `toml = "1.2.3"`, `serde = { version = "1.0.229", features = ["derive"] }`, `serde_json = "1.0.154"`, `regex = "1.13.2"`, `regex-syntax = "0.8.12"`, `signal-hook = "0.4.6"`, `log = "0.4.34"`, `env_logger = "0.11.12"`, `thiserror = "2.0.21"`, `anyhow = "1.0.105"`; dev: `tempfile = "3.27"`. Step 4 confirms `zwlr_output_manager_v1` is generated at version 4 in `wayland-protocols-wlr` 0.3.12 (grep its bundled XML under `~/.cargo/registry/src/*/wayland-protocols-wlr-0.3.*/`); if not, stop and tell the user. `main.rs` prints usage and exits 2 for unknown subcommands.

- [ ] **Step 4: First build creates the lockfile**

Run: `cargo build`
Expected: `Finished`; `Cargo.lock` created.

- [ ] **Step 5: Locked build and smoke test**

Run: `cargo build --locked && ./target/debug/workspace-rs bogus; echo $?`
Expected: usage text, exit code `2`.

Packaging check: `V=$(mktemp -d) && cargo vendor --locked "$V/vendor" > "$V/config.toml" && cargo build --offline --locked --config "$V/config.toml" && rm -rf "$V"`
Expected: `Finished` with no network access needed. Record the result in the Task 1 report.

- [ ] **Step 6: Commit**

```bash
git pull --ff-only
git add Cargo.toml Cargo.lock src/
git commit -m "Scaffold workspace-rs crate"
```

---

### Task 2: Hyprland Lua and IPC spikes (spikes 1, 2, 4) — GATE

**Files:**
- Create: `spikes/hypr_lua_probe.sh`, `docs/superpowers/spikes/2026-12-15-findings.md`

**Interfaces:**
- Produces (in the findings doc, consumed by Tasks 8 and 10): the exact Lua for a validity check after reload; the exact move and focus commands; socket framing for `eval` and `[[BATCH]]`; the outcome of spike 1. (Superseded by the rulings recorded in the findings doc, rounds 10 to 12: outcome (C), so no validity check after reload and no `repl` in the apply path; one command per request, no `[[BATCH]]`; Tasks 8 and 10 consume the findings doc's "Apply sequence", "Disable-only script", "Rules script" and "Reads: JSON queries".)

The script uses `hyprctl` (allowed in spikes, not in the daemon) and workspace `99` plus a headless output so the user's real workspaces are not touched. Tell the user before running; it calls `hyprctl reload`.

- [ ] **Step 1: Write `spikes/hypr_lua_probe.sh`** that, printing each command and its output:
  1. `hyprctl output create headless SPIKE-1`, reads its description from `hyprctl -j monitors`.
  2. Spike 1a: `hyprctl eval '__workspace_rs = { rules = {} }'`, then `hyprctl eval 'return type(__workspace_rs)'` (or the 0.57 equivalent that prints a value; try `print` too).
  3. Spike 2: `hyprctl eval` creating `hl.workspace_rule({ workspace = "99", monitor = "desc:<headless desc>", default = true })` stored in `__workspace_rs.rules["99|desc:...|true"]`; `hyprctl workspacerules -j`; switch to workspace 99 and check `hyprctl -j workspaces` shows it on the headless output.
  4. Spike 1c: `set_enabled(false)` on the stored handle; `workspacerules -j`; `is_enabled()`; re-enable; `workspacerules -j`.
  5. Spike 2: move workspace 99 with both `hyprctl dispatch moveworkspacetomonitor 99 <connector>` and `hyprctl eval 'hl.dispatch(hl.dsp.workspace.move({...}))'` (try the argument shapes `{ workspace = "99", monitor = "<connector>" }` and positional); same for focus (`hl.dsp.focus`). Record which forms work.
  6. Spike 2 framing: send `eval return 1`, `j/monitors` and `[[BATCH]]dispatch ...;dispatch ...` directly to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` with `socat - UNIX-CONNECT:...` (install `socat` via dnf if missing); record the raw replies, including the per-command result format of a batch.
  7. Spike 1b + 4: in a second terminal `socat -U - UNIX-CONNECT:.../.socket2.sock | grep -i reload`; run `hyprctl reload`; record the event line; then check `type(__workspace_rs)`, whether rule `99` is still in `workspacerules -j`, and whether `set_enabled` on the surviving handle (if any) changes `workspacerules -j`.
  8. Cleanup: disable the handle, `hyprctl output remove SPIKE-1`.

- [ ] **Step 2: Run it with the user present**

Run: `bash spikes/hypr_lua_probe.sh 2>&1 | tee /tmp/claude-spike12.log` (scratchpad path if available)
Expected: every step prints output; the headless output is removed at the end.

- [ ] **Step 3: Write the findings doc** with one section per spike: commands, raw output, and the decision. For spike 1 classify the reload outcome as exactly one of the spec's Rule ownership outcomes: (A) table and rules survive with working handles; (B) table survives, rules cleared; (C) both gone; (D) rules survive, table gone → STOP; (E) globals do not persist between evals → STOP. Write the validity-check Lua that tells (A) from (B), and the move/focus commands that worked.

- [ ] **Step 4: Gate**

Continue only if all of these hold, otherwise stop, report to the user and send the design back for revision:
  - spike 1 outcome is (A), (B) or (C), and for (A)/(B) the findings doc gives a validity-check Lua expression that returns a value telling them apart, with the observed output for both cases (or the reason only one could be observed);
  - a Lua expression evaluated through `eval` returns a value readable from the socket reply (needed for the validity check and `status`);
  - at least one move command and one show/focus command each produce the observed result in `hyprctl -j workspaces` / `-j monitors`, and their success reply text is recorded;
  - the batch reply format lets each command's result be told apart, or the findings doc says to send one command per request.

- [ ] **Step 5: Commit**

```bash
git pull --ff-only
git add spikes/hypr_lua_probe.sh docs/superpowers/spikes/2026-12-15-findings.md
git commit -m "Record Hyprland Lua and IPC spike results"
```

---

### Task 3: Shared model and config parsing/validation

**Files:**
- Create: `src/model.rs`, `src/config.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Produces (`model.rs`):
  - `pub struct Mode { pub width: i32, pub height: i32, pub refresh_mhz: i32, pub preferred: bool }`
  - `pub enum Transform { Normal, R90, R180, R270, Flipped, Flipped90, Flipped180, Flipped270 }` with `from_config(&str|i64) -> Option<Self>` accepting `0, 90, 180, 270, "flipped", "flipped-90", "flipped-180", "flipped-270"`, and `to_wl` / `from_wl` for the protocol enum.
  - `pub struct HeadInfo { pub connector: String, pub key: String, pub enabled: bool, pub current_mode: Option<Mode>, pub modes: Vec<Mode>, pub position: (i32, i32), pub scale: f64, pub transform: Transform }`
  - `pub struct Snapshot { pub heads: Vec<HeadInfo> }` (sorted by connector)
  - `pub fn head_key(make: &str, model: &str, serial: Option<&str>) -> String` (empty serial = none)
  - `pub fn is_internal_connector(connector: &str) -> bool` (`eDP` or `LVDS` prefix)
- Produces (`config.rs`):
  - `pub enum Pattern { Exact(String), Regex { source: String, re: regex::Regex, min_len: usize } }` with `pub fn matches(&self, key: &str) -> bool` (used by `matcher.rs`; regex anchored: compile as `^(?:src)$`)
  - `pub struct Alias { pub pattern: Pattern, pub internal: bool }`
  - `pub enum ModeSpec { Preferred, Exact { width: i32, height: i32, refresh_mhz: Option<i32> } }`
  - `pub struct OutputCfg { pub monitor: String, pub enabled: bool, pub mode: ModeSpec, pub position: (i32, i32), pub scale: f64, pub transform: Transform, pub workspaces: Vec<u32> }`
  - `pub struct Group { pub name: String, pub outputs: Vec<OutputCfg> }`
  - `pub struct Settings { pub debounce_ms: u64, pub verify_timeout_ms: u64, pub ready_timeout_ms: u64 }` defaults `1000, 2000, 2000`, from an optional `[settings]` table
  - `pub struct Config { pub monitors: BTreeMap<String, Alias>, pub groups: Vec<Group>, pub settings: Settings }`
  - `pub struct ConfigError { pub path: Option<PathBuf>, pub line: Option<usize>, pub message: String }` (Display: `path:line: message`)
  - `pub fn parse(text: &str) -> Result<Config, Vec<ConfigError>>`, `pub fn load(path: &Path) -> Result<Config, Vec<ConfigError>>`, `pub fn default_path() -> PathBuf`

Alias syntax per spec: plain string = exact; table with `desc` (exact) or `regex`, plus optional `internal = true`. Line numbers: TOML syntax errors from `toml::de::Error::span()`; semantic errors via `toml::Spanned` on `monitor`, group `name` and `regex` fields, converted from byte offset to 1-based line. Regex `min_len` = `regex_syntax::parse(src)?.properties().minimum_len().unwrap_or(0)`.

- [ ] **Step 1: Write the failing tests** (in `config.rs` `#[cfg(test)]`, plus `model.rs` for `head_key`)

```rust
#[test] fn head_key_omits_missing_serial() {
    assert_eq!(head_key("Lenovo Group Limited", "0x40A9", None), "Lenovo Group Limited 0x40A9");
    assert_eq!(head_key("Lenovo Group Limited", "0x40A9", Some("")), "Lenovo Group Limited 0x40A9");
    assert_eq!(head_key("Dell Inc.", "DELL S2722DC", Some("ABC1234")), "Dell Inc. DELL S2722DC ABC1234");
}
#[test] fn parses_spec_example() { // the spec's Config example verbatim, as a const
    let c = parse(SPEC_EXAMPLE).unwrap();
    assert_eq!(c.groups.len(), 2);
    assert_eq!(c.groups[0].outputs[0].workspaces, vec![1, 2, 3]);
    assert_eq!(c.groups[0].outputs[1].transform, Transform::R90);
    assert!(matches!(c.groups[0].outputs[0].mode, ModeSpec::Preferred));
    assert_eq!(c.settings.debounce_ms, 1000);
}
#[test] fn regex_alias_is_anchored_with_min_len() {
    let c = parse(SPEC_EXAMPLE).unwrap();
    let p = &c.monitors["office-dell"].pattern;
    assert!(p.matches("Dell Inc. DELL P2425HE 6DQV004"));
    assert!(!p.matches("XDell Inc. DELL P2425HE 6DQV004"));
    assert!(matches!(p, Pattern::Regex { min_len: 23, .. }));
}
#[test] fn mode_string_parses() { /* "2560x1440@59.95" → Exact{2560,1440,Some(59950)}; "1920x1080" → refresh None */ }
#[test] fn undefined_alias_error_has_line() {
    let errs = parse("[monitors]\na = \"A\"\n[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"nope\"\nposition = [0,0]\n").unwrap_err();
    assert!(errs.iter().any(|e| e.line == Some(6) && e.message.contains("nope")));
}
#[test] fn missing_file_error_names_path() {
    let errs = load(Path::new("/nonexistent/workspace-rs.toml")).unwrap_err();
    assert!(errs[0].to_string().contains("/nonexistent/workspace-rs.toml"));
}
#[test] fn validation_rejects_each_spec_case() {
    // one sub-case per spec Validation bullet, each asserting one error mentioning it:
    // duplicate workspace in a group; unknown transform (45); group with zero outputs;
    // two groups with the same alias set; invalid regex ("("); workspaces on enabled=false output;
    // every output disabled.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --locked --lib -- config:: model::`
Expected: FAIL (unresolved items).

- [ ] **Step 3: Implement `model.rs` and `config.rs`** with the signatures above. Parse into raw serde structs, then validate into `Config`, collecting all errors.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --locked --lib -- config:: model::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git pull --ff-only
git add src/model.rs src/config.rs src/lib.rs
git commit -m "Add config model, parsing and validation"
```

---

### Task 4: Matcher (effective set, assignment, ranking)

**Files:**
- Create: `src/matcher.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Config`, `Alias`, `Pattern`, `HeadInfo`, `Snapshot`, `is_internal_connector`.
- Produces:
  - `pub fn is_internal(head: &HeadInfo, cfg: &Config) -> bool` (connector prefix, or any alias with `internal = true` matching the key)
  - `pub fn effective_set<'a>(snap: &'a Snapshot, cfg: &Config, lid_closed: bool) -> Vec<&'a HeadInfo>`
  - `pub struct Match { pub group: usize, pub assignment: Vec<(usize, String)>, pub ambiguous: bool, pub tied_with: Vec<usize> }` — `assignment[i] = (output index, connector)`
  - `pub fn select(cfg: &Config, effective: &[&HeadInfo]) -> Option<Match>`
  - `pub fn specificity(cfg: &Config, group: &Group) -> (usize, usize)` — (exact alias count, sum of regex `min_len`)

Assignment algorithm (spec Matching): heads sorted by connector; enumerate permutations of heads against outputs in file order; first valid permutation wins; `ambiguous = true` if a second valid permutation exists. Ranking: higher `specificity` tuple wins; remaining tie → lowest group index, others in `tied_with`.

- [ ] **Step 1: Write the failing tests** (helper `head(connector, key)` builds an enabled `HeadInfo`)

```rust
#[test] fn lid_closed_with_external_drops_panel() {
    let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
    assert_eq!(connectors(effective_set(&s, &cfg(), true)), ["DP-2"]);
    assert_eq!(connectors(effective_set(&s, &cfg(), false)), ["DP-2", "eDP-1"]);
}
#[test] fn lid_closed_panel_only_keeps_panel() {
    let s = snap(&[("eDP-1", LAPTOP)]);
    assert_eq!(connectors(effective_set(&s, &cfg(), true)), ["eDP-1"]);
}
#[test] fn exact_group_beats_regex_beats_catch_all() {
    // groups in file order: "any" = laptop + {regex=".*"}, "office" = laptop + office-dell regex,
    // "desk-3" = laptop + exact "Dell Inc. DELL P2425HE 6DQV004"
    let s = snap(&[("eDP-1", LAPTOP), ("DP-1", "Dell Inc. DELL P2425HE 6DQV004")]);
    assert_eq!(group_name(select(&ranked_cfg(), &all(&s))), "desk-3");
    let s2 = snap(&[("eDP-1", LAPTOP), ("DP-1", "Dell Inc. DELL P2425HE ZZZ")]);
    assert_eq!(group_name(select(&ranked_cfg(), &all(&s2))), "office");
    let s3 = snap(&[("eDP-1", LAPTOP), ("HDMI-A-1", "Samsung Electric Company C27 X")]);
    assert_eq!(group_name(select(&ranked_cfg(), &all(&s3))), "any");
}
#[test] fn count_mismatch_is_no_match() {
    let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]); // home group needs 3
    assert!(select(&home_only_cfg(), &all(&s)).is_none());
}
#[test] fn ambiguous_assignment_is_deterministic_and_flagged() {
    // one group: two outputs both alias office-dell regex, positions [0,0] and [1920,0]
    let s = snap(&[("DP-2", "Dell Inc. DELL P2425HE B"), ("DP-1", "Dell Inc. DELL P2425HE A")]);
    let m = select(&twin_cfg(), &all(&s)).unwrap();
    assert!(m.ambiguous);
    assert_eq!(m.assignment, vec![(0, "DP-1".into()), (1, "DP-2".into())]);
}
#[test] fn equal_specificity_tie_goes_to_file_order() { /* two groups both laptop + ".*": group 0 wins, tied_with == [1] */ }
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- matcher::` → FAIL.
- [ ] **Step 3: Implement** the signatures above.
- [ ] **Step 4: Run to verify pass** — same command → PASS.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/matcher.rs src/lib.rs`, `git commit -m "Add group matcher with assignment and ranking"`.

---

### Task 5: Plan (target state, layout stages, rules, workspace actions)

**Files:**
- Create: `src/plan.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Config`, `Snapshot`, `HeadInfo`, `Mode`, `Transform`, `matcher::{effective_set, select, is_internal, Match}`.
- Produces:
  - `#[derive(Clone, PartialEq, Debug)] pub enum HeadTarget { Enabled { mode: Mode, position: (i32, i32), scale: f64, transform: Transform }, AsIs { corner: (i32, i32) }, Disabled }` with `pub fn is_on(&self) -> bool` — `AsIs` = on, and nothing is set: only without a group, for a head in a mode that it does not list. `corner` is its left x and bottom y, estimated from its fallback mode, for `place_below`
  - `pub type HeadsTarget = BTreeMap<String, HeadTarget>` (connector → target; always every connected head)
  - `#[derive(Clone, PartialEq, Eq, Hash, Debug, Ord, PartialOrd)] pub struct RuleSpec { pub workspace: u32, pub monitor_key: String, pub default: bool }` with `pub fn lua_key(&self) -> String` = `format!("{}|desc:{}|{}", workspace, monitor_key, default)`
  - `pub struct Target { pub heads: HeadsTarget, pub matched: Option<Match>, pub group_name: Option<String>, pub unknown_set: Option<String>, pub rules: Vec<RuleSpec>, pub placement: Vec<(u32, String)>, pub lists: BTreeMap<String, Vec<u32>>, pub warnings: Vec<String> }` — `placement` = (workspace, connector) for every listed workspace; `lists` = connector → listed workspaces in config order
  - `pub fn compute_target(cfg: &Config, snap: &Snapshot, lid_closed: bool) -> Target`
  - `pub fn head_matches(head: &HeadInfo, t: &HeadTarget) -> bool` (scale compared with a 1/256 tolerance: the protocol carries scale as `wl_fixed`, so a clean scale such as 1.6 comes back as 1.6015625; clean scales are 1/120 apart, so this stays unambiguous)
  - `pub fn layout_stages(snap: &Snapshot, target: &HeadsTarget) -> Vec<HeadsTarget>` — `[]` if every head matches, and also when the target enables no head (nothing can be lit: the layout is skipped); `[full]` normally; `[stage_a, full]` when no head is enabled both now and in the target. `stage_a` = target's enabled heads enabled, currently enabled heads kept at their live state, others as live. Known limits (Task 5 review): a currently enabled head with no modes, or on a mode missing from its list, is not kept exactly, so stage A may switch it to its fallback mode or disable it; a disabled head reports position (0, 0), scale 1 and no transform, so a head that is re-enabled without a group's settings goes below the other enabled heads (`place_below`) at scale 1 and no transform, not where it was. The README lists both.
  - `pub struct WsState { pub workspaces: Vec<(i64, String)>, pub visible: BTreeMap<String, i64>, pub focused_monitor: Option<String> }` (id, connector)
  - `#[derive(Clone, PartialEq, Debug)] pub enum WsAction { Move { workspace: u32, connector: String }, Show { workspace: u32, connector: String }, FocusMonitor { connector: String } }`
  - `pub fn move_actions(target: &Target, ws: &WsState) -> Vec<WsAction>` — phase 5, from the state read after layout
  - `pub fn show_actions(target: &Target, ws_after_moves: &WsState, focus_connector: Option<&str>) -> Vec<WsAction>` — phase 6, from the state re-read after the moves; `focus_connector` = the connector that now carries the key that had focus before the apply (the daemon resolves it)

Rules (spec Rule ownership, Apply sequence): enabled outputs of the matched group give one `RuleSpec` per listed workspace, `default = true` only on the first; `monitor_key` = key of the assigned head. No match → `rules` empty, external heads' targets = live state (`AsIs` for a head without a known mode, which `head_matches` accepts whenever the head is on), panel per policy, `unknown_set = Some(<effective keys sorted, joined by " + ">)`, warning `"no group for: <unknown_set>"`. Panel policy and never-zero per spec Lid. Mode resolution: `Preferred` → the head's preferred mode (else current); `Exact` → same width/height and refresh within 500 mHz of the given (closest wins; no refresh → highest); none → preferred + warning. `move_actions`: `Move` for each placement whose workspace exists on another connector, in placement order. `show_actions`: `Show` first listed workspace on each connector whose visible workspace (positive ids only) is not in its list, in connector order; then `FocusMonitor` on `focus_connector` if given and enabled in the target. Ids ≤ 0 (special, named) are ignored everywhere.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn home_group_targets_and_rules() {
    let t = compute_target(&spec_cfg(), &home_snap(), false);
    assert_eq!(t.group_name.as_deref(), Some("home"));
    assert_eq!(t.heads["DP-3"], HeadTarget::Enabled { mode: mode(1920,1080,60000), position: (-1080,0), scale: 1.0, transform: Transform::R90 });
    assert_eq!(t.rules[0], RuleSpec { workspace: 1, monitor_key: HOME_DELL.into(), default: true });
    assert_eq!(t.rules[1], RuleSpec { workspace: 2, monitor_key: HOME_DELL.into(), default: false });
}
#[test] fn lid_closed_panel_disabled_in_same_target() {
    let t = compute_target(&spec_cfg(), &hotdesk_snap(), true); // eDP-1 + office dell; hot-desk needs laptop → no match with lid closed
    assert_eq!(t.heads["eDP-1"], HeadTarget::Disabled);
    assert!(t.rules.is_empty());
}
#[test] fn no_match_keeps_externals_live_and_warns() {
    let s = snap_with_unknown(); // eDP-1 + Samsung on HDMI-A-1 at (100,0)
    let t = compute_target(&spec_cfg(), &s, false);
    assert!(t.matched.is_none());
    assert_eq!(t.heads["HDMI-A-1"], live_target(&s, "HDMI-A-1"));
    assert!(t.warnings.iter().any(|w| w.starts_with("no group for: ")));
}
#[test] fn never_zero_outputs_keeps_panel_on() {
    let s = snap_lid_external_disabled(); // eDP-1 enabled, DP-2 connected but disabled, unknown → no match
    let t = compute_target(&spec_cfg(), &s, true);
    assert!(matches!(t.heads["eDP-1"], HeadTarget::Enabled { .. }));
    assert!(!t.warnings.is_empty());
}
#[test] fn two_stages_when_no_head_stays_enabled() {
    let s = snap_panel_only_enabled_with_external(); // eDP-1 on, DP-2 off
    let full = btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(0, 0))]);
    let stages = layout_stages(&s, &full);
    assert_eq!(stages.len(), 2);
    assert!(matches!(stages[0]["eDP-1"], HeadTarget::Enabled { .. }));
    assert_eq!(stages[0]["DP-2"], enabled_at(0, 0));
    assert_eq!(stages[1], full);
}
#[test] fn no_stage_when_layout_already_correct() { /* layout_stages(snap, target_equal_to_snap) is empty */ }
#[test] fn unavailable_mode_falls_back_to_preferred() {
    // group asks "2560x1440@144"; head offers only 2560x1440@59951 (preferred)
    let t = compute_target(&cfg_with_mode("2560x1440@144"), &home_snap(), false);
    assert!(matches!(&t.heads["DP-2"], HeadTarget::Enabled { mode, .. } if mode.refresh_mhz == 59951));
    assert!(t.warnings.iter().any(|w| w.contains("2560x1440@144")));
}
#[test] fn moves_from_state_after_layout() {
    let ws = WsState { workspaces: vec![(1, "DP-3".into()), (7, "DP-2".into())],
                       visible: btree([("DP-2", 7), ("DP-3", 1)]), focused_monitor: Some("DP-3".into()) };
    assert_eq!(move_actions(&home_target(), &ws), vec![WsAction::Move { workspace: 1, connector: "DP-2".into() }]);
}
#[test] fn shows_from_state_after_moves() {
    // after the move Hyprland shows 1 on DP-2 and DP-3 fell back to 7's neighbour 8
    let after = WsState { workspaces: vec![(1, "DP-2".into()), (7, "DP-2".into()), (8, "DP-3".into())],
                          visible: btree([("DP-2", 1), ("DP-3", 8)]), focused_monitor: Some("DP-2".into()) };
    assert_eq!(show_actions(&home_target(), &after, Some("DP-3")), vec![
        WsAction::Show { workspace: 4, connector: "DP-3".into() },   // no redundant Show 1 on DP-2
        WsAction::FocusMonitor { connector: "DP-3".into() },
    ]);
}
#[test] fn missing_workspace_gets_rule_but_no_move() { /* ws 5 listed, absent from WsState → no Move for 5, rule present */ }
#[test] fn special_and_named_workspaces_are_ignored() {
    // WsState has (-98, "DP-2") visible on DP-2 and (-1337, "DP-3"): no Move or Show mentions them,
    // and a special workspace visible on DP-2 does not trigger Show on DP-2 by itself
}
```

(`shows_from_state_after_moves`: DP-2 already shows a listed workspace, so no `Show` there; DP-3 shows 8, not in [4, 5], so `Show 4`; workspace 4 need not exist, Hyprland creates it.)

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- plan::` → FAIL.
- [ ] **Step 3: Implement** the signatures above.
- [ ] **Step 4: Run to verify pass** — PASS.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/plan.rs src/lib.rs`, `git commit -m "Add target state, layout stages and workspace action planning"`.

---

### Task 6: Protocol probe (spike 3) and head tracker — GATE

**Files:**
- Create: `src/output/tracker.rs`, `src/output/mod.rs` (module skeleton only), `examples/probe_output.rs`
- Modify: `src/lib.rs`, `docs/superpowers/spikes/2026-12-15-findings.md`

**Interfaces:**
- Consumes: `HeadInfo`, `Mode`, `Transform`, `Snapshot`, `head_key`.
- Produces (`tracker.rs`, pure, no Wayland types):
  - `pub enum HeadEv { New(u32), Name(u32, String), Make(u32, String), Model(u32, String), Serial(u32, String), Enabled(u32, bool), CurrentMode(u32, u32), Mode(u32 /*head*/, u32 /*mode id*/), ModeSize(u32, i32, i32), ModeRefresh(u32, i32), ModePreferred(u32), Position(u32, i32, i32), Transform(u32, Transform), Scale(u32, f64), Finished(u32), Done(u32 /*serial*/) }`
  - `pub struct Tracker` with `pub fn new() -> Self`, `pub fn feed(&mut self, ev: HeadEv) -> Feed`, `pub fn pending_topology(&self) -> bool` (true between a `New`/`Finished` and the next `Done`)
  - `pub enum Feed { Nothing, TopologyNow, Done(TrackerOut) }` — `TopologyNow` is returned on the `New` or `Finished` event itself, so the caller can bump the generation the moment the event arrives
  - `pub struct TrackerOut { pub snapshot: Snapshot, pub topology: bool, pub serial: u32 }` — on `Done`; `topology = true` when a head was created or finished since the previous `Done`

`probe_output.rs` binds `zwlr_output_manager_v1`, feeds a `Tracker`, prints each snapshot (connector, key, enabled, mode, position, scale, transform). With `--nudge <connector>` it applies one configuration naming every head with their live state except `<connector>` moved by +10 px in x, prints every event with a timestamp (`done`, `succeeded`, `failed`, `cancelled`), then opens a second manager binding and prints its first snapshot, then restores the original position the same way.

- [ ] **Step 1: Write the failing tracker tests**

```rust
#[test] fn done_emits_snapshot_with_key() {
    let mut t = Tracker::new();
    assert!(matches!(t.feed(New(1)), Feed::TopologyNow));
    assert!(t.pending_topology());
    for e in [Name(1, "DP-2".into()), Make(1, "Dell Inc.".into()), Model(1, "DELL S2722DC".into()),
              Serial(1, "ABC1234".into()), Enabled(1, true), Position(1, 0, 0), Scale(1, 1.0)] { assert!(matches!(t.feed(e), Feed::Nothing)); }
    let Feed::Done(out) = t.feed(Done(7)) else { panic!() };
    assert!(!t.pending_topology());
    assert_eq!(out.snapshot.heads[0].key, "Dell Inc. DELL S2722DC ABC1234");
    assert!(out.topology);
    assert_eq!(out.serial, 7);
}
#[test] fn property_change_is_not_topology() { /* after first Done, Position(1, 10, 0) + Done → topology == false */ }
#[test] fn finished_then_new_same_connector_is_topology() { /* Finished(1) → TopologyNow; New(2) Name(2,"DP-2")... → TopologyNow; Done → topology == true, one head */ }
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- output::tracker` → FAIL.
- [ ] **Step 3: Implement `Tracker`**, then `examples/probe_output.rs` using `wayland_client` (`Connection::connect_to_env`, registry `Dispatch`, `zwlr_output_manager_v1` v4, head/mode `Dispatch` impls translating to `HeadEv`).
- [ ] **Step 4: Run tracker tests** — PASS.
- [ ] **Step 5: Run the probe with the user present** (it nudges a headless output, not a real monitor)

```bash
hyprctl output create headless SPIKE-3
cargo run --locked --example probe_output -- --nudge SPIKE-3   # name as printed in the snapshot
hyprctl output remove SPIKE-3
```

Also, with the user, unplug and replug one external monitor while `probe_output` (no flags) runs, and record whether a `finished` + new head appears.

- [ ] **Step 6: Record spike 3 in the findings doc**: make/model/serial values per head; whether `done` arrives before `succeeded`; whether the applying manager sends a later `done`; whether the second binding's first snapshot shows the nudged position (acceptance); replug behaviour. Add a `--reject <connector>` probe run that requests a mode the headless output does not have and one with a stale serial, and record the replies (`failed`/`cancelled`/`succeeded`) and whether the head state rolled back. Gate: stop and report to the user if (a) the second binding does not show the applied state, or (b) make/model/serial do not arrive. A `failed` apply without rollback does not stop the build: stage A never disables a head, so a failed stage A cannot remove an output; record it as a known limit in the findings doc.

- [ ] **Step 7: Commit** — `git pull --ff-only`, add `src/output/ src/lib.rs examples/probe_output.rs docs/superpowers/spikes/`, `git commit -m "Add head tracker and output-management probe with spike results"`.

---

### Task 7: Output thread (apply, two stages, verification, generation checkpoint)

**Files:**
- Create: `src/events.rs`
- Modify: `src/output/mod.rs`, `src/lib.rs` (declare `events`, `output`)
- Test: `src/output/mod.rs` (unit tests on the pure logic); live check via `examples/probe_output.rs`

**Interfaces:**
- Consumes: `Tracker`, `Feed`, `TrackerOut`, `Snapshot`, `HeadsTarget`, `HeadTarget`, `plan::head_matches`.
- Produces (`events.rs`, complete; later tasks use these exact declarations):
  - `pub enum DaemonEvent { Topology, Lid(bool), Resume, HyprReloaded, Sighup, Explicit(std::sync::mpsc::Sender<Result<(), String>>), Fatal(String) }`
  - `#[derive(Debug, Clone, PartialEq)] pub enum ApplyOutcome { Verified, Mismatch(Snapshot), Timeout, Cancelled, Failed, Stale }`
  - `pub enum Unread { Unsettled, Unannounced }` — why there is no snapshot; `pub enum Release { Forget, Reset(BTreeSet<String>) }` — the two forms of a release (spec "Held settings"); a reset is told which connectors are panels, because the config decides that too; `pub enum Released { Clear, KeptOn, Unconfirmed, NotDone }` — what came of it
  - `pub trait Outputs { fn snapshot(&self) -> Result<Snapshot, Unread>; fn apply(&self, heads: &HeadsTarget, shown: Option<&Snapshot>, run_gen: u64) -> ApplyOutcome; fn release(&self, how: &Release, run_gen: u64) -> Released; }` — `snapshot()` is a blocking fresh read (ruling after spike 3); it returns `Unsettled` while the persistent tracker has `pending_topology()` and when the read fails or times out, and `Unannounced` when nothing is under way but the read's set of connectors differs from the persistent tracker's. With `shown`, a head that already shows its target there gets a bare `enable_head`. `release` returns `NotDone` when it was not done to the end; a head set that changed meanwhile moves the generation
  - `#[derive(Clone, Default)] pub struct Shared(Arc<Mutex<SharedState>>)`, `#[derive(Default)] struct SharedState { generation: u64, lid_closed: bool, reloads: u64 }`. Methods: `pub fn generation(&self) -> u64`; `pub fn lid_closed(&self) -> bool`; `pub fn note_reload(&self) -> u64` (reloads += 1; does not bump the generation); `pub fn reloads(&self) -> u64`; `pub fn bump(&self) -> u64` (generation += 1 under the lock); `pub fn set_lid(&self, closed: bool) -> u64` (stores the lid and bumps the generation in the same critical section); `pub fn coherent<O: Outputs>(&self, outputs: &O) -> Result<(u64, Snapshot, bool), Unread>`: lock → read `(g1, lid)` → unlock; `read = outputs.snapshot()`; lock → read `g2`; `g1 != g2` → `Err(Unsettled)`, whatever the read gave; else `(g1, read?, lid)`. Because lid and generation change together, a lid read with `g1` always belongs to `g1`. Writers update their own state, call `bump`/`set_lid`, then send the event. Nothing else writes the lid; queued `Lid` events only mark the daemon dirty.
- Produces (`output/mod.rs`):
  - `pub struct OutputHandle` implementing `events::Outputs`
  - `pub fn spawn(shared: Shared, events: Sender<DaemonEvent>, verify_timeout: Duration) -> anyhow::Result<OutputHandle>` — returns after the first `Done` so `snapshot()` is valid; the heads found before that first `Done` neither move the generation nor send `DaemonEvent::Topology`, because the daemon's startup run covers them. The same holds for every connection that replaces it
  - `fn read_heads(timeout: Duration) -> anyhow::Result<Snapshot>` — opens a new Wayland connection, binds the manager read-only, collects heads in its own `Tracker` until the first `Done`, then drops the connection. The timeout covers the whole call, connecting included. Used by `snapshot()` and by verification
  - `pub enum Role { Persistent, Verify }` and `fn on_feed(role: Role, feed: &Feed, shared: &Shared) -> bool` — pure: bumps the generation and returns true (send `Topology`) only for `Role::Persistent` + `Feed::TopologyNow`
  - `fn config_entries(snap: &Snapshot, heads: &HeadsTarget) -> Result<Vec<(String, HeadTarget)>, String>` — pure; errors if any connected head is missing from `heads` (never send `unconfigured_head`)

Behaviour (spec Apply sequence step 2, Triggers): the thread owns the connection and dispatches events continuously (poll the Wayland fd and a request channel; use `calloop`-free loop: `conn.prepare_read()` + `poll(2)` on the fd and an `eventfd`/pipe woken by the request sender). Persistent manager: on `Feed::TopologyNow`, `on_feed` bumps the generation immediately and the thread sends `DaemonEvent::Topology`; on `Feed::Done` it updates its set of connectors and mode objects, and sends nothing. **Its snapshot is never used as live state**: spike 3 showed that it stays stale after an apply (findings, "What this means for Task 7"). `OutputHandle::snapshot()` runs `read_heads` instead. A head's mode proxies and their entries in any id map are removed when the head finishes, because Hyprland reuses protocol ids. `apply(heads, run_gen)`: immediately before creating the configuration (and again after all `enable_head` requests, just before the first `disable_head`; Hyprland acts on `disable_head` without waiting for `apply()`, so nothing may come between that check, the `disable_head` requests and `apply()`), if `shared.generation() != run_gen` or `pending_topology()`, destroy any half-built configuration and return `ApplyOutcome::Stale`; create configuration, `enable_head`/`disable_head` per `config_entries`, set mode (by matching width, height and refresh to one of the head's mode objects, the preferred one first when several match; no match → destroy the configuration and return `Failed`, never send a custom mode), position, transform, scale; `apply()`. On `succeeded`: call `read_heads(verify_timeout)` (its tracker never touches `shared` or `events`) and compare every head with `head_matches` → `Verified` or `Mismatch(snapshot)`; the read fails or times out → `Timeout`. `failed` → `Failed`; `cancelled` → `Cancelled`. No result within `verify_timeout` (Hyprland answers only after it renders a frame, so this can happen with the screens off): call `read_heads` anyway; every head matches → `Verified`, otherwise → `Timeout`. While it waits for a result the thread keeps dispatching the persistent connection, so topology events still bump the generation; a bump after the configuration was sent does not change the outcome, because the daemon checks the generation after every blocking call. Only the persistent manager ever creates configurations.

`FALLBACK`: `Tracker::snapshot()` leaves out a head named `FALLBACK` without make and model, for both roles, so the connector comparison still works. Its end is no topology event; its start is one, because the name comes only after the `head` event.

Release (spec "Held settings", spike 6): `release(how, run_gen)` runs on the output thread, after the same checks as an apply. `replace` opens a `Verify` connection that watches the heads, closes the persistent connection, opens the next one, and does a roundtrip on it before anything is applied, so that the compositor has seen the old one close. If the watching connection saw a head come or go, or the monitors (connector and key) are not the ones from before, the generation moves and `Topology` is sent; otherwise nothing happens. `Forget` is one `replace`. `Reset(panels)` is `replace`, a stale check, and a configuration with a bare `enable_head` for the first head that is on and no panel, or for every panel that is on if there is no such head (the others are left out: the rules decide about them, and `disable_head` would hold them off). With no head on there is nothing to send. No `succeeded` in time → `Unconfirmed`, with the connection kept. Then a fresh read: if a head is on that was not named, another `replace` → `Clear`; otherwise the connection is kept → `KeptOn`. Each `replace` has 5 s. A connection that cannot be replaced ends the thread with `Fatal`, like a lost one.

- [ ] **Step 1: Write failing tests for `config_entries`, `on_feed` and `Shared::coherent`**

```rust
#[test] fn entries_cover_every_head() {
    let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
    let e = config_entries(&s, &btree([("eDP-1", HeadTarget::Disabled), ("DP-2", enabled_at(0, 0))])).unwrap();
    assert_eq!(e.len(), 2);
}
#[test] fn entries_reject_missing_head() {
    let s = snap(&[("eDP-1", LAPTOP), ("DP-2", HOME_DELL)]);
    assert!(config_entries(&s, &btree([("DP-2", enabled_at(0, 0))])).is_err());
}
#[test] fn verification_binding_never_bumps_generation() {
    let sh = Shared::default();
    assert!(!on_feed(Role::Verify, &Feed::TopologyNow, &sh));
    assert_eq!(sh.generation(), 0);
    assert!(on_feed(Role::Persistent, &Feed::TopologyNow, &sh));
    assert_eq!(sh.generation(), 1);
}
#[test] fn coherent_rejects_pending_or_moving_state() {
    // FakeOutputs whose snapshot() calls sh.set_lid(true) once (a writer racing the read) → coherent() is Err(Unsettled),
    // also when the read itself said Unannounced; any other Err is passed on; stable → Ok((g, snap, lid)) with lid equal to sh.lid_closed()
}
#[test] fn set_lid_updates_lid_and_generation_together() {
    let sh = Shared::default();
    assert_eq!(sh.set_lid(true), 1);
    assert!(sh.lid_closed());
}
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- output::` → FAIL.
- [ ] **Step 3: Implement** `spawn`, the thread loop, `OutputHandle` and `config_entries`.
- [ ] **Step 4: Run unit tests** — PASS.
- [ ] **Step 5: Live check** (the controller runs it, on a headless output only): add an `--apply-test <connector>` flag to `probe_output`, limited like `--nudge` to heads without make and model, that calls `OutputHandle::apply` moving a headless output by +10 px with the current generation, and once with `run_gen - 1`, then calls `snapshot()` and restores the original position. Expected: the first prints `Verified`, the second prints `Stale` and sends nothing (no `done` from the compositor follows), and `snapshot()` shows the moved position, which the persistent tracker would not. Remove the headless output afterwards.
- [ ] **Step 6: Commit** — `git pull --ff-only`, add `src/output/ src/events.rs src/lib.rs examples/`, `git commit -m "Add output thread with verified apply and generation checkpoint"`.

---

### Task 8: Hyprland backend (IPC, Lua scripts, socket2)

**Files:**
- Create: `src/workspace/mod.rs`, `src/workspace/lua.rs`, `src/workspace/hyprland.rs`, `tests/hyprland_fake_socket.rs`, `tests/lua_scripts.rs`, `examples/rules_check.rs` (live check)
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `RuleSpec` (incl. `pub fn lua_key`), `WsState`, `WsAction`, `head_key`, `events::{DaemonEvent, Shared}`, `serde_json`, spike findings ("Apply sequence", "Disable-only script", "Rules script", "Reads: JSON queries", move/focus forms, framing).
- Produces:
  - `pub struct IpcMonitor { pub connector: String, pub key: String, pub enabled: bool }`
  - `pub trait WorkspaceBackend { fn monitors(&self) -> anyhow::Result<Vec<IpcMonitor>>; fn workspace_state(&self) -> anyhow::Result<WsState>; fn set_rules(&self, rules: &[RuleSpec], after_reload: bool) -> anyhow::Result<()>; fn run(&self, action: &WsAction) -> anyhow::Result<()>; fn owned_rules(&self) -> anyhow::Result<Vec<(String, bool)>>; }` — `owned_rules` returns (`lua_key`, enabled) for every handle in `__workspace_rs.rules`. It sends the findings doc's owned_rules read form with `repl`, because `eval` replies only `ok` and drops return values (findings F:37 to F:38). It is called only by the `workspace-rs status` command, never by the daemon or `apply`, and that command documents that it empties the list `hyprctl configerrors` reports
  - `lua.rs`: `pub fn lua_str(s: &str) -> String` (double-quoted Lua literal; escapes `\`, `"`, `\n`, `\r`, other control bytes as `\ddd`); `pub fn desc_value(key: &str) -> Option<String>` (the key with every comma removed, then trimmed; `None` when that is empty); `pub fn rules_script(rules: &[RuleSpec]) -> String`; `pub fn disable_script() -> String` (the findings doc's disable-only script)
  - `hyprland.rs`: `pub struct Hyprland { sock: PathBuf }`, `pub fn Hyprland::from_env() -> anyhow::Result<Self>`, `pub fn Hyprland::with_socket(path: PathBuf) -> Self`, `fn request(&self, cmd: &str) -> anyhow::Result<String>` (connect, write, read to EOF); `pub fn Hyprland::config_errors(&self) -> anyhow::Result<Vec<String>>` (one `j/configerrors` request; returns the non-empty entries, so `[]` and `[""]` both give an empty vec); `pub fn spawn_events(sock2: PathBuf, shared: Shared, tx: Sender<DaemonEvent>) -> anyhow::Result<()>` (on `configreloaded>>`: `shared.note_reload()`, then send `DaemonEvent::HyprReloaded`; `DaemonEvent::Fatal(msg)` on EOF/error)

`rules_script`: starts with `__workspace_rs = __workspace_rs or { rules = {} }` (nil on first start; under reload outcome (C) also nil after every `configreloaded`, so there is no validity check and no `repl`; a surviving table after a daemon restart is the owned record); then step 1 and step 2 of spec Rule ownership, using `RuleSpec::lua_key` as the table key and `hl.workspace_rule({ workspace = "<n>", monitor = "desc:<desc_value(key)>", default = <bool> })`. The `desc:` value is `desc_value(key)`: commas removed (ruling, findings concern 8), then trimmed, as Hyprland trims the text after `desc:`; `RuleSpec::lua_key` keeps the key unchanged. A spec whose `desc_value` is `None` is never written (`set_rules` drops it, and `rules_script` also skips it): an empty `desc:` value would match the first monitor (findings "Spike 2: desc: rule and default = true"). Example: a headless output with key `" "` matched by a `.*` alias. `disable_script`: exactly the findings doc's nil-guarded loop, `if type(__workspace_rs) == "table" and type(__workspace_rs.rules) == "table" then for _, h in pairs(__workspace_rs.rules) do if h:is_enabled() then h:set_enabled(false) end end end`; it keeps the table. Both scripts call `set_enabled` only on a handle that is not already in the wanted state (findings "Spike 5", ruling 2), so an apply that changes no rule calls neither `set_enabled` nor `hl.workspace_rule`; a wanted handle whose `is_enabled()` is `nil` is created again. `tests/lua_scripts.rs` runs both in a real Lua.

`set_rules(rules, after_reload)` is phase 4, in the findings doc's "Apply sequence" order. `Hyprland` keeps the in-memory record of owned handles it enabled (keys; behind a `Mutex`, since the trait takes `&self`). The record starts empty. `after_reload = true` empties it first; the daemon passes the sticky reload flag here (Task 10). **Any `Err` from `set_rules` empties the record before it returns** (ruling): after a failed or partial step the record may not match the table, so the next call starts again with the disable-only `eval`. Before step 1, specs whose `desc_value` is `None` are dropped with a warning (ruling). Each step is one request:
1. `config_errors()` (`j/configerrors`). Log each entry it returns at warn level. This comes before any `eval`, because every `eval` empties the list `hyprctl configerrors` reports. The README states this.
2. Only when the record is empty (start, standalone `apply`, `after_reload`, after an earlier `Err`, or after an apply that kept no specs (no match, or all user-owned); the extra `eval` is harmless there): `eval` + `disable_script()`.
3. `j/workspacerules` (decode `workspaceString` and `enabled`; `monitor` and `default` are optional), then the ownership check: a workspace with an enabled rule and no enabled owned handle in the record is user-owned, so its specs are dropped from this apply with a warning.
4. `eval` + `rules_script(remaining specs)`. Then the record holds the keys of the remaining specs.

Every `eval` reply must be exactly `ok`, otherwise `Err`. Dispatches (`run()`) come after `set_rules`.

JSON replies are decoded with `serde_json` into private structs. `id` in `j/workspaces` and in `activeWorkspace` of `j/monitors` is `Option<i64>` (absent for special/named workspaces on 0.57): workspaces without an `id` are dropped, and a monitor whose `activeWorkspace` has no `id` gets no `visible` entry. `monitors()` from `j/monitors` (`name`, `make`, `model`, `serial`, `disabled`). `j/monitors` lists only enabled, non-mirrored monitors (findings "Reads: JSON queries"), so a monitor missing from it counts as not enabled. `workspace_state()` from `j/workspaces` (`id`, `monitor`), `j/monitors` (`activeWorkspace.id`, `focused`). `run()` uses the move/show/focus forms recorded in the findings doc; the reply must be the success marker recorded there, otherwise `Err`.

- [ ] **Step 1: Write failing tests**

```rust
// lua.rs
#[test] fn lua_str_escapes() { assert_eq!(lua_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\""); }
#[test] fn rules_script_disables_then_enables() {
    let s = rules_script(&[RuleSpec { workspace: 1, monitor_key: "Dell Inc. DELL S2722DC ABC1234".into(), default: true }]);
    assert!(s.starts_with("__workspace_rs = __workspace_rs or { rules = {} }"));
    let dis = s.find("set_enabled(false)").unwrap();
    let add = s.find("hl.workspace_rule({ workspace = \"1\", monitor = \"desc:Dell Inc. DELL S2722DC ABC1234\", default = true })").unwrap();
    assert!(dis < add);
    assert!(s.contains("\"1|desc:Dell Inc. DELL S2722DC ABC1234|true\""));
}
#[test] fn empty_rules_script_only_disables() { /* rules_script(&[]) contains set_enabled(false) and no hl.workspace_rule */ }
#[test] fn rules_script_has_preamble_and_no_validity_check_or_repl() {
    let s = rules_script(&[RuleSpec { workspace: 1, monitor_key: "Dell Inc. DELL S2722DC ABC1234".into(), default: true }]);
    assert!(s.starts_with("__workspace_rs = __workspace_rs or { rules = {} }"));
    assert!(!s.contains("repl") && !s.contains("is_enabled() == nil") && !s.contains("detached"));
}
#[test] fn disable_script_is_nil_guarded_and_keeps_table() {
    let s = disable_script();
    assert!(s.starts_with("if type(__workspace_rs) == \"table\" and type(__workspace_rs.rules) == \"table\" then"));
    assert!(s.contains("set_enabled(false)"));
    assert!(!s.contains("__workspace_rs = nil") && !s.contains("__workspace_rs = {"));
}
#[test] fn desc_value_rejects_keys_that_become_empty() {
    assert_eq!(desc_value(" "), None);
    assert_eq!(desc_value(" , "), None);
    assert_eq!(desc_value("Foo Co., Ltd. X1 123").as_deref(), Some("Foo Co. Ltd. X1 123"));
}
#[test] fn desc_value_strips_commas_but_lua_key_keeps_them() {
    let r = RuleSpec { workspace: 2, monitor_key: "Foo Co., Ltd. X1 123".into(), default: false };
    let s = rules_script(&[r.clone()]);
    assert!(s.contains("monitor = \"desc:Foo Co. Ltd. X1 123\", default = false"));
    assert!(s.contains(&lua_str(&r.lua_key())));   // table key "2|desc:Foo Co., Ltd. X1 123|false" unchanged
}
// tests/hyprland_fake_socket.rs: a UnixListener in a tempdir answering canned replies per request
#[test] fn monitors_parses_keys() { /* canned j/monitors with serial "" → key without serial; disabled → enabled=false */ }
#[test] fn run_move_sends_recorded_form_and_checks_reply() { /* server records the request; non-success reply → Err */ }
#[test] fn owned_rules_parses_repl_reply() { /* server sees a request starting with "repl "; canned reply in the findings-doc format → vec![("1|desc:...|true".into(), true)] */ }
#[test] fn set_rules_follows_apply_sequence() { /* first call: j/configerrors, eval disable_script, j/workspacerules, eval rules script, in that order; second call (record not empty): no disable_script; after_reload = true: disable_script again; a non-"ok" eval reply → Err */ }
#[test] fn set_rules_skips_user_owned_workspace() { /* j/workspacerules has an enabled rule for "3" with an empty record → the rules script has no hl.workspace_rule for workspace 3 */ }
#[test] fn config_errors_drops_empty_entries() { /* config_errors() with canned "[]" → vec![]; "[\n\t\"\"\n]\n" → vec![]; "[\n\t\"a\",\n\t\"\",\n\t\"b\"\n]\n" → vec!["a", "b"] */ }
#[test] fn set_rules_error_empties_record() { /* set_rules succeeds once (record filled); next call gets a non-"ok" reply to the rules script → Err; the call after that sends disable_script again although after_reload = false */ }
#[test] fn set_rules_skips_spec_with_empty_desc_value() { /* specs with keys " " and "Dell Inc. DELL S2722DC ABC1234" → the rules script has one hl.workspace_rule, for the Dell key, and no "desc:\"" */ }
#[test] fn socket2_reload_event_is_forwarded() { /* server writes "configreloaded>>\n" → shared.reloads() == 1 before rx gets HyprReloaded; close → Fatal */ }
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- workspace::` and `cargo test --locked --test hyprland_fake_socket` → both FAIL.
- [ ] **Step 3: Implement** the signatures above.
- [ ] **Step 4: Run to verify pass** — both commands PASS.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/workspace/ src/lib.rs tests/`, `git commit -m "Add Hyprland backend with Lua rule ownership"`.

---

### Task 9: logind lid/resume and notifications

**Files:**
- Create: `src/lid.rs`, `src/notify.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `events::{DaemonEvent, Shared}` (Task 7).
- Produces:
  - `pub fn lid::spawn(shared: Shared, tx: Sender<DaemonEvent>) -> anyhow::Result<()>` — stores the initial `LidClosed` through `shared.set_lid` before returning; on each change: `shared.set_lid(closed)`, then send `DaemonEvent::Lid(closed)`; on `PrepareForSleep(false)`: `shared.bump()`, send `DaemonEvent::Resume`. Before returning it calls `shared.set_lid(initial)`. If the system bus or property is unavailable: log a warning, leave the lid open, return `Ok(())`, send nothing.
  - `pub trait Notifier { fn notify(&self, summary: &str, body: &str); }`
  - `pub struct DesktopNotifier` (session bus `org.freedesktop.Notifications.Notify`, app name `workspace-rs`; errors logged, never returned)
  - `#[derive(Default)] pub struct Dedup { last: Option<String> }` with `pub fn should_send(&mut self, key: &str) -> bool` (true when `key` differs from the last sent key, then remembers it) and `pub fn clear(&mut self)` (called on every run where a group matched, so the same unknown set notifies again after a matched set in between)
  - Notification text: summary `"No group for this monitor set"`, body `"<unknown_set>. Run: workspace-rs save <name>"`. Other notifications use summary `"workspace-rs"` and the failure text as body.

zbus 6 has no blocking API (removed in 6.0.0), so each thread runs `zbus::block_on(async { ... })`: `zbus::Connection::system().await`, a `zbus::Proxy` on `org.freedesktop.login1` `/org/freedesktop/login1` `org.freedesktop.login1.Manager`, `receive_property_changed::<bool>("LidClosed").await` and `receive_signal("PrepareForSleep").await`, each stream iterated in its own thread with a `next()` from a crate already in `Cargo.lock` (prefer `futures-lite`/`futures-util` `StreamExt` if present; otherwise a direct `futures-core` dependency with `std::future::poll_fn`). The same applies to `notify.rs`.

- [ ] **Step 1: Write failing test**

```rust
#[test] fn dedup_suppresses_repeats_until_key_changes() {
    let mut d = Dedup::default();
    assert!(d.should_send("A + B")); assert!(!d.should_send("A + B"));
    assert!(d.should_send("A")); assert!(d.should_send("A + B"));
    d.clear(); assert!(d.should_send("A + B"));   // unknown A+B → matched set → unknown A+B notifies again
}
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- notify::` → FAIL.
- [ ] **Step 3: Implement** `lid.rs` and `notify.rs`.
- [ ] **Step 4: Run test** — PASS. Then live check: a temporary `examples/lid_watch.rs` (or `workspace-rs status` once Task 11 lands) prints the initial lid state; the user closes and opens the lid with an external connected; expect two `Lid` events printed.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/lid.rs src/notify.rs src/lib.rs`, `git commit -m "Add logind lid and resume watcher and desktop notifications"`.

---

### Task 10: Daemon loop and apply sequence

**Files:**
- Create: `src/daemon.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: everything above.
- Produces:
- Consumes from Task 7 (`events.rs`): `DaemonEvent`, `ApplyOutcome`, `Outputs`, `Shared` exactly as declared there. From Task 8: `WorkspaceBackend`. From Task 9: `Notifier`, `Dedup`.
- Produces:
  - `pub enum Reason { Startup, Topology, HyprReloaded, Sighup { layout: bool, moves: bool }, Explicit }` with `fn layout(&self) -> bool` (true except `Sighup { layout: false, .. }`) and `fn moves(&self) -> bool` (true for `Startup`, `Topology`, `Explicit`, `Sighup { moves: true, .. }`; false for `HyprReloaded`)
  - `pub enum RunResult { Done, NoGroup(String), Incomplete(String), Abandoned }` — `Incomplete(text)` = the run went through all its phases, but the layout failed, timed out, mismatched, ran out of cancellations or lost its last usable monitor in a restart, the readiness poll timed out, or at least one move or show failed. `text` is one line with every problem, worded as in the notification (a readiness timeout is only logged, not notified). `NoGroup(text)` = like `Done`, but no group matches; `text` is `no group for: <set>. Run: workspace-rs save <name>`, the error for whoever asked for the apply. If such a run has a problem as well, it is `Incomplete` and its text starts with that sentence. A target with nothing to light from the start is `Done`
  - `pub struct Daemon<O: Outputs, W: WorkspaceBackend, N: Notifier> { pub cfg: Config, pub outputs: O, pub ws: W, pub notifier: N, pub shared: Shared, dedup: Dedup, last_applied: Option<(String, Group, HeadsTarget)>, layout_owed: bool, moves_owed: bool, focus: Option<Focus>, reloads_seen: u64, sent_layout: Option<HeadsTarget>, pub stays: bool, held: Held, unannounced: bool, missed_plug: bool }` — `sent_layout` = the full heads target this process last sent and saw `Verified` (see phase 2), `None` after a release; `stays` = true, but false for a standalone `apply`, whose settings end with it: it sends every setting and releases nothing before its first layout; `held` = the connector and key of every monitor configured on the current persistent connection, whether a group's layout is among them, whether they were forgotten without a change of the outputs since, and whether the last reset was unconfirmed; `unannounced` = the last read that started a run (or a SIGHUP) was `Unannounced`; `missed_plug` = a release for such reads happened, so the next run must have `Reason::Topology` as well; `last_applied` = matched group name, a clone of that group's config, and the resolved heads target of the last run without a problem, `None` when that run matched no group and after an `Incomplete` run with `reason.moves()` (an `Incomplete` run without moves keeps it); `layout_owed` and `moves_owed` = whether the last finished run with `reason.layout()`, or with `reason.moves()`, was `Incomplete`; `focus` = connector and key of the monitor focused before the first of a series of abandoned runs, dropped when a run is abandoned before any layout or workspace command was sent; `reloads_seen` = the value of `shared.reloads()` that the last successful `set_rules` covered (starts at 0)
  - `pub fn Daemon::new(cfg: Config, outputs: O, ws: W, notifier: N, shared: Shared) -> Self`
  - `pub fn Daemon::sighup_reason(&self, new_cfg: &Config, snap: &Snapshot, lid: bool) -> Reason` — computes the target under `new_cfg` from the current snapshot and lid; `moves` = matched group name differs from `last_applied`'s; `layout` = `moves`, or the matched group's config (every output field, workspace lists included) differs from `last_applied`'s group, or the new resolved `HeadsTarget` differs from `last_applied`'s (the last one catches alias edits that change the assignment); per the spec's SIGHUP row, any change to the matched group's settings re-applies the layout; a change to `[settings]` alone gives `layout: false, moves: false` (rules are still reconciled); `moves_owed` makes both true and `layout_owed` makes `layout` true, also without a group
  - `pub fn Daemon::run_once(&mut self, reason: Reason) -> anyhow::Result<RunResult>`
  - `pub fn Daemon::run_loop(&mut self, rx: Receiver<DaemonEvent>, config_path: &Path) -> anyhow::Result<()>`

`run_once` follows spec Apply sequence exactly (empty `layout_stages` means either "already matches" or "nothing can be lit"; phase 2 then sends nothing, except for the send-once rule below and phase 3 is ready at once; test `nothing_can_be_lit_skips_layout_and_retires_rules`: a lone head with no modes → no `apply`, `set_rules` called with an empty list, `Done`): `shared.coherent(&outputs)` gives `(run_gen, snapshot, lid)`; an error → `Abandoned`, and the second `Unannounced` in a row first releases (`Forget`). A snapshot without heads → `Done` at once: no group, no notification, nothing sent. Read `ws.workspace_state()` once now and remember the key of the focused monitor (from the snapshot) for phase 6. `compute_target`; notify: no-match → `Dedup::should_send(unknown_set)`, matched → `Dedup::clear()`; other warnings logged. Check the generation before each mutating phase (2, 4, 5, 6) and after every blocking call, and return `Abandoned` if it moved. The blocking calls, exhaustively: the pre-layout `workspace_state`, the release, each `apply`, each readiness `monitors` poll, `set_rules`, the phase-5 `workspace_state`, each phase-5 `ws.run`, the phase-6 `workspace_state`, the phase-6 focus lookup `monitors`, each phase-6 `ws.run`. Phase 2 (only if `reason.layout()`) first releases what is held, at most once per run and not again when the layout restarts, if `Held::release_for` says so: a configured connector is gone or has another key, or no group matches and a group's layout is held, the last reset was not confirmed, or a head differs from its target. With a group that is `Forget`, and the full target follows; without one it is `Reset`, and the run goes on with a new snapshot and target. A release that is not done, or that finds the head set changed, → `Abandoned`. After `KeptOn` and `Unconfirmed` the heads of the snapshot count as configured. After `Unconfirmed` the target is sent even if every head matches, so that the panel policy is held, and whatever comes of it, the run is `Incomplete`. `-v` logs one line with the form and the reason. Then: when `layout_stages` is empty but a group matched, the target enables at least one head and `sent_layout` differs from the target, use one stage, the full target (findings, spike 5: a layout this process never sent is lost at the next rule change). `sent_layout` becomes the target when its last stage is `Verified` and a group matched (without one, not every setting was sent), and `None` on any other outcome. Then it iterates the stages, calling `outputs.apply(stage, shown, run_gen)`, where `shown` is the snapshot when no group matches and `None` otherwise; `Cancelled` → re-snapshot and restart from phase 1, max 3, then treat as `Failed`; `Stale` → `Abandoned`; `Failed`/`Timeout`/`Mismatch` → notify, set `skip_moves`; stage B only after stage A `Verified`. Phase 3 (only if `reason.layout()`: otherwise a monitor that the user turned off by hand would make the run wait) polls `ws.monitors()` every 100 ms up to `ready_timeout_ms` for every target-enabled connector, checking the generation between polls; timeout → log, set `skip_moves` (phase 4 still runs). Phase 4: **sticky reload flag** (ruling). `let r = shared.reloads(); let after_reload = r != self.reloads_seen;` then `ws.set_rules(&target.rules, after_reload)`; only on `Ok` set `self.reloads_seen = r`. The flag is raised by the socket2 thread (`spawn_events` calls `shared.note_reload()` before it sends `HyprReloaded`), so it is set as soon as the event is received, not when the loop dequeues it: a reload that lands during phase 2 or 3 of another run is seen at that run's phase 4, and a reload whose own run was abandoned is still pending for the next run, whatever its `Reason`. A reload that arrives while `set_rules` runs leaves `shared.reloads() > r`, so the next phase 4 sees it. `Reason::HyprReloaded` still only decides `moves()`. Phases 5–6 (`if reason.moves() && !skip_moves`): read `ws.workspace_state()`, run `move_actions`; read `ws.workspace_state()` again, resolve the remembered focus key to its current connector via `ws.monitors()` (enabled monitors only; if it is not there, use the `focused_monitor` that phase 5 read before the moves), run `show_actions`; the remembered focus is kept while runs are abandoned, and forgotten when a run finishes, except when a run without moves finishes while an abandoned run with moves still has to be repeated; failures collected into one notification (the first one and how many more; each is logged). A run with a problem returns `Incomplete` and, if `reason.moves()`, sets `last_applied` to `None`; otherwise it returns `Done` or `NoGroup` and sets `last_applied`. Each run logs one info line, `applying: <reason>, group "<name>"` or `applying: <reason>, no group matches`. Any `ws` error from `monitors`/`workspace_state`/`set_rules` returns `Err` (Hyprland gone). `run_loop`: startup `run_once(Startup)`; then `recv_timeout`; `Topology`/`Lid`/`Resume` set dirty and the deadline `now + debounce` (the lid value itself is read only from `shared` inside `run_once`); at the deadline with dirty → `run_once(Topology)` (on `Abandoned`, stay dirty and wait again); `HyprReloaded` → `run_once(HyprReloaded)` (the flag is already raised in `shared`; on `Abandoned` the flag stays raised, so the next run's phase 4 passes `after_reload = true`); `Sighup` → reload config (on error log and keep the old one), `run_once(sighup_reason(..))`; `Explicit(reply)` → `run_once(Explicit)` and send `Ok(())`/`Err(text)` on `reply` (`Incomplete(text)` and `NoGroup(text)` → `Err(text)`; `Abandoned` → wait for the debounce, run again, then reply; abandoned twice → `Err`, while the daemon keeps retrying); `Incomplete` is not retried until the next trigger; topology events that never pause delay a run by about 10 debounce periods at most; `Fatal` → return `Err`.

- [ ] **Step 1: Write failing tests** with fakes in `daemon.rs` tests: `FakeOutputs` (scripted snapshots and outcomes, records applied stages), `FakeWs` (records calls including the `after_reload` value of each `set_rules`, scripted `monitors` and `workspace_state` sequences, a scripted `set_rules` error, hooks that call `shared.bump()` or `shared.note_reload()` on the Nth call, including inside `set_rules` before it returns), `FakeOutputs` also gets a hook that calls `shared.note_reload()` during the Nth `apply`, `FakeNotifier` (records summary + body).

```rust
#[test] fn startup_applies_layout_rules_and_moves() {
    let mut d = daemon(home_snap(), vec![ApplyOutcome::Verified]);
    assert!(matches!(d.run_once(Reason::Startup).unwrap(), RunResult::Done));
    assert_eq!(d.outputs.applied().len(), 1);
    assert_eq!(d.ws.rules_set().last().unwrap().len(), 5);   // home: [1,2,3] + [4,5]
    assert!(d.ws.actions().contains(&WsAction::Move { workspace: 1, connector: "DP-2".into() }));
}
#[test] fn matching_layout_is_still_sent_once_per_process() {
    // live state equals the home target: first run_once(Startup) sends exactly one stage, the full target;
    // a second run_once(Topology) sends none; after a run whose apply is Mismatch, the next run sends again
}
#[test] fn no_match_never_forces_a_layout() { /* unknown set, live state equals the target → no apply */ }
#[test] fn topology_during_readiness_abandons_run() {
    let mut d = daemon(home_snap(), vec![ApplyOutcome::Verified]);
    d.ws.bump_generation_on_monitors_call(1, d.shared.clone()); // monitors() not ready the first time
    assert!(matches!(d.run_once(Reason::Topology).unwrap(), RunResult::Abandoned));
    assert!(d.ws.actions().is_empty());
}
#[test] fn topology_during_move_loop_stops_moves() { /* bump on first ws.run → only one action ran, Abandoned */ }
#[test] fn unplug_between_stages_never_sends_stage_b() {
    let mut d = daemon(panel_only_lid_closed_snap(), vec![ApplyOutcome::Verified, ApplyOutcome::Stale]);
    d.outputs.bump_generation_after_apply(0, d.shared.clone());
    d.shared.set_lid(true);
    assert!(matches!(d.run_once(Reason::Topology).unwrap(), RunResult::Abandoned));
    assert_eq!(d.outputs.sent_after_stale(), 0);
}
#[test] fn stage_a_failure_keeps_panel_and_still_sets_rules() {
    let mut d = daemon(panel_only_lid_closed_snap(), vec![ApplyOutcome::Failed]);
    d.shared.set_lid(true);
    d.run_once(Reason::Topology).unwrap();
    assert_eq!(d.outputs.applied().len(), 1);        // stage B not sent
    assert_eq!(d.ws.rules_set().len(), 1);          // phase 4 ran
    assert!(d.ws.actions().is_empty());             // phases 5-6 skipped
}
#[test] fn no_match_clears_rules_and_notifies_once() {
    let mut d = daemon(unknown_snap(), vec![]);
    d.run_once(Reason::Topology).unwrap(); d.run_once(Reason::Topology).unwrap();
    assert_eq!(d.ws.rules_set().len(), 2);
    assert!(d.ws.rules_set().iter().all(|r| r.is_empty()));   // every owned rule disabled each time
    assert_eq!(d.notifier.count_summary("No group for this monitor set"), 1);
}
#[test] fn unknown_then_matched_then_unknown_notifies_twice() { /* snapshots unknown → home → unknown: count_summary == 2 */ }
#[test] fn sighup_unchanged_group_keeps_manual_layout() {
    // after a Done run, sighup_reason(same cfg) == Sighup { layout: false, moves: false }: no apply, set_rules called, no actions
}
#[test] fn sighup_changed_position_reapplies_layout_without_moves() { /* home DP-2 position edited → Sighup { layout: true, moves: false } */ }
#[test] fn sighup_workspace_list_edit_reapplies_layout_without_moves() {
    // after a Done run and a manual layout tweak, edit only home-dell's workspaces [1,2,3] → [1,2]
    // → Sighup { layout: true, moves: false }
}
#[test] fn bump_during_phase5_or_phase6_reads_blocks_next_command() {
    // three cases: bump during the phase-5 workspace_state, the phase-6 workspace_state, the phase-6 focus monitors()
    // → no ws.run after the bump, Abandoned
}
#[test] fn sighup_alias_swap_reapplies_layout_without_moves() {
    // swap the strings of home-dell and home-lg in [monitors]; group name and output fields unchanged
    // → Sighup { layout: true, moves: false }
}
#[test] fn queued_lid_events_do_not_override_shared_lid() {
    // shared.set_lid(true); queue Lid(false), Lid(true), Lid(false) without touching shared → the debounced run computes
    // the target with lid closed (panel disabled), one run only
}
#[test] fn readiness_timeout_skips_moves_but_sets_rules() { /* monitors() never ready → set_rules called, no actions, Incomplete */ }
#[test] fn exhausted_cancellations_skip_moves_but_set_rules() { /* Cancelled ×4 → 4 applies max, set_rules called, no actions, Incomplete */ }
#[test] fn topology_during_first_workspace_read_abandons_before_layout() { /* bump on first workspace_state → no apply, Abandoned */ }
#[test] fn reload_reapplies_rules_without_moves() { /* shared.note_reload(); Reason::HyprReloaded → set_rules(after_reload=true), no actions; a following run_once(Topology) passes after_reload=false */ }
#[test] fn abandoned_reload_run_keeps_flag_for_next_run() {
    // shared.note_reload(); bump on the first workspace_state → run_once(HyprReloaded) is Abandoned, set_rules not called;
    // then run_once(Topology) → set_rules called with after_reload = true
}
#[test] fn reload_during_layout_is_seen_at_that_runs_phase4() {
    // FakeOutputs hook calls shared.note_reload() during apply (phase 2) of run_once(Topology)
    // → that run's set_rules gets after_reload = true; the next run gets false
}
#[test] fn reload_during_set_rules_stays_pending() {
    // FakeWs::set_rules hook calls shared.note_reload() and returns Ok during run_once(Topology)
    // → the next run's set_rules gets after_reload = true (reloads_seen must be the snapshot r, not shared.reloads() read after Ok)
}
#[test] fn failed_set_rules_keeps_flag() { /* shared.note_reload(); FakeWs::set_rules returns Err → run_once is Err and reloads_seen unchanged */ }
#[test] fn backend_connection_error_ends_run_with_error() { /* FakeWs::monitors returns Err → run_once is Err */ }
#[test] fn loop_debounces_fast_replug_into_one_run() {
    // debounce 200 ms; send Topology, Topology 10 ms apart (unplug + replug of the same monitor, same final snapshot);
    // after 500 ms exactly one run_once(Topology) happened, and it ran phase 4-6 even though the snapshot is unchanged
}
#[test] fn explicit_event_replies_with_result() { /* send Explicit(tx) → reply Ok(()) after one run */ }
#[test] fn incomplete_explicit_replies_with_the_problem_and_is_not_repeated() { /* Failed → reply Err(text), no second run */ }
#[test] fn explicit_without_a_group_gets_an_error() { /* unknown set → reply Err("no group for: ..."), no second run */ }
#[test] fn sighup_after_an_incomplete_run_does_everything_again() { /* same config → Sighup { layout: true, moves: true }; after a Done run false, false */ }
#[test] fn runs_without_moves_never_make_sighup_move_workspaces() { /* home applied, workspace moved by hand, reload Incomplete → Sighup { layout: true, moves: false }; reload Done, layout changed by hand → false, false */ }
```

Held settings are tested twice: which release a run asks for, with `FakeOutputs` in `daemon.rs`; and what the outputs then show, in `src/daemon/held_tests.rs`, with the output thread against `src/output/fake.rs`, which keeps settings per connection and connector as Hyprland does.

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- daemon::` → FAIL.
- [ ] **Step 3: Implement** `run_once` and `run_loop`. Use a `debounce: Duration` from `cfg.settings` so the loop test can set 200 ms.
- [ ] **Step 4: Run all tests** — `cargo test --locked` → PASS.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/daemon.rs src/lib.rs`, `git commit -m "Add daemon loop with debounce, generation checks and phased apply"`.

---

### Task 11: CLI (daemon, check, status, apply, save)

**Files:**
- Create: `src/save.rs`, `src/control.rs`
- Modify: `src/main.rs`, `src/lib.rs`

**Interfaces:**
- Consumes: all modules.
- Produces:
  - `save.rs`: `pub fn capture(cfg: &Config, snap: &Snapshot, lid_closed: bool, ws: &WsState, name: &str) -> Result<Captured, String>`; `pub struct Captured { pub new_aliases: Vec<(String, String)>, pub group: Group, pub toml: String }`. Per spec Structure `save`: effective set heads; alias = an existing exact alias equal to the key, else a new exact alias `monitor-N` (first free N). Regex aliases are never reused, so the captured group is all-exact and outranks every regex group for this set; `enabled`, mode (`"preferred"` when current == preferred, else `"WxH@R.RR"`), position, scale, transform; `workspaces` = positive workspace ids currently on that monitor, visible one first then ascending; omit on disabled heads. Winner check: merge into a clone of `cfg`, run `select` on the effective set; require the new group's index and the captured assignment; reject a duplicate alias set; error text names the winning or colliding group; two connected heads with the same key (identical monitors) are rejected with a message saying exact capture cannot tell them apart.
  - `control.rs`, all paths under a `dir: &Path` argument (production: `$XDG_RUNTIME_DIR`; tests: a tempdir):
    - `pub struct InstanceLock(File)`; `pub fn InstanceLock::try_acquire(dir: &Path) -> std::io::Result<Option<InstanceLock>>` — opens/creates `dir/workspace-rs.lock` and calls `std::fs::File::try_lock()` (stable since Rust 1.89; Fedora ships 1.99); `None` when another process holds it; released on drop. One writer at a time: the daemon holds it for its whole life; a standalone `apply` holds it for its run.
    - `pub fn serve(dir: &Path, _lock: &InstanceLock, tx: Sender<DaemonEvent>) -> anyhow::Result<()>` — only callable with the lock held, so removing a stale `dir/workspace-rs.sock` and binding cannot race another daemon; thread; per connection reads one line `apply`, sends `DaemonEvent::Explicit(reply_tx)`, writes `ok\n` or `error: <text>\n`.
    - `pub fn request_apply(dir: &Path) -> std::io::Result<Option<Result<(), String>>>` — `Ok(None)` when nothing listens (socket missing or `ConnectionRefused`).
  - `daemon` startup order: `InstanceLock::try_acquire` (`None` → print "workspace-rs is already running", exit 1), then `serve`, then the other threads.
  - `apply` order: `request_apply`; `Some(r)` → report `r`; `None` → `InstanceLock::try_acquire`: `Some(lock)` → run in-process holding it, then wait 500 ms before exiting so that the monitor re-evaluation triggered by the rule changes runs while the output manager is still connected, and print that without a daemon the layout lasts only until Hyprland next evaluates its monitor rules (findings, spike 5); `None` (a daemon is starting or another standalone apply runs) → retry `request_apply` every 100 ms for up to 3 s, then error "another workspace-rs instance holds the lock".
  - `main.rs` subcommands: `daemon` (spawn threads, `Daemon::run_loop`, SIGHUP/SIGTERM via `signal-hook` iterator thread → `Sighup` / clean exit 0), `check [path]` (prints `ok` or every `ConfigError`, exit 1), `status` (heads with key/connector/enabled, lid, matched group + `specificity`, ambiguity/tie warnings, owned rules (keys and `is_enabled()` of `__workspace_rs.rules`, read through `repl` with the findings doc's owned_rules read form via `WorkspaceBackend::owned_rules`, because `eval` replies only `ok`; `status` is the only command allowed to send `repl`, and its output and the README say that it empties the list `hyprctl configerrors` reports), planned vs actual placement), `apply` (the order above; `Some(Ok)` → exit 0, `Some(Err)` → print, exit 1; in-process path builds a `Daemon` and calls `run_once(Explicit)`), `save <name>` (prints `# Add these lines inside [monitors]:`, then each new alias as a plain TOML line `monitor-1 = "<key>"`, a blank line, `# Append this group:`, then the `[[group]]` block). The daemon subcommand acquires the lock and starts `control::serve` as described above. `-v` sets `RUST_LOG=debug` default.

- [ ] **Step 1: Write failing tests** (`save.rs`)

```rust
#[test] fn capture_new_desk_proposes_alias_and_wins() {
    let c = capture(&spec_cfg(), &unknown_desk_snap(), false, &ws_with(&[(1, "HDMI-A-1"), (2, "HDMI-A-1")]), "desk-4").unwrap();
    assert_eq!(c.new_aliases, vec![("monitor-1".into(), "Samsung Electric Company C27 X".into())]);
    assert!(c.toml.contains("name = \"desk-4\""));
    assert!(c.toml.contains("workspaces = [1, 2]"));
}
#[test] fn capture_includes_disabled_head() { /* DP-3 connected but disabled → output with enabled = false, no workspaces */ }
#[test] fn capture_with_lid_closed_omits_panel() { /* lid closed + external → no laptop output */ }
#[test] fn capture_rejects_duplicate_alias_set() {
    // config already has an exact group for the same set: capture of the same set errors naming it
    let err = capture(&spec_cfg(), &home_snap(), false, &empty_ws(), "home-2").unwrap_err();
    assert!(err.contains("home"));
}
#[test] fn capture_beats_existing_regex_group() {
    // hot desk with office-dell regex: capture creates monitor-1 = "Dell Inc. DELL P2425HE 6DQV004" and wins over "hot-desk"
}
#[test] fn capture_rejects_identical_twins() { /* two heads with the same key → Err mentioning identical monitors */ }
// control.rs, with a tempdir
#[test] fn second_lock_is_refused_until_first_drops() { /* try_acquire Some, second None, drop first, third Some */ }
#[test] fn standalone_apply_while_daemon_holds_lock_goes_through_socket() { /* lock + serve in a thread; request_apply returns Some(Ok) after the fake loop replies */ }
#[test] fn two_standalone_applies_do_not_overlap() { /* two threads: exactly one gets the lock at a time; the other waits/retries */ }
#[test] fn captured_toml_parses_back() {
    // insert the alias lines into the existing text's [monitors] section and append the group block; parse() succeeds
    // and select() returns the new group
}
```

- [ ] **Step 2: Run to verify failure** — `cargo test --locked --lib -- save::` → FAIL.
- [ ] **Step 3: Implement** `save.rs` and the CLI.
- [ ] **Step 4: Run all tests** — `cargo test --locked` → PASS. Then `./target/debug/workspace-rs apply` with no daemon running performs one in-process run, and `./target/debug/workspace-rs status` on the live session prints the three connected heads with keys matching the spec's config example.
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `src/`, `git commit -m "Add CLI with check, status, apply and save"`.

---

### Task 12: Systemd unit, README, manual checklist (spikes 4–6, service half)

**Files:**
- Create: `systemd/workspace-rs.service`, `README.md`
- Modify: `docs/superpowers/spikes/2026-12-15-findings.md`

**Interfaces:**
- Consumes: the built binary.

- [ ] **Step 1: Write `systemd/workspace-rs.service`**: `[Unit] Description=Monitor groups and workspace placement`, `PartOf=graphical-session.target`, `After=graphical-session.target`; `[Service] ExecStart=%h/.local/bin/workspace-rs daemon`, `ExecReload=/bin/kill -HUP $MAINPID`, `Restart=on-failure`, `RestartSec=2`. No `[Install]` (started from Hyprland).
- [ ] **Step 2: Write `README.md`**: build (`cargo build --release --locked`, Rust ≥ 1.89; on Fedora with an older rustup toolchain in `PATH`, prefix `RUSTC=/usr/bin/rustc /usr/bin/cargo`), install (`install -Dm755 target/release/workspace-rs ~/.local/bin/workspace-rs`, `install -Dm644 systemd/workspace-rs.service ~/.config/systemd/user/workspace-rs.service`, `systemctl --user daemon-reload`), config reference (the spec's example), the spec's Migration steps 1–3 verbatim with the `hl.exec_cmd(...)` line, and the CLI commands. State that applying (daemon or `workspace-rs apply`) and `workspace-rs status` empty the list `hyprctl configerrors` reports and do not remove the on-screen overlay; the daemon logs the list's entries at warn level before it applies. Known limits section: `desc:` is a prefix match; a layout set by `workspace-rs apply` without a running daemon lasts only until Hyprland next evaluates its monitor rules (findings, spike 5); the two Task 5 layout limits (a head on an unlisted mode or with no modes cannot be kept exactly by stage A; on an unknown set, a panel that is switched back on goes below the other monitors at scale 1, not where it was); Hyprland 0.57 accepted every configuration spike 3 sent, unlisted modes and stale serials included, so what it does after a `failed` apply is unknown and the daemon does not assume a rollback.
- [ ] **Step 3: Install and start with the user present**; the user edits `hyprland.lua` per Migration (do not edit the user's dotfiles without their go-ahead). Run `systemctl --user start workspace-rs` after `import-environment`; `journalctl --user -u workspace-rs -n 20` shows the startup run and the matched group.
- [ ] **Step 4: Manual checklist with the user** (spec Testing + spikes 4 and 5), recording pass/fail per item in the findings doc: boot at home; dock/undock; fast replug of the same monitor (spike 3 replaced the cable pull with a headless output: run `probe_output` during this one and record the `finished` and new-head events); lid close at desk with only the panel on (two-stage); close → unplug → open (panel returns); suspend/resume; swap offices (or simulate with headless outputs); `hyprctl reload` (layout and rules re-applied, `configreloaded` seen in the log); unknown monitor (one notification, rules cleared); `systemctl --user restart workspace-rs` with rules active (no duplicate rules in `hyprctl workspacerules -j`).
- [ ] **Step 5: Commit** — `git pull --ff-only`, add `systemd/ README.md docs/superpowers/spikes/`, `git commit -m "Add systemd unit, README and manual test results"`.
