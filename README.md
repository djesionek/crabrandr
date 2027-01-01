<p align="center">
  <img src="crates/crabrandr-gui/icons/logo.svg" alt="crabrandr logo: a red crab whose stalked eyes are two monitors" width="160">
</p>

# crabrandr 🦀

A display layout manager for X11, written in Rust: ARandR's editor, plus the parts everyone
scripts around it.

- **Editor** — arrange your screens graphically.
- **Automatic profiles** — plug in a known set of monitors, get the layout you used last time.
- **i3 restore** — workspaces and windows go back to the screens they were on.
- **Quick chooser** — extend / mirror / external only, one keypress away.

> **Status:** not released yet (version 0.1.0 is prepared; see [the changelog](CHANGELOG.md)).
> The command line, daemon, editor, chooser, ARandR import and export, i3 restore and the tray
> icon are in place. The tests run against a fake display, and the ones under Xvfb with i3 run
> in CI. **On real hardware it has been tried on one laptop with docks, under i3 with the
> `modesetting` driver:** undock and re-dock, a known setup getting its layout by itself, the
> panel coming back when undocked while it was off, the lid closed while docked, pause and
> resume, the chooser on a setup without a profile (the choice is remembered) and from a key
> binding with the keyboard, a dock that had refused a configure, an X server that refuses
> a screen size, and workspace and window restore; and, in the editor, position, primary
> output, on/off, rotation, reflection, resolution, refresh rate and scale. **Not tried:**
> other drivers, other window managers and a longer time of daily use. So keep a way back when
> you try it (a known-good `xrandr` command, for example).

![The editor with three made-up monitors](docs/images/editor.png)

It follows the system's light or dark preference:

![The same in the dark appearance](docs/images/editor-dark.png)

- [Command line](docs/CLI.md) and the [man pages](dist/man)
- [Specification](docs/SPEC.md)
- [Roadmap](docs/ROADMAP.md)
- [Implementation plan](docs/IMPLEMENTATION.md)

## Installing

There are no published packages yet. An Arch package is prepared in
[`dist/aur/PKGBUILD`](dist/aur/PKGBUILD); [releasing](dist/RELEASING.md) lists what is left.

### The short way

With a Rust toolchain, from a clone of this repository, as your own user (never with sudo):

```sh
dist/local.sh install --i3
```

It builds both programs with `cargo install --locked` into `~/.cargo/bin` (`CARGO_INSTALL_ROOT`
or `CARGO_HOME` change that; `install.root` in Cargo's config is not read) and puts the man
pages, the desktop file, the icon (in the hicolor theme) and the systemd user unit, with the
path of the installed program in the unit and the desktop file, under your own directories.
`--i3` adds the autostart to the i3 config, between two marker comments:

```
# >>> crabrandr >>> added by dist/local.sh
exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service
# <<< crabrandr <<<
```

The daemon then starts with your next i3 login. Without `--i3` the script prints the line
instead. Run it again to update: a daemon that runs through the unit is restarted, one that
does not run stays off. `--dry-run` shows what would happen and changes nothing. The editor
and the chooser load the X11 client libraries and `libxkbcommon-x11` when they start.

Launchers that read desktop files (`rofi -show drun`, `i3-dmenu-desktop`) show the menu entry
whatever their `PATH` is; `dmenu_run` and `rofi -show run` list only the programs on `PATH`.
If `~/.cargo/bin` (or the directory you chose) is not on it, the script says so: add it for the
whole session, before i3 starts (in a file your login reads, such as `~/.profile` with many
login managers), not only in your shell's rc file. If the `PATH` has another `crabrandr-gui`
that comes first, such as a package's, the script names that one instead: it is the one those two
start. The script sees only the `PATH` of the shell it runs in, so all this applies also if the
session's `PATH` differs. It edits no shell or session file.

If the directory holds a `=`, which a desktop file cannot express, the menu entry runs
`crabrandr-gui` by name and needs the `PATH` too. A directory with a `%` gives an entry that
follows the specification but that GLib-based launchers reject and hide; `i3-dmenu-desktop`
starts it. A directory with a `:` cannot be on the `PATH` at all.

What the script does when in doubt:

- A unit, man page or desktop file that you changed, or that is a link, is kept and named.
  Move it away and run `install` again to get the new one.
- If a build fails, the programs installed before stay as they were.
- The i3 config edited is `~/.config/i3/config`, or `~/.i3/config` if only that one exists.
  It is copied first (`config.crabrandr-backup`), and a link stays a link. With neither
  file, none is created, as it would replace i3's defaults.
- The config is left alone if it starts the daemon already (files it includes are not
  searched), if it is read-only, if it ends in a `\`, or if the marker lines are incomplete
  or the line between them was changed.
- The chooser's key binding is not added: [choose a key](#the-chooser) yourself.

### By hand

```sh
cargo install --locked --path crates/crabrandr
cargo install --locked --path crates/crabrandr-gui   # the editor and the chooser
```

Both go to `~/.cargo/bin`. The man pages are copied:

```sh
mkdir -p ~/.local/share/man/man1
cp dist/man/*.1 ~/.local/share/man/man1/
man -M ~/.local/share/man crabrandr
```

The unit and the i3 line are described under [Starting the daemon](#starting-the-daemon).

## Uninstalling

```sh
dist/local.sh uninstall
```

It stops the daemon that runs through the unit (a running trial is taken back first) and
removes what `install` put there, the i3 block included; the i3 config is copied first and
the copies stay. The programs are removed from every directory `install` built into; if cargo
cannot remove one, it is named and `uninstall` can be run again. It also removes an install
made by hand as above, as far as the files are unchanged (a copy of the shipped desktop file
included). Your profiles, `config.toml` and state stay, and it says where they are;
`--purge` removes `~/.config/crabrandr` and `~/.local/state/crabrandr` too (or the ones
under `XDG_CONFIG_HOME` and `XDG_STATE_HOME`), after a question. A directory that is a link
is kept. `--dry-run` works here too.

It leaves alone: files you changed, programs installed elsewhere (`/usr/bin`) and their
daemon, and lines of your own in the i3 config. A daemon started with `exec crabrandr daemon`
is not stopped; stop it with `pkill -x crabrandr`, or log out.

## First steps

Arrange the screens with `crabrandr-gui` (or with any tool you use now), then save the
result for the monitors that are connected. `save <name>` does not add a second profile for a
setup: if the connected setup has a profile under another name already, `save` renames it and
replaces its layout.

```sh
crabrandr status            # monitors, setup fingerprint, matching profile, daemon
crabrandr save desk         # the layout on screen is now the profile `desk`
crabrandr list              # profiles and unbound layouts; `*` marks the current setup
crabrandr apply desk
crabrandr preset --no-save mirror   # try a preset and keep `desk` as it is; the presets are
                            # extend-right, extend-left, extend-above, mirror,
                            # external-only, internal-only
crabrandr export desk       # the profile as an ARandR script
```

Without `--no-save`, `preset`, and `apply` of an unbound layout, also save what they applied
as the profile of the connected setup, replacing its layout;
`--no-save` or `auto_save = false` prevents that.

Every command that reports a result takes `--json`; `daemon` and `chooser` accept it without
effect, and `debug dump`, which writes a file, does not take it. A command that fails prints
one line on stderr. A usage error exits 2 and prints clap's message on stderr, which may run
to several lines (the usage text, or the help when no command is given).

With the daemon running (below), the profile of a setup is applied when its monitors are
plugged in. A layout you change by other means is saved to the setup's profile, unless
`auto_save = false`. `crabrandr pause` stops the daemon applying and saving by itself until
`crabrandr resume`.

## Starting the daemon

The daemon is `crabrandr daemon`. It runs in the foreground, logs to stderr, places its
socket under `$XDG_RUNTIME_DIR`, and exits cleanly on SIGTERM. It needs an X11 session:
`DISPLAY` and `XAUTHORITY` must be set in the environment it runs in, so start it from the
graphical session, not from a plain login shell.

The daemon runs one instance at a time. A second `crabrandr daemon` on the same socket
refuses to start, prints `another daemon is already running`, and exits with status 3. The
first daemon is not affected. A `config.toml` that cannot be loaded stops the daemon at
start with one line naming the file and the problem, and status 4.

There are two ways to start it with i3. Use one of them. Using both is harmless, because
the second start is refused, but pointless.

### Recommended: systemd user unit

The unit file is [`dist/systemd/crabrandr.service`](dist/systemd/crabrandr.service). Copy it
to `~/.config/systemd/user/`, then run `systemctl --user daemon-reload`. The file expects
`/usr/bin/crabrandr`; after `cargo install` change its `ExecStart` line to
`ExecStart=%h/.cargo/bin/crabrandr daemon`. In the i3 lines below, write the full path too
if `~/.cargo/bin` is not on i3's `PATH`.

Start it with the i3 config (`~/.config/i3/config`). i3 does not start
`graphical-session.target`, so the unit must be started from i3 itself. The import passes
i3's `DISPLAY` and `XAUTHORITY` to the user manager before the unit starts:

```
exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service
```

On a desktop that does start `graphical-session.target`, run
`systemctl --user enable crabrandr.service` once instead. The unit then starts with the
session and stops with it. Under i3, `enable` alone does nothing: keep the i3 line.

**What happens at the end of the session:** where `graphical-session.target` is started, the
unit stops when that target stops. Under i3 the target never starts, so the daemon keeps
running until you stop it, or until your user manager stops at logout. The user manager
stops at logout unless lingering is enabled (`loginctl enable-linger`); with lingering, the
daemon keeps running after X has gone. Run `systemctl --user stop crabrandr` to stop it at
any time.

The unit restarts the daemon after a crash, but at most 5 times within 60 seconds. After
that systemd stops trying, and `systemctl --user status crabrandr` shows the unit as failed.
A second instance, refused with status 3, is not restarted, nor is a daemon stopped by a
broken `config.toml` (status 4): fix the file, then `systemctl --user restart crabrandr`. Logs go to the journal:
`journalctl --user -u crabrandr`.

**Why this is the recommended route:** the daemon is supervised, its logs are kept, and
stop, restart and status use the same commands on every desktop.

### Simple: i3 `exec`

If you do not use systemd, or want the fewest moving parts, start the daemon directly from
the i3 config:

```
exec --no-startup-id crabrandr daemon
```

i3 passes its own `DISPLAY` and `XAUTHORITY` to the daemon, so no import is needed. The
drawbacks: nothing restarts the daemon if it crashes, and its stderr output has nowhere to go
unless you redirect it yourself.

## Workspaces and windows (i3)

Each profile keeps its own arrangement of workspaces and windows. When a profile becomes
active again, they go back to where they were when it was last active: a window you moved
while another profile was active returns to the workspace remembered for this one, if that
workspace still exists (i3 closes a workspace once it is empty). A paused daemon moves
nothing by itself.

After a reboot or a new login the workspaces go back to their monitors too: a profile
remembers the last monitor of each workspace by name. Each monitor shows the workspace it showed
last, unless you have opened something there already. The first time you open a workspace in an
i3 session, it is shown on that monitor, with the focus. After that it is yours to move. A
`workspace … output …` line in your i3 config wins over what is remembered.

This counts for each profile. If you log in undocked, open your workspaces and then dock, each
goes to the monitor it has in the docked profile.

This is on by default. Each part can be switched off in `config.toml`:

```toml
[restore]
workspaces = true   # which monitor each workspace is on, and which one each monitor shows
windows = true      # which workspace each window is on
focus = true        # which workspace has the focus
```

With `windows = false` windows stay on the workspace they are on. Restarting i3 in place
moves nothing.

## The chooser

`crabrandr chooser` opens a small popup with the profiles of the connected setup, the
presets and the editor. Bind it to a key in the i3 config:

```
bindsym $mod+p exec --no-startup-id crabrandr chooser
```

With `on_unknown_setup = "chooser"` (the default) the daemon also opens it for a set of
monitors it has no profile for, and when a profile fails to apply. That needs `crabrandr-gui`
beside `crabrandr` or on the daemon's `PATH`. A chooser you close, or choose in, is not opened
again by itself for that setup until the setup got a layout. One that was still open when the
monitors or the lid changed opens again the next time. `crabrandr chooser` always opens it.

Under the systemd unit the daemon starts the popup with `systemd-run --user --scope`, so
stopping or restarting the service leaves it, and an editor opened from it, running.

The number keys and the arrow keys select, Enter applies, Escape closes without a change.

![The chooser](docs/images/chooser.png)

## The editor

`crabrandr-gui` shows the outputs to scale. Drag them into place (they snap to each other;
hold Shift to stop that) and set resolution, rate, rotation, reflection, scale and the
primary output. Ctrl+Z takes back an edit, Ctrl+Shift+Z or Ctrl+Y brings it back, and
**Reset** returns to the layout on screen. **Apply** starts a countdown: unless you keep the
new layout, the old one comes back after `confirm_timeout_s` (15 seconds). **Profiles…**
lists, applies, renames, duplicates and deletes profiles. **Import script…** and **Export
script…** do what the `import` and `export` commands do. The editor works with or without
the daemon.

### i3 window rules

The windows set a `WM_CLASS` (class and instance are the same) for i3 to match:
`crabrandr-editor` for the editor, `crabrandr-chooser` for the chooser and
`crabrandr-tray` for the tray icon. For example, to keep the editor floating:

```
for_window [class="crabrandr-editor"] floating enable
```

## The tray icon

With `tray = true` (the default) the daemon starts `crabrandr-gui tray`, an icon for
i3bar or any other XEmbed tray. A right click opens a menu: the name of the setup's
profile, the presets, the profiles of this setup, pause or resume of the daemon, and the
editor. A left click opens the chooser. Hosts that accept only StatusNotifier items show
no icon. `tray = false` turns it off. Without the daemon, `crabrandr-gui tray` runs it
by hand (pause and resume are then greyed out). Keep `tray_output` of the i3 bar block
on an output that exists: with `tray_output primary` and no primary output the icon is
gone until there is one.

## Configuration

`~/.config/crabrandr/config.toml` (under `$XDG_CONFIG_HOME` if set). The file and every key
are optional; these are the defaults:

```toml
debounce_ms = 500              # how long monitor changes must settle; 0 means no wait
auto_save = true               # save layouts you apply or change as the setup's profile
lid_aware = true               # an open and a closed laptop lid are different setups
on_unknown_setup = "chooser"   # or "nothing", or "preset:<name>", e.g. "preset:mirror"
confirm_timeout_s = 15         # the editor's countdown, 1 to 180
notifications = true           # desktop notifications when the daemon fails at something
tray = true                    # the daemon starts the tray icon; false: no icon
# tray_icon_color = "#e8e8e8"  # colour of the tray icon, "#rrggbb"; the default suits dark bars
# gui_scale = 1.5              # size of the windows and the tray menu, 0.5 to 4; not set: Xft.dpi / 96, else 1

[restore]                      # i3 only
workspaces = true
windows = true
focus = true

[hooks]
pre_apply = []                 # commands run before every apply
post_apply = []                # commands run after it
hook_timeout_s = 10            # per command, at least 1
```

The daemon reads the file when it starts, so restart it after a change. A file with a value
that is not allowed stops it with a message naming the key.

### Size of the windows

`crabrandr-gui` draws the editor, the chooser and the tray menu at a scale it chooses itself,
like most programs of an X11 desktop: `Xft.dpi` divided by 96 when your X resources set it
(`xrdb -query | grep Xft.dpi`), else 1. The size of the screen in millimetres that RandR
reports is never used: it is often wrong for a laptop panel. To change the size, set
`gui_scale` in `config.toml` (a number from 0.5 to 4) or start the program with
`crabrandr-gui --scale 1.25` (also `--scale 1.25 chooser` and `--scale 1.25 tray`); the
option wins over the file, the file over `Xft.dpi`. The daemon starts the chooser and the
tray without options, so for them the file is what counts. `WINIT_X11_SCALE_FACTOR` is ignored.
Only `Xft.dpi` is read (the last line of it wins); a scale that your desktop sets only through
XSETTINGS (for example with `xsettingsd`) is not followed and gives 1: set `gui_scale` then.
At scale 4 a window can be larger than a small screen.

### Tray icon

The icon is two monitors, drawn by hand for 16, 22, 24 and 32 pixels; the bar decides which
by the size of the icon window it gives. The background is transparent, so the bar's colour
shows around it. For a light bar set `tray_icon_color` to a dark colour, for example
`"#333333"`. Enlarged previews of the four sizes are in [docs/tray-icon](docs/tray-icon). The
colour is read when the tray starts; restart the daemon (or the tray) after a change.
Without a compositor the icon takes the bar's `background` colour, so on the focused output,
when i3bar draws `focused_background` in a different colour, the icon sits in a square of
`background`; that is a limit of i3bar's tray, which only offers its parent's background.

### Hooks

A hook is a command, not a shell line: it is split into words and run directly, without
`$VAR`, `~`, pipes or redirections. Use `sh -c '…'` for those:

```toml
[hooks]
post_apply = ["sh -c 'echo $CRABRANDR_PROFILE >> ~/crabrandr-profiles.log'"]
```

Hooks get `CRABRANDR_HOOK` (`pre_apply` or `post_apply`), `CRABRANDR_FINGERPRINT` and
`CRABRANDR_PROFILE` (empty if what is applied is not a saved profile), and only a small part
of your environment. A hook that fails or takes too long never stops the apply. A profile
can have hooks of its own, which run after the global ones.

## Profile files

Profiles are TOML files, `profiles/<name>.toml` beside `config.toml`, one file per profile. You
may edit them: comments and unknown keys are kept when crabrandr writes them again. This is
a profile of a laptop with one external monitor, with the line breaks added for reading
(crabrandr writes `layout` on one line):

```toml
name = "desk"
fingerprint = "<64 hex digits>"    # which setup this is, see `crabrandr status`

# Keyed by monitor, not by connector: "internal" is the laptop panel, "edid:…" a monitor
# with an EDID, "fallback:…" one without a usable one.
[layout.outputs.internal]
state = "enabled"                  # or "disabled", with no other key
mode = { width = 1920, height = 1200, refresh = 60.0, interlaced = false }
position = { x = 0, y = 240 }
rotation = "normal"                # normal, left, inverted, right
reflection = "normal"              # normal, x, y, xy
scale = { x = 1.0, y = 1.0 }       # as `xrandr --scale`
primary = false

[layout.outputs."edid:<64 hex digits>"]
state = "enabled"
mode = { width = 2560, height = 1440, refresh = 60.0, interlaced = false }
position = { x = 1920, y = 0 }
rotation = "normal"
reflection = "normal"
scale = { x = 1.0, y = 1.0 }
primary = true

[hooks]
pre_apply = []
post_apply = []
```

Beside `profiles/`, `layouts/<name>.toml` holds unbound layouts (a `name` and a `layout`
like the above), and `preferred.toml` records which profile you chose for a setup that has
several.

## Coming from ARandR

`crabrandr import` reads the `xrandr` call in an ARandR script. The script is parsed, never
run.

```sh
crabrandr import ~/.screenlayout/desk.sh --name desk
```

- Run it with the monitors of that script connected. If every output the script switches on
  is connected, and every connected output is named in the script with a `--mode` or `--off`, it
  becomes the profile of this setup. Matching is by connector name only: a script says nothing about which monitor
  was there.
- Otherwise it is stored as an *unbound layout* and the output says which connectors did not
  match. `crabrandr apply <name>` applies it only if its monitors can be found.
- If the setup has a profile already, the script is stored as an unbound layout; `--replace`
  (without `--name`) replaces the profile's layout instead.
- Read from each output: `--mode`, `--rate`, `--pos`, `--rotate`, `--reflect`, `--scale`,
  `--primary` and `--off`. Without `--pos` an output is at 0x0. An output without `--mode`
  (or with `--auto`) is skipped. A script with an output at a negative position, or that
  switches no output on, is refused. Anything else is reported as a warning with its line
  number; it is not imported.
- `crabrandr export [name] -o <file>` writes a script ARandR can open, for the way back.
  An existing file is not overwritten.

Key bindings that run `~/.screenlayout/*.sh` can run `crabrandr apply --no-save <name>`
instead. Keep the `--no-save`: a plain apply of an unbound layout saves it as the profile of
the connected setup and replaces what that profile held.

## Coming from autorandr

**crabrandr does not import autorandr profiles.** Its `config` files are not `xrandr`
scripts, and `import` refuses them. Recreate each profile on the hardware it is for:

1. Turn off whatever runs autorandr by itself (its service, udev rule or a line in your
   window manager's config), so that two tools do not fight over the screens.
2. If the crabrandr daemon is running, run `crabrandr pause` (or stop the daemon). Otherwise
   it saves each layout that autorandr loads over the profile of the setup.
3. With the monitors connected, load the profile: `autorandr --load <profile>`.
4. Save it: `crabrandr save <name>`.

`save <name>` does not add a second profile for a setup: if the connected setup has a profile
already, that profile is renamed to `<name>` and gets the layout on screen. So do not repeat step 4 for a
second autorandr profile of the same monitors (extend and mirror, say). Instead:

1. In the editor, under **Profiles…**, duplicate the first profile under the second name.
2. Choose the copy: `crabrandr apply <copy>`.
3. Load the second layout: `autorandr --load <profile>`.
4. Save it with no name, which writes to the copy: `crabrandr save`.

When everything is recreated, run `crabrandr resume` (or start the daemon again).

Only mode, rate, position, rotation, reflection, scale and the primary output are saved:
not DPI, gamma, panning or other transforms. Move what your autorandr hooks did to
`[hooks]` or to the profile's `[hooks]`; the variables are crabrandr's, listed above.

## Troubleshooting

### The layout or the primary output is lost on an i3 reload

The sign is this line in the daemon's log right after a reload:
`saved the layout changed outside crabrandr as the profile of the setup`. A line of the i3
config still sets up the monitors, typically `exec_always` with `xrandr`, `autorandr` or a
script in `~/.screenlayout/`. i3 runs it again on every reload, and with `auto_save` the
daemon then saves its layout over your profile. Remove the line or comment it out, also in
files the config includes, then set the layout once more. `dist/local.sh install` names the
lines of the config that run one of these; some of them may only ask and can stay. It does not
look into included files, and does not see a command run through a wrapper script elsewhere,
after `cd` into `~/.screenlayout` (`cd ~/.screenlayout && ./desk.sh`), with `env -u` or
`exec -a`, behind a leading redirection, or inside a quoted `"$(...)"`.

### All screens go blank when the lid is closed while docked

If the system does not go to sleep, this can be the screen locker, not crabrandr: some lock
and blank every screen when the lid closes, the external ones too. `light-locker` does so with
its `lock-on-lid` setting. To switch that off:

```sh
gsettings set apps.light-locker lock-on-lid false
```

Closing the lid then no longer locks the screen by itself: lock it yourself before you leave.

### A monitor on a dock stays dark, or the log says `the server answered FAILED`

The graphics driver refused a mode it can show, often because the dock is not ready yet or an
old mode still takes the bandwidth of its link. crabrandr then turns the outputs that change off
and on again one at a time, and the daemon tries again after 1, 3 and 8 seconds. The chooser and the
notification come only when the last try failed. Applying something yourself, or
`crabrandr pause`, ends the tries. To see what was refused:

```
journalctl --user -u crabrandr | grep -e refused -e 'try '
```

Each line names the output, mode, rate, position and CRTC. If the last try fails too, choose a
lower refresh rate or resolution for one monitor on the dock: the link may not carry them all.

### All screens go dark for a moment, or the log says `step 'screen size' refused`

The server refused to change the size of the screen while outputs were lit. xorg-server 26.1 does
so though every output fits: it counts the position of an output twice, so one that is not at 0,0
can seem to reach too far. crabrandr knows that version and turns such outputs off before it
changes the size, so only they go dark for a moment. With a later version it learns this from the
first refusal, once per start of the daemon. Another cause is a driver that cannot resize. After a
refusal crabrandr turns every output off, sets the size and turns the outputs on one at a time, as
`xrandr` does. If the log goes on with `the dark route worked`, nothing is left to do. If not, the
layout before is back, or, if the log has a line with `restoring the layout before`, perhaps only
the part of it that the driver accepted: apply a profile or preset again to get the rest. To see
all of these lines:

```
journalctl --user -u crabrandr | grep -e refused -e 'route worked'
```

The line lists the lit outputs with their places and whether each fits the new size, and ends with
the cause: `past the new size: …`, `every lit CRTC fits, but this X server counts positions twice: …`
(the fault of xorg-server 26.1, see above), or `every lit CRTC fits, so the driver could not
resize`. Please include it when you report the problem.

## Limitations

- X11 only. DPI (`Xft.dpi`) is not managed; crabrandr only follows it to size its own windows.
- i3 restore covers which screen a workspace is on and which workspace a window is on, not
  the arrangement inside a workspace.
- With systemd before 256, closing or opening the lid is noticed only with the next display
  change ([#179](https://github.com/djesionek/crabrandr/issues/179)).
- For a bug report, `crabrandr debug dump` writes the display state to a file, with monitor
  serial numbers removed. See `crabrandr debug dump --help`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
