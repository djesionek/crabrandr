# Command line

`crabrandr <command> [--json]`. Commands work without a daemon (R-CLI-1, R-CLI-2). `status`,
`list`, `apply`, `preset` and `save` need a reachable X display: they read the connected monitors to
compute the current fingerprint.

Only `apply`, `preset` and `save` need the state directory (`$XDG_STATE_HOME/crabrandr` or
`$HOME/.local/state/crabrandr`); without either variable they fail, and `status` and `list`
still work.

**Exit codes.** 0 on success. 1 on failure, with one line on stderr, `crabrandr: <message>`;
stdout stays empty. 2 for a usage error (clap's own message). 3 only from `crabrandr daemon`,
when another daemon is already running (see `daemon`).

**`--json`.** Valid before or after the command. Output is one pretty-printed JSON object on
stdout. The shapes below are owned by the CLI and do not follow the profile file format.
Existing fields keep their name, type and meaning; new fields may be added.

**Monitor identities** are strings as in profile files: `internal`, `edid:<64 hex digits>` or
`fallback:<64 hex digits>`. Identical monitors are told apart as the fingerprint does.

**Lid.** The reading comes from logind. Without logind it is `unknown`, which is not an
error; for the fingerprint it counts as "no lid" (SPEC R-PROF-3).

## `status`

| Field | Type | Meaning |
|---|---|---|
| `fingerprint` | string | Fingerprint of the connected setup, 64 lowercase hex digits. |
| `lid` | string | `open`, `closed`, `none` (no lid) or `unknown` (could not be read). |
| `connector_dependent` | bool | The fingerprint depends on connector names (identical or fallback-identified monitors). |
| `profile` | string or null | Name of the saved profile with this fingerprint; null if none. |
| `unreadable_profiles` | number | Count of files in `profiles/` that could not be read. `list` names them. |
| `monitors` | array | Connected monitors, sorted by connector. Disconnected outputs are not listed. |
| `daemon` | object | Whether a daemon answers on its socket, and its state. |

Each monitor:

| Field | Type | Meaning |
|---|---|---|
| `connector` | string | Connector name, for example `DP-2`. |
| `monitor` | string | Monitor identity. |
| `model` | string or null | Model name from the EDID, if it has one. |
| `output` | object | Current configuration, below. |

`output` has `enabled` and, only when `enabled` is true, all the other fields:

| Field | Type | Meaning |
|---|---|---|
| `enabled` | bool | The output is on. When false, no other field is present. |
| `width`, `height` | number | Mode size in pixels, before rotation. |
| `refresh_hz` | number or null | Refresh rate in hertz; null if the mode reports none. |
| `interlaced` | bool | Interlaced mode. |
| `x`, `y` | number | Position of the top-left corner in pixels. |
| `rotation` | string | `normal`, `left`, `inverted` or `right`. |
| `reflection` | string | `normal`, `x`, `y` or `xy`. |
| `scale_x`, `scale_y` | number | Scale factors; 1 is no scaling. |
| `primary` | bool | The primary output. |

`daemon` says whether a daemon answers on `$XDG_RUNTIME_DIR/crabrandr.sock`. No socket, a
stale socket or an unset `XDG_RUNTIME_DIR` all count as not running. A daemon problem never
fails `status` and never hides the rest of the output: when the daemon cannot be asked, for
example because it does not answer within 5 seconds, it speaks another protocol version, or
the runtime directory is owned by someone else or open to others (it must be mode 700),
`running` is false and `error` says why. The text output ends with a `Daemon:` line:
`not running`, `running (version …), active|paused since <time>`, or `unknown (<reason>)`. The exit code
stays 0 unless the display part fails.

| Field | Type | Meaning |
|---|---|---|
| `running` | bool | A daemon answers. When false, `version`, `paused` and `trial` are absent. |
| `error` | string | Only when the daemon could not be asked: why. Absent otherwise. |
| `version` | string | The crabrandr version of the daemon. |
| `paused` | bool | The daemon is paused (R-DMN-5). |
| `paused_since` | number | Only while paused: Unix time in seconds when it was paused. The text output shows it in UTC. |
| `trial` | bool | A trial apply waits for `confirm` or `revert`. |

## `apply`

`crabrandr apply <name> [--no-save]` applies the saved profile called `<name>`, or, when there
is no such profile, the unbound layout (R-MIG-3) of that name; a profile wins over a layout
of the same name. The layout is matched to the connected monitors by identity (R-PROF-4). If
a monitor it names is not connected, nothing changes and the command fails.

Unless `--no-save` is given or `auto_save = false` in `config.toml`, the layout is then saved
as the profile for the connected setup, replacing the layout of the profile that has this
fingerprint (R-PROF-7). Applying an unbound layout therefore binds it to the current setup:
the profile is created, named after the monitors' models, if the setup has none. Applying
the profile that already is the one for this setup writes nothing. If a profile file cannot
be read, the layout is still applied but not saved, as that file might be the profile for
this setup; the command says so in a warning that names the file. `save` refuses likewise.

Before it applies, the command settles an apply that an earlier process did not finish
(SPEC §7 case 11): it puts the previous layout back, and lights an output if none is lit. A
failure there stops the command before anything is applied. What it did is reported as a
warning. A failed apply leaves the screen as it was or restores it (R-X11-3); the error line
says what state it is in. Failing to remove the record of the apply only produces a warning.

With no daemon running, `apply` applies through the engine in the CLI process. While a daemon
answers on its socket, applies are meant to go through it (R-DMN-7), which is not supported
yet: the command then fails with `crabrandr: a daemon (version …) is running, and applying
through a running daemon is not supported yet; …` and changes nothing. A daemon that accepts
the connection but does not answer within 5 seconds fails the command the same way, with
`cannot tell whether a daemon is running: …`; it never falls back to a direct apply. The
check is a snapshot: a daemon that starts just after it is not seen by that apply. There is no trial
apply (confirm or revert) on the command line: R-DMN-7 gives that to the daemon, because
only a process that keeps running can hold the timer.

`apply` runs the hooks (R-DMN-4): the global ones from `[hooks]` in `config.toml`, then the profile's own, before and after the layout, as the daemon does. A failing or hanging hook never fails the apply. `save` runs none.

Output is `Applied profile `<name>`.` (or `layout`), a line on what was saved, and one
`Warning:` line per warning; with `--json`:

| Field | Type | Meaning |
|---|---|---|
| `fingerprint` | string | Fingerprint of the setup the layout was applied to. |
| `source` | object | What was applied, below. |
| `saved` | object | Whether and where the layout was saved, below. |
| `warnings` | array | Strings: what recovery did before the apply, and problems that did not fail the apply: with the apply record, or a save skipped because a profile file cannot be read (all of them are listed). |

`source`:

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | `profile`, `layout` (an unbound layout) or `preset` (for `preset`). |
| `name` | string | The name given. |

`saved`:

| Field | Type | Meaning |
|---|---|---|
| `result` | string | `off` (`--no-save`, `auto_save = false`, or a profile file that cannot be read), `unchanged` (the profile for this setup held this layout), `created` or `replaced`. |
| `profile` | string or null | The profile for this setup after the apply; null when `result` is `off`. |

## `preset`

`crabrandr preset <name> [--no-save]` generates the built-in preset `<name>` for the connected
monitors (R-CHO-1, R-CHO-5) and applies it. The names are `extend-right`, `extend-left`,
`extend-above`, `mirror`, `external-only` and `internal-only`; anything else is a usage error
(exit code 2) that lists them. Monitors are all unrotated, unreflected and unscaled and start
at 0,0; a monitor runs its preferred mode, or the best mode it lists when it names none.

- `extend-right`: left to right, the internal panel first, then the external monitors in
  connector order.
- `extend-left`: the same order from right to left, so the panel is rightmost.
- `extend-above`: stacked, left-aligned, the panel at the bottom and the first external
  monitor right above it.
- `mirror`: every monitor at 0,0 in the highest resolution all of them offer (largest area,
  then widest). Each monitor runs its preferred mode if that has the resolution, otherwise its
  fastest non-interlaced mode of it. Monitors with no resolution in common fail the command.
- `external-only`: the external monitors left to right, the panel off. Fails without an
  external monitor.
- `internal-only`: the panel alone. Fails without a panel, and while the lid is closed with an
  external monitor connected.

The primary output is the first external monitor the preset uses, else the panel. A closed lid
(R-PROF-3) leaves the panel off in every preset while an external monitor can be used; with no
external monitor the panel stays, so no screen goes dark (R-X11-5). A monitor that offers no
mode at all is left off. A preset that cannot be made fails with `cannot apply the preset
`<name>`: <reason>` and changes nothing.

A preset is an ad-hoc layout and is applied like `apply`: through the same path (recovery of an
earlier cut-short apply first, hooks, the daemon check), and, as R-PROF-7 says of a layout the
user applies from the CLI, saved as the profile for the connected setup, replacing the layout of
the profile that has this fingerprint, unless `--no-save` is given or `auto_save = false`. The
saved profile holds the generated layout, not the preset's name. Output and `--json` are those
of `apply`; the fields are:

| Field | Type | Meaning |
|---|---|---|
| `fingerprint` | string | Fingerprint of the setup the layout was applied to. |
| `source` | object | What was applied, below. |
| `saved` | object | Whether and where the layout was saved, below. |
| `warnings` | array | Strings, as for `apply`. |

`source`:

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | Always `preset`. |
| `name` | string | The preset's name. |

`saved`:

| Field | Type | Meaning |
|---|---|---|
| `result` | string | `off`, `unchanged`, `created` or `replaced`, as for `apply`. |
| `profile` | string or null | The profile for this setup after the apply; null when `result` is `off`. |

## `save`

`crabrandr save [name]` saves the layout the connected monitors show now as the profile for
the current fingerprint (R-PROF-7), whatever `auto_save` says. It only reads the display.
If the setup has a profile already, its layout is replaced and its hooks stay. Without
`name`, a profile of this setup keeps its name and a new one is named after the monitors'
models (R-PROF-6). With `name`, a profile of this setup is renamed to it; if another profile
has that name already, the command fails and changes nothing. It also fails, changing
nothing, when no connected output is enabled, when a record of an apply is in place (an
apply under way or cut short, or a trial: run `apply` to settle it or wait, then save again),
and when a profile file cannot be read (the error names it; it might be the profile for this
setup). The change is all or nothing: the layout is written first and the rename last; if the
rename fails the old layout is written back, and the error says if even that failed.

Output is one line; with `--json`:

| Field | Type | Meaning |
|---|---|---|
| `fingerprint` | string | Fingerprint of the setup the profile is bound to. |
| `profile` | string | Name of the profile holding the layout. |
| `result` | string | `created`, `replaced`, or `unchanged` (it held this layout already). |
| `renamed_from` | string | Only when `name` renamed the profile of this setup: its old name. |

## `daemon`

`crabrandr daemon [--log-level <level>]` runs the daemon in the foreground until SIGINT or
SIGTERM and serves the protocol in [PROTOCOL.md](PROTOCOL.md) on
`$XDG_RUNTIME_DIR/crabrandr.sock`. It logs to stderr (default level `info`). It exits with 1
and one line on stderr when `XDG_RUNTIME_DIR` is not an absolute path, when that directory is
not owned by you or is accessible to group or others (it must be mode 700), or when the socket
path holds something that is not a socket. When another daemon is already running it exits
with 3 and one line on stderr, `another daemon is already running`; the first daemon is not
affected. The systemd unit does not restart on status 3. Only one
daemon runs at a time: it holds an exclusive lock on `crabrandr.lock` next to the socket for
its whole life. A stale socket is replaced; the socket is removed on exit, and only if it is
still the one this daemon created. The daemon serves at most 64 clients at once.

## `pause` and `resume`

`crabrandr pause` stops the daemon applying layouts by itself, so manual experiments are not
overridden (R-DMN-5); `crabrandr resume` lets it go on. The daemon still notices display
changes while paused, it just does not act on them. Both talk to the daemon only, so they
need no X display. Pausing a paused daemon (or resuming an active one) is not an error. The
state is kept in a small file, `crabrandr.paused`, next to the daemon's socket in the
runtime directory, so it survives a daemon restart or crash within the login session (a restart never silently resumes
applying) and ends with the session, when the system clears that directory. `status` shows it
(`daemon.paused`, and since when in `daemon.paused_since`). `pause` returns once the paused
state is in force: an apply that is already running finishes first. If it does not finish
within 30 seconds, `pause` fails with an error, but the daemon starts no new apply (the CLI
waits that long for the answer). If a `resume` arrives while `pause` waits, `pause` fails: the
daemon is active. `resume` removes the file, or an empty directory in its place; if the path
holds something else, the error names the path to remove by hand.

With no daemon running, they exit with 1 and `crabrandr: no daemon is running`. Output is one
line of text, or with `--json`:

| Field | Type | Meaning |
|---|---|---|
| `paused` | bool | The state the daemon is in after the command: true for `pause`, false for `resume`. |

## `list`

| Field | Type | Meaning |
|---|---|---|
| `current_fingerprint` | string | Fingerprint of the connected setup. |
| `profiles` | array | Saved profiles, sorted by name. |
| `layouts` | array | Unbound layouts (R-MIG-3), sorted by name. |
| `problems` | array | Files that could not be read. They hide nothing else; the exit code stays 0. |

Each profile:

| Field | Type | Meaning |
|---|---|---|
| `name` | string | Profile name. |
| `fingerprint` | string | The setup fingerprint the profile is saved for. |
| `current` | bool | True for the profile matching the connected setup. If several profiles share a fingerprint, the first by name matches, here and in `status`. |
| `monitors` | array | Monitor identities in the profile's layout. |

Each layout:

| Field | Type | Meaning |
|---|---|---|
| `name` | string | Layout name. |
| `monitors` | array | Monitor identities in the layout. |

Each problem:

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | `profile` or `layout`. |
| `name` | string | File name without extension. |
| `error` | string | What is wrong, one line. |
