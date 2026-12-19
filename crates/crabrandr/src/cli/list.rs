//! `crabrandr list`: saved profiles and unbound layouts.

use std::io::Write;

use anyhow::Context;
use crabrandr_core::{
    model::{Layout, MonitorId},
    store::ProfileStore,
};
use serde::Serialize;

use super::{Current, Env};

#[derive(Serialize)]
struct ListJson {
    /// Fingerprint of the setup connected now.
    current_fingerprint: String,
    profiles: Vec<ProfileJson>,
    layouts: Vec<LayoutJson>,
    /// Files that could not be read; they do not hide the others.
    problems: Vec<ProblemJson>,
}

#[derive(Serialize)]
struct ProfileJson {
    name: String,
    fingerprint: String,
    /// Whether this profile matches the setup connected now.
    current: bool,
    monitors: Vec<MonitorId>,
}

#[derive(Serialize)]
struct LayoutJson {
    name: String,
    monitors: Vec<MonitorId>,
}

#[derive(Serialize)]
struct ProblemJson {
    /// `profile` or `layout`.
    kind: &'static str,
    name: String,
    error: String,
}

fn monitors(layout: &Layout) -> Vec<MonitorId> {
    layout.outputs.keys().cloned().collect()
}

fn problem(kind: &'static str, (name, error): &(String, impl std::fmt::Display)) -> ProblemJson {
    ProblemJson {
        kind,
        name: name.clone(),
        error: error.to_string().replace('\n', " "),
    }
}

pub(super) fn run(env: &Env, json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let current = Current::read(env.backend, env.lid, env.lid_aware)?;
    let now = &current.fingerprint.fingerprint;
    let store = ProfileStore::new(env.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let layouts = store.layouts().list().context("cannot read layouts")?;

    // Only the first profile with the fingerprint is the match (see `match_profile`).
    let matching = profiles
        .items
        .iter()
        .position(|stored| &stored.value.fingerprint == now);

    let report = ListJson {
        current_fingerprint: now.to_string(),
        profiles: profiles
            .items
            .iter()
            .enumerate()
            .map(|(i, stored)| ProfileJson {
                name: stored.value.name.clone(),
                fingerprint: stored.value.fingerprint.to_string(),
                current: Some(i) == matching,
                monitors: monitors(&stored.value.layout),
            })
            .collect(),
        layouts: layouts
            .items
            .iter()
            .map(|stored| LayoutJson {
                name: stored.value.name.clone(),
                monitors: monitors(&stored.value.layout),
            })
            .collect(),
        problems: profiles
            .problems
            .iter()
            .map(|p| problem("profile", p))
            .chain(layouts.problems.iter().map(|p| problem("layout", p)))
            .collect(),
    };

    if json {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
        return Ok(());
    }

    writeln!(out, "Profiles:")?;
    if report.profiles.is_empty() {
        writeln!(out, "  (none)")?;
    }
    for p in &report.profiles {
        let mark = if p.current { "*" } else { " " };
        writeln!(
            out,
            "{mark} {:<20} {:.12}  {} monitor(s)",
            p.name,
            p.fingerprint,
            p.monitors.len()
        )?;
    }
    writeln!(out, "Unbound layouts:")?;
    if report.layouts.is_empty() {
        writeln!(out, "  (none)")?;
    }
    for l in &report.layouts {
        writeln!(out, "  {:<20} {} monitor(s)", l.name, l.monitors.len())?;
    }
    if !report.problems.is_empty() {
        writeln!(out, "Unreadable files:")?;
        for p in &report.problems {
            writeln!(out, "  {} {}: {}", p.kind, p.name, p.error)?;
        }
    }
    Ok(())
}
