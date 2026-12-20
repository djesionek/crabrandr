//! `crabrandr apply <name>`: apply a saved profile or an unbound layout (SPEC §4.8,
//! R-PROF-7).

use std::{io::Write, path::Path, time::Duration};

use anyhow::{Context, bail};
use crabrandr_core::store::ProfileStore;
use serde::Serialize;

use crate::{
    client::{Client, IO_TIMEOUT},
    engine::{
        Applied, ApplyRequest, Engine, EngineError, LayoutSource, RecordOutcome, RecoveryReport,
        SaveResult, Settings, SystemClock,
    },
    hooks::SystemRunner,
};

use super::{ApplyArgs, Env};

/// Where an apply goes (R-DMN-7).
enum ApplyRoute {
    /// No daemon answers: the CLI applies through the engine itself.
    Direct,
    /// A daemon runs, so the apply has to go through it. The version is the daemon's.
    Daemon { version: String },
}

/// Decides between applying directly and through a running daemon (R-DMN-7). This is the
/// one place the CLI makes that choice; sending the apply to the daemon is issue #29's
/// work and goes where [`run`] matches on [`ApplyRoute::Daemon`].
///
/// The answer is a snapshot. A daemon can start between this check and the direct apply:
/// then two processes apply at once, and the later one wins. A daemon can also stop between
/// the check and the send: the send then fails and changes nothing. Issue #29 must make
/// the route and the send one step, using the connection opened here, and report a failed
/// send instead of falling back to a direct apply. A daemon that accepts but does not answer
/// within `timeout` is an error, never a reason to apply directly.
fn apply_route(socket: Option<&Path>, timeout: Duration) -> anyhow::Result<ApplyRoute> {
    let Some(socket) = socket else {
        return Ok(ApplyRoute::Direct);
    };
    let context = "cannot tell whether a daemon is running";
    let Some(mut client) = Client::connect_with_timeout(socket, timeout).context(context)? else {
        return Ok(ApplyRoute::Direct);
    };
    let hello = client.hello().context(context)?;
    Ok(ApplyRoute::Daemon {
        version: hello.daemon,
    })
}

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

/// What recovery did, as lines to show, and whether it left the screen in doubt.
struct RecoveryNotes {
    lines: Vec<String>,
    failed: bool,
}

impl RecoveryNotes {
    fn of(report: &RecoveryReport) -> Self {
        let mut notes = Self {
            lines: Vec::new(),
            failed: false,
        };
        match &report.record {
            None | Some(RecordOutcome::TargetShown | RecordOutcome::PreviousShown) => {}
            Some(RecordOutcome::Unreadable(why)) => notes.lines.push(format!(
                "dropped an unreadable record of an earlier apply: {why}"
            )),
            Some(RecordOutcome::Reapplied(Ok(()))) => notes.lines.push(
                "an earlier apply was cut short; the layout from before it is back".to_owned(),
            ),
            Some(RecordOutcome::Reapplied(Err(error))) => notes.fail(format!(
                "an earlier apply was cut short and its previous layout could not be restored: \
                 {error}"
            )),
        }
        if let Some(rescue) = &report.rescue {
            match &rescue.result {
                Ok(()) => notes
                    .lines
                    .push(format!("no output was lit; switched on {}", rescue.output)),
                Err(error) => notes.fail(format!(
                    "no output was lit and switching on {} failed: {error}",
                    rescue.output
                )),
            }
        }
        if let Some(problem) = &report.record_problem {
            notes.lines.push(problem.to_string());
        }
        notes
    }

    fn fail(&mut self, line: String) {
        self.failed = true;
        self.lines.push(line);
    }
}

/// An engine error as one message, with what the engine did about it.
fn engine_error(error: &EngineError) -> anyhow::Error {
    let mut message = error.to_string();
    if let EngineError::Apply {
        recovery,
        record_problem,
        ..
    } = error
    {
        match recovery.as_deref() {
            Some(Ok(report)) => {
                for line in RecoveryNotes::of(report).lines {
                    message.push_str("; ");
                    message.push_str(&line);
                }
            }
            Some(Err(error)) => message.push_str(&format!("; recovery failed: {error}")),
            None => {}
        }
        if let Some(problem) = record_problem {
            message.push_str(&format!("; {problem}"));
        }
    }
    anyhow::anyhow!(message)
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

/// [`run`] with `timeout` as the wait for the daemon's answer.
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

/// The one apply path of the CLI: route (R-DMN-7), engine with hooks, recovery first, apply,
/// report. `apply` and `preset` both end here.
pub(super) fn apply_through_engine(
    what: Applying,
    json: bool,
    env: &mut Env,
    out: &mut dyn Write,
    timeout: Duration,
) -> anyhow::Result<()> {
    match apply_route(env.socket, timeout)? {
        ApplyRoute::Direct => {}
        ApplyRoute::Daemon { version } => bail!(
            "a daemon (version {version}) is running, and applying through a running daemon \
             is not supported yet; stop the daemon to apply from here"
        ),
    }
    // Before any hook can start: an inherited-ignored SIGCHLD would lose their results.
    crate::hooks::reset_sigchld()?;
    let runner = env
        .hook_runner
        .take()
        .unwrap_or_else(|| Box::new(SystemRunner));
    let mut engine = Engine::configured(
        env.store_root,
        env.state_dir()?,
        Settings {
            auto_save: env.auto_save,
            lid_aware: env.lid_aware,
            ..Settings::default()
        },
        Box::new(SystemClock),
        &env.hooks,
        runner,
    );
    // An apply cut short earlier is settled before a new one starts (SPEC §7 case 11).
    let report = engine
        .recover(&mut *env.backend, env.lid)
        .map_err(|error| anyhow::anyhow!("cannot check for an interrupted apply: {error}"))?;
    let notes = RecoveryNotes::of(&report);
    if notes.failed {
        bail!("{}", notes.lines.join("; "));
    }
    let mut warnings = notes.lines;
    let request = ApplyRequest {
        source: what.source,
        save: what.save,
        lid: env.lid,
    };
    let applied = engine
        .apply(&mut *env.backend, &request)
        .map_err(|error| engine_error(&error))?;
    warnings.extend(applied.problems.iter().map(ToString::to_string));
    report_applied(what.kind, what.name, &applied, warnings, json, out)
}

fn report_applied(
    kind: &'static str,
    name: &str,
    applied: &Applied,
    warnings: Vec<String>,
    json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    if json {
        let result = ApplyJson {
            fingerprint: applied.fingerprint.to_string(),
            source: SourceJson {
                kind,
                name: name.to_owned(),
            },
            saved: (&applied.saved).into(),
            warnings,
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
    for warning in warnings {
        writeln!(out, "Warning: {warning}")?;
    }
    Ok(())
}
