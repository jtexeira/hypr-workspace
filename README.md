# workspace-rs

A Hyprland daemon that remembers your desks. Plug in at home, at the office or nowhere at all, and each monitor gets its layout and each workspace lands on the monitor where you want it.

You describe every desk once, as a **group** of monitors with their positions and workspaces. The daemon applies the group that fits when you log in, plug or unplug a monitor, open or close the lid, or wake the computer.

```console
$ workspace-rs status
Lid: open
Monitors:
  DP-2: Dell Inc. DELL U2723QE ABC1234
    2560x1440@59.951 at [0, 0], scale 1.0, transform 0
  eDP-1: BOE 0x0A1B
    1920x1080@60.049 at [320, 1440], scale 1.0, transform 0
Group: home (specificity: 2 exact, 0 regex)
  DP-2 is home-main
  eDP-1 is laptop
Layout:
  DP-2: as planned
  eDP-1: as planned
Workspaces:
  1 on DP-2: as planned
  2 on DP-2: as planned
  9 on eDP-1: as planned
...
```

- It knows monitors by make, model and serial number. Connector names such as `DP-2` can change at every plug-in, so it does not use them.
- One regular expression can cover every monitor of a model, for offices with hot desks.
- Closing the lid at a desk is a set of its own, with its own layout.
- It moves workspaces that are already open and tells Hyprland where to open new ones. It leaves workspaces that no group lists alone.
- In a place it does not know, it tells you once and leaves the external monitors to your Hyprland config.

## Requirements

- Hyprland 0.57 or newer with a Lua config (`hyprland.lua`). It does not work with `hyprland.conf`, because Hyprland has the interface it needs only with a Lua config.
- Rust 1.89 or newer to build.
- systemd-logind, for the lid and for waking up. Without it, the lid counts as open.
- Optional: a notification daemon, and systemd user services to run the daemon.

Stop other programs that set the monitor layout, such as kanshi. Two of them would work against each other.

## Quick start

### 1. Build and install

There is no package yet, so build it from source:

```sh
git clone https://github.com/jtexeira/hypr-workspace
cd hypr-workspace
cargo build --release --locked
install -Dm755 target/release/workspace-rs ~/.local/bin/workspace-rs
install -Dm644 systemd/workspace-rs.service ~/.config/systemd/user/workspace-rs.service
systemctl --user daemon-reload
```

The commands below expect `~/.local/bin` in your `PATH`.

If the build says that your Rust is too old, an old rustup toolchain may come first in your `PATH`. Run `rustup update stable`, or use the Rust of your distribution with `RUSTC=/usr/bin/rustc /usr/bin/cargo build --release --locked`.

### 2. Save your first desk

Arrange the monitors and workspaces the way you want them. Then write them to a new config file. This overwrites an existing one:

```sh
mkdir -p ~/.config/workspace-rs
workspace-rs save home > ~/.config/workspace-rs/config.toml
workspace-rs check
```

`check` prints `ok`. You can now rename `monitor-1` and so on to something readable, and edit the workspace lists.

### 3. Start it from Hyprland

The daemon needs `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE`, which only Hyprland knows, so Hyprland has to start it. Put this line into the `hyprland.start` handler in `hyprland.lua`, or add the whole block if there is none:

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE && systemctl --user reset-failed workspace-rs; systemctl --user start workspace-rs")
end)
```

`reset-failed` clears failed starts from an earlier session, which could otherwise block this one. If it says "not loaded", ignore it.

To start the daemon now, without logging in again, run this in a terminal inside Hyprland:

```sh
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
systemctl --user start workspace-rs
workspace-rs status
```

Without systemd, run `workspace-rs daemon` from the same handler. It logs to stderr.

### 4. Add your other desks

Every set of monitors needs its own group. A laptop with one external monitor usually has three: both, the laptop alone, and the external monitor alone for when the lid is closed.

Connect the set, arrange it and run:

```sh
workspace-rs save office
```

This prints what to add and changes nothing. Copy the alias lines into `[monitors]` and the group to the end of the config. Then load it:

```sh
workspace-rs check && systemctl --user reload workspace-rs
```

To capture a set with the lid closed, run `save` with the lid closed. While the daemon runs, `wlr-randr` has no effect in that state. Use `hl.monitor` to arrange the monitors there, or stop the daemon first.

If `hyprland.lua` already has rules for your monitors or workspaces, see [how to move them](docs/configuration.md#move-your-rules-out-of-hyprlandlua).

## Config

The file is `~/.config/workspace-rs/config.toml`:

```toml
[monitors]
# alias = "make model serial", as `workspace-rs status` shows it
laptop    = "BOE 0x0A1B"
home-main = "Dell Inc. DELL U2723QE ABC1234"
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
  monitor    = "laptop"
  position   = [320, 1440]
  workspaces = [9, 10]

[[group]]
name = "hot desk"
  [[group.output]]
  monitor    = "desk"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 1080]
```

The daemon does not watch the file. After a change, run `workspace-rs check && systemctl --user reload workspace-rs`. If the file has errors, the daemon logs them and keeps the old config.

[docs/configuration.md](docs/configuration.md) has every key, how the daemon chooses a group, and how to rearrange a desk.

## Changes by hand

You can move workspaces by hand. They stay there until the next plug, unplug, lid change, wake-up or `workspace-rs apply`.

You cannot move monitors by hand while a group matches. `wlr-randr` and `hl.monitor` have no effect then, even if they report success. [Change the group instead](docs/configuration.md#rearrange-your-monitors).

## Commands

| Command | What it does |
|---|---|
| `workspace-rs daemon` | Runs the daemon. Only one can run at a time. |
| `workspace-rs check [path]` | Checks the config, or the file at `path`. Prints `ok`, or the errors with their lines. It reports a syntax error, a wrong type or an unknown key alone. |
| `workspace-rs status` | Shows the monitors, the lid, the group that matches, and where the layout or a workspace differs from it. |
| `workspace-rs apply` | Applies the matching group now and moves the workspaces. If a daemon is running, the daemon does it. |
| `workspace-rs save <name>` | Prints a group for the monitors as they are now. Changes nothing. |

`-v` logs more. That includes what is sent to Hyprland and the start of its answers, which can hold window titles. If `RUST_LOG` is set, it is used instead.

The exit status is 0 on success, 1 on an error and 2 on wrong usage. `apply` also fails when no group matches, or when the layout or a workspace could not be set.

`status`, `apply` and every run of the daemon empty the list that `hyprctl configerrors` reports. They do not remove the error overlay on the screen. So that nothing is lost, `status` prints the list first, and the daemon and `apply` log it as warnings.

## If a screen is dark or wrong

1. If you still see a terminal, go to step 2. If not, press Ctrl+Alt+F3, log in and run:

   ```sh
   export HYPRLAND_INSTANCE_SIGNATURE=$(ls -t "$XDG_RUNTIME_DIR/hypr" | head -1)
   ```

2. Stop the daemon and go back to the layout of your Hyprland config. Without systemd, the first command is `pkill -x workspace-rs`.

   ```sh
   systemctl --user stop workspace-rs
   hyprctl reload
   ```

3. If you used Ctrl+Alt+F3, go back with Ctrl+Alt+F1 or Ctrl+Alt+F2.

4. Still dark? Check that `hyprland.lua` has this line, then run `hyprctl reload` again:

   ```lua
   hl.monitor({ output = "", mode = "preferred", position = "auto", scale = 1 })
   ```

5. The daemon starts again at the next login. To prevent that, move its config away:

   ```sh
   mv ~/.config/workspace-rs/config.toml ~/.config/workspace-rs/config.toml.off
   ```

To find the cause, read the log with `journalctl --user -u workspace-rs -n 50`. systemd tries a daemon that cannot start five times and then gives up. Once the config is corrected and back in its place, run:

```sh
workspace-rs check && systemctl --user reset-failed workspace-rs
systemctl --user start workspace-rs
```

## Known limits

These are the ones you are most likely to meet. [docs/limits.md](docs/limits.md) has all of them.

- It cannot tell two monitors with the same make, model and serial number apart.
- It handles numbered workspaces only, not named or special ones.
- If your Hyprland config has its own rule for a workspace that a group lists, that rule wins.
- If the monitors change while the screens are turned off (DPMS), the layout may not be applied. The next change or `workspace-rs apply` does it.

## Remove it

1. Stop the daemon with `systemctl --user stop workspace-rs`.
2. In `hyprland.lua`, delete the `hl.exec_cmd(...)` line that starts `workspace-rs`. Put back the `hl.monitor` and `hl.workspace_rule` lines that you removed.
3. Delete the program and the service file, and load your Hyprland config. The reload also removes the workspace rules that the daemon made.

   ```sh
   rm ~/.local/bin/workspace-rs ~/.config/systemd/user/workspace-rs.service
   systemctl --user daemon-reload
   hyprctl reload
   ```

4. If you do not need your groups any more, run `rm -r ~/.config/workspace-rs`.

## Development

```sh
cargo test --locked
```

The tests need no compositor. Some are skipped if `dbus-daemon` or `lua` (or `luajit`) is missing. CI also runs `cargo fmt --check` and clippy with warnings as errors.

The [design](docs/superpowers/specs/2026-12-15-hypr-workspace-design.md) explains how the daemon works, and the [findings](docs/superpowers/spikes/2026-12-15-findings.md) record how Hyprland behaved in our tests.

### Packaging

- The service file works as it is for a package that puts the binary into `/usr/bin`. Install it to `/usr/lib/systemd/user/workspace-rs.service`.
- It looks in `~/.local/bin` first, so that a user's own build wins. If you do not want that, use `ExecStart=/usr/bin/workspace-rs daemon`.
- Do not enable it for users. It has no `[Install]` section, because Hyprland must start it.

For a build without network, vendor the crates first:

```sh
mkdir -p .cargo
cargo vendor --locked > .cargo/config.toml
cargo build --release --locked --offline
```

## License

[MIT](LICENSE)
