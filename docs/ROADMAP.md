# crabrandr — Roadmap

Milestones in build order. Each is a GitHub milestone. The issues per milestone, their
dependencies and the technical approach are in [IMPLEMENTATION.md](IMPLEMENTATION.md).
Requirement IDs refer to [SPEC.md](SPEC.md).

"Done when" criteria that need real monitors are checked by the maintainer in one hardware
acceptance issue per milestone from M1 on.

The order is deliberate: the daemon and the i3 restore are what no existing tool offers, so
they come before the editor, where ARandR is already good enough to keep using meanwhile.

The status line under each milestone says where it stands; the issues have the detail.

## M0 — Scaffolding

**Status:** complete.

- Cargo workspace with the five crates from SPEC §3 (empty shells)
- CI: fmt, clippy, tests, licence check; issue and PR templates
- Decisions that shape the data model and the daemon: scaling, profile portability, daemon
  protocol (decided, see SPEC §1)

Done when: `cargo test` passes in CI on an empty workspace.

## M1 — Core, X11 backend, CLI

**Status:** complete; hardware acceptance in [#25](https://github.com/djesionek/crabrandr/issues/25).

- Data model, fingerprinting, profile file format (R-PROF-1…6)
- Internal-panel detection and lid state source (R-PROF-3, -8)
- RandR query and apply (R-X11-1, -2, -3, -5); `debug dump` fixtures
- Apply engine shared by CLI, daemon and GUI (R-PROF-7)
- CLI: `status`, `list`, `save`, `apply`, `--json` (R-CLI-1, -2)
- ARandR import/export (R-MIG-1…3)
- Core unit tests and fixtures (R-Q-3, R-Q-4)

Done when: a layout saved with `crabrandr save` can be re-applied with `crabrandr apply`
after changing it with `xrandr`, and an existing `~/.screenlayout/*.sh` imports and exports
without loss.

## M2 — Daemon and automatic profiles

**Status:** complete; hardware acceptance in [#40](https://github.com/djesionek/crabrandr/issues/40).

- Hotplug and lid events with debounce (R-X11-4, R-PROF-3)
- All applies go through the daemon while it runs (R-DMN-7)
- Match-and-apply loop, `on_unknown_setup = preset:…|nothing` (R-DMN-1…3)
- Preset generation and `crabrandr preset` (R-CHO-1, -5)
- Auto-save of user-applied layouts (R-PROF-7)
- Hooks, pause/resume, systemd user unit (R-DMN-4…6)
- Edge cases 1–4, 6, 7 and 10 from SPEC §7

Done when: plugging a known monitor set applies its layout within R-Q-2's limit without any
user action, on at least two different setups.

## M3 — i3 restore

**Status:** complete; hardware acceptance in [#52](https://github.com/djesionek/crabrandr/issues/52).

- State tracking and snapshots (R-WM-1, -2)
- Restore sequence (R-WM-3, -4), switches (R-WM-5), no-i3 fallback (R-WM-6)
- Edge cases 8 and 9
- Integration test under Xvfb + i3

Done when: undock → re-dock returns every workspace to its monitor and every still-open
window to its workspace, with the same workspaces visible as before.

## M4 — Chooser

**Status:** complete; hardware acceptance in [#57](https://github.com/djesionek/crabrandr/issues/57).

- GUI application shell (R-GUI-6)
- Chooser popup in iced (R-CHO-2…4)
- `on_unknown_setup = chooser` wired into the daemon (R-DMN-2); edge case 5

Done when: plugging an unknown monitor opens the chooser, and the choice is applied and
remembered for that setup.

## M5 — Editor

**Status:** complete; hardware acceptance in [#63](https://github.com/djesionek/crabrandr/issues/63). A week of normal use is part of [#66](https://github.com/djesionek/crabrandr/issues/66).

- Canvas with drag and snap (R-GUI-1), per-output settings (R-GUI-2)
- Apply with revert countdown (R-GUI-3)
- Profile management and ARandR import/export in the GUI (R-GUI-4, -5)

Done when: everything ARandR can do can be done in crabrandr-gui.

## M6 — Tray, packaging, release 0.1

**Status:** not complete. Built: the tray, the man pages and the README. Open: performance checks and
acceptance ([#66](https://github.com/djesionek/crabrandr/issues/66)), publishing the packages ([#68](https://github.com/djesionek/crabrandr/issues/68)) and the release ([#69](https://github.com/djesionek/crabrandr/issues/69)).

- Tray icon (R-TRAY-1, -2). Q1 (the tray under i3bar) is settled by spike M6-01, see
  SPEC §8.
- AUR package, crates.io release, man page, README with screenshots
- Quality checks R-Q-1, R-Q-2

Done when: installable from the AUR and usable as a drop-in replacement for ARandR +
autorandr on an i3 setup.

## After 0.1

See SPEC §9: sway/Wayland backend, autorandr import, more window managers, per-profile
extras.
