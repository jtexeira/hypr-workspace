# workspace-rs

A daemon for Hyprland that sets up your monitors and puts your workspaces on the right ones.

You describe each place where you use the computer as a **group**: the exact set of monitors connected there, with their positions and workspaces. When a monitor is plugged in or out, the lid opens or closes, or the computer wakes up, the daemon looks for the group that fits. It then:

1. sets mode, position, scale and rotation of every monitor in the group;
2. binds the listed workspaces to their monitors, so that new ones open in the right place;
3. moves the listed workspaces that are already open.

Monitors are recognised by make, model and serial number, not by connector name (`DP-2`), which can change at every plug-in. Workspaces that no group lists are left alone.

## Requirements

- Hyprland 0.57 or newer with a Lua config (`hyprland.lua`). It does not work with a `hyprland.conf`: Hyprland offers the interface it needs only with a Lua config.
- Rust 1.89 or newer to build.
- systemd-logind for the lid and for resume. Without it, the lid counts as open.
- Optional: a notification daemon, and systemd user services to run the daemon.

Do not run another program that sets the monitor layout, such as kanshi, at the same time.

## Build

```sh
cargo build --release --locked
```

If an older rustup toolchain comes first in your `PATH`, use the one from your distribution. On Fedora:

```sh
RUSTC=/usr/bin/rustc /usr/bin/cargo build --release --locked
```

## Install

```sh
install -Dm755 target/release/workspace-rs ~/.local/bin/workspace-rs
install -Dm644 systemd/workspace-rs.service ~/.config/systemd/user/workspace-rs.service
systemctl --user daemon-reload
```

The commands below expect `~/.local/bin` in your `PATH`. The service does not need that.

## First config

Arrange the monitors and workspaces the way you want them. Then write them to a new config file:

```sh
mkdir -p ~/.config/workspace-rs
workspace-rs save home > ~/.config/workspace-rs/config.toml
workspace-rs check
```

This overwrites the file, so do it only for the first group. `check` prints `ok`. You can now rename `monitor-1` and so on to something readable, and edit the workspace lists.

For every other set of monitors, connect it, arrange it and run:

```sh
workspace-rs save office
```

This also works while the daemon runs: no group matches a new set, so the daemon leaves your changes alone.

With a config file in place, `save` only prints what to add. Copy the alias lines into `[monitors]` and the group to the end of the file. If the daemon runs already, load the change:

```sh
workspace-rs check && systemctl --user reload workspace-rs
```

To change a group later, see [Rearrange your monitors](#rearrange-your-monitors).

Every set needs its own group. For a laptop with one external monitor these are usually three: both, the laptop alone, and the external monitor alone for when the lid is closed. To capture the last one, run `save` with the lid closed. If you want to arrange the monitors in that state first, use `hl.monitor`, or stop the daemon: `wlr-randr` has no effect there while the daemon runs.

## Start it from Hyprland

The service needs `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE`, which only Hyprland knows. So Hyprland starts it. Put this line into the `hyprland.start` handler in `hyprland.lua`, or add the whole block if there is none:

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE && systemctl --user reset-failed workspace-rs; systemctl --user start workspace-rs")
end)
```

`reset-failed` clears failed starts from an earlier session, which could otherwise block this one. The message "not loaded" from it is harmless.

To start the daemon now, without logging in again, run the same in a terminal inside Hyprland:

```sh
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
systemctl --user start workspace-rs
journalctl --user -u workspace-rs -n 20
```

The log shows `applying: Startup` and the group that matched, or `no group matches`. `workspace-rs status` shows more.

If the daemon cannot start, for example because of an error in the config, systemd tries five times and gives up. Read the log, fix the cause, then run:

```sh
systemctl --user reset-failed workspace-rs
systemctl --user start workspace-rs
```

Without systemd, run `workspace-rs daemon` from the same handler. It logs to stderr.

## If a screen is dark or wrong

1. If you still see a terminal, go to step 2. If not, press Ctrl+Alt+F3, log in and run:

   ```sh
   export HYPRLAND_INSTANCE_SIGNATURE=$(ls -t "$XDG_RUNTIME_DIR/hypr" | head -1)
   ```

2. Stop the daemon and go back to the layout of your Hyprland config:

   ```sh
   systemctl --user stop workspace-rs
   hyprctl reload
   ```

   Without systemd, the first command is `pkill -x workspace-rs`.

3. If you used Ctrl+Alt+F3, go back with Ctrl+Alt+F1 or Ctrl+Alt+F2.

4. Still dark? Check that `hyprland.lua` has this line, then run `hyprctl reload` again:

   ```lua
   hl.monitor({ output = "", mode = "preferred", position = "auto", scale = 1 })
   ```

5. The daemon starts again at the next login. To prevent that, move its config away:

   ```sh
   mv ~/.config/workspace-rs/config.toml ~/.config/workspace-rs/config.toml.off
   ```

To find the cause, run `journalctl --user -u workspace-rs -n 50`. When the config is corrected and back in its place, run:

```sh
workspace-rs check && systemctl --user reset-failed workspace-rs
systemctl --user start workspace-rs
```

## Move your monitor rules

If `hyprland.lua` already has a rule for each monitor:

1. Move the `hl.monitor({ output = "desc:..." })` lines from `hyprland.lua` into the config as aliases and groups (or capture each desk with `save`).
2. Keep only the catch-all `hl.monitor({ output = "", mode = "preferred", position = "auto-center-down", scale = 1 })` so unknown monitors still light up.
3. Add the `hl.exec_cmd(...)` line above inside the existing `hyprland.start` handler.

You can do this one desk at a time. While no group matches, external monitors get their layout from Hyprland, so the `hl.monitor` lines for a desk you have not captured yet still work. While a group matches, its layout wins over all `hl.monitor` lines.

Remove your own `hl.workspace_rule` lines for workspaces that a group lists. See [Known limits](#known-limits).

## Rearrange your monitors

While a group matches, the daemon's layout wins. Changes with `hl.monitor` or with other tools, such as `wlr-randr`, have no effect, even if the tool reports success. What to do depends on whether the connected monitors have a group. `workspace-rs status` shows it.

**No group matches.** Arrange the monitors, then run `workspace-rs save <name>` and add what it prints to the config. With the lid closed or only one monitor on, use `hl.monitor` for that, or stop the daemon first: see [Known limits](#known-limits).

**A group matches.** Edit its `position`, `mode`, `scale` or `transform` in the config. Then run:

```sh
workspace-rs check && systemctl --user reload workspace-rs
```

Or arrange the monitors with another tool:

1. Stop the daemon: `systemctl --user stop workspace-rs`
2. Arrange the monitors.
3. Delete the old group from the config. `save` refuses a second group for the same monitors.
4. Run `workspace-rs save <name>` and add what it prints to the config.
5. Start the daemon: `workspace-rs check && systemctl --user start workspace-rs`

## Commands

| Command | What it does |
|---|---|
| `workspace-rs daemon` | Runs the daemon. Only one can run at a time. |
| `workspace-rs check [path]` | Checks the config, or the file at `path`. Prints `ok`, or the errors with their lines. A syntax error, a wrong type or an unknown key is reported alone. |
| `workspace-rs status` | Shows the monitors with their names, the lid, the group that matches, and where the layout or a workspace differs from it. |
| `workspace-rs apply` | Applies the matching group now and moves the workspaces. The daemon does it if one is running. |
| `workspace-rs save <name>` | Prints a group for the monitors as they are now. Changes nothing. |

`-v` logs more, also what is sent to Hyprland and the start of its answers, which can hold window titles. `RUST_LOG` is used instead if it is set.

The exit status is 0 on success, 1 on an error and 2 on wrong usage. `apply` also fails when no group matches, or when the layout or a workspace could not be set.

`status`, `apply` and every run of the daemon empty the list that `hyprctl configerrors` reports. They do not remove the error overlay on the screen. So that nothing is lost, `status` reads the list first and prints it, and the daemon and `apply` log it as warnings.

## Config

The file is `$XDG_CONFIG_HOME/workspace-rs/config.toml`, normally `~/.config/workspace-rs/config.toml`. If you set `XDG_CONFIG_HOME` yourself, the systemd user session must have it too.

The daemon does not watch the file. After a change, run:

```sh
workspace-rs check && systemctl --user reload workspace-rs
```

If the file has errors, the daemon logs them and keeps the old config. A reload moves workspaces only when another group matches than before, or when the last run failed. To move them in any case, run `workspace-rs apply`.

### Example

```toml
[monitors]
# alias = "make model serial"
laptop    = "BOE 0x0A1B"
home-main = "Dell Inc. DELL U2723QE ABC1234"
home-side = "LG Electronics 24BL650C 000XYZ11"
# Any monitor of this model, for hot desks
desk      = { regex = 'Dell Inc\. DELL P2419H .*' }

[[group]]
name = "home"
  [[group.output]]
  monitor    = "home-main"
  mode       = "2560x1440@59.95"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "home-side"
  position   = [-1080, 0]
  transform  = 90
  workspaces = [4, 5]
  [[group.output]]
  monitor    = "laptop"
  position   = [320, 1440]

[[group]]
name = "home, lid closed"
  [[group.output]]
  monitor    = "home-main"
  mode       = "2560x1440@59.95"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "home-side"
  position   = [-1080, 0]
  transform  = 90
  workspaces = [4, 5]

[[group]]
name = "hot desk"
  [[group.output]]
  monitor    = "desk"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 1080]
  workspaces = [4, 5]

[[group]]
name = "laptop only"
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 0]
```

### `[monitors]`

Each line gives a monitor a short name, the alias. The value is one of:

- `"make model serial"`: the exact text that `workspace-rs status` shows for the monitor. The serial is missing for monitors that have none, such as most laptop panels. This is also the text after `desc:` in a Hyprland rule, unless it has a comma, which Hyprland removes.
- `{ regex = '...' }`: a regular expression that must match the whole text. Single quotes save you from doubling every backslash.
- `{ desc = "...", internal = true }` or `{ regex = '...', internal = true }`: the same, and the monitor counts as the built-in panel. You need this only if the panel's connector does not start with `eDP` or `LVDS`.

### `[[group]]` and `[[group.output]]`

A group has a unique `name` and one `[[group.output]]` for each monitor that is connected.

| Key | Default | Meaning |
|---|---|---|
| `monitor` | required | An alias from `[monitors]`. |
| `enabled` | `true` | `false` keeps the monitor off. It must still be connected for the group to match. |
| `mode` | `"preferred"` | `"preferred"`, `"2560x1440"` (highest refresh rate) or `"2560x1440@59.95"` (the closest rate, at most 0.5 Hz away). If the monitor does not offer the mode, its preferred one is used and the log has a warning. |
| `position` | required if enabled | `[x, y]` of the top left corner, in pixels after scaling and rotation. |
| `scale` | `1.0` | Above `0.1` and at most `10`. The width and the height of the mode, divided by the scale, must be whole numbers. If they are not, the nearest valid scale is used and the log has a warning. You can round: `1.33` means 4/3. If no valid scale is near, Hyprland chooses one, and the layout counts as not applied. |
| `transform` | `0` | `0`, `90`, `180`, `270`, `"flipped"`, `"flipped-90"`, `"flipped-180"` or `"flipped-270"`. These are Hyprland's transforms 0 to 7, in this order. |
| `workspaces` | none | Workspace numbers. The first one is the monitor's default. A workspace can be listed once per group, and not on a disabled monitor. |

### `[settings]`

Optional. These are the defaults:

```toml
[settings]
debounce_ms       = 1000  # wait until no monitor has come or gone for this long
verify_timeout_ms = 2000  # how long the compositor may take to show the layout
ready_timeout_ms  = 2000  # how long Hyprland may take to list the monitors
```

A change of `verify_timeout_ms` takes effect when the daemon is restarted.

## How it decides

**Which group.** A group matches when its outputs and the connected monitors pair up one to one, with none left over on either side. If several groups match, the one with more exact aliases wins. Then the one with the longer regular expressions wins, measured by the shortest text each can match. Then the first in the file wins, and the log has a warning.

**The lid.** With the lid closed and another monitor connected, the panel is turned off and does not count as connected. In every other case it counts. If a layout would leave no monitor on, the panel stays on.

**No group.** If nothing matches, you get one notification that names the monitors. External monitors get the layout from your Hyprland config, and you can change it by hand. The panel follows the lid, no workspace is moved and the rules of the last group are turned off.

**Changes by hand.** You can move workspaces by hand. They stay there until the next plug, unplug, lid change, resume or `apply`. A Hyprland reload does not move them back.

You can change the monitors by hand only while no group matches. A Hyprland reload brings back the layout from your Hyprland config, so run `save` before that. While a group matches, changes to the monitors have no effect: see [Rearrange your monitors](#rearrange-your-monitors).

## Known limits

- **Identical monitors.** Two monitors with the same make, model and serial cannot be told apart. `save` refuses such a set. With one regular expression for several of them, they can swap places.
- **Similar names.** Hyprland binds a workspace to the first monitor whose name *starts with* the given text. If the full name of one monitor is the start of another's, a workspace can open on the wrong one.
- **Your own workspace rules win.** If your Hyprland config has a rule for a workspace that a group lists, the daemon leaves that rule in place and logs a warning. It still moves the workspace if it is open.
- **Numbered workspaces only.** Named and special workspaces are left alone. About 100 workspaces per group is the most that Hyprland takes in one request.
- **Focus and cursor.** Moving a visible workspace can move the focus and the cursor for a moment. The focus returns to the monitor that had it.
- **`apply` without a daemon does not last.** Hyprland drops the layout the next time it evaluates its monitor rules, for example after a reload or a rule change. The command says so.
- **The same when the daemon stops.** The layout stays at first, but the one from your Hyprland config can come back at the next rule change or reload. If that config turns the panel off, this can also happen after a restart of the daemon in an unknown set, until the next change of the monitors or the lid.
- **A panel that comes back in an unknown set.** It gets the place from your Hyprland config. If that config keeps it off, the daemon turns it on below the other monitors, at scale 1 and without rotation.
- **Other tools in an unknown set.** Tools such as `wlr-randr` have no effect there while the daemon has to keep a monitor on or off. That can be so with the lid closed, with only one monitor on, and when your Hyprland config turns the panel off. `hl.monitor` still works for the external monitors, but it cannot turn off one that the daemon keeps on. To use other tools, stop the daemon first.
- **Dark for a moment in an unknown set.** If your Hyprland config turns the panel off, it can go dark for a moment before the daemon turns it on again. Monitors with an automatic position can move when that happens.
- **Blank screens.** Hyprland answers only when it draws. If the monitors change while the screens are turned off (DPMS), you can get the notification "Monitor layout not applied", and the workspaces are not moved. The next change or `workspace-rs apply` does it. In an unknown set the panel still follows the lid, and the layout from your Hyprland config is brought back completely at the next change or `apply`.
- **Switching from one set of lit monitors to an entirely different one.** The new monitors are turned on before the old ones go off. For that moment, an old monitor in a mode it does not list changes to its preferred mode, and one that lists no modes is turned off.
- **A refused layout.** Hyprland 0.57 accepted every layout in our tests, even modes that the monitor does not list. What it does after it refuses one is not known. The daemon does not assume that the old layout is back: it reports the failure, leaves the workspaces where they are and tries again at the next change.

## Remove it

1. Stop the daemon:

   ```sh
   systemctl --user stop workspace-rs
   ```

2. In `hyprland.lua`, delete the `hl.exec_cmd(...)` line that starts `workspace-rs`. Put back the `hl.monitor` and `hl.workspace_rule` lines that you removed.

3. Delete the program and the service file. If you installed a package, remove that instead.

   ```sh
   rm ~/.local/bin/workspace-rs ~/.config/systemd/user/workspace-rs.service
   systemctl --user daemon-reload
   ```

4. Load your Hyprland config. This also removes the workspace rules that the daemon made.

   ```sh
   hyprctl reload
   ```

5. If you do not need your groups any more, delete them:

   ```sh
   rm -r ~/.config/workspace-rs
   ```

## Packaging

The service file works as it is for a package that puts the binary into `/usr/bin`. It looks in `~/.local/bin` first, so that a user's own build wins. If you do not want that, replace the line with `ExecStart=/usr/bin/workspace-rs daemon`. Install the file to `/usr/lib/systemd/user/workspace-rs.service`. Do not enable it for users: it has no `[Install]` section, because Hyprland must start it.

For a build without network, vendor the crates first:

```sh
mkdir -p .cargo
cargo vendor --locked > .cargo/config.toml
cargo build --release --locked --offline
```

`cargo test --locked` needs no compositor. Some tests are skipped if `dbus-daemon` or `lua` (or `luajit`) is missing.

## License

[MIT](LICENSE)
