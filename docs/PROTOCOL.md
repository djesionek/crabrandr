# Daemon protocol

One JSON object per line (UTF-8, `\n`-terminated, at most 1 MiB without the newline) over
the Unix socket `$XDG_RUNTIME_DIR/crabrandr.sock`, mode 0600. The Rust types are in
`crabrandr::protocol`; the tests there fix every shape below. The message set comes from
IMPLEMENTATION §2.

## Where the socket lives

`$XDG_RUNTIME_DIR` must be an absolute path to a directory owned by the current user and
inaccessible to group and others (mode 700). The daemon and every client check this and
refuse otherwise, with an error that names the directory. The daemon takes an exclusive lock
on `crabrandr.lock` next to the socket for its whole life (so only one daemon runs), replaces
a stale socket, and removes the socket on exit only while it is still the file it created.
Told to stop, the daemon closes its connections, waits for a running apply and takes back an
unconfirmed trial, together at most 30 seconds, before it removes the socket and lets the
lock go; an apply or revert it has to abandon
leaves both to the end of the process. A second SIGINT or SIGTERM ends the wait at once (SPEC
R-DMN-8).

## Requests and answers

A client sends `{"id": n, "method": "...", "params": {...}}` with an unsigned integer `id`
and receives `{"id": n, "result": ...}` or
`{"id": n, "error": {"code": "...", "message": "...", "data": ...}}` (`data` only for the
codes below that have it). Every method has a params object; one without parameters takes
`{}` (a missing `params` is read as `{}`). The daemon answers the requests of one connection
in order. An error to a line whose id could not be read has `"id": null`. A line over the
limit is answered with `line_too_long` and skipped; the connection stays open.

`params` must be a JSON object; anything else (an array, a string, `null`) fails with
`invalid_params`. A request with the same key twice in one object, anywhere in it, fails with
`bad_request`.

A client may close its sending side after its requests (a half-close). The daemon still
writes the answers to every request it read, for up to 5 seconds (`DRAIN_TIMEOUT`), then
closes the connection.

The first request on a connection must be `hello`; every other method before a successful
`hello` fails with `hello_required`.

A daemon that starts while another process holds the apply lock (an editor's trial without
the daemon, say) cannot serve anyone until it is let go. Once that has lasted a second or
more, it answers every request, `hello` included, with `invalid_state` and a message that
says so; nothing is done. The connection stays usable: the same requests are served once
the daemon has the lock. A shorter wait is not said, and a request made during it is
answered after it.

## Compatibility rules

These hold for every version of the protocol:

1. **Unknown params are rejected.** A request with a field the daemon does not know, in the
   request itself or in `params` (also inside a target), fails with `invalid_params`. An
   old daemon therefore never ignores a new safety flag.
2. **Unknown methods** answer `unknown_method`.
3. **Clients tolerate the unknown**: an error code they do not know is read as a generic
   failure (`unknown` in the Rust type), an event type they do not know is skipped, fields
   they do not know in events and results are ignored, and a value they do not know of an
   enumerated field (such as the `outcome` of `trial_ended`) is read as unknown, not as an
   error. A daemon may therefore add such a value without a version bump.
4. **Results may gain fields.** Existing fields keep name, type and meaning.
5. **Anything else needs a version bump**, negotiated in `hello`: removing or changing a
   field, a new required param, a changed meaning.

`hello` carries the range of versions the client speaks, `{"min_version": a, "max_version":
b}`. The daemon picks the highest version in both ranges and returns it as `version`. If the
ranges do not meet, the error is `unsupported_version` with `data` `{"min": x, "max": y}`,
the range the daemon speaks. Both are 1 today.

**After an upgrade, restart the daemon** (`systemctl --user restart crabrandr`, or stop it
and start it again). The daemon keeps running the old program until then, while the editor
and the CLI are already the new ones. A daemon older than a new param refuses it: one from
before `expect` answers the editor's `trial_apply` with `invalid_params`, and nothing is
applied.

## Methods

| Method | Params | Result |
|---|---|---|
| `hello` | `{"min_version": n, "max_version": n}` | `{"version": n, "daemon": "<crabrandr version>", "apply_bound_ms": n}` (`apply_bound_ms`: see Applies) |
| `status` | `{}` | `{"setup": null or {"fingerprint", "profile", "connectors"}, "paused": bool, "paused_since": unix seconds (only while paused), "trial": bool, "revert_pending": true (only while a revert is pending), "revert_failed": string (only after a trial that could not be taken back, until something is applied), "revert_asked": true (only with `revert_pending` or `revert_failed`, when a `revert` asked for it before the deadline)}` |
| `apply` | `{"target": <target>, "save": bool}` (`save` defaults to false) | an apply result (below) |
| `trial_apply` | `{"target": <target>, "timeout_secs": n, "expect": [{"monitor": "<monitor id>", "connector": "..."}, ...]}` (`expect` optional) | `{"timeout_secs": n}`, the timeout the daemon uses: at least 1. `n` above 180 is refused with `invalid_params`. `panel_modes` (only when there are any): see Applies |
| `confirm` | `{}` | an apply result |
| `revert` | `{}` | `{"warnings": [...]}`, `warnings` only when there are any |
| `pause`, `resume` | `{}` | `{}` |
| `subscribe` | `{}` | `{}`, then events on this connection |

A target is `{"kind": "profile", "name": "..."}`, `{"kind": "preset", "name": "..."}` or
`{"kind": "layout", "layout": <a layout object, the JSON form of core's `Layout`>}`.

An apply result is `{"saved": bool, "profile": "...", "save": "...", "fingerprint": "...",
"warnings": [...]}`. `saved` says the layout is the profile for the setup now (R-PROF-7):
written now, or that profile held it already. `profile` names that profile and `save` says
how (`unchanged`, `created` or `replaced`); both only when `saved`. `fingerprint` is that of
the setup the layout was applied to. `warnings` lists problems that did not make the request
fail, one line each, such as an apply record that could not be removed; it is absent when
there are none.

## Applies (R-DMN-7)

`apply` applies a layout and, with `save` and `auto_save` on, saves it for the setup.
`trial_apply` applies one without saving: `confirm` keeps and saves it as `apply` would,
`revert` takes it back, and the daemon takes it back by itself once `timeout_secs` passed.
The limit for `timeout_secs` is 180 seconds: a longer one is refused with `invalid_params`,
the message names the limit, and no trial starts. `expect`, when given, lists the
connected monitors the layout was made for, each on its connector (R-GUI-8): right before the
apply, after any `pre_apply` hook, the daemon reads the outputs, and when the connected
monitors or their connectors differ from `expect` in any way (one more, one less, one moved),
nothing is applied, no trial starts and the answer is `setup_changed`. A monitor or connector
named twice in `expect` is refused with `invalid_params`. Without `expect` nothing is checked,
as before the field existed. A daemon older than the field refuses it with `invalid_params`
(compatibility rule 1), so a client that sends it applies nothing on such a daemon. A
`confirm` that arrives at or after that deadline is too late: the trial is taken back and the
answer is `invalid_state`. One trial runs at a time, and no other apply runs beside it:
`apply` and `trial_apply` during a trial, and `confirm` or `revert` without one, fail with
`invalid_state`. One exception: a `revert` after the trial was already taken back, because its
time was up or because the daemon finished an earlier `revert` (also once a pending revert went
through), with nothing applied since, succeeds, with the warning `the trial was already taken
back: its time was up` or `the trial was already taken back, as asked`; it applies nothing and
sends no event. A trial the daemon began to take back before its deadline with no `revert`
asking, as after a lost connection, is not such a case: a later `revert` fails with
`invalid_state`, except that a `revert` whose own reaching of the display takes back the
pending trial succeeds, with no warning. A daemon told to stop during a trial takes it back before it exits, with no event, as
its connections are closed by then (SPEC R-DMN-8). The trial is also kept in the apply record
(SPEC §7 case 11): a daemon that crashes during a trial, or cannot reach the display when it
stops, takes it back at its next start, before it serves anyone. Applies
run one at a time in the order they arrive.

**How long to wait.** The daemon reports in `hello` how long a request that may apply
(`apply`, `trial_apply`, `confirm`, `revert`) may take if sent now, as `apply_bound_ms`,
in milliseconds. It is one share for each apply or other use of the display running or
queued in the daemon, one for the request itself, and one for an apply that may get in
first (the daemon's own after a setup change, or another client's). A share is the 30 seconds
of `pause` below plus every hook an apply may run, before and after the layout, each for
`hook_timeout_s` (at least 1) and 0.5 seconds: the global hooks the daemon runs (R-DMN-4)
and those of the saved profile that has the most. A client waits its usual timeout plus the
bound. The number changes with the queue, so a client sends `hello` again right before the
request; a later `hello` on a connection is answered like the first. The bound is not a
promise: two applies that get in between that `hello` and the request can exceed it. A
client whose wait runs out reports that the daemon may still apply, and does not apply by
itself. A daemon older than the field, or one with no display to apply to, does not send it;
a client then estimates the wait as its usual timeout plus twice one share, with the hooks
of its own configuration.

A `trial_apply` of a saved profile whose internal panel mode is not offered puts the panel's
preferred mode on trial (SPEC R-PROF-1). Its result then has `panel_modes`, an array of
strings, one line per replaced mode, to be shown to the user at the start of the trial. The
`confirm` of that trial repeats them among its `warnings`. A daemon older than the field
never sends it.

A target of kind `preset` answers `not_implemented`: the daemon does not make presets by name
yet. `crabrandr preset` makes the layout itself and sends it as a `layout` target. A request that
fails before or while applying answers `apply_failed` with the apply failure as `data` and
sends an `apply_failed` event; a layout that was applied but could not be saved answers
`internal` (the `applied` event is sent all the same). When the daemon cannot reach the
display, these four methods answer `internal` with a message that says so; the daemon keeps
serving and connects again with the next request, taking back first whatever the lost
connection cut short.

A trial whose time is up while the daemon cannot reach the display, whose revert lost the
connection, or which the daemon began to take back after a lost connection and could not yet,
is *revert pending*: `status` shows `"trial": true, "revert_pending": true`. The
daemon tries to reach the display every 2 seconds, and each time it can, takes the trial
back with the recovery of SPEC §7 case 11. Only when that brings the layout before the trial
back, with an output lit, is the trial over: the daemon sends `trial_ended` with `timed_out`,
or `reverted` if a `revert` asked for it before the deadline (`status` then shows
`"revert_asked": true` while it is pending) or if the daemon first tried to take it back
before the deadline, however late that works.
Otherwise (the record of the trial cannot be read because of an I/O error, the layout before
was applied again but the screen is left unknown, no output can be lit, a request fails) the
revert stays pending and the daemon tries again 2 seconds later. A request that reaches the
display first does the same before its own work; while the revert stays pending, the four
methods answer `internal` with what is in the way. While the display cannot be reached the
daemon keeps trying without a limit.

A try that shows no later try can take the trial back does not keep the revert pending,
since every apply would be refused: the layout before was applied again, failed, and the
record was dropped. A record that is gone, is not a file, is behind a path that runs through
a file or holds no record crabrandr can use does not end the trial: the daemon keeps a copy
of the layout before until the trial is over, and takes the trial back from it. A record
that stayed unreadable because of an I/O error for a minute from the first try that could
not read it (time, not tries: a burst of requests does not shorten it), does not keep the
revert pending either; it is left where it is. The trial then ends as one whose revert
failed (SPEC R-DMN-7): unsaved, its layout still on screen, with the zero-outputs check of
SPEC §7 case 7 run. The daemon sends `trial_ended` with `revert_failed` and a `message` that
says why (and what the check switched on), and accepts applies again.

A revert that fails while the display can be reached (on `revert`, at the deadline, or on a
`confirm` that came too late) ends the trial the same way: the request, if any, answers
`apply_failed`, and the daemon sends `apply_failed`, then `trial_ended` with
`revert_failed`. The exception is a revert whose rollback failed: the daemon then takes the
trial back from its record at once, as after a lost connection, and sends `reverted` or
`timed_out` if that brings the layout before back, leaves the revert pending if a later try
may, or sends `revert_failed` with why if no later try can.

After a trial ended with `revert_failed`, until something is applied (an apply refused before
anything changed does not count), `status` carries the message as `revert_failed`, and a
`revert` or `confirm` answers `internal` with a message that says the trial layout is still
shown and why. A record left in place (one that could not be read) that a later connection's
recovery uses ends this state too: the screen no longer shows the trial.

Pause (R-DMN-5) stops only what the daemon applies by itself, and the `pre_apply` hooks of
those applies. It does not stop the zero-outputs check of SPEC §7 case 7. `apply`, `trial_apply`, `confirm` and `revert` are what a user asked for: they
are carried out while the daemon is paused, hooks included, and `pause` does not wait for
them, nor for a running trial, which is still taken back when its time is up. All applies,
the daemon's own and the requested ones, run one at a time. A setup change the pause held
back is not lost: after `resume` the daemon looks once more and applies the profile of the
setup shown then; if nothing was held back, `resume` applies nothing. What the user did while
paused wins: a successful `apply` or `confirm` while paused forgets what was held back, and so
does a later look that finds the profile's layout already shown, or no profile for the setup.
Nothing is held back for the setup the daemon was paused on, or the setup of the user's last
`apply` or `confirm` while paused. A setup change after that is held back again. The pause
file keeps that setup's fingerprint (none while something is held back), so a daemon
restarted while paused owes a look on `resume` only if the setup changed.

`pause` answers once the paused state is in force: the daemon starts no apply of its own
from then on, and one already running has finished, or after 30 seconds with an `internal`
error (the daemon is paused all the same). Pausing a paused daemon, or resuming an active
one, is not an error. The paused state is kept in the file `crabrandr.paused` next to the
socket and survives a daemon restart within the login session. If the file cannot be written
or removed, the answer is an `internal` error naming its path, and the state is unchanged.
If a `resume` arrives while a `pause` waits, the `pause` is answered with `invalid_state`:
the daemon is active. A client waits for the answer to `pause` for its usual timeout plus
those 30 seconds.

`setup` in `status` is the setup the match-and-apply loop last looked at; it is `null` until
the loop has first read the display, and stays as it was while the display cannot be reached.
`profile` is the saved profile for that setup as of that look, null when none matches (or the
profiles could not be read). Paused, the loop still looks, so `setup` follows the setup.
A profile saved later (an `apply` with `save`, a `confirm`) shows in `setup` only after the
next look, and sends no `setup_changed`, which is sent only when the fingerprint changes.

## Subscriptions

`subscribe` turns the connection into a subscriber. Its answer is sent before the first
event. Events carry no `id` (they have an `event` field instead), so a client tells them
from answers by that, and they can arrive between a request and its answer. Requests stay
allowed on a subscribed connection. A second `subscribe` on the connection changes nothing.

Events, `{"event": "<name>", ...}`:

| Event | Fields | Sent when |
|---|---|---|
| `setup_changed` | `setup` (as in `status`) | The loop looked at the setup after a debounced change (or for the first time) and its fingerprint is not the one `status` showed. One per settled change, sent before the daemon's own `applied` for it; never for a layout change on the same setup, such as the daemon's own applies. During a trial it waits until the trial has ended |
| `applied` | `by` (`daemon`, `client`, `external`), `profile` (string or null: the profile named in the request; for `daemon`, the profile of the setup it applied, null for the preset of an unknown setup) | A layout was applied (`daemon`: by the daemon itself, never while paused; the zero-outputs check sends none) |
| `apply_failed` | `message`, and the fields of an apply failure (below) | An apply failed. Not sent when the daemon's own look failed before any apply started (the display or the profiles could not be read, or the profile's layout does not fit the setup): that is only logged. A profile that asks for a mode that is not offered is the exception: the daemon sends it, then handles the setup as unknown (SPEC §7 case 5). When the daemon tries its own apply again (SPEC R-DMN-1), this is sent once, after the last try, and not at all if a try works |
| `trial_started` | `timeout_secs` | A trial began |
| `trial_ended` | `outcome` (`confirmed`, `reverted`, `timed_out`, `revert_failed`), `message` (only with `revert_failed`: why the trial could not be taken back) | A trial ended (`reverted`, `timed_out`: the layout before it is back; `revert_failed`: it was to be taken back, but its layout is still shown, unsaved) |
| `paused`, `resumed` | none | The daemon state changed (not sent for a `pause` of a paused daemon, or a `resume` of an active one) |

**Apply failures (R-X11-3).** The `data` of an `apply_failed` error and the fields of an
`apply_failed` event: `output` (connector, or null when the failure belongs to no output),
`step` (the step that failed: `disable`, `screen_size`, `scale`, `configure` or `primary`;
null for a layout refused before any step) and `rollback`:
`not_needed` (refused before anything changed), `succeeded` (a step failed, the previous
layout is back), `failed` (restoring failed too, the layout may be partly applied) or
`unknown` (the connection to the display was lost during the apply).

## Slow clients

One client can never block the daemon or another client. Every connection has a queue of
64 outgoing lines (answers and events). When it is full, because the client does not read,
the daemon disconnects that client: for a subscriber it is dropped from the subscribers and
its connection closed. A client that was disconnected for falling behind reconnects, sends
`hello` and calls `status` to learn the current state; events it missed are not replayed.

A connection that has not completed a successful `hello` within 30 seconds of being
accepted (`IDLE_TIMEOUT`) is closed, however many requests it sends meanwhile and even if
they are refused `hello`s; this keeps such connections from holding every slot. The one
deadline runs from accept to the first good `hello`; after that a connection may stay idle,
for example to wait for events.

The daemon serves at most 64 connections at once. One more gets a single
`too_many_connections` error (id `null`) and is closed. When the daemon runs out of file
descriptors while accepting, it logs the failure, waits 100 ms and keeps serving.

## Error codes

`bad_request`, `line_too_long`, `unknown_method`, `invalid_params`, `unsupported_version`
(`data`: supported range), `hello_required`, `not_implemented`, `invalid_state`,
`apply_failed` (`data`: apply failure), `too_many_connections`, `setup_changed` (the
connected monitors are not those of `expect`; nothing was applied), `internal`.

## What the daemon does today

The daemon answers every method above. The match-and-apply loop (M2-05) fills `setup` in
`status`, sends `setup_changed`, and applies the matching profile by itself (`applied` by
`daemon`); a setup without a profile gets the preset of `on_unknown_setup = "preset:<name>"`
(`applied` by `daemon` with `profile: null`) and nothing otherwise; with
`on_unknown_setup = "chooser"` it opens the chooser, a program of its own, with no event
(R-DMN-2). A setup whose profile asks for a mode that is not offered gets the same, after
`apply_failed` (SPEC §7 case 5), and the chooser also follows any other failed apply of a
profile. If no output is lit after a look, the daemon switches
one on (SPEC §7 case 7, while paused too), with no event. Requests to apply send
`applied`, `apply_failed`, `trial_started` and `trial_ended`; `pause` and `resume` send
`paused` and `resumed`.
