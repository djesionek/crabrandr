# Command line

`crabrandr <command> [--json]`. Commands work without a daemon (R-CLI-1, R-CLI-2).

**Exit codes.** 0 on success. 1 on failure, with one line on stderr, `crabrandr: <message>`;
stdout stays empty. 2 for a usage error (clap's own message).

**`--json`.** Valid before or after the command. Output is one pretty-printed JSON object on
stdout. Existing keys keep their meaning and type; new keys may be added. Monitor identities
are written as in profile files (`internal`, `edid:<hash>`, `fallback:<hash>`).

The lid reading comes from logind. Without logind it is `unknown`, which is not an error and
counts as "no lid" for the fingerprint.

## `status`

```json
{
  "fingerprint": "<64 hex digits>",
  "lid": "open | closed | none | unknown",
  "connector_dependent": false,
  "profile": "<name of the matching profile>" ,
  "monitors": [
    {
      "connector": "DP-2",
      "monitor": "edid:…",
      "model": "<EDID model name or null>",
      "current": { "state": "enabled", "mode": {…}, "position": {"x": 0, "y": 0}, … }
    }
  ]
}
```

`profile` is `null` when no saved profile has this fingerprint. `current` is
`{"state": "disabled"}` for a connected monitor that is switched off. Monitors are sorted by
connector; disconnected outputs are not listed.

## `list`

```json
{
  "current_fingerprint": "<64 hex digits>",
  "profiles": [
    { "name": "desk", "fingerprint": "…", "current": true, "monitors": ["internal", "edid:…"] }
  ],
  "layouts": [ { "name": "imported", "monitors": ["internal"] } ],
  "problems": [ { "kind": "profile | layout", "name": "bad", "error": "…" } ]
}
```

`current` marks the profile matching the connected setup. `layouts` are unbound layouts
(R-MIG-3), listed apart from profiles. A file that cannot be read goes to `problems` and
hides nothing else; the exit code stays 0. Lists are sorted by name.
