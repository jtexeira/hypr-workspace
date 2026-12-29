# workspace-rs: monitor groups and workspace placement

Status: approved by external review, revision 5 (2026-12-15). Revision 1 had a builder check and the user's answers folded in. Revisions 2 to 4 answer three external reviews (GPT 6.2 Sol, NEEDS CHANGES); the fourth review passed (SATISFACTORY) and revision 5 folds in its notes; see "Review log" at the end.

## Why

The user moves between several offices and a home desk with a laptop. Each place has its own external monitors. Today:

- At boot, Hyprland puts workspaces 1, 2 and 3 on the wrong monitors.
- On unplug/replug or a change of location, Hyprland sometimes moves workspaces back and sometimes treats the monitor as new (new connector id) and leaves them scattered.
- Moving workspaces back by hand is slow; there is no direct "put workspace N on monitor X" flow.

Monitor layouts already work through static `hl.monitor({ output = "desc:..." })` rules in `~/.config/hypr/hyprland.lua`, but a monitor's position cannot depend on which other monitors are connected, and no workspace rules exist (`hyprctl workspacerules -j` returns `[]`).

## Goals

1. One TOML config file holds every monitor and every group.
2. A **group** is an exact set of connected monitors (e.g. laptop only, laptop + home Dell, laptop + home Dell + LG, each office). Each group sets, per monitor: enabled, mode, position, scale, transform, and an optional list of workspaces.
3. A daemon applies the matching group at startup, on every monitor plug/unplug, on lid change and on resume:
   1. Apply the monitor layout through the Wayland `wlr-output-management-unstable-v1` protocol.
   2. Bind the listed workspaces to their monitors (so new workspaces open in the right place).
   3. Move already-existing listed workspaces to their monitors.
4. Lid support in v1: lid closed with an external monitor connected disables the laptop panel, and the group is matched against the remaining monitors.
5. A `save <name>` command prints the live layout as a TOML group block, so positions are not typed by hand.
6. Written in Rust, distro-neutral (user decision, 2026-12-15): it must build on any Linux with Rust ≥ 1.89 (declared as `rust-version`), including the user's Arch machine, and be packageable for several package managers later (RPM, AUR/PKGBUILD, `cargo install`, others). Crates come from crates.io with a committed `Cargo.lock`; `cargo vendor` must give an offline, locked build.

## Non-goals

- Workspaces not listed in a group: untouched, normal Hyprland behaviour.
- Mirroring, per-monitor wallpapers, bar restarts, window-level placement.
- Compositors other than Hyprland for the workspace part (the monitor part is compositor-agnostic by design; other workspace backends come later).
- Telling apart two monitors with identical make + model + serial.
- GUI/TUI layout editor.
- `save --write` (editing the config file in place). v1 prints; the user pastes.

## Anti-goals (failure even if it "works")

- Workspaces bouncing between monitors during a dock/undock (applying intermediate groups).
- Rules from a previous group staying active after a group change or a no-match (recreates the original bug).
- Leaving the user with no enabled output.
- A toolchain from rustup; git or path dependencies, build scripts that download, or anything else that blocks a vendored offline build for distro packaging.

## Approaches considered

| Approach | Trade-off | Outcome |
|---|---|---|
| hyprmoncfg (existing tool) | Profiles by make/model/serial, Lua support, workspace rules; docs do not promise moving open workspaces; not in Fedora repos; owns monitor config | Rejected |
| kanshi (in Fedora) + own workspace tool | Little code, but two config files linked by profile name | Rejected: user wants one config |
| Rust tool generating kanshi config + callback | One config for the user, but generate/reload/callback chain and split matching logic | Rejected: fragile |
| **Everything in Rust, own protocol client** | One config, full control over matching and ordering; ~500-800 lines of protocol code | **Chosen by the user** |

## Constraints and findings (verified on the user's machine)

- Hyprland 0.57.0, Lua config (`~/.config/hypr/hyprland.lua`). A legacy `hyprland.conf` also exists.
- Hyprland exposes `zwlr_output_manager_v1` version 4.
- `hyprctl eval '<lua>'` runs Lua at runtime; `hyprctl workspacerules -j` lists rules.
- Lua API (from `/usr/share/hypr/stubs/hl.meta.lua`): `hl.workspace_rule(spec)` returns an `HL.WorkspaceRule` handle with `is_enabled()` and `set_enabled(bool)`. The spec has `workspace`, `monitor`, `default`, `persistent`, among others. Dispatchers run as `hl.dispatch(hl.dsp.workspace.move(...))` and `hl.dispatch(hl.dsp.focus(...))`; argument shapes are not in the stubs. The `config.reloaded` and `workspace.move_to_monitor` events exist.
- logind exposes `LidClosed` (emits-change) on `org.freedesktop.login1.Manager`. `HandleLidSwitch=suspend`, `HandleLidSwitchDocked=ignore`.
- The protocol's `description` includes the connector (`Dell Inc. DELL S2722DC ABC1234 (DP-2)`), so it cannot be the identity. `make`, `model`, `serial` are clean. The laptop panel has no serial (`null`). The LG reports a placeholder serial `0x01010101`.
- Fedora 44 repo versions: `rust`/`cargo` 1.99.1 (installed at `/usr/bin`), `rust-wayland-client-devel` 0.31.15, `rust-wayland-backend-devel` 0.3.17, `rust-wayland-protocols-wlr-devel` 0.3.12, `rust-zbus-devel` 6.6.0, `rust-toml-devel` 1.2.3, `rust-serde-devel` 1.0.229, `rust-regex-devel` 1.13.2, `rust-regex-syntax-devel` 0.8.12, `rust-log-devel` 0.4.34, `rust-env_logger-devel` 0.11.12, `rust-thiserror-devel` 2.0.21, `rust-anyhow-devel` 1.0.105, `rust-signal-hook-devel` 0.4.6. None of the crate packages are installed yet. No Hyprland IPC crate.
- rustup's `~/.cargo/bin` is earlier in `PATH` than `/usr/bin`; it must not be used.

Claims from the external review, cited to Hyprland v0.57.0 source. Spike 3 (2026-12-25) confirmed that the serial is ignored and that `done` comes before `succeeded`. The other two, `test` and rollback, are not verified; the design below works whether they hold or not:

- The output-management implementation ignores the configuration serial, answers `test` with success without testing, and sends a manager `done` from the apply handler before the deferred `succeeded`.
- Disable requests update saved monitor state before `apply`, so a `failed` apply may not roll back fully.

## Design

### Name

Binary, crate and config directory: `workspace-rs` (chosen by the user on 2026-12-15). The git repo stays `hypr-workspace`.

### Config

Path: `$XDG_CONFIG_HOME/workspace-rs/config.toml`.

```toml
[monitors]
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
```

- **Identity:** a connected head's key is `make + " " + model + (" " + serial if present)`, compared to the alias. Matches Hyprland's `desc:` format, so existing desc lines can be copied.
- **Aliases:** a plain string is matched exactly. `{ regex = '...' }` is a regex (`regex` crate syntax), always anchored to the whole key. Use case: hot desks with identical monitor models. One group with a regex alias covers all of them, so the same workspaces land on that monitor at every desk.
- **Outputs:** `enabled = false` keeps a connected monitor off in that group; it still counts toward the group's monitor set. A disabled output must not list workspaces.
- **Scale:** above 0.1 and at most 10; `check` refuses any other (0.1 or less means "automatic" to Hyprland, and the protocol ends the connection outside 0.1 to 10). Hyprland changes a scale that does not divide the mode's width and height into whole numbers, so the target holds the scale Hyprland will use, with one warning if that is another one than asked for. If Hyprland would find none, the asked scale stays, with a warning. `save` writes a scale that gives no warning (spike 6).
- **Internal panel:** connector name starts with `eDP` or `LVDS`; override per alias with `{ desc = "...", internal = true }` or `{ regex = "...", internal = true }`.
- A monitor alias may appear in any number of groups.
- **Validation** (`check` subcommand and at daemon start; errors carry line numbers): unknown alias, duplicate workspace within a group, unknown transform, a group with zero outputs, two groups with the same set of aliases, invalid regex, workspaces on a disabled output, a group where every output is disabled.

### Matching

- **`FALLBACK`:** Hyprland creates an output of this name, without make and model, when no monitor is on. It is not a monitor: it is left out of every snapshot, so it counts nowhere and is never configured. A snapshot without heads matches nothing, changes nothing and sends no notification.
- **Effective set** = connected heads, minus the internal panel when the lid is closed and at least one other head is connected.
- **Assignment:** a group matches when its outputs and the effective heads pair one-to-one: every head pairs with exactly one output whose alias matches its key, every output gets exactly one head, counts are equal. Groups hold a handful of outputs, so the matcher enumerates permutations of the heads (sorted by connector name) against the outputs (in file order) and takes the first valid one. When more than one valid assignment exists (two identical monitors on one regex in one group), log a warning: their positions can swap between plug-ins. Exact aliases pin them.
- **Ranking** when several groups match. The most specific match always wins (user decision):
  1. More exact aliases.
  2. Higher regex specificity: the sum over the group's regex aliases of the regex's minimum match length, from `regex-syntax` (`Hir::properties().minimum_len()`). `.*` scores 0; `Dell Inc\. DELL P2425HE .*` scores 23; an alternation scores its shortest branch, so a broad alternation is not rewarded.
  3. First group in file order, with a warning.
- **No match** (no group matches the full effective set): disable every workspace rule the tool owns, move no workspaces, keep every external head's current settings, apply the panel policy (see Lid), and send one desktop notification naming the unknown set and suggesting `workspace-rs save <name>`. Do not repeat it for the same set until the set changes.

### Lid

- Read `LidClosed` at startup (the laptop may boot with the lid closed) and subscribe to its changes on logind over D-Bus (`zbus` 6; it has no blocking API, so each thread drives the async API with `zbus::block_on`). Subscribe to `PrepareForSleep` too; its `false` edge (resume) is a trigger.
- **Panel policy**, part of computing the target state, independent of any group:
  - lid closed and at least one external head connected → panel off;
  - otherwise → panel on.
- The panel state is part of the same target as the group's outputs (on no-match, the target is the externals' live state plus the panel policy). There is no separate pre-match step.
- **Never zero outputs (target):** if the target would leave no head enabled (for example lid closed while every external is disabled), keep the panel on and log a warning.
- **Never zero outputs (transition):** Hyprland may act on a disable before the enable in the same request succeeds. So when the target disables every head that is enabled right now (typical case: lid closes with only the panel on, and an external must take over), the layout is applied in two stages; see Apply sequence step 2.
- Lid closed and only the panel connected: panel on (re-enabled if it was off). logind suspends; that is not this tool's business.

### Triggers and debounce

A **topology event** is: a new head object, a head's `finished` event, a `LidClosed` change, or a resume. Every topology event sets a dirty flag and increments a generation counter. Head property changes alone (mode, position, scale, transform changed by hand) are not topology events.

The generation counter is a shared atomic. The thread that sees the event (Wayland, logind) increments it before it enqueues the event, so a run that is blocked in an apply, a readiness poll or the move loop sees the change at its next check, without waiting for the daemon loop to drain its queue. Each run records the generation of the snapshot it started from.

When the dirty flag is set and no topology event has arrived for the debounce period (default 1 s, configurable), the daemon runs the apply sequence on the latest completed head snapshot. A fast unplug and replug of the same monitor inside the window still triggers a full apply, even though the final set equals the old one.

Manual changes stay while no topology event happens (user decision): a workspace moved by hand stays until the next plug, unplug, lid change or resume. For the layout this holds only while no group matches. While one does, Hyprland ignores changes made by other tools or by `hl.monitor`, because the daemon's saved settings win (spike 6). To rearrange monitors that already have a group, edit the config and send SIGHUP, or stop the service, arrange, `save` and start it again. For an unknown set of monitors the daemon holds no settings of a group (see "Held settings"), so the user can arrange them and then run `save`. While it has to keep a head on or off there (lid closed, one head on, a panel that the user's rules turn off), only `hl.monitor` works for that, not other output-management clients.

| Trigger | Layout | Workspace rules | Move workspaces |
|---|---|---|---|
| Startup | apply | apply | yes |
| Topology event (plug, unplug, replug of the same monitor, lid change, resume), even if the same group matches again | apply | apply | yes |
| Head property change only | no | no | no |
| Hyprland `configreloaded` (socket2) | re-apply (Hyprland re-applies its own monitor rules on reload, which already loses manual tweaks) | re-apply | no |
| `SIGHUP` (`systemctl --user reload workspace-rs`): re-read config | apply if the matched group or its settings changed | re-apply | only if the matched group changed |
| `workspace-rs apply` (explicit) | apply | apply | yes |

### Apply sequence

Each phase is compared and applied on its own. Before each phase, between readiness polls and between move commands, the run compares the shared generation counter with its own; if it moved, it abandons the run and waits for the debounce to expire again.

1. **Target.** From the snapshot and lid state: effective set, matched group (or none), assignment, and the target state of every connected head (enabled + settings, or disabled), including the panel policy. On no-match, every external head's target is its live state. A head that is on in a mode it does not list has no mode that a target could name; on no-match its target is "on, as it is", which it always shows, so nothing is changed and nothing is released because of it. In a group it gets the group's mode.
2. **Layout.** Skip if every head in the snapshot already equals its target and this process has already sent that target (a matched group's layout is sent at least once per process, because Hyprland forgets it when the client that set it exits), or if the target enables no head (nothing can be lit; outputs are never reduced to zero). Otherwise apply a configuration that names every connected head exactly once (`enable_head` with mode, position, scale, transform, or `disable_head`); the protocol rejects a configuration that leaves a head out (`unconfigured_head`).
   - **Two stages when needed.** If no head is enabled both now and in the target, stage A enables the target's heads and keeps the currently enabled heads as they are; after stage A verifies, stage B applies the full target. Stage B is a generation checkpoint: every apply request carries the run's generation, and the Wayland thread compares it with the shared counter right before sending each configuration; if it moved, the request is discarded and the run abandoned. If stage A fails, cancels 3 times or does not verify, stage B is not sent: the current outputs stay on, notify, skip phase 5 and 6, still run phase 4.
   - **Verification.** Hyprland 0.57 sends a manager `done` before `succeeded` and may send none after it when only existing heads changed (from v0.57.0 source). Spike 3 confirmed both. So after `succeeded`, `apply` (on the daemon's thread, while the Wayland thread keeps dispatching) opens a second, short-lived connection with a read-only `zwlr_output_manager_v1` (the applying manager stays alive), waits for that binding's first `done`, compares its full head state with the target, then closes the connection. The snapshot in step 1 is read the same way, because the applying manager's own view goes stale after an apply. If no result arrives in time (Hyprland answers only after it renders a frame), `apply` reads the state anyway and accepts it when it matches. A fresh binding always receives the complete current state, on any compositor. Its `head` events are verification data only: topology events come solely from the persistent manager, so a verification never moves the generation counter. Within 2 s: match → verified; mismatch or timeout → log, notify once, skip phase 5 and 6, still run phase 4. These fresh bindings never create configurations.
   - **Asking for a frame.** Hyprland only notes a configuration. It works it out, and answers, in the render hook of the next frame of any monitor, and the protocol request does not schedule one (`MonitorRuleManager.cpp`, v0.57.2). On a still screen, such as a locked one, no frame may come for minutes. So once Hyprland has taken a configuration (its answer to a `sync` sent right after it) and has not confirmed it yet, the Wayland thread calls a hook once. For Hyprland the hook sends `r/version`: the `r` flag refreshes its state and redraws every monitor. The Wayland code itself knows nothing about Hyprland. The refresh also makes Hyprland work out its monitor rules again, which would undo a layout whose client has exited. So it is sent only after a configuration, which has that effect anyway. Rule changes need no such request: Hyprland draws a frame for them.
   - `cancelled`: take a fresh snapshot and restart from step 1, at most 3 times.
   - `failed`: notify, skip phase 5 and 6, still run phase 4. Do not retry until the next trigger.
   - **Held settings (spike 6).** Hyprland keeps what a manager applied per connector name for as long as that manager is connected, also after the monitor is unplugged, and uses it for the next monitor on that connector. So the daemon remembers which connector and key it configured on its current connection, and before phase 2 of a run with a layout it *releases* them, at most once per run, when:
     - a configured connector is gone or now has another key; or
     - no group matches, and either a group's layout is held or a head differs from its target.

     Releasing closes the persistent connection and opens a new one; `sent_layout` is forgotten. When a group matches, the full target is sent right after it. When none matches, Hyprland must first evaluate its own rules again (a *reset*). A configuration that only enables one external head that is on, without any setting, does that. The other heads are left out, the panels above all, so that the fresh snapshot shows what the user's rules do with them: a panel that they turn off is then turned on by the normal path, with settings that stay held. If only panels are on, all of them are enabled, because the panel policy wants them on.
     After that, if an external head was named and another head is on, the user's rules keep that one on, and the connection is replaced once more, so that nothing is held. Otherwise dropping the hold could turn a panel off or leave every head off at the next evaluation. So the hold stays, and is remembered like any configured head; it is no reason for another release. The run continues with a fresh snapshot.
     If Hyprland does not confirm the reset (it renders no frame while the screens are blank), its rules can come back at any time later. The hold stays, the target is sent even if the heads show it already, so that the panel policy is held, and the run is reported as incomplete. The next trigger does the reset again; there is no retry before that.
   - When no group matches and nothing is held, but the policy wants a panel off (a daemon that was restarted with the lid closed), the target is sent once even if the heads show it already, so that the panel stays off.
     If no head is on, there is nothing to enable, so Hyprland cannot be made to evaluate its rules; the layout that follows turns the panel on with settings, which are held until the next release. A standalone `apply` holds nothing at its start and never releases.
   - When no group matches, a head that already shows its target is enabled without any setting, so that its layout is not held. The verification then only asks that this head is on: with automatic positions in the user's rules it can move when another head goes on or off. Hyprland still counts this process as the one that configured the head: `hl.monitor` works for it, other output-management clients do not until the next release.
   - A monitor that comes back disabled is not announced to connected managers. The persistent view then lacks a head that a fresh read shows. When that happens in two runs in a row, the daemon releases as well, and the retried run applies the layout.
3. **Readiness.** Before any workspace phase, read Hyprland's `j/monitors` until every target-enabled head is listed with the expected connector and enabled (poll every 100 ms, up to 2 s). If not ready, log and skip phase 5 and 6.
4. **Workspace rules.** Runs whatever the outcome of phase 2. See "Rule ownership". Before the first `eval`, read `j/configerrors` and log each non-empty entry (every `eval` empties that list; the on-screen overlay is not removed). When the daemon's record of owned handles is empty (daemon start, standalone `apply`, a pending reload, after a failed phase 4, or after an apply that kept no specs (no match, or all user-owned)), a first `eval` disables every handle in a surviving `__workspace_rs.rules`; then the ownership check reads `j/workspacerules` and the rules script runs. A `configreloaded` event raises a sticky reload-pending flag as soon as it is received, before any queued run starts phase 4; phase 4 of the next run that reaches it, whatever triggered that run, empties the record, and the flag is cleared only when phase 4 succeeds. Any error in phase 4 also empties the record. Specs whose key is empty after removing commas and trimming are skipped with a warning.
5. **Move workspaces.** For each listed workspace that exists and sits on another monitor, move it to the monitor its rule names. Commands go one per IPC request (no `[[BATCH]]`: its joined replies cannot be split safely, spike findings); a failed move is logged and the others continue; one notification summarises failures.
6. **Visible workspace and focus.** For each monitor with a non-empty list that shows a workspace outside its list, show its first listed workspace. Then return keyboard focus to the monitor (by key) that had it before the apply, showing whatever that monitor now shows; do not re-show a workspace that the placement just moved away.

### Rule ownership (Hyprland)

- Each rule binds a workspace to a monitor by description: `hl.workspace_rule({ workspace = "1", monitor = "desc:Dell Inc. DELL S2722DC ABC1234", default = true })`. The description is the key of the head paired at apply time (for regex aliases, the actual monitor's key), so rules survive connector renames. `default = true` only on the first listed workspace of each output.
- The daemon keeps its rule handles in a Lua global table inside Hyprland, `__workspace_rs.rules`, keyed by the full rule spec (`workspace|monitor|default`). It lives in Hyprland's Lua state, not in the daemon, so a restarted daemon finds and retires rules left by a crashed one.
- The daemon never drops a handle (on 0.57 a reload removes the handles together with their rules and the table, see below). "Removing" a rule means `set_enabled(false)`; desiring it again re-enables the same handle. So the number of rules the tool creates is bounded by the distinct specs ever used in a Hyprland session, and disabled rules cannot pile up beyond that.
- One rules-script `eval` per apply, after the `j/configerrors` read, the disable-only `eval` (only when the record is empty) and the `j/workspacerules` ownership check of phase 4; it starts with the preamble below:
  1. every handle in the table whose spec is not desired and that is enabled: `set_enabled(false)`;
  2. every desired spec: nothing if its handle is enabled, `set_enabled(true)` if it is disabled, otherwise create the rule and store the handle.
- `set_enabled` is called only on a handle that is not already in the wanted state, in the disable-only `eval` too: each call, and each new rule, makes Hyprland evaluate its monitor rules again, which resets a layout whose client has exited (spike 5).
- No-match: step 1 disables every handle.
- After `configreloaded`: on Hyprland 0.57 a reload wipes both the rules and the Lua table (spike 1, outcome C), so the daemon empties its record (through the sticky reload flag of phase 4) and recreates the current group's rules; there is no validity check and no `repl` in the apply path (spike findings, round-10 and later rulings). Every rules script starts with `__workspace_rs = __workspace_rs or { rules = {} }`.
- The `desc:` value is the key with commas removed, then trimmed (Hyprland strips commas from monitor descriptions and trims the text after `desc:` before matching); the table key keeps the key as is.
- Rules created by the user's own config are never touched.
- Spike 1 outcomes that stop the build and send the design back for revision: Lua globals do not persist between `eval` calls; or after `hyprctl reload` the eval-created rules stay active while the table is gone (rules alive, ownership lost). Outcomes that need no change: table and rules both survive reload with working handles; table survives but rules are cleared (would need a rebuild; cannot happen on 0.57 by the source, spike findings); both are gone (what 0.57 does, outcome C). Spike 1 must show which one happens and that a surviving handle's `set_enabled` still changes `workspacerules -j` after reload, or that it does not.

### Structure

```
src/
  main.rs        CLI: daemon | save <name> | check | status | apply
  config.rs      TOML model, validation
  matcher.rs     effective set, assignment, ranking (pure, unit-tested)
  plan.rs        target state + workspace move plan (pure, unit-tested)
  output/        wlr-output-management client: snapshots, apply, verify
  lid.rs         logind LidClosed + PrepareForSleep via zbus
  workspace/     trait WorkspaceBackend; hyprland.rs (socket + socket2 + Lua scripts)
  notify.rs      org.freedesktop.Notifications via zbus
  daemon.rs      event loop, dirty flag, generation, debounce, apply sequence
```

- **Threads:** one per event source (Wayland, logind, Hyprland socket2), each sending events over an `mpsc` channel to the daemon loop, which owns the dirty flag, debounce and apply sequence. The generation counter is a shared atomic (see Triggers). The Wayland thread owns the connection: the daemon sends it apply requests over a channel and it keeps dispatching protocol events while an apply is in flight, so head events are never stuck behind an apply. No async runtime.
- **Hyprland IPC:** Unix sockets at `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` and `.socket2.sock`. Command socket: one connection per request, write the request, read to EOF; `j/` prefix for JSON; `[[BATCH]]` with `;` separators for batches exists, but the daemon sends one command per request (spike findings). socket2: newline-separated `EVENT>>DATA` lines. Spike 2 confirms framing and the exact Lua move/focus calls on 0.57. No `hyprctl` subprocess.
- **WorkspaceBackend:** a small trait (`set_rules`, `move_and_show`, `monitors`, `workspaces`, `events`) with one implementation, kept because the user wants other compositors later.
- **`status`:** connected heads with their key and connector, lid state, matched group and ranking, owned rules, planned vs actual workspace placement.
- **`save <name>`:** captures every connected head in the effective set, including heads the user disabled (`enabled = false`); with the lid closed and the panel off by policy, the panel is left out, matching the effective set. New monitors get a proposed alias (`monitor-1`, ...) and a `[monitors]` line. Before printing, it merges the new group (and new aliases) into the loaded config and runs the matcher against the live snapshot: the new group must be the winner, with the assignment it was captured from, and must not duplicate an existing group's alias set. Otherwise it fails and names the group that wins or collides. Prints TOML to stdout.
- Logging to stderr (journald under systemd) with `log` + `env_logger`; `-v` for debug.

### Build and packaging

- Toolchain: any Rust ≥ 1.89 (`rust-version = "1.89"` in `Cargo.toml`; `std::fs::File::try_lock` needs it). The repo carries no machine-specific toolchain paths. On the user's Fedora laptop rustup's 1.86 comes first in `PATH`, so local builds there use Fedora's `/usr/bin/cargo` with `RUSTC=/usr/bin/rustc` (a local habit, not a repo setting). `Cargo.lock` is committed and builds use `--locked`.
- Crates: from crates.io (user decision, 2026-12-15, replacing the earlier Fedora-packages-only rule), with the versions above as minimums. Only runtime dependency outside Rust: `libwayland-client` is not needed (`wayland-client` default backend is pure Rust); D-Bus is reached over its socket by `zbus`. Packaging check: `cargo vendor` into a scratch directory followed by `cargo build --offline --locked` against it must succeed. Distro packages (RPM `.spec`, Arch PKGBUILD, others) come later and are not part of v1.
- Runtime assumptions, all common to systemd distros (Fedora, Arch, ...): logind on the system bus for the lid (missing logind only disables lid handling), a notification daemon on the session bus (optional), systemd user units for the service (optional; the binary runs without it).
- Systemd user unit `workspace-rs.service`, `PartOf=graphical-session.target`, `Restart=on-failure`. Started from the existing `hl.on("hyprland.start", function() ... end)` block in `hyprland.lua` (the Lua config has no `exec-once` keyword):
  `hl.exec_cmd("systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE && systemctl --user reset-failed workspace-rs; systemctl --user start workspace-rs")`
  Without the import, the unit cannot find either socket.
- If Hyprland exits, the sockets close and the daemon exits non-zero; the next Hyprland start re-imports the environment and starts it again.
- An RPM `.spec` can come later; not part of v1.

### Migration (user's dotfiles, done by hand, documented in README)

1. Move the `hl.monitor({ output = "desc:..." })` lines from `hyprland.lua` into the config as aliases and groups (or capture each desk with `save`).
2. Keep only the catch-all `hl.monitor({ output = "", mode = "preferred", position = "auto-center-down", scale = 1 })` so unknown monitors still light up.
3. Add the `hl.exec_cmd(...)` line above inside the existing `hyprland.start` handler.

## Risks to test first (spikes before the main build)

Ordered by how much a failure would change the design.

1. **Rule handles across evals.** (a) Does a Lua global set in one `hyprctl eval` exist in the next one? (b) What happens to eval-created rules and globals on `hyprctl reload`? (c) Does `set_enabled(false)` stop a rule from applying, does re-enabling restore it, and what does `workspacerules -j` show for disabled rules? Stop-and-revise outcomes are listed under Rule ownership.
2. **Lua rule and dispatch details.** `monitor = "desc:..."` in `hl.workspace_rule` works on 0.57; `default = true` makes a new workspace open there; argument shapes of `hl.dsp.workspace.move` and `hl.dsp.focus`; command socket framing for `eval` and `[[BATCH]]` and the per-command result format.
3. **Protocol behaviour on 0.57.** `make`/`model`/`serial_number` arrive through `wayland-protocols-wlr` 0.3.12 for v4; the review's claims (serial ignored, `test` stubbed, early `done`, disable before apply, rollback on `failed`); acceptance case: change only existing heads (e.g. move a position); record whether the applying manager sends a later `done`, and accept when a fresh binding's first `done` shows the applied state either way; a stale or rejected configuration; head `finished` and new head on replug of the same monitor.
4. **Reload.** `configreloaded` fires on `hyprctl reload`; Hyprland re-applies its own monitor rules over the protocol layout.
5. **Lid sequences.** Close the lid with only the panel enabled and an external connected but disabled: the two-stage apply enables the external before the panel goes off. Close lid at a desk, unplug the last external, open lid: the panel comes back. Suspend/resume with externals swapped while asleep.
6. **Toolchain and packaging.** The crate set builds with `--locked` on Rust 1.89+ and again offline from a `cargo vendor` directory, and the unit sees both sockets after `import-environment`.

Testing aid: Hyprland can create headless outputs (`hyprctl output create headless`) to simulate plug/unplug without hardware.

## Testing

- Unit tests: config parsing/validation, matcher (assignment, ranking, lid cases, no-match), target state (panel policy, never zero outputs, two-stage decision), workspace move plan from live state + group, save's winner check.
- Hyprland backend: tests against a fake Unix socket server, including the generated Lua rule script.
- Daemon loop: with fake event sources, a topology event during the readiness poll, during the move loop, and between stage A and stage B abandons the run (stage B is never sent) and a new run follows the debounce; a verification binding's initial head events alone leave the generation unchanged.
- Manual checklist: boot at home, dock/undock, fast replug of the same monitor, lid close at desk with only the panel on, close → unplug → open, suspend/resume, swap offices, `hyprctl reload`, unknown monitor, daemon restart with rules active.

## Left to the builder

- Exact debounce default (around 1 s) and the verify/readiness timeouts.
- Systemd details beyond the unit fields above.
- Notification wording.
- Error types (`thiserror` / `anyhow`).

## Review log

Revision 2 answers the external review (GPT 6.2 Sol, 2026-12-15):

| Finding | Severity | Change |
|---|---|---|
| Rule removal had no mechanism; `reload config-only` fallback unfounded | blocker | Rule ownership section: Lua handle table, `set_enabled(false)`, survives daemon restart; spike 1 |
| Protocol `succeeded`/serial/`test` cannot be trusted on 0.57 | blocker | Apply phase 2 verifies the next snapshot; generation counter abandons stale runs; readiness check before workspace phases; claims listed as unverified, spike 3 |
| Lid as a separate pre-match step; replug of the same monitor missed by set comparison | blocker | Panel policy folded into the target state and one transaction; topology events set a dirty flag regardless of final set; resume trigger; no-match keeps externals; never zero outputs |
| Phase-level skip, partial IPC failure, focus override, config reload vs manual edits | should-fix | Per-phase skip; moves checked per command; focus restored by monitor; reload row explains Hyprland already resets layout |
| One-to-one assignment, tie-breaks, `priority`, regex literal count, save omitting disabled heads | should-fix | Assignment by permutation with warning; `priority` dropped (conflicts with "most specific wins"); specificity = regex minimum match length; save captures disabled heads and validates with the matcher |
| Locked offline build, explicit rustc, feature packages, service environment | should-fix | Build section pins `/usr/bin/cargo`, `build.rustc`, `--offline`, `Cargo.lock`, feature subpackages; `import-environment` line |
| Backend trait and `save --write` optional | nit | `save --write` cut from v1. Trait kept: the user wants other compositors later |

Revision 3 answers the second review (GPT 6.2 Sol, 2026-12-15):

| Finding | Severity | Change |
|---|---|---|
| Zero-output guard checked only the target; Hyprland can disable the last output before the replacement is enabled | blocker | Two-stage apply when no head stays enabled across the change; stage B only after stage A verifies; failure keeps current outputs on |
| No-match configuration named only the panel (`unconfigured_head`); early `done` could verify a stale snapshot | should-fix | Every head is always named, externals carry live state on no-match; snapshots buffered from submission, only one after `succeeded` verifies |
| Generation counter owned by the blocked daemon loop | should-fix | Shared atomic incremented by the event thread; Wayland thread keeps dispatching during apply; checks between polls and moves; daemon-loop test added |
| Handle reuse fallback contradicted dropping handles; key omitted `default`; reload outcome "rules survive, ownership lost" undecided | should-fix | Handles keyed by full spec, never dropped, re-enabled on reuse; reload reconciles any surviving table; stop-and-revise outcomes listed |
| `exec-once` is legacy syntax in `hyprland.lua`; builds not `--locked` | should-fix | `hl.exec_cmd` inside the existing `hyprland.start` handler (verified in the user's config and the stubs); `--locked --offline` |
| Save only checked that the group matches | should-fix | Save merges into the config and requires the new group to win with its captured assignment and not collide |

Revision 4 answers the third review (GPT 6.2 Sol, 2026-12-15):

| Finding | Severity | Change |
|---|---|---|
| No `done` is guaranteed after `succeeded` on 0.57 when only existing heads change, so verification could time out and block stage B | blocker | Verify from a fresh read-only manager binding opened after `succeeded`; spike 3 acceptance case added |
| Topology event between stage A and stage B | should-fix | Stage B is a generation checkpoint on the Wayland thread; daemon-loop test injects an unplug between stages |
| Lua table survives reload but its rules are cleared (detached handles) | should-fix | `configreloaded` checks handle validity; detached → rebuild table; spike 1 must show which outcome happens |

Revision 5 folds in the fourth review's notes (GPT 6.2 Sol, 2026-12-15, verdict SATISFACTORY):

| Finding | Severity | Change |
|---|---|---|
| Verification binding's initial `head` events could bump the generation | should-fix | Topology events only from the persistent manager; test added |
| Phase 4 skip could run before the reload validity check; "never dropped" too broad | should-fix | Validity check before the skip; wording limited to handles that control a registered rule |
| Spike 3 acceptance assumed no later `done` | nit | Record it; accept on the fresh binding's state either way |

After revision 5 (2026-12-15), the user allowed crates from crates.io and made the tool distro-neutral: it must build and run on their Arch machine too and be packageable for several package managers later. Goal 6, the anti-goals, Build and packaging, and spike 6 changed accordingly; the Fedora versions in Constraints are kept as reference minimums. Nothing else in the design depends on it.

After the Hyprland spikes (findings doc, rulings of 2026-12-15 to 2026-12-24): reload outcome (C) on 0.57 replaces the revision-4 and revision-5 validity-check rows above. Phase 4 is now the `j/configerrors` read, a disable-only `eval` when the record is empty, the `j/workspacerules` ownership check and one rules-script `eval`. `desc:` values drop commas, and commands go one per request without `[[BATCH]]`.
