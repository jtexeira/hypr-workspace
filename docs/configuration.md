# Configuration

The file is `$XDG_CONFIG_HOME/workspace-rs/config.toml`, normally `~/.config/workspace-rs/config.toml`. If you set `XDG_CONFIG_HOME` yourself, the systemd user session must have it too.

The daemon does not watch the file. After a change, run:

```sh
workspace-rs check && systemctl --user reload workspace-rs
```

If the file has errors, the daemon logs them and keeps the old config. A reload moves workspaces only when another group matches than before, or when the last run failed. To move them in any case, run `workspace-rs apply`.

## Example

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

## `[monitors]`

Each line gives a monitor a short name, the alias. The value is one of:

- `"make model serial"`: the exact text that `workspace-rs status` shows for the monitor. The serial is missing for monitors that have none, such as most laptop panels. This is also the text after `desc:` in a Hyprland rule, unless it has a comma, which Hyprland removes.
- `{ regex = '...' }`: a regular expression that must match the whole text. Single quotes save you from doubling every backslash.
- `{ desc = "...", internal = true }` or `{ regex = '...', internal = true }`: the same, and the monitor counts as the built-in panel. You need this only if the panel's connector does not start with `eDP` or `LVDS`.

## `[[group]]` and `[[group.output]]`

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

## `[settings]`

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

## Rearrange your monitors

While a group matches, the daemon's layout wins. Changes with `hl.monitor` or with other tools, such as `wlr-randr`, have no effect, even if the tool reports success. What to do depends on whether the connected monitors have a group. `workspace-rs status` shows it.

**No group matches.** Arrange the monitors, then run `workspace-rs save <name>` and add what it prints to the config. With the lid closed or only one monitor on, use `hl.monitor` for that, or stop the daemon first: see [Known limits](limits.md).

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

## Move your rules out of `hyprland.lua`

If `hyprland.lua` already has a rule for each monitor:

1. Move the `hl.monitor({ output = "desc:..." })` lines from `hyprland.lua` into the config as aliases and groups (or capture each desk with `save`).
2. Keep only the catch-all `hl.monitor({ output = "", mode = "preferred", position = "auto-center-down", scale = 1 })` so unknown monitors still light up.
3. Add the line that starts the daemon to your `hyprland.start` handler, as in the [README](../README.md#3-start-it-from-hyprland).

You can do this one desk at a time. While no group matches, external monitors get their layout from Hyprland, so the `hl.monitor` lines for a desk you have not captured yet still work. While a group matches, its layout wins over all `hl.monitor` lines.

Remove your own `hl.workspace_rule` lines for workspaces that a group lists. See [Known limits](limits.md).
