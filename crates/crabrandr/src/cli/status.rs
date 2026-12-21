//! `crabrandr status`: the setup, its fingerprint and the matching profile.

use std::io::Write;

use anyhow::Context;
use crabrandr_core::{
    lid::{LidReading, LidState},
    model::OutputConfig,
    store::ProfileStore,
};
use serde::Serialize;

use crate::client::{RunningDaemon, daemon_state};

use super::{Current, Env, current::matching_profile, json::OutputJson};

#[derive(Serialize)]
struct StatusJson {
    fingerprint: String,
    /// `open`, `closed`, `none` (no lid) or `unknown` (the lid state could not be read).
    lid: &'static str,
    connector_dependent: bool,
    /// Name of the saved profile for this setup, or null.
    profile: Option<String>,
    /// Why the profile chosen last for this setup could not be followed, or null.
    profile_warning: Option<String>,
    /// Number of files in `profiles/` that could not be read (see `list`).
    unreadable_profiles: usize,
    monitors: Vec<MonitorJson>,
    daemon: DaemonJson,
}

/// `running` is false when no daemon answers on the socket; the other fields are then absent.
/// `error` says why the daemon could not be asked, and then `running` is false as well.
#[derive(Serialize)]
struct DaemonJson {
    running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paused: Option<bool>,
    /// Unix seconds since when the daemon is paused; only while it is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    paused_since: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial: Option<bool>,
    /// Only when true: the trial is to be taken back and that waits for the display.
    #[serde(skip_serializing_if = "Option::is_none")]
    revert_pending: Option<bool>,
    /// Only while the last trial could not be taken back and nothing was applied since: why.
    #[serde(skip_serializing_if = "Option::is_none")]
    revert_failed: Option<String>,
    /// Only when true: what `revert_pending` or `revert_failed` is about was asked for by a
    /// `revert` before the trial's deadline.
    #[serde(skip_serializing_if = "Option::is_none")]
    revert_asked: Option<bool>,
}

/// What asking the daemon came to: its state, none running, or why it could not be asked.
pub(super) type DaemonReport = Result<Option<RunningDaemon>, String>;

impl From<&DaemonReport> for DaemonJson {
    fn from(report: &DaemonReport) -> Self {
        let daemon = report.as_ref().ok().and_then(Option::as_ref);
        Self {
            running: daemon.is_some(),
            error: report.as_ref().err().cloned(),
            version: daemon.as_ref().map(|d| d.version.clone()),
            paused: daemon.as_ref().map(|d| d.status.paused),
            paused_since: daemon.as_ref().and_then(|d| d.status.paused_since),
            trial: daemon.as_ref().map(|d| d.status.trial),
            revert_pending: daemon
                .as_ref()
                .and_then(|d| d.status.revert_pending.then_some(true)),
            revert_failed: daemon.as_ref().and_then(|d| d.status.revert_failed.clone()),
            revert_asked: daemon
                .as_ref()
                .and_then(|d| d.status.revert_asked.then_some(true)),
        }
    }
}

#[derive(Serialize)]
struct MonitorJson {
    connector: String,
    monitor: String,
    model: Option<String>,
    output: OutputJson,
}

/// Unix seconds as `2026-12-19 14:03:22 UTC`.
pub(super) fn utc(secs: u64) -> String {
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from a day count (proleptic Gregorian), shifted to start in March.
    let z = days as i64 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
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
    let current = Current::read(&*env.backend, env.lid, env.lid_aware)?;
    let store = ProfileStore::new(env.store_root);
    let listing = store.profiles().list().context("cannot read profiles")?;
    let matching = matching_profile(&store, &listing.items, &current.fingerprint.fingerprint);
    let profile = matching.profile.map(|profile| profile.name.clone());
    let profile_warning = matching.fallback.map(|fallback| fallback.to_string());
    let lid = lid_word(env.lid);
    // A daemon that cannot be asked is reported, and does not fail the command.
    let daemon: DaemonReport = match env.socket {
        Some(socket) => daemon_state(socket).map_err(|e| format!("{e:#}").replace('\n', " ")),
        None => Ok(None),
    };

    if json {
        let status = StatusJson {
            fingerprint: current.fingerprint.fingerprint.to_string(),
            lid,
            connector_dependent: current.fingerprint.connector_dependent,
            profile,
            profile_warning,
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
            daemon: (&daemon).into(),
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
    if let Some(warning) = &profile_warning {
        writeln!(out, "Warning: {warning}")?;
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
    writeln!(out, "{}", daemon_line(&daemon))?;
    Ok(())
}

/// The `Daemon:` line of the text output.
pub(super) fn daemon_line(daemon: &DaemonReport) -> String {
    match daemon {
        Err(error) => format!("Daemon: unknown ({error})"),
        Ok(None) => "Daemon: not running".to_owned(),
        Ok(Some(d)) => format!(
            "Daemon: running (version {}), {}{}",
            d.version,
            match d.status.paused_since {
                Some(since) => format!("paused since {}", utc(since)),
                None if d.status.paused => "paused".to_owned(),
                None => "active".to_owned(),
            },
            match &d.status.revert_failed {
                _ if d.status.revert_pending && d.status.revert_asked => {
                    ", trial revert pending".to_owned()
                }
                _ if d.status.revert_pending => {
                    ", trial apply timed out, revert pending".to_owned()
                }
                _ if d.status.trial => ", trial apply pending".to_owned(),
                Some(why) if d.status.revert_asked => {
                    format!(", trial not taken back ({why})")
                }
                Some(why) => format!(", trial apply timed out, not taken back ({why})"),
                None => String::new(),
            },
        ),
    }
}
