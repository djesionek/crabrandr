# crabrandr 🦀

A display layout manager for X11, written in Rust: ARandR's editor, plus the parts everyone
scripts around it.

- **Editor** — arrange your screens graphically.
- **Automatic profiles** — plug in a known set of monitors, get the layout you used last time.
- **i3 restore** — workspaces and windows go back to the screens they were on.
- **Quick chooser** — extend / mirror / external only, one keypress away.

> **Status:** specification and an empty Cargo workspace. Nothing is implemented yet.

- [Specification](docs/SPEC.md)
- [Roadmap](docs/ROADMAP.md)
- [Implementation plan](docs/IMPLEMENTATION.md)

## Starting the daemon

The daemon is `crabrandr daemon`. It runs in the foreground, logs to stderr, places its
socket under `$XDG_RUNTIME_DIR`, and exits cleanly on SIGTERM. It needs an X11 session:
`DISPLAY` and `XAUTHORITY` must be set in the environment it runs in. Start it from the
graphical session, not from a plain login shell.

There are two ways to start it with i3. Both work; pick one.

### Recommended: systemd user unit

The unit file is [`dist/systemd/crabrandr.service`](dist/systemd/crabrandr.service). Copy it
to `~/.config/systemd/user/`, then:

```sh
systemctl --user daemon-reload
```

Add these lines to the i3 config (`~/.config/i3/config`). i3 does not start
`graphical-session.target`, so the unit is started by hand from i3. The import passes the
X11 variables from i3's environment to the user manager, and the start runs after it:

```
exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service
```

The unit only starts when `DISPLAY` is set, so it never runs outside a graphical session.
It restarts after a failure every two seconds, and systemd never gives up on it, so it keeps
retrying while X is not up yet. Logs go to the journal (`journalctl --user -u crabrandr`),
and `systemctl --user stop crabrandr` stops it.

**Why this is the recommended route:** the daemon is then supervised, its logs are kept, and
stop, restart and status use the same commands on every desktop. It also starts with
`graphical-session.target` on desktops that start that target, with no extra configuration.

### Simple: i3 `exec`

If you do not use systemd, or want the fewest moving parts, start the daemon directly from
the i3 config:

```
exec --no-startup-id crabrandr daemon
```

i3 passes its own `DISPLAY` and `XAUTHORITY` to the daemon, so no import is needed. The
drawbacks: nothing restarts the daemon if it crashes, and its stderr output has nowhere to go
unless you redirect it yourself.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
