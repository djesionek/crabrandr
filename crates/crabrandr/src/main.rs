//! Command-line interface and daemon entry point.

use std::{io::Write, path::PathBuf, process::ExitCode};

use anyhow::Context;
use clap::Parser;
use crabrandr::{
    cli::{self, Cli, Env},
    lid::LogindLidSource,
};
use crabrandr_core::{
    config::Config,
    lid::{LidReading, LidSource},
};
use crabrandr_x11::X11Backend;

/// `crabrandr debug dump` is handled before the clap tree sees the arguments, until it
/// joins the tree.
fn debug_dump(args: &[String]) -> Option<ExitCode> {
    let [debug, dump, rest @ ..] = args else {
        return None;
    };
    if debug != "debug" || dump != "dump" {
        return None;
    }
    Some(match crabrandr::debug_dump::run(rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("crabrandr: {error}");
            ExitCode::FAILURE
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = debug_dump(&args) {
        return code;
    }
    let cli = Cli::parse();
    match real_main(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", cli::error_line(&error));
            ExitCode::FAILURE
        }
    }
}

fn real_main(cli: &Cli) -> anyhow::Result<()> {
    let root = config_dir().context("cannot find the config directory: set HOME")?;
    let config = Config::load(&root.join("config.toml")).context("cannot load config.toml")?;
    let backend = X11Backend::connect(None).context("cannot connect to the X server")?;
    // Without logind the lid state is unknown, which is not an error.
    let lid: Option<LidReading> = LogindLidSource::connect()
        .and_then(|source| source.current())
        .ok();
    let env = Env {
        backend: &backend,
        store_root: &root,
        lid,
        lid_aware: config.lid_aware,
    };
    let mut stdout = std::io::stdout().lock();
    cli::run(cli, &env, &mut stdout)?;
    stdout.flush()?;
    Ok(())
}

/// `$XDG_CONFIG_HOME/crabrandr`, or `~/.config/crabrandr`. Relative values are ignored, as
/// the XDG specification says.
fn config_dir() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base =
        absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|h| h.join(".config")))?;
    Some(base.join("crabrandr"))
}
