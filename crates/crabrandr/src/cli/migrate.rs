//! `crabrandr import` and `crabrandr export`: ARandR script conversion (SPEC §4.8, R-MIG-1
//! to R-MIG-3). The decisions are the engine's ([`Engine::import_script`],
//! [`Engine::export_script`]); this reads the script or the display, calls it and prints.
//! A script is only ever parsed: it is never run, and no path in it is opened.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use anyhow::{Context, bail};
use serde::Serialize;

use crate::engine::{Engine, ImportedAs, SaveKind, Settings, SystemClock, UnmatchedReason};

use super::{Env, ExportArgs, ImportArgs};

/// The most of a script `import` reads. Real scripts are a few hundred bytes.
pub(super) const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
struct ImportJson {
    /// `profile` (bound to the current setup) or `layout` (unbound).
    kind: &'static str,
    /// Name of the profile or layout.
    name: String,
    /// Only for `profile`: `created`, `replaced` or `unchanged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'static str>,
    /// Only for `profile`: fingerprint of the setup it is bound to.
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    /// Only for `layout`, when the script did not match the connected outputs: which did not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unmatched: Vec<UnmatchedJson>,
    /// Only for `layout`, when the setup has a profile and `--replace` was not given: its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    existing_profile: Option<String>,
    warnings: Vec<WarningJson>,
}

#[derive(Serialize)]
struct UnmatchedJson {
    connector: String,
    /// `not_connected`, `not_in_script` or `no_monitor`.
    reason: &'static str,
}

#[derive(Serialize)]
struct WarningJson {
    line: usize,
    message: String,
}

#[derive(Serialize)]
struct ExportJson {
    /// The script.
    script: String,
    /// Only when it was written to a file: the path as given.
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
}

/// Reads the script at `path`: its text, and the name a layout made from it gets when none
/// is given (the file name without its extension, R-MIG-3).
pub fn read_script_file(path: &Path) -> anyhow::Result<(String, Option<&str>)> {
    let cannot = || format!("cannot read {}", path.display());
    let file = File::open(path).with_context(cannot)?;
    let text = read_script(file).with_context(cannot)?;
    Ok((text, path.file_stem().and_then(|s| s.to_str())))
}

/// Reads at most [`MAX_SCRIPT_BYTES`] as UTF-8 text.
pub(super) fn read_script(reader: impl Read) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    reader.take(MAX_SCRIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SCRIPT_BYTES {
        bail!("the script is larger than {MAX_SCRIPT_BYTES} bytes; it is not an ARandR script");
    }
    String::from_utf8(bytes).context("the script is not valid UTF-8 text")
}

fn engine(env: &Env) -> Engine {
    // Neither command reads or writes the record of applies, so they need no state
    // directory; the engine just wants a place to name.
    Engine::new(
        env.store_root,
        env.state_dir.unwrap_or(env.store_root),
        Settings {
            lid_aware: env.lid_aware,
            ..Settings::default()
        },
        Box::new(SystemClock),
    )
}

pub(super) fn run_import(
    args: &ImportArgs,
    json: bool,
    env: &Env,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let (text, stem) = if args.script == "-" {
        (read_script(io::stdin().lock())?, None)
    } else {
        read_script_file(Path::new(&args.script))?
    };
    let outputs = env.backend.query()?;
    let imported = engine(env).import_script(
        &outputs,
        env.lid,
        &text,
        args.name.as_deref(),
        stem,
        args.replace,
    )?;
    if json {
        let (kind, name, result, fingerprint, unmatched, existing_profile) = match &imported.stored
        {
            ImportedAs::Profile {
                fingerprint,
                result,
                name,
            } => (
                "profile",
                name,
                Some(save_result(*result)),
                Some(fingerprint.to_string()),
                Vec::new(),
                None,
            ),
            ImportedAs::Layout {
                name,
                unmatched,
                existing_profile,
            } => (
                "layout",
                name,
                None,
                None,
                unmatched
                    .iter()
                    .map(|(connector, reason)| UnmatchedJson {
                        connector: connector.to_string(),
                        reason: match reason {
                            UnmatchedReason::NotConnected => "not_connected",
                            UnmatchedReason::NotInScript => "not_in_script",
                            UnmatchedReason::NoMonitor => "no_monitor",
                        },
                    })
                    .collect(),
                existing_profile.clone(),
            ),
        };
        let shown = ImportJson {
            kind,
            name: name.clone(),
            result,
            fingerprint,
            unmatched,
            existing_profile,
            warnings: imported
                .warnings
                .iter()
                .map(|w| WarningJson {
                    line: w.line,
                    message: w.message.clone(),
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &shown)?;
        writeln!(out)?;
        return Ok(());
    }
    match &imported.stored {
        ImportedAs::Profile { result, name, .. } => match result {
            SaveKind::Created => writeln!(
                out,
                "Imported the script as the new profile `{name}` for the current setup."
            )?,
            SaveKind::Replaced => writeln!(
                out,
                "Replaced the layout of profile `{name}` with the script's."
            )?,
            SaveKind::Unchanged => {
                writeln!(out, "Profile `{name}` holds the script's layout already.")?
            }
        },
        ImportedAs::Layout {
            name,
            unmatched,
            existing_profile,
        } => {
            if let Some(profile) = existing_profile {
                writeln!(
                    out,
                    "This setup has the profile `{profile}` already, so the script is stored as \
                     the unbound layout `{name}`. To replace the profile's layout, import again \
                     with --replace."
                )?;
            } else {
                let which: Vec<String> = unmatched
                    .iter()
                    .map(|(connector, reason)| format!("{connector} ({})", reason.text()))
                    .collect();
                writeln!(
                    out,
                    "The script does not match the connected monitors: {}. It is stored as the \
                     unbound layout `{name}`.",
                    which.join(", ")
                )?;
            }
        }
    }
    for w in &imported.warnings {
        writeln!(out, "Warning: line {}: {}", w.line, w.message)?;
    }
    Ok(())
}

fn save_result(result: SaveKind) -> &'static str {
    match result {
        SaveKind::Created => "created",
        SaveKind::Replaced => "replaced",
        SaveKind::Unchanged => "unchanged",
    }
}

pub(super) fn run_export(
    args: &ExportArgs,
    json: bool,
    env: &Env,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let outputs = env.backend.query()?;
    let script = engine(env).export_script(&outputs, env.lid, args.profile.as_deref())?;
    if let Some(path) = &args.output {
        write_new_file(path, |file| file.write_all(script.as_bytes()))?;
    }
    let file = args.output.as_ref().map(|p| p.display().to_string());
    if json {
        serde_json::to_writer_pretty(&mut *out, &ExportJson { script, file })?;
        writeln!(out)?;
    } else if let Some(file) = file {
        writeln!(out, "Wrote the script to {file}.")?;
    } else {
        out.write_all(script.as_bytes())?;
    }
    Ok(())
}

/// Creates `path`, which must not exist, and fills it with `write`.
///
/// If `write` fails, the partial file is removed: it is ours, as `create_new` succeeded. A
/// file that existed before is refused and never removed.
pub fn write_new_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> anyhow::Result<()> {
    // `create_new` refuses an existing file, also a symbolic link.
    // Mode 0755, like the scripts ARandR writes (still subject to the umask).
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => anyhow::anyhow!(
                "{} exists already; choose another file or remove it first",
                path.display()
            ),
            _ => anyhow::Error::new(error).context(format!("cannot create {}", path.display())),
        })?;
    if let Err(error) = write(&mut file) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(anyhow::Error::new(error).context(format!("cannot write {}", path.display())));
    }
    Ok(())
}
