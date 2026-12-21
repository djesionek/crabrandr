//! `crabrandr pause` and `crabrandr resume` (R-DMN-5).

use std::{io::Write, path::Path};

use anyhow::{Context, bail};
use serde::Serialize;

use crate::client::{Client, Refused};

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
        client.pause().map_err(|error| {
            // The daemon says so when the pause is in force but something else failed.
            let paused = error
                .downcast_ref::<Refused>()
                .is_some_and(|refused| refused.0.message.starts_with("paused"));
            error.context(if paused {
                "the pause took effect, with a problem"
            } else {
                "cannot pause the daemon"
            })
        })?;
    } else {
        client.resume().context("cannot resume the daemon")?;
    }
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
