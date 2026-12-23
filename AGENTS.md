# Working on crabrandr

Instructions for coding agents and human contributors. Read this first, then
[docs/SPEC.md](docs/SPEC.md), [docs/ROADMAP.md](docs/ROADMAP.md) and
[docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md).

## What this is

crabrandr is a display layout manager for X11 in Rust: ARandR's editor plus automatic
per-monitor-setup profiles, i3 workspace/window restore and a quick chooser.

**Status:** version 0.1.0 is prepared and not released yet (see [CHANGELOG.md](CHANGELOG.md)).
All five crates are in place. Open work is tracked in GitHub issues: the items of the plan have
titles that start with a plan ID (`M1-07`, …), follow-ups from reviews have none.

## The spec is the source of truth

- `docs/SPEC.md` defines what gets built. Every requirement has an ID (`R-X11-1`, `R-WM-3`, …).
- Reference the IDs in commits, issues and PRs (`R-PROF-2: disambiguate identical EDIDs`).
- If an implementation needs to deviate from the spec, change the spec in the same PR and
  say why. Do not let code and spec drift apart.
- "Decisions already made" (SPEC §1) are settled. Do not reopen them without being asked.
- "Open questions" (SPEC §8) are not settled. Do not pick an answer silently: raise it, or
  propose one in a PR that also updates §8.
- Work in roadmap order (M0 → M6), on issues whose dependencies are closed
  (IMPLEMENTATION §3). Do not start a later milestone's feature because it looks easy.

## Hard rules

- **Licence hygiene.** The project is `MIT OR Apache-2.0`. ARandR and autorandr are GPL-3:
  never copy or port their code. Reimplement from documented behaviour (xrandr man page,
  RandR protocol, i3 IPC docs) only.
- **Dependencies** must be compatible with `MIT OR Apache-2.0`. No GPL/LGPL crates without
  asking first.
- **No `unsafe`** in this workspace's own code (R-Q-5).
- **Core stays pure.** `crabrandr-core` has no X11, i3 or GUI types and does no I/O against
  them. Backends implement the core's traits (SPEC §3).
- **Never leave the user without a screen.** Anything that applies a layout must respect
  R-X11-3 and R-X11-5. When testing on a real machine, keep a way back (revert timer, or a
  known-good `xrandr` command ready).
- English for code, comments, docs, commits, issues.

## Layout (SPEC §3)

```
crates/
  crabrandr-core/   model, fingerprints, profiles, presets, debounce, restore planning,
                    ARandR script parse/emit
  crabrandr-x11/    RandR backend
  crabrandr-i3/     i3 IPC integration
  crabrandr/        library (apply engine, daemon protocol and client) + CLI and daemon binary
  crabrandr-gui/    iced editor, chooser, tray
dist/               packaging and release: systemd user unit, desktop file, man pages, AUR
                    PKGBUILD, local install script (local.sh), RELEASING.md
docs/               SPEC.md, ROADMAP.md, IMPLEMENTATION.md, CLI.md, PROTOCOL.md, pictures
.github/            CI and release workflows, issue and PR templates
```

One repository, one Cargo workspace.

## Commands

Before every commit:

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Testing

- Core logic: unit tests, including round-trip tests for ARandR import/export (R-Q-3).
- Backend and i3 integration: fixtures built by hand (RandR state dumps, i3 tree dumps), so
  these tests need no X server (R-Q-4).
- One integration job under Xvfb + i3.
- A change is not done until its tests pass. Do not mark work complete with skipped tests,
  stubs or TODO placeholders.

## Commits and PRs

- Small commits, imperative subject, requirement ID where one applies.
- One milestone item per PR where possible.
- Progress is tracked in issues: close the issue from the PR (`Closes #n`). Change
  `docs/ROADMAP.md` and `docs/IMPLEMENTATION.md` only when scope or order changes.
