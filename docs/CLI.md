# Command line

`crabrandr <command> [--json]`. Commands work without a daemon, except `pause` and `resume`
(R-CLI-1, R-CLI-2). `status`, `list`, `apply`, `preset`, `save`, `import` and `export` need a
reachable X display: they read the connected monitors to compute the current fingerprint or to name
the outputs.

Only `apply`, `preset`, `save` and `daemon` need the state directory
(`$XDG_STATE_HOME/crabrandr` or `$HOME/.local/state/crabrandr`); without either variable they
fail, and `status` and `list` still work.

**Exit codes.** 0 on success. 1 on failure, with one line on stderr, `crabrandr: <message>`;
stdout stays empty. 2 for a usage error: clap's own message on stderr, which may run to
several lines (it names what is wrong, and may add the usage text or, with no command, the
help). Stdout stays empty too. 3 only from `crabrandr daemon`,
when another daemon is already running, and 4 only from `crabrandr daemon`, when
`config.toml` cannot be loaded (see `daemon`).

**`--json`.** For every command that reports a result, before or after the command.
`daemon` and `chooser` accept it without effect; `debug dump` writes a file and does not
take it (a usage error). Output is one pretty-printed JSON object on stdout. The shapes below are owned by the CLI and do not follow the profile file format.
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
| `profile` | string or null | Name of the saved profile with this fingerprint, of several the one chosen last (R-PROF-9); null if none. |
| `profile_warning` | string or null | Why the profile chosen last for this setup could not be followed; null otherwise. |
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
`not running`, `running (version …), active|paused since <time>`, or `unknown (<reason>)`;
`, trial apply pending` follows while a trial waits for `confirm` or `revert`;
`, trial revert pending` while a revert is pending; and `, trial not taken back (<why>)` after a
trial whose layout could not be taken back, until something is applied. The exit code
stays 0 unless the display part fails.

| Field | Type | Meaning |
|---|---|---|
| `running` | bool | A daemon answers. When false, `version`, `paused` and `trial` are absent. |
| `error` | string | Only when the daemon could not be asked: why. Absent otherwise. |
| `version` | string | The crabrandr version of the daemon. |
| `paused` | bool | The daemon is paused (R-DMN-5). |
| `paused_since` | number | Only while paused: Unix time in seconds when it was paused. The text output shows it in UTC. |
| `trial` | bool | A trial apply waits for `confirm` or `revert`, or for its revert (`revert_pending`). |
| `revert_pending` | bool | Only when true: the trial is to be taken back (its time is up, or its revert lost the connection) and is not yet, because the daemon cannot reach the display or taking it back failed; the daemon tries again every 2 seconds. |
| `revert_failed` | string | Only after a trial that was to be taken back but could not be and never will be (applying the layout before it failed, or its record could not be read for a minute), until something is applied: why. Its layout is still shown, unsaved. |
| `revert_asked` | bool | Only when true, with `revert_pending` or `revert_failed`: a `revert` asked for it before the trial's deadline, so it did not time out. |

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

Several profiles may share the setup's fingerprint. Applying one of them by name, without
`--no-save`, makes it the setup's profile until another is chosen (R-PROF-9); a layout that
is no profile of the setup is saved into the chosen one. The choice is kept in
`preferred.toml` in the configuration directory, not in the profile files. If the choice
cannot be followed (the profile was renamed or removed by hand, or `preferred.toml` cannot
be read) and the setup has several profiles, no layout is saved over any of them: an apply
warns, `save` and `import --replace` fail. Apply the profile you want by name, after fixing
or removing an unreadable `preferred.toml`.

Before it applies, the command settles an apply that an earlier process did not finish
(SPEC §7 case 11): it puts the previous layout back, and lights an output if none is lit. A
failure there stops the command before anything is applied. What it did is reported as a
warning. A failed apply leaves the screen as it was or restores it (R-X11-3); the error line
says what state it is in. Failing to remove the record of the apply only produces a warning.

With no daemon running, `apply` applies through the engine in the CLI process. While a daemon
answers on its socket, the apply goes through the daemon (R-DMN-7), which applies with its
own display connection, lid reading and `config.toml` as read at its start (`auto_save`,
hooks); the CLI sends only what to apply and whether to save. This works while the daemon is
paused: pause stops only what the daemon applies by itself. The output, the warnings, the
error line and the exit code are the same on both routes. Through the daemon the settling of
an earlier apply happens when the daemon starts or reconnects to the display, so it is not
among the warnings; a trial the daemon runs makes `apply` fail with `a trial apply is in
progress; confirm or revert it first`. A daemon that accepts the connection but does not
answer within 5 seconds, or cannot be used (its runtime directory is open to others, it
speaks another protocol version), fails the command with `cannot tell whether a daemon is
running: …`; it never falls back to a direct apply. Once the daemon took the request, the
CLI waits for its answer for 5 seconds plus the bound the daemon reports in `hello`, which
the CLI asks for again right before the request ([PROTOCOL.md](PROTOCOL.md), Applies). The
daemon counts the hooks it runs itself, whatever `config.toml` holds by now, and the applies
queued ahead. With nothing queued and no hooks the wait is 65 seconds; with two global hooks
and the default timeout of 10 seconds, 107.

A daemon older than that reports no bound, and the CLI estimates one: 5 seconds plus twice
what one apply may take, to cover an apply the daemon runs ahead of it: 30 seconds for the
apply, plus, for each hook, `hook_timeout_s` (at least 1) and 0.5 seconds. The hooks counted
are the global ones before and after the layout, from `config.toml` as the CLI reads it, and
those of the saved profile that has the most. The estimate assumes that the daemon runs the
hooks `config.toml` holds now and that at most one apply is queued ahead.

When the wait runs out the command fails with
``the daemon did not answer within N s; it may still apply the layout, see `crabrandr status` ``:
it does not apply by itself instead. The daemon goes on with the apply, and
`crabrandr status` shows the layout once it is applied.
The check for a daemon is a snapshot: a daemon that starts just after it is not seen by that
apply. There is no trial apply (confirm or revert) on the command line: R-DMN-7 gives that
to the daemon, because only a process that keeps running can hold the timer. A trial waits
at most 180 seconds for its confirmation: the daemon refuses a longer `trial_apply`, and a
`confirm_timeout_s` above 180 in `config.toml` is an invalid value, like 0.

`apply` runs the hooks (R-DMN-4): the global ones from `[hooks]` in `config.toml`, then the profile's own, before and after the layout, on either route (through the daemon, the daemon runs them). A failing or hanging hook never fails the apply. `save` runs none.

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
earlier cut-short apply first, hooks, and through the daemon while one runs, which gets the
layout the CLI made from the monitors it reads), and, as R-PROF-7 says of a layout the user
applies from the CLI, saved as the profile for the connected setup, replacing the layout of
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

`save` works the same whether a daemon runs or not, and never talks to it: it changes no
display, so it cannot look like an external change (R-DMN-7), and the daemon reads the
profile store anew for every apply, so it sees the saved profile from its next apply on. A
trial the daemon runs keeps a record of an apply in place, so `save` fails until the trial is
confirmed, reverted or timed out.

Output is one line; with `--json`:

| Field | Type | Meaning |
|---|---|---|
| `fingerprint` | string | Fingerprint of the setup the profile is bound to. |
| `profile` | string | Name of the profile holding the layout. |
| `result` | string | `created`, `replaced`, or `unchanged` (it held this layout already). |
| `renamed_from` | string | Only when `name` renamed the profile of this setup: its old name. |

## `import`

`crabrandr import <script> [--name <name>] [--replace]` reads an ARandR script (R-MIG-1) and
stores it. `<script>` is a file, or `-` for standard input; at most 1 MiB of UTF-8 text. The
script is only parsed: it is never run, and no path or command in it is used. The command
changes no display.

The script matches the connected monitors (R-MIG-3) if every output it enables is connected
and every connected output appears in it, on or off. Outputs of the script that are off and
not connected are left out. A script is matched by connector name, mapped to the monitors
currently on those connectors: it carries no EDID, so a script from another machine with the
same connector names binds to whatever monitors sit there. A connected output that cannot be
mapped to a monitor identity counts as not matching.

A script that matches is bound to the connected monitors and saved as the profile for the
current setup, as `save` does: a new profile, named `--name` or after the monitors' models.
If the setup has a profile already, it is never overwritten silently: without `--replace`
the layout is stored as an unbound layout (below) and the output says which profile the setup
has and how to replace it; with `--replace` the profile's layout is replaced and its hooks
are kept (`result` is `replaced`, or `unchanged` when it held this layout already). A script
that gives the profile's layout again is `unchanged` in either case. `--replace` together
with `--name` fails, changing nothing: it does not rename the profile (use `save` for that).
A profile file that cannot be read stops the command, as with `save`.

A script that does not match is stored as an unbound layout (R-MIG-3), and the output names
the outputs that did not match and why. It is called `--name`, or the file's name without
its extension; reading standard input needs `--name`. Connected outputs keep the identity of
their monitor, the others get one made from the connector alone, so applying the layout
fails with a message naming the monitor until it is assigned to monitors. An existing
profile or layout is never overwritten: the command fails if the name is taken.

Anything in the script that is not understood is reported as a warning with its line
(R-MIG-1) and the rest is imported. The command fails, changing nothing, when the script
enables no output or cannot be applied (an output at a negative position); the error names
the first line it could not read.

Output is a line on what was stored and one `Warning: line <n>: <message>` line per warning;
with `--json`:

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | `profile` (bound to the current setup) or `layout` (unbound). |
| `name` | string | Name of the profile or layout. |
| `result` | string | Only for `profile`: `created`, `replaced`, or `unchanged` (it held this layout already). |
| `fingerprint` | string | Only for `profile`: fingerprint of the setup it is bound to. |
| `existing_profile` | string | Only for `layout`, when the script matched but the setup has this profile and `--replace` was not given. |
| `unmatched` | array | Only for `layout`, when the script did not match: the outputs that did not, below. |
| `warnings` | array | Parts of the script that were not understood, below. |

Each warning:

| Field | Type | Meaning |
|---|---|---|
| `line` | number | 1-based line of the script. |
| `message` | string | What was not understood. |

Each unmatched output:

| Field | Type | Meaning |
|---|---|---|
| `connector` | string | The connector. |
| `reason` | string | `not_connected` (enabled in the script), `not_in_script` (connected), or `no_monitor` (connected, no monitor identity). |

## `export`

`crabrandr export [name] [-o <file>]` writes a script that ARandR can open again (R-MIG-2).
Without `name` it is the layout the connected monitors show now; with it, the saved profile
called `name` or, when there is none, the unbound layout of that name (a profile wins),
written for the connectors its monitors are on now. It fails, writing nothing, when a monitor
of that layout is not connected, or when it has more than one primary output, which a script
cannot say. It only reads the display and the store.

The script goes to standard output, or with `-o` to a new file, which is created with mode
0755 (before the umask), as ARandR does for its scripts. An existing file, also a symbolic
link, is never overwritten: the command fails. When the layout is an unbound layout made by
`import` for a connector that is not on this machine, the error says the monitor is known
only by its fallback identity, shows the first eight digits of that id and says the layout
has to be imported again on the machine it is exported on. If writing the file fails after
it was created, the partial file is removed and the error names the path; a file that
existed before is never removed.

With `--json`, the output is one object, and the script is not printed raw:

| Field | Type | Meaning |
|---|---|---|
| `script` | string | The script. |
| `file` | string | Only with `-o`: the path as given. |

## `daemon`

`crabrandr daemon [--log-level <level>]` runs the daemon in the foreground until SIGINT or
SIGTERM (a running apply is waited for, up to 30 seconds; a second signal ends the wait) and serves the protocol in [PROTOCOL.md](PROTOCOL.md) on
`$XDG_RUNTIME_DIR/crabrandr.sock`. It logs to stderr (default level `info`). It exits with 1
and one line on stderr when `XDG_RUNTIME_DIR` is not an absolute path, when that directory is
not owned by you or is accessible to group or others (it must be mode 700), or when the socket
path holds something that is not a socket. When another daemon is already running it exits
with 3 and one line on stderr, `another daemon is already running`; the first daemon is not
affected. When `config.toml` cannot be read or holds an invalid value it exits with 4 and one
line on stderr, `crabrandr: cannot load <path>: <what is wrong>`, before it takes the socket;
it never runs with the defaults instead. A missing file is not an error (the defaults
apply). The systemd unit does not restart on status 3 or 4. Only one
daemon runs at a time: it holds an exclusive lock on `crabrandr.lock` next to the socket for
its whole life. A stale socket is replaced; the socket is removed on exit, and only if it is
still the one this daemon created. The daemon serves at most 64 clients at once.

## `chooser`

`crabrandr chooser` opens the chooser popup (R-CHO-3): it becomes `crabrandr-gui chooser`,
taking the `crabrandr-gui` installed beside it, else the one on `PATH`. Exit status and
messages are the popup's; if it cannot be started, the command exits with 1 and one line.
It prints nothing of its own, so `--json` changes nothing.

With `on_unknown_setup = "chooser"` the daemon opens the same popup by itself (SPEC
R-DMN-2), but not again for a setup whose popup you closed: this command always opens it.

## `pause` and `resume`

`crabrandr pause` stops the daemon applying layouts by itself, so manual experiments are not
overridden (R-DMN-5); `crabrandr resume` lets it go on. The daemon still notices display
changes while paused, it just does not act on them, with one exception: if no output is lit,
it switches one on (SPEC §7 case 7, R-X11-5). What you ask for yourself still works
while paused: `crabrandr apply` (through the daemon) and the GUI's trial apply, confirm and
revert. Both talk to the daemon only, so they
need no X display. Pausing a paused daemon (or resuming an active one) is not an error. The
state is kept in a small file, `crabrandr.paused`, next to the daemon's socket in the
runtime directory, so it survives a daemon restart or crash within the login session (a restart never silently resumes
applying) and ends with the session, when the system clears that directory. `status` shows it
(`daemon.paused`, and since when in `daemon.paused_since`). `pause` returns once the paused
state is in force: an apply the daemon started by itself that is already running finishes
first (applies you asked for, a running trial included, are not waited for). If it does not
finish within 30 seconds, `pause` fails with an error, but the daemon starts no new apply of its own (the CLI
waits that long for the answer). If a `resume` arrives while `pause` waits, `pause` fails: the
daemon is active. `resume` removes the file, or an empty directory in its place; if the path
holds something else, the error names the path to remove by hand.
`pause` also fails if the file cannot be written; the daemon then stays active. If a later
update of the file failed, the next `pause` tries again and says so if it still cannot: the
daemon is paused, but a restarted one reads what was saved before.

`resume` applies the profile of the setup on screen only if the pause held an apply back, and
does so `debounce_ms` later (500 ms by default), so that a change made just before has settled.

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
| `current` | bool | True for the profile matching the connected setup. If several profiles share a fingerprint, the one chosen last matches, else the first by name, here and in `status`. |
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

## `debug dump`

`crabrandr debug dump [--no-redact] [-o <file>]` writes the RandR state (outputs, CRTCs,
modes, EDIDs, screen size) as JSON, for bug reports and test fixtures. It needs a reachable X
display and only reads it. The file is `crabrandr-dump.json` in the current directory, or the
one named with `-o` (also `--output`); `-o -` writes to standard output. An existing file is
never overwritten. Monitor serial numbers are removed from the EDIDs, and extension blocks
dropped, unless `--no-redact` is given; do not attach an unredacted dump to a public issue.
`-h` or `--help` prints the usage.
