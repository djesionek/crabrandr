# Daemon protocol

One JSON object per line (UTF-8, `\n`-terminated, at most 1 MiB without the newline) over
the Unix socket `$XDG_RUNTIME_DIR/crabrandr.sock`, mode 0600. The Rust types are in
`crabrandr::protocol`; the tests there fix every shape below. The message set comes from
IMPLEMENTATION §2.

A client sends `{"id": n, "method": "...", "params": {...}}` with an unsigned integer `id`
and receives `{"id": n, "result": ...}` or
`{"id": n, "error": {"code": "...", "message": "..."}}`. A method without parameters takes no
`params` or `{}`. The daemon answers requests of one connection in order. An error to a line
whose id could not be read has `"id": null`. A line over the limit is answered with
`line_too_long` and skipped; the connection stays open.

The first request on a connection must be `hello`; every other method before a successful
`hello` fails with `hello_required`.

## Methods

| Method | Params | Result |
|---|---|---|
| `hello` | `{"version": 1}` | `{"version": 1, "daemon": "<crabrandr version>"}`; `unsupported_version` for any other number |
| `status` | none | `{"setup": null or {"fingerprint", "profile", "connectors"}, "paused": bool, "trial": bool}` |
| `apply` | `{"target": <target>, "save": bool}` (`save` defaults to false) | `{"saved": bool}` |
| `trial_apply` | `{"target": <target>, "timeout_secs": n}` | `{"timeout_secs": n}` |
| `confirm`, `revert` | none | `{}` |
| `pause`, `resume` | none | `{}` |
| `subscribe` | none | `{}`, then events on this connection |

A target is `{"kind": "profile", "name": "..."}`, `{"kind": "preset", "name": "..."}` or
`{"kind": "layout", "layout": <a layout object, the JSON form of core's `Layout`>}`.

`setup` in `status` is the setup the daemon last read; it is `null` while the daemon has not
read the display. `profile` is null when no saved profile matches.

## Events

Sent on a connection after `subscribe`: `{"event": "<name>", ...}`.

| Event | Fields | Sent when |
|---|---|---|
| `setup_changed` | `setup` (as in `status`) | A debounced setup change was detected |
| `applied` | `by` (`daemon`, `client`, `external`), `profile` (string or null) | A layout was applied |
| `apply_failed` | `output`, `step` (strings or null), `message` | An apply failed (R-X11-3) |
| `trial_started` | `timeout_secs` | A trial began |
| `trial_ended` | `outcome` (`confirmed`, `reverted`, `timed_out`) | A trial ended |
| `paused`, `resumed` | none | The daemon state changed |

## Error codes

`bad_request`, `line_too_long`, `unknown_method`, `invalid_params`, `unsupported_version`,
`hello_required`, `not_implemented`, `invalid_state`, `apply_failed`, `internal`.

## What the daemon does today

The skeleton (M2-03) answers `hello` and `status` (always `setup: null`, not paused, no
trial). The other methods are defined but answer `not_implemented` until their issues land:
`apply`, `trial_apply`, `confirm`, `revert` (M2-04), `pause`, `resume` (M2-11), `subscribe`
and the events (M2-05 onwards).
