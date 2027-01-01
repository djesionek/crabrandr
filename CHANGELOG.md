# Changelog

All notable changes are listed here, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/).

## [0.1.0] - unreleased

The first release. It lists what is in `master`. **The test suite uses a fake display and
hand-built RandR and i3 fixtures, and its tests under a private Xvfb with i3 run in CI. On
real hardware it has only been tried on one laptop with docks, and one hardware acceptance
issue, #66 (performance checks and a week of normal use), is still open** (see "Known
open").

### Upgrading

Restart the daemon after installing a new build (`systemctl --user restart crabrandr`, or
stop it and start it again): the running one is still the old program. An old daemon answers
the editor's Apply with `invalid_params`, as it does not know the `expect` field, and nothing
is applied.

### Added

- The editor has a new look: the settings of the selected output in a sidebar, messages in one
  place, a bar with Apply, or the countdown of a trial, that always stays in view, and the
  profile in use as the title; in light and dark (SPEC §4.6, #230).
- The chooser, the profile list, the script dialogs and the message boxes have the same look.
  The chooser shows each entry with a drawing of the arrangement it results in, and its window
  is as large as its content. In the editor, Keep is the button that stands out during a trial,
  the "Primary" mark stays inside its output, the daemon's state follows a daemon that starts
  or stops, and the "Off: …" note is gone (R-CHO-2, #231).
- The editor has undo and redo (Ctrl+Z, Ctrl+Shift+Z or Ctrl+Y, and two buttons) and a Reset
  button that returns to the layout on screen; the daemon's state is small, muted text
  (R-GUI-9, #239).
- The GUI's scale follows `Xft.dpi`, else 1, and never the screen's millimetres; `gui_scale` in
  `config.toml` and `crabrandr-gui --scale` override it (R-GUI-7, #220).

- After a reboot or a new login, workspaces go to the monitors they were on: each profile
  remembers the last monitor of every workspace, and the first time a workspace is opened in an
  i3 session it is put there. `workspace … output …` in the i3 config wins, and
  `restore.workspaces = false` switches it off (R-WM-8, #290). This counts for each profile:
  workspaces opened undocked go to their docked monitors at the first dock. After a login every
  monitor shows the workspace it showed last, in place of an empty one that i3 made, and the
  first restore puts no empty workspace in front of one with windows (R-WM-3, R-WM-8, #293).
- An apply that the graphics driver fails, as through a dock, is made once more with the
  changing outputs turned off first and on one at a time, and the daemon tries its own apply
  again after 1, 3 and 8 seconds before it reports a failure (R-X11-3, R-DMN-1, #259).
- An apply whose new screen size the server refuses, as when the panel goes off and the monitors
  on a dock move to the left, is made once more in the order of `xrandr`: every output off, the
  size, then one output at a time. The log then lists what was lit and whether it fits
  (R-X11-3, #270).
- xorg-server 26.1 refuses screen sizes that fit, as it counts the position of an output twice.
  On that version an output counted too far is turned off before the resize and on again after
  it, so a change at a dock is made in one go instead of three (R-X11-3, #295).
- In the editor, the text of an output no longer runs into its neighbours, as with portrait
  monitors: it is broken, shortened or left out to stay inside its box (R-GUI-1, #269).

Layout model and storage (M1)

- Monitor identity from EDID, the setup fingerprint and profiles stored per setup, with a
  config file that has defaults (R-PROF, R-CFG).
- ARandR script import and export, with round-trip tests, as `crabrandr import` and
  `crabrandr export`.
- X11 (RandR) backend: query outputs, modes and EDID; plan the request sequence for a layout;
  apply it with rollback; use the internal panel's preferred mode when a stored mode is gone
  (R-X11-3, R-X11-5, R-PROF-1).
- Command line: `status`, `list`, `save`, `apply`, `import`, `export`, JSON output and exit
  codes, and `debug dump` for RandR fixtures.

Daemon (M2)

- `crabrandr daemon` with a debounced event loop, a socket protocol, and a systemd user unit
  (`dist/systemd`) with autostart notes.
- Match-and-apply loop: a known monitor setup gets its profile; lid changes trigger a new
  evaluation; applies go through the daemon.
- Presets (`extend-right`, `extend-left`, `extend-above`, `mirror`, `external-only`,
  `internal-only`) and `crabrandr preset`; the unknown-setup handling (a preset or nothing).
- Auto-save of layout changes and detection of changes made by other tools.
- Hooks with a timeout, `pause` and `resume`, desktop notifications for daemon failures,
  and screen rescue for zero outputs and missing modes.
- Trial applies with a revert timer (at most 180 s) that is taken back on SIGTERM, and on a
  killed GUI.

i3 integration (M3)

- i3 IPC client; per-profile snapshots of workspaces and windows with an output guard;
  restore planning and execution when a profile is applied; survives an i3 restart.
- Window restore is on by default and can be switched off (`restore.windows`, decision Q3,
  SPEC §1).
- An integration test under Xvfb and i3 in CI.

Graphical tools (M4, M5, M6)

- `crabrandr-gui`: the editor (canvas, per-output settings, apply with a revert countdown,
  profile management, ARandR import and export) and the chooser popup, started from a
  command, for an unknown setup or after a failed apply.
- A tray icon and menu for XEmbed hosts such as i3bar (SPEC §8 Q1).

Documentation and packaging (M6)

- Man pages (`dist/man`), `docs/CLI.md`, an Arch `PKGBUILD` (`dist/aur`), a desktop entry,
  and a release workflow that checks the tag against the version and does a `cargo publish`
  dry run; publishing is off until the owner turns it on (`dist/RELEASING.md`).
- `dist/local.sh`, which installs from a clone for the current user and uninstalls again.

### Known open

- **Hardware acceptance is not complete:** #66 (M6-03: performance checks and a week of normal
  use) is open. Keep a way back, for example a known-good `xrandr` command, when you try 0.1
  on a real machine.
- Tried on one laptop with docks, under i3 with the `modesetting` driver: `save` and `apply`,
  ARandR import and export, automatic profiles, undock and re-dock, the lid closed while
  docked, pause and resume, the chooser, the editor's per-output settings, a dock that had
  refused a configure (#259), an X server that refuses a screen size (#270), and window
  restore. Not tried: other drivers, other window managers, a longer time of daily use.
- **Q8:** there is no tray icon on StatusNotifier-only hosts; 0.1 does not support them
  (#203, SPEC §1). The tray works where XEmbed icons are shown.
- The editor still shows a daemon that is alive but does not answer as running (#282).
- With systemd before 256, a lid change is noticed only with the next display change (#179).
- Leftovers from reviews are open as issues (#184, #213, #246, #248, #252, #254, #260, #264,
  #265).
- Publishing: no crate is on crates.io and there is no AUR package yet (#68).
