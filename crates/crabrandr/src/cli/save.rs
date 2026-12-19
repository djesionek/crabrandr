//! `crabrandr save [name]`: save the layout on screen as the profile for the connected
//! setup (SPEC §4.8, R-PROF-7).

use std::io::Write;

use anyhow::{Context, bail};
use crabrandr_core::{
    model::{Hooks, Layout, Profile},
    store::{ProfileStore, generated_name, match_profile},
};
use serde::Serialize;

use super::{Current, Env, SaveArgs};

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
    let current = Current::read(&*env.backend, env.lid, env.lid_aware)?;
    let fingerprint = current.fingerprint.fingerprint.clone();
    let layout = Layout {
        outputs: current
            .monitors
            .iter()
            .map(|m| (m.monitor.clone(), m.current))
            .collect(),
    };
    if !layout.outputs.values().any(|config| config.is_enabled()) {
        bail!("no connected output is enabled, so there is no layout worth saving");
    }
    let store = ProfileStore::new(env.store_root);
    let profiles = store.profiles();
    let listing = profiles.list().context("cannot read profiles")?;
    let matched = match_profile(
        listing.items.iter().map(|stored| &stored.value),
        &fingerprint,
    )
    .map(|profile| profile.name.clone());

    let mut renamed_from = None;
    let name = match (&matched, &args.name) {
        (Some(matched), Some(name)) if matched != name => {
            if profiles.contains(name)? {
                bail!(
                    "a profile called `{name}` exists already, for another setup; \
                     choose another name"
                );
            }
            profiles.rename(matched, name)?;
            renamed_from = Some(matched.clone());
            name.clone()
        }
        (Some(matched), _) => matched.clone(),
        (None, Some(name)) => {
            if profiles.contains(name)? {
                bail!(
                    "a profile called `{name}` exists already, for another setup; \
                     choose another name"
                );
            }
            name.clone()
        }
        (None, None) => profiles.unique_name(&generated_name(&current.identities))?,
    };

    let result = if matched.is_some() {
        let mut stored = profiles.load(&name)?;
        if stored.value.layout == layout {
            "unchanged"
        } else {
            stored.value.layout = layout;
            profiles.save(&mut stored)?;
            "replaced"
        }
    } else {
        profiles.create(Profile {
            name: name.clone(),
            fingerprint: fingerprint.clone(),
            layout,
            hooks: Hooks::default(),
        })?;
        "created"
    };

    if json {
        let saved = SaveJson {
            fingerprint: fingerprint.to_string(),
            profile: name,
            result,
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
        "created" => writeln!(out, "Saved the current layout as the new profile `{name}`.")?,
        "replaced" => writeln!(
            out,
            "Replaced the layout of profile `{name}` with the current one."
        )?,
        _ => writeln!(out, "Profile `{name}` holds the current layout already.")?,
    }
    Ok(())
}
