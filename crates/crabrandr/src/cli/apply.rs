//! `crabrandr apply <name>`: apply a saved profile or an unbound layout (SPEC §4.8,
//! R-PROF-7).

use std::{io::Write, time::Duration};

use anyhow::bail;
use crabrandr_core::store::ProfileStore;
use serde::Serialize;

use crate::{
    client::{self, ApplyOutcome, Direct, IO_TIMEOUT, Refused},
    engine::{ApplyRequest, LayoutSource, SaveResult, Settings},
    hooks::SystemRunner,
};

use super::{ApplyArgs, Env};

#[derive(Serialize)]
struct ApplyJson {
    /// Fingerprint of the setup the layout was applied to.
    fingerprint: String,
    source: SourceJson,
    saved: SavedJson,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct SourceJson {
    /// `profile`, `layout` (an unbound layout) or `preset`.
    kind: &'static str,
    name: String,
}

#[derive(Serialize)]
struct SavedJson {
    /// `off`, `unchanged`, `created` or `replaced`.
    result: &'static str,
    /// The profile the layout is saved in; null when `result` is `off`.
    profile: Option<String>,
}

impl From<&SaveResult> for SavedJson {
    fn from(saved: &SaveResult) -> Self {
        let (result, profile) = match saved {
            SaveResult::Off => ("off", None),
            SaveResult::Unchanged(name) => ("unchanged", Some(name)),
            SaveResult::Created(name) => ("created", Some(name)),
            SaveResult::Replaced(name) => ("replaced", Some(name)),
        };
        Self {
            result,
            profile: profile.cloned(),
        }
    }
}

/// The profile or unbound layout called `name`. A profile wins over an unbound layout of
/// the same name.
fn find_source(store: &ProfileStore, name: &str) -> anyhow::Result<(LayoutSource, &'static str)> {
    if store.profiles().contains(name)? {
        Ok((LayoutSource::Profile(name.to_owned()), "profile"))
    } else if store.layouts().contains(name)? {
        Ok((LayoutSource::Unbound(name.to_owned()), "layout"))
    } else {
        bail!("no profile or layout named `{name}`; see `crabrandr list`")
    }
}

pub(super) fn run(
    args: &ApplyArgs,
    json: bool,
    env: &mut Env,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    run_within(args, json, env, out, IO_TIMEOUT)
}

/// [`run`] with `timeout` as the wait for the daemon's answer to `hello`. While a daemon
/// runs, the apply goes through it (R-DMN-7); otherwise the engine runs here. Output and
/// errors are the same either way.
pub(super) fn run_within(
    args: &ApplyArgs,
    json: bool,
    env: &mut Env,
    out: &mut dyn Write,
    timeout: Duration,
) -> anyhow::Result<()> {
    let (source, kind) = find_source(&ProfileStore::new(env.store_root), &args.name)?;
    let what = Applying {
        source,
        kind,
        name: &args.name,
        save: !args.no_save,
    };
    apply_through_engine(what, json, env, out, timeout)
}

/// What one apply of the CLI applies, and how it is called in the output.
pub(super) struct Applying<'a> {
    pub source: LayoutSource,
    /// `profile`, `layout` or `preset`.
    pub kind: &'static str,
    pub name: &'a str,
    /// Save the layout as the profile for the setup (R-PROF-7).
    pub save: bool,
}

/// The one apply path of the CLI: through the daemon when one runs, otherwise the engine
/// here with hooks and the recovery first (R-DMN-7); then the report. `apply` and `preset`
/// both end here, and hooks run on either route.
pub(super) fn apply_through_engine(
    what: Applying,
    json: bool,
    env: &mut Env,
    out: &mut dyn Write,
    timeout: Duration,
) -> anyhow::Result<()> {
    let mut route = client::route_with_timeout(env.socket, timeout)?;
    let state_dir = env.state_dir()?;
    let runner = env
        .hook_runner
        .take()
        .unwrap_or_else(|| Box::new(SystemRunner));
    let direct = Direct {
        backend: &mut *env.backend,
        store_root: env.store_root,
        state_dir,
        settings: Settings {
            auto_save: env.auto_save,
            lid_aware: env.lid_aware,
            ..Settings::default()
        },
        hooks: &env.hooks,
        runner,
    };
    let request = ApplyRequest {
        source: what.source,
        save: what.save,
        lid: env.lid,
        expect: None,
    };
    let outcome = route.apply(&request, direct).map_err(|error| {
        // The daemon's message is the engine's, as the in-process apply reports it.
        match error.downcast_ref::<Refused>() {
            Some(refused) => anyhow::anyhow!(refused.0.message.clone()),
            None => error,
        }
    })?;
    report_applied(what.kind, what.name, outcome, json, out)
}

fn report_applied(
    kind: &'static str,
    name: &str,
    applied: ApplyOutcome,
    json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    if json {
        let result = ApplyJson {
            fingerprint: applied.fingerprint,
            source: SourceJson {
                kind,
                name: name.to_owned(),
            },
            saved: (&applied.saved).into(),
            warnings: applied.warnings,
        };
        serde_json::to_writer_pretty(&mut *out, &result)?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "Applied {kind} `{name}`.")?;
    match &applied.saved {
        SaveResult::Off => writeln!(out, "Not saved.")?,
        SaveResult::Unchanged(profile) => writeln!(out, "Profile for this setup: `{profile}`.")?,
        SaveResult::Created(profile) => {
            writeln!(out, "Saved as the new profile `{profile}` for this setup.")?
        }
        SaveResult::Replaced(profile) => writeln!(
            out,
            "Saved as profile `{profile}` for this setup, replacing it."
        )?,
    }
    for warning in applied.warnings {
        writeln!(out, "Warning: {warning}")?;
    }
    Ok(())
}
