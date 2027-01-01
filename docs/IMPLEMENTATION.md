# crabrandr — Implementation plan

Status: **draft 0.3** (2026-12-19). How the [specification](SPEC.md) gets built, in the
order of the [roadmap](ROADMAP.md). Every row in §5 is a GitHub issue with the same ID at
the start of its title; the milestones are GitHub milestones.

## 1. Technical choices

Versions and licences were checked on crates.io on 2026-12-19. All are compatible with
`MIT OR Apache-2.0`.

| Concern | Choice | Why |
|---|---|---|
| Rust | stable, edition 2024, no pinned MSRV before 0.1 | One maintainer; no downstream users to protect yet. |
| X11 / RandR | `x11rb` (pure-Rust protocol implementation, `randr` feature) | No C library, no `unsafe` on our side, actively maintained. |
| i3 IPC | Own small client in `crabrandr-i3` (length-prefixed JSON over a Unix socket) | The existing crates are stale (`i3ipc` last released 2019, `tokio-i3ipc` 2022). The protocol is small, and an own client keeps the door open for sway, which speaks the same protocol. |
| EDID | Own parser in `crabrandr-core` for the base-block fields we need | A handful of fields from a 128-byte block; the only crate is unmaintained since 2019. |
| Lid state | logind over D-Bus with `zbus` | Lid state is not RandR data and closing a lid often produces no RandR event; logind gives the state and change signals without polling. |
| Async runtime | `tokio` in the daemon and GUI only | Timers, socket clients and hook timeouts in one loop. Library crates stay runtime-free: blocking calls, plus event subscriptions that each own their connection, run on their own thread and feed a channel. |
| CLI | `clap` (derive) | Standard; man page and completions can be generated from it. |
| Serialisation | `serde`, `serde_json`, `toml_edit` for profiles and config | `toml_edit` preserves comments and unknown keys (R-PROF-5). |
| Fingerprint hash | `sha2` (SHA-256, hex, truncated for display) | Stable across versions and platforms. |
| Errors / logging | `thiserror` in libraries, `anyhow` in binaries, `tracing` | Typed errors where callers branch on them (R-X11-3). |
| Paths | Hand-written XDG lookup in the binary | `directories` pulls in `option-ext` (MPL-2.0), which `deny.toml` does not allow. The lookup is a few lines: `$XDG_CONFIG_HOME` or `~/.config`, relative values ignored. |
| Notifications | `org.freedesktop.Notifications` with `zbus` | R-Q-6. The daemon already uses `zbus` for the lid, the call is one method, and tests serve it on a private peer-to-peer connection. |
| GUI | `iced` 0.14 with the X11 backend and the software renderer (`tiny-skia`), no `wgpu`; its canvas widget (feature added with M5-01) | `iced` is decided in SPEC §1. Backend and renderer are an orchestrator ruling the owner can reverse: the tool must work without GPU drivers, and the spec has no Wayland in v1. |
| Tray | XEmbed over `x11rb`, own menu; StatusNotifier-only hosts are not supported in 0.1 (SPEC §1) | i3bar shows XEmbed icons only, and a bridge would be one more program to install. Findings of spike M6-01: SPEC §8 Q1. |
| Daemon protocol | JSON lines over a Unix socket | Decided (SPEC §1): small, no extra dependency, scriptable and easy to test. |
| Dependency policy | `cargo-deny` in CI | Enforces the licence rule and flags advisories. |

## 2. Architecture

```
        CLI (crabrandr)              crabrandr-gui (editor, chooser, tray)
              │                                   │
              └──────────────┬────────────────────┘
                             ▼
              client  ── socket ──►  daemon          crabrandr (library + binary)
                 │                     │
                 │  no daemon running  │
                 └──────────┬──────────┘
                            ▼
                      apply engine                   resolve · validate · hooks · apply · save
                 ┌──────────┼───────────┐
                 ▼          ▼           ▼
           crabrandr-x11  crabrandr-i3  lid source   translate only, no decisions
                 └──────────┼───────────┘
                            ▼
                     crabrandr-core                  model · fingerprints · profiles · presets
                                                     debounce · snapshot guard · restore planning
                                                     ARandR scripts
```

Rules that follow from SPEC §3:

- **Decisions live in core.** Which profile matches, whether a snapshot may be updated, which
  windows a restore has to move, when a burst of events has settled: all pure functions over
  core types, tested without a display.
- **Backends translate and execute.** `crabrandr-x11` and `crabrandr-i3` report state,
  deliver events and carry out what they are handed. The i3 backend does not decide what to
  restore; it executes a list of commands planned by core.
- **One apply path.** Every apply runs through the engine in the `crabrandr` library. CLI and
  GUI reach it through a client that uses the daemon when one runs and the engine in-process
  otherwise (R-DMN-7). This is what keeps the daemon from treating a GUI trial layout as an
  external change.
- **Time is an input.** The debounce is a state machine that is handed events and the current
  time; the daemon drives it with a timer. No sleeping inside libraries.

The two seams, both object-safe and blocking: `DisplayBackend` in `crabrandr_core::backend`
(M1-06) and `WmIntegration` in `crabrandr_core::wm` (M3-03), each with an in-memory fake for
tests in its `fake` submodule. The display backend is `Send` so the daemon can run it on a
worker thread. A display backend that lost
its connection stays unusable; reconnecting means creating a new one. Callers subscribe
before the first query, so no change falls between the two.

```rust
pub trait DisplayBackend: Send {
    /// Raw outputs: connector, connection, modes, current state, EDID bytes.
    /// Core builds the `Setup` from them.
    fn query(&self) -> Result<Vec<Output>, BackendError>;
    /// How each output can be turned, mirrored and scaled; by default it tells nothing.
    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError>;
    /// Outputs the layout does not list are turned off (R-X11-3, R-X11-5). The error says
    /// what state the screen is in: unchanged (`NoEnabledOutput`, `Rejected`, a request
    /// error outside the steps), restored (`StepFailed`), or unknown (`RollbackFailed`, a
    /// connection lost during the apply). Rejections and failed steps name the output when
    /// they belong to one.
    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError>;
    /// Own connection, own thread; a lost connection arrives as an `Err` item.
    fn subscribe(&self) -> Result<EventReceiver, BackendError>;
}

pub trait WmIntegration {
    fn outputs(&mut self) -> Result<Vec<WmOutput>, WmError>;
    fn state(&mut self) -> Result<WmState, WmError>;
    fn execute(&mut self, commands: &[WmCommand]) -> Result<Vec<CommandOutcome>, WmError>;
    /// Announces `WmEvent::Barrier` with the returned token after every event sent so far
    /// (for i3, `SEND_TICK`).
    fn barrier(&mut self) -> Result<u64, WmError>;
    /// Process id and start time of the window manager that answered the last call, to tell
    /// a restart in place from a new one, and how long ago it started.
    fn process(&mut self) -> Result<Option<WmProcess>, WmError>;
    fn age(&mut self) -> Result<Option<Duration>, WmError>;
    /// The workspaces the WM's own configuration assigns to an output (R-WM-8).
    fn assigned_workspaces(&mut self) -> Result<Vec<String>, WmError>;
    /// Names of workspaces the WM made by itself for `outputs` outputs and nobody chose since;
    /// empty where that cannot be told (R-WM-3).
    fn made_up_workspaces(&mut self, outputs: usize) -> Result<Vec<String>, WmError>;
    /// Follows whether anybody uses these workspaces, which the daemon is about to show, and
    /// tells which ones nobody has: still open, or closed since (R-WM-8).
    fn watch_unused(&mut self, names: &[String]);
    fn unused(&mut self) -> Unused;
    /// The handle owns the receiver and the backend's thread and connection; dropping it
    /// stops them.
    fn subscribe(&self) -> Result<WmSubscription, WmError>;
}

// core, pure. Snapshot tracking (R-WM-1, R-WM-2): `SnapshotTracker::update` records a
// state only while the WM's active outputs are the active profile's (`profile` is its
// layout). `WmState` places workspaces on connectors, `WmSnapshot` on monitors; the `Setup`
// translates between the two. When monitors mirror each other, the snapshot names the
// monitor whose output the WM kept active. The guard itself is crate-private, so it cannot
// be called past the latch.
// The latch: suspended on an output change, a resync, a setup change or an apply;
// `restore_due` says when to restore (R-WM-3) and only then hands out the ticket that
// `finish_restore` needs to resume; resumed by a due restore that began after the last
// suspension and ran to the end. The daemon calls `update` with a ticket taken before the
// state was read; before the update it hands every event the WM sent before the read to
// `on_wm_event` (for i3 a barrier such as a tick event). Any suspension or finished
// restore (ran or cut off) after the read invalidates the ticket. Restores should not
// overlap; if they do, the first to finish decides whether tracking resumes.
struct SnapshotTracker; // on_wm_event, on_setup_change, on_apply, restore_due, finish_restore, begin_read, update
fn update(&self, ticket: ReadTicket, previous: &WmSnapshot, outputs: &[WmOutput], state: &WmState, setup: &Setup, profile: &Layout) -> SnapshotUpdate;
fn restore_due(&self, display_settled: bool, setup: &Setup, profile: Option<&Layout>, wm_outputs: Option<&[WmOutput]>) -> Option<RestoreTicket>;
fn finish_restore(&mut self, ticket: RestoreTicket, executed: &Result<Vec<CommandOutcome>, WmError>) -> bool;
fn plan_restore(snapshot: &WmSnapshot, outputs: &[WmOutput], state: &WmState, setup: &Setup, profile: &Layout, switches: &RestoreConfig, keep_focus: KeepFocus) -> RestorePlan;
// The same for the first restore of a session, with the names of `made_up_workspaces`.
fn plan_session_start(snapshot: &WmSnapshot, outputs: &[WmOutput], state: &WmState, setup: &Setup, profile: &Layout, switches: &RestoreConfig, made_up: &[String]) -> RestorePlan;
// Where workspaces go that are new in the WM's session (R-WM-8). `Session` says which are not
// new and which the WM's configuration assigns.
fn plan_places(snapshot: &WmSnapshot, outputs: &[WmOutput], state: &WmState, setup: &Setup, profile: &Layout, session: &Session<'_>) -> Placement;
```

### Daemon protocol

One JSON object per line over the socket named in SPEC §3. A client sends requests
`{"id": n, "method": "...", "params": {...}}` and receives `{"id": n, "result": ...}` or
`{"id": n, "error": {"code": "...", "message": "..."}}`. After `subscribe`, the daemon also
sends events `{"event": "...", ...}` on that connection. M2-03 fixed the exact
schemas, see [PROTOCOL.md](PROTOCOL.md); this is the message set they cover:

| Method | Purpose |
|---|---|
| `hello` | Exchange protocol version; the daemon refuses versions it does not speak |
| `status` | Setup, fingerprint, matching profile, paused or not, trial in progress or not |
| `apply` | Apply a profile or a given layout; `save` flag per R-PROF-7. A `preset` target answers `not_implemented`: the CLI sends a preset as a layout |
| `trial_apply` | Apply without saving and start the revert timer (R-GUI-3) |
| `confirm` / `revert` | End a trial: keep and save, or restore the previous layout |
| `pause` / `resume` | R-DMN-5 |
| `subscribe` | Receive events on this connection |

| Event | Sent when |
|---|---|
| `setup_changed` | A debounced setup change was detected |
| `applied` | A layout was applied (by whom: daemon, client) |
| `apply_failed` | An apply failed; output and step as in R-X11-3 |
| `trial_started` / `trial_ended` | A trial began, or was confirmed, reverted, timed out, or could not be reverted |
| `paused` / `resumed` | The daemon state changed |

## 3. How work flows

1. An issue is workable when everything under "Depends on" is closed. Workable issues get
   the `agent-ready` label; at the start only M0-01 and M0-05 carry it.
2. One issue, one branch, one pull request. The PR title starts with the plan ID, if the
   issue has one (`M1-07: …`), the description lists the requirement IDs it satisfies and the
   test evidence, and closes the issue (`Closes #n`).
3. A PR is mergeable when CI is green, every "Done when" box of the issue is ticked with
   evidence, and the spec was updated in the same PR if behaviour deviates from it.
4. Review is done by a reviewer other than the author. Once CI is green and that reviewer
   has approved, the maintainer, or an agent acting on the maintainer's behalf,
   squash-merges the pull request.
5. Decision issues (`needs-decision`) are answered by the maintainer and closed by a change
   to the spec and whatever the decision affects, not by a comment alone.
6. Hardware acceptance issues (`needs-hardware`) are the maintainer's: they tick the
   milestone's "Done when" on real monitors. Only the maintainer closes them.

Labels: `area:*` (core, x11, i3, engine, daemon, cli, gui, ci, docs), `size:S|M|L`,
`agent-ready`, `needs-decision`, `needs-hardware`, `spike`. `area:engine` is the library
half of the `crabrandr` crate.

Sizes are relative: S fits in one sitting, M is a day-sized piece, L should be split if it
grows further.

## 4. Testing strategy

| Level | What | Where it runs |
|---|---|---|
| Unit | Fingerprints, matching, presets, debounce (fake clock), snapshot guard, restore planning, RandR request planning, ARandR round trips, EDID, config | every PR |
| Fixture | hand-built dumps in the `debug dump` format → backend parsing and request planning; i3 replies written from the IPC documentation → IPC parsing; event sequences → snapshot decisions | every PR |
| Engine / daemon | Engine and daemon against fake display, WM and lid backends, including failure injection at every apply step | every PR |
| Integration | Xvfb + i3, real windows, simulated output change | CI job from M3-11 |
| Hardware | Dock/undock, lid, identical monitors, KVM | maintainer, one acceptance issue per milestone |

Xvfb cannot hotplug outputs or supply EDID, so multi-output applies cannot be exercised in
CI directly. That is why applying is split into a pure planning step tested on fixtures
(M1-13) and a small executor tested with injected failures (M1-14), and why the fixtures
(M1-12) come before both. They are synthetic, built by hand.

## 5. Work breakdown

69 issues: 57 tasks, 5 decisions, 6 hardware acceptance checks, 1 spike. "Depends on" lists
plan IDs. Decision and spike issues do not produce shipped code; they unblock the issues
that name them.

### M0 — Scaffolding

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M0-01 | Create Cargo workspace with five crate shells | ci | S | SPEC §3, R-Q-5 | — |
| M0-02 | CI: fmt, clippy and tests on GitHub Actions | ci | S | R-Q-4 | M0-01 |
| M0-03 | Licence and advisory check with cargo-deny | ci | S | AGENTS.md licence hygiene | M0-01 |
| M0-04 | Decide the daemon protocol *(decision — done: JSON lines over a Unix socket)* | daemon | S | SPEC §1, R-DMN-7 | — |
| M0-05 | Issue and PR templates, CONTRIBUTING | docs | S | AGENTS.md | — |
| M0-06 | Decide profile portability *(decision — done: generic `internal` marker)* | core | S | SPEC §1, R-PROF-1 | — |
| M0-07 | Decide the scaling scope *(decision — done: RandR scale only)* | core | S | SPEC §1 | — |

### M1 — Core, X11 backend, CLI

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M1-01 | Core data model | core | M | SPEC §2, R-X11-1, R-PROF-4 | M0-01, M0-07 |
| M1-02 | EDID parsing and monitor identity | core | S | R-PROF-1, SPEC §7 case 4 | M0-06, M1-01 |
| M1-03 | Setup fingerprint | core | M | R-PROF-2, R-PROF-3, SPEC §7 cases 2–3 | M0-06, M1-02 |
| M1-04 | Profile and layout store | core | M | R-PROF-5, R-PROF-6, R-MIG-3, R-DMN-1 | M1-01, M1-02 |
| M1-05 | Config file with defaults | core | S | SPEC §5 | M0-01 |
| M1-06 | DisplayBackend trait and fake backend | core | S | SPEC §3 | M1-01 |
| M1-07 | X11: query outputs, modes and EDID | x11 | M | R-X11-1 | M1-06 |
| M1-08 | Internal-panel detection and lid state source | engine | M | R-PROF-8, R-PROF-3 | M1-01 |
| M1-09 | ARandR script parser | core | M | R-MIG-1 | M1-01 |
| M1-10 | ARandR script emitter and round-trip tests | core | S | R-MIG-2, R-Q-3 | M1-09 |
| M1-11 | CLI: status and list, JSON output, exit codes | cli | M | R-CLI-1, R-CLI-2 | M1-03, M1-04, M1-07, M1-08 |
| M1-12 | RandR fixtures: `debug dump` and fixture-based tests | x11 | M | R-Q-4, SPEC §4.8 | M1-07, M1-11 |
| M1-13 | X11: plan the RandR request sequence for a layout | x11 | L | R-X11-2, R-X11-5 | M1-12 |
| M1-14 | X11: execute an apply plan with rollback | x11 | M | R-X11-2, R-X11-3 | M1-13 |
| M1-15 | Apply engine: resolve, validate, apply, save | engine | M | R-PROF-4, R-PROF-7, R-DMN-7 | M1-03, M1-04, M1-05, M1-14 |
| M1-16 | CLI: save and apply | cli | S | R-PROF-7, SPEC §4.8 | M1-11, M1-15 |
| M1-17 | CLI: import and export | cli | S | R-MIG-3 | M1-10, M1-16 |
| M1-18 | Hardware acceptance for M1 *(maintainer, hardware)* | x11 | S | ROADMAP M1 "Done when" | M1-16, M1-17 |

### M2 — Daemon and automatic profiles

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M2-01 | X11: change events | x11 | M | R-X11-4 | M1-07 |
| M2-02 | Debounce state machine | core | S | R-X11-4, SPEC §7 case 1 | M1-01 |
| M2-03 | Daemon skeleton: event loop, socket, logging | daemon | M | SPEC §3, R-DMN-6 | M0-04, M1-11 |
| M2-04 | Applies go through the daemon | engine | M | R-DMN-7, R-GUI-3 | M1-15, M2-03 |
| M2-05 | Match-and-apply loop | daemon | M | R-DMN-1, R-DMN-3 | M2-01, M2-02, M2-04 |
| M2-06 | Lid changes trigger re-evaluation | daemon | S | R-PROF-3, SPEC §7 case 6 | M1-08, M2-05 |
| M2-07 | Presets and `crabrandr preset` | core | M | R-CHO-1, R-CHO-5 | M1-08, M1-16 |
| M2-08 | Unknown-setup handling: preset and nothing | daemon | S | R-DMN-2 | M2-05, M2-07 |
| M2-09 | Auto-save and detection of external changes | daemon | M | R-PROF-7, SPEC §7 case 10 | M2-05 |
| M2-10 | Hooks with timeout | engine | S | R-DMN-4 | M1-15 |
| M2-11 | Pause and resume | daemon | S | R-DMN-5 | M2-03 |
| M2-12 | Screen rescue: zero outputs and missing modes | daemon | M | R-X11-5, SPEC §7 cases 5 and 7 | M2-05, M2-08 |
| M2-13 | Desktop notifications for daemon failures | daemon | S | R-Q-6 | M2-05 |
| M2-14 | systemd user unit and autostart notes | docs | S | R-DMN-6 | M2-03 |
| M2-15 | Hardware acceptance for M2 *(maintainer, hardware)* | daemon | S | ROADMAP M2 "Done when", R-Q-2 | M2-06, M2-09, M2-12 |

### M3 — i3 restore

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M3-01 | Decide the default for window restore *(decision — done: on by default)* | i3 | S | SPEC §1 | — |
| M3-02 | i3 IPC client | i3 | M | SPEC §3 | M0-01 |
| M3-03 | WmIntegration trait, snapshot types and fake | core | S | SPEC §3, R-WM-1 | M1-01 |
| M3-04 | Snapshot tracking with the output guard | core | M | R-WM-1, R-WM-2 | M3-03 |
| M3-05 | Snapshot persistence per profile | core | S | SPEC §4.4 | M3-04, M1-04 |
| M3-06 | Restore planning | core | M | R-WM-3, R-WM-4, R-WM-5 | M3-03 |
| M3-07 | i3: report state and execute commands | i3 | M | R-WM-1, R-WM-3 | M3-02, M3-03 |
| M3-08 | Wire tracking and restore into the daemon | daemon | M | R-WM-2, R-WM-3, R-WM-6 | M2-05, M3-05, M3-06, M3-07 |
| M3-09 | Apply the Q3 decision to defaults and docs | i3 | S | R-WM-5, SPEC §5 | M3-01, M3-08 |
| M3-10 | Survive an i3 restart | i3 | S | R-WM-4, SPEC §7 case 8 | M3-08 |
| M3-11 | Integration test under Xvfb and i3 | ci | M | R-Q-4 | M3-08 |
| M3-12 | Hardware acceptance for M3 *(maintainer, hardware)* | i3 | S | ROADMAP M3 "Done when" | M3-09, M3-10 |

### M4 — Chooser

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M4-01 | Decide the chooser form *(decision — done: own window only)* | gui | S | SPEC §1 | — |
| M4-02 | GUI application shell | gui | M | SPEC §3, R-GUI-6 | M2-04 |
| M4-03 | Chooser popup | gui | M | R-CHO-2, R-CHO-4 | M2-07, M4-01, M4-02 |
| M4-04 | Chooser triggers: command, unknown setup, failed apply | daemon | S | R-CHO-3, R-DMN-2, SPEC §7 case 5 | M2-08, M2-12, M4-03 |
| M4-05 | Hardware acceptance for M4 *(maintainer, hardware)* | gui | S | ROADMAP M4 "Done when" | M4-04 |

### M5 — Editor

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M5-01 | Editor canvas | gui | L | R-GUI-1 | M4-02 |
| M5-02 | Per-output settings | gui | M | R-GUI-2 | M5-01 |
| M5-03 | Apply with revert countdown | gui | M | R-GUI-3, R-DMN-7, R-Q-6 | M5-02 |
| M5-04 | Profile management | gui | M | R-GUI-4 | M3-05, M4-02 |
| M5-05 | ARandR import and export in the GUI | gui | S | R-GUI-5 | M1-17, M5-01 |
| M5-06 | Hardware acceptance for M5 *(maintainer, hardware)* | gui | S | ROADMAP M5 "Done when" | M5-03, M5-04, M5-05 |

### M6 — Tray, packaging, release 0.1

| ID | Issue | Area | Size | Spec | Depends on |
|---|---|---|---|---|---|
| M6-01 | Spike: tray icon under i3bar (open question Q1) *(spike)* | gui | M | SPEC §8 Q1 | — |
| M6-02 | Tray icon and menu | gui | M | R-TRAY-1, R-TRAY-2 | M2-11, M4-03, M5-01, M6-01 |
| M6-03 | Performance checks and acceptance for 0.1 *(maintainer, hardware)* | daemon | S | R-Q-1, R-Q-2, ROADMAP M6 "Done when" | M3-12, M5-06 |
| M6-04 | Man page and user documentation | docs | M | SPEC §4.8 | M5-03 |
| M6-05 | Packaging: AUR and crates.io | ci | M | ROADMAP M6 | M6-04 |
| M6-06 | Release 0.1 | docs | S | ROADMAP M6 | M6-03, M6-05 |

## 6. Critical path and parallel work

The shortest route to the first thing no existing tool does — plugging in a known setup
applies its layout:

`M0-01 → M1-01 → M1-06 → M1-07 → M1-11 → M1-12 → M1-13 → M1-14 → M1-15 → M2-04 → M2-05`

All five decision issues (M0-04, M0-06, M0-07, M3-01, M4-01) were answered on 2026-12-19, so
nothing but M0-01 stands in front of the critical path. Spike M6-01 settled how the tray
reaches i3bar; 0.1 does not support StatusNotifier-only hosts (SPEC §1).

Off the critical path, these can proceed in parallel:

- from M0-01: config (M1-05), i3 client (M3-02), CI (M0-02, M0-03)
- from M1-01: ARandR scripts (M1-09 → M1-10), profile store (M1-04), EDID (M1-02), lid and
  internal panel (M1-08), debounce (M2-02), WM seam and restore logic (M3-03 → M3-04, M3-06)
- at any time: templates (M0-05), tray spike (M6-01)

## 7. Risks

| Risk | Effect | Mitigation |
|---|---|---|
| RandR apply ordering (CRTC assignment, screen size changes) is harder than the xrandr CLI makes it look | M1-13 overruns | Isolated as a pure function with synthetic fixtures; the only L-sized issue in M1. |
| Race between RandR events and i3 moving workspaces | Snapshots get overwritten with the evacuated state | R-WM-2 guard as a pure function, tested with event sequences (M3-04). |
| Daemon and GUI both apply layouts | Trial layouts saved as profiles, reverts recorded as user choices | One apply path through the daemon (R-DMN-7, M2-04); M2-09 tests that daemon-initiated changes are never seen as external. |
| Lid changes arrive without RandR events | Lid-aware profiles never switch | Separate lid source (M1-08) fed into the same debounce (M2-06). |
| Tray does not work under i3bar | R-TRAY slips | Spike M6-01 showed an XEmbed icon and menu working in i3bar; the tray is optional for 0.1 and Release 0.1 (M6-06) does not depend on it. |
| iced API changes between releases | GUI rework | Pin the minor version; keep GUI code thin over the client and core; GUI comes last. |
| A bad layout locks the user out during development | Lost time, lost trust | Rollback (M1-14) and the zero-outputs rule (M1-13) are in M1; AGENTS.md requires a way back when testing on real hardware. |
| Hardware variety (docks, KVMs, EDID quirks) | Bugs only users can reproduce | `crabrandr debug dump` fixtures (M1-12) and the low-confidence identity path (M1-02). |
| Simulating an output change in CI may not make i3 react | No end-to-end test | M3-11 has to establish the method first; fallback is the fake-backend sequence test in M3-08 plus hardware acceptance M3-12. |

## 8. Before starting

- A Rust toolchain (`rustup default stable`) on every machine that builds.
- A ruleset on `master`: changes arrive by pull request.
