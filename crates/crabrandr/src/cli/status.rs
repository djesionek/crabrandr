//! `crabrandr status`: the setup, its fingerprint and the matching profile.

use std::io::Write;

use anyhow::Context;
use crabrandr_core::{
    lid::{LidReading, LidState},
    model::OutputConfig,
    store::{ProfileStore, match_profile},
};
use serde::Serialize;

use super::{Current, Env, json::OutputJson};

#[derive(Serialize)]
struct StatusJson {
    fingerprint: String,
    /// `open`, `closed`, `none` (no lid) or `unknown` (the lid state could not be read).
    lid: &'static str,
    connector_dependent: bool,
    /// Name of the saved profile for this setup, or null.
    profile: Option<String>,
    /// Number of files in `profiles/` that could not be read (see `list`).
    unreadable_profiles: usize,
    monitors: Vec<MonitorJson>,
}

#[derive(Serialize)]
struct MonitorJson {
    connector: String,
    monitor: String,
    model: Option<String>,
    output: OutputJson,
}

pub(super) fn lid_word(lid: Option<LidReading>) -> &'static str {
    match lid {
        None => "unknown",
        Some(LidReading::NoLid) => "none",
        Some(LidReading::Lid(LidState::Open)) => "open",
        Some(LidReading::Lid(LidState::Closed)) => "closed",
    }
}

/// How an output is configured, for people: `2560x1440@59.95 +1920+0 primary` or `off`.
pub(super) fn describe(config: &OutputConfig) -> String {
    let Some(s) = config.settings() else {
        return "off".to_owned();
    };
    let mut text = format!("{}x{}", s.mode.width, s.mode.height);
    if s.mode.interlaced {
        text.push('i');
    }
    if let Some(rate) = s.mode.refresh {
        text.push_str(&format!("@{:.2}", rate.hz()));
    }
    text.push_str(&format!(" {:+}{:+}", s.position.x, s.position.y));
    if s.primary {
        text.push_str(" primary");
    }
    text
}

pub(super) fn run(env: &Env, json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let current = Current::read(env.backend, env.lid, env.lid_aware)?;
    let store = ProfileStore::new(env.store_root);
    let listing = store.profiles().list().context("cannot read profiles")?;
    let profile = match_profile(
        listing.items.iter().map(|stored| &stored.value),
        &current.fingerprint.fingerprint,
    )
    .map(|profile| profile.name.clone());
    let lid = lid_word(env.lid);

    if json {
        let status = StatusJson {
            fingerprint: current.fingerprint.fingerprint.to_string(),
            lid,
            connector_dependent: current.fingerprint.connector_dependent,
            profile,
            unreadable_profiles: listing.problems.len(),
            monitors: current
                .monitors
                .iter()
                .map(|m| MonitorJson {
                    connector: m.connector.as_str().to_owned(),
                    monitor: m.monitor.to_string(),
                    model: m.model.clone(),
                    output: (&m.current).into(),
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &status)?;
        writeln!(out)?;
        return Ok(());
    }

    writeln!(out, "Fingerprint: {}", current.fingerprint.fingerprint)?;
    if current.fingerprint.connector_dependent {
        writeln!(out, "  (depends on connector names)")?;
    }
    writeln!(out, "Lid: {lid}")?;
    match &profile {
        Some(name) => writeln!(out, "Profile: {name}")?,
        None => writeln!(out, "Profile: none (this setup is not saved)")?,
    }
    if !listing.problems.is_empty() {
        writeln!(
            out,
            "Warning: {} unreadable profile file(s); see `crabrandr list`",
            listing.problems.len()
        )?;
    }
    writeln!(out, "Monitors: {}", current.monitors.len())?;
    for m in &current.monitors {
        let model = m.model.as_deref().unwrap_or("-");
        writeln!(
            out,
            "  {:<10} {:<20} {}  {}",
            m.connector.as_str(),
            model,
            describe(&m.current),
            m.monitor
        )?;
    }
    Ok(())
}
