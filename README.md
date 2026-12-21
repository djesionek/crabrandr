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
`DISPLAY` and `XAUTHORITY` must be set in the environment it runs in, so start it from the
graphical session, not from a plain login shell.

The daemon runs one instance at a time. A second `crabrandr daemon` on the same socket
refuses to start, prints `another daemon is already running`, and exits with status 3. The
first daemon is not affected. A `config.toml` that cannot be loaded stops the daemon at
start with one line naming the file and the problem, and status 4.

There are two ways to start it with i3. Use one of them. Using both is harmless, because
the second start is refused, but pointless.

### Recommended: systemd user unit

The unit file is [`dist/systemd/crabrandr.service`](dist/systemd/crabrandr.service). Copy it
to `~/.config/systemd/user/`, then run `systemctl --user daemon-reload`.

Start it with the i3 config (`~/.config/i3/config`). i3 does not start
`graphical-session.target`, so the unit must be started from i3 itself. The import passes
i3's `DISPLAY` and `XAUTHORITY` to the user manager before the unit starts:

```
exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service
```

On a desktop that does start `graphical-session.target`, run
`systemctl --user enable crabrandr.service` once instead. The unit then starts with the
session and stops with it. Under i3, `enable` alone does nothing: keep the i3 line.

**What happens at the end of the session:** where `graphical-session.target` is started, the
unit stops when that target stops. Under i3 the target never starts, so the daemon keeps
running until you stop it, or until your user manager stops at logout. The user manager
stops at logout unless lingering is enabled (`loginctl enable-linger`); with lingering, the
daemon keeps running after X has gone. Run `systemctl --user stop crabrandr` to stop it at
any time.

The unit restarts the daemon after a crash, but at most 5 times within 60 seconds. After
that systemd stops trying, and `systemctl --user status crabrandr` shows the unit as failed.
A second instance, refused with status 3, is not restarted, nor is a daemon stopped by a
broken `config.toml` (status 4): fix the file, then `systemctl --user restart crabrandr`. Logs go to the journal:
`journalctl --user -u crabrandr`.

**Why this is the recommended route:** the daemon is supervised, its logs are kept, and
stop, restart and status use the same commands on every desktop.

### Simple: i3 `exec`

If you do not use systemd, or want the fewest moving parts, start the daemon directly from
the i3 config:

```
exec --no-startup-id crabrandr daemon
```

i3 passes its own `DISPLAY` and `XAUTHORITY` to the daemon, so no import is needed. The
drawbacks: nothing restarts the daemon if it crashes, and its stderr output has nowhere to go
unless you redirect it yourself.

## The chooser

`crabrandr chooser` opens a small popup with the profiles of the connected setup, the
presets and the editor. Bind it to a key in the i3 config:

```
bindsym $mod+p exec --no-startup-id crabrandr chooser
```

With `on_unknown_setup = "chooser"` (the default) the daemon also opens it for a set of
monitors it has no profile for, and when a profile fails to apply. That needs `crabrandr-gui`
beside `crabrandr` or on the daemon's `PATH`.

Under the systemd unit the daemon starts the popup with `systemd-run --user --scope`, so
stopping or restarting the service leaves it, and an editor opened from it, running.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
