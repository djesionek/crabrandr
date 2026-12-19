//! `crabrandr pause` and `crabrandr resume` (R-DMN-5).

use std::{io::Write, path::Path};

use anyhow::{Context, bail};
use serde::Serialize;

use crate::client::Client;

use super::{Cli, Command};

#[derive(Serialize)]
struct PausedJson {
    /// The state the daemon is in after the command.
    paused: bool,
}

pub(super) fn run(cli: &Cli, socket: Option<&Path>, out: &mut dyn Write) -> anyhow::Result<()> {
    let pause = match cli.command {
        Command::Pause => true,
        Command::Resume => false,
        _ => bail!("not a daemon control command"),
    };
    let Some(socket) = socket else {
        bail!("cannot place the daemon socket: set XDG_RUNTIME_DIR to an absolute path");
    };
    let Some(mut client) = Client::connect(socket)? else {
        bail!("no daemon is running");
    };
    client.hello()?;
    if pause {
        client.pause()
    } else {
        client.resume()
    }
    .context(if pause {
        "cannot pause the daemon"
    } else {
        "cannot resume the daemon"
    })?;
    if cli.json {
        serde_json::to_writer_pretty(&mut *out, &PausedJson { paused: pause })?;
        writeln!(out)?;
    } else if pause {
        writeln!(out, "Daemon paused: layouts are not applied automatically.")?;
    } else {
        writeln!(out, "Daemon resumed.")?;
    }
    Ok(())
}
