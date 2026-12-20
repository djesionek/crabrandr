//! `crabrandr save [name]`: save the layout on screen as the profile for the connected
//! setup (SPEC §4.8, R-PROF-7). The decisions are the engine's ([`Engine::save_current`]);
//! this reads the display, calls it and prints the result.

use std::io::Write;

use serde::Serialize;

use crate::engine::{Engine, SaveKind, SavedCurrent, Settings, SystemClock};

use super::{Env, SaveArgs};

#[derive(Serialize)]
struct SaveJson {
    /// Fingerprint of the setup the profile is bound to.
    fingerprint: String,
    /// Name of the profile now holding the layout.
    profile: String,
    /// `created`, `replaced` (the profile for this setup got the new layout) or
    /// `unchanged` (it held this layout already).
    result: &'static str,
    /// Only when the profile for this setup was called something else and `name` renamed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    renamed_from: Option<String>,
}

pub(super) fn run(
    args: &SaveArgs,
    json: bool,
    env: &Env,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let engine = Engine::new(
        env.store_root,
        env.state_dir()?,
        Settings {
            lid_aware: env.lid_aware,
            ..Settings::default()
        },
        Box::new(SystemClock),
    );
    let outputs = env.backend.query()?;
    let SavedCurrent {
        fingerprint,
        result,
        profile: name,
        renamed_from,
    } = engine.save_current(&outputs, env.lid, args.name.as_deref())?;
    if json {
        let saved = SaveJson {
            fingerprint: fingerprint.to_string(),
            profile: name,
            result: match result {
                SaveKind::Created => "created",
                SaveKind::Replaced => "replaced",
                SaveKind::Unchanged => "unchanged",
            },
            renamed_from,
        };
        serde_json::to_writer_pretty(&mut *out, &saved)?;
        writeln!(out)?;
        return Ok(());
    }
    if let Some(old) = &renamed_from {
        writeln!(out, "Renamed profile `{old}` to `{name}`.")?;
    }
    match result {
        SaveKind::Created => {
            writeln!(out, "Saved the current layout as the new profile `{name}`.")?
        }
        SaveKind::Replaced => writeln!(
            out,
            "Replaced the layout of profile `{name}` with the current one."
        )?,
        SaveKind::Unchanged => writeln!(out, "Profile `{name}` holds the current layout already.")?,
    }
    Ok(())
}
