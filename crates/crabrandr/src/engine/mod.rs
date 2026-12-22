//! The apply engine: the one path every layout change takes (R-PROF-4, R-PROF-7,
//! R-DMN-7). The daemon runs it, and so do the CLI and the GUI when no daemon runs; the
//! client in [`crate::client`] picks the way.
//!
//! An apply goes: read the layout (a saved profile, an unbound layout, or a layout made
//! elsewhere, such as by a preset or the editor), query the outputs, fingerprint the setup,
//! resolve the layout's monitor identities to connectors (R-PROF-4), validate, apply, and
//! save it as the profile for the setup's fingerprint (R-PROF-7). A trial apply (R-DMN-7,
//! R-GUI-3) skips the save until it is confirmed, and is reverted on request or when the
//! confirmation timeout passes; one trial runs at a time.
//!
//! The engine is written against a [`DisplayBackend`], the profile store's directory, a
//! state directory and a [`Clock`]; it does no other I/O. The decisions it relies on are
//! core's: [`Layout::resolve`], [`ProfileStore::match_setup`], the [`Trial`] state machine and the
//! [`recovery`] functions.
//!
//! # Crash safety
//!
//! Before each apply the engine writes an [`ApplyRecord`] (the layout before, the target)
//! to the [`ApplyJournal`] in the state directory, and removes it once the outcome leaves
//! the screen in a known state: `Ok`, or an error after which nothing changed or the
//! previous layout was restored. A trial keeps its record until it is confirmed or
//! reverted. Which errors keep the record is core's [`recovery::keeps_record`]. Two
//! outcomes leave the screen unknown:
//!
//! - [`ApplyError::RollbackFailed`]: the engine runs [`Engine::recover`] at once with the
//!   same backend, and reports what it did with the error.
//! - [`ApplyError::Backend`] with [`BackendError::ConnectionLost`]: the backend is
//!   finished, so the record stays. The caller connects a new backend and calls
//!   [`Engine::recover`].
//!
//! [`Engine::recover`] is also what the caller runs at start: it handles a record left by
//! a process that died during an apply, and switches an output on if none is. The same
//! check for a dark screen runs after a revert that fails: the layout before the trial may
//! be gone, such as when its monitor was unplugged during the trial.

mod migrate;

pub use migrate::{ExportError, ImportError, Imported, ImportedAs, UnmatchedReason};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{Duration, Instant},
};

use crate::hooks::{HookContext, HookEvent, HookExec, ProcessRunner};
use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend},
    config::{Config, HooksConfig, OnUnknownSetup},
    fingerprint::SetupFingerprint,
    identity::{MonitorIdentity, identify},
    lid::LidReading,
    model::{
        Connection, ConnectorName, Fingerprint, Hooks, Layout, MonitorId, Output, OutputConfig,
        Profile, RequestedMode, ResolveError, ResolvedLayout, Setup, SetupError,
    },
    panel::{self, PanelMode},
    preset::{self, Preset, PresetError, PresetMonitor},
    recovery::{self, ApplyJournal, ApplyRecord, Decision, JournalError, RecordKind},
    store::{Collection, Fallback, Listing, ProfileStore, StoreError, Stored, generated_name},
    trial::{Trial, TrialError},
};

/// Where the engine gets the current time from, so trials are tested without sleeping.
pub trait Clock: Send {
    fn now(&self) -> Instant;
}

/// The system's monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// The shortest confirmation timeout a trial gets (SPEC §5: `confirm_timeout_s` is at
/// least 1).
pub const MIN_CONFIRM_TIMEOUT: Duration = Duration::from_secs(1);

/// The parts of the configuration the engine uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Save applied layouts as profiles (R-PROF-7).
    pub auto_save: bool,
    /// Whether the lid state is part of the fingerprint (R-PROF-3).
    pub lid_aware: bool,
    /// What [`Engine::apply_matching_gated`] does with a setup no profile matches
    /// (R-DMN-2).
    pub on_unknown_setup: OnUnknownSetup,
    /// How long a trial waits for a confirmation. Shorter values count as
    /// [`MIN_CONFIRM_TIMEOUT`].
    pub confirm_timeout: Duration,
}

impl Settings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            auto_save: config.auto_save,
            lid_aware: config.lid_aware,
            on_unknown_setup: config.on_unknown_setup.clone(),
            confirm_timeout: Duration::from_secs(config.confirm_timeout_s),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

/// The layout to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutSource {
    /// A saved profile, by name.
    Profile(String),
    /// A layout not bound to a setup (R-MIG-3), by name.
    Unbound(String),
    /// A layout made elsewhere: by a preset (R-CHO-1), the editor or an import.
    Layout(Layout),
}

/// One apply, as the user or the daemon asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyRequest {
    pub source: LayoutSource,
    /// Save the layout as the profile for the setup (R-PROF-7): `false` for `--no-save`
    /// and for the daemon's own applies. Saving also needs [`Settings::auto_save`].
    pub save: bool,
    /// What the lid source reported; `None` when it could not be read, which counts as no
    /// lid (R-PROF-3).
    pub lid: Option<LidReading>,
    /// The connected monitors, each on its connector, the layout was made for (R-GUI-8).
    /// When the outputs read right before the apply (after any `pre_apply` hook) show
    /// others, nothing is applied: [`EngineError::SetupChanged`]. `None`: not checked.
    pub expect: Option<BTreeMap<MonitorId, ConnectorName>>,
}

/// Whether and where an applied layout was saved (R-PROF-7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveResult {
    /// Not saved: the request or `auto_save` said not to.
    Off,
    /// The profile for the setup already held this layout; nothing was written.
    Unchanged(String),
    /// No profile matched the setup; this one was created.
    Created(String),
    /// The layout replaced that of this profile, the one matching the setup.
    Replaced(String),
}

/// What saving a layout did to the profile for the setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveKind {
    /// No profile matched the setup; one was created.
    Created,
    /// The layout replaced that of the profile matching the setup.
    Replaced,
    /// That profile held the layout already; nothing was written (a rename apart).
    Unchanged,
}

/// What [`Engine::save_current`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedCurrent {
    /// The fingerprint of the setup the profile is bound to.
    pub fingerprint: Fingerprint,
    pub result: SaveKind,
    /// The profile now holding the layout, by the name it has after any rename.
    pub profile: String,
    /// The name the setup's profile had before it was renamed to the one asked for.
    pub renamed_from: Option<String>,
}

/// Why [`Engine::save_current`] saved nothing.
#[derive(Debug, thiserror::Error)]
pub enum SaveCurrentError {
    /// A record of an apply is in place. Nothing changed.
    #[error(
        "an earlier apply was cut short or is still running, so the screen may not be what \
         you chose; run `crabrandr apply <name>` to settle it, or wait for it to finish, then \
         save again"
    )]
    ApplyRecord,
    /// Whether a record is in place could not be told. Nothing changed.
    #[error("cannot check for an apply under way: {0}")]
    RecordUnknown(String),
    #[error(transparent)]
    Setup(EngineError),
    /// No connected output is on. Nothing changed.
    #[error("no connected output is enabled, so there is no layout worth saving")]
    NothingOn,
    /// Profile files that cannot be read; one might be the profile for this setup. Nothing
    /// changed.
    #[error(
        "cannot tell which profile belongs to this setup: {} could not be read; fix or remove \
         {} first (see `crabrandr list`)",
        .0.join(", "),
        if .0.len() == 1 { "it" } else { "them" }
    )]
    Unreadable(Vec<String>),
    /// The setup has several profiles and which one is preferred cannot be told, so none
    /// is overwritten (R-PROF-9). Nothing changed.
    #[error("this setup has several profiles and {0}; {CHOOSE_FIRST}")]
    Undecided(Fallback),
    /// A profile of this name exists already (of another setup, or another profile of this
    /// one). Nothing changed.
    #[error("a profile called `{0}` exists already; choose another name")]
    NameTaken(String),
    #[error(transparent)]
    Store(StoreError),
    /// The layout was written but the profile could not be renamed. Unless
    /// `restore_failed` is set, the old layout is back and nothing changed.
    #[error("{}", rename_failure(from, to, error, restore_failed))]
    RenameFailed {
        from: String,
        to: String,
        error: StoreError,
        restore_failed: Option<Box<StoreError>>,
    },
}

fn rename_failure(
    from: &str,
    to: &str,
    error: &StoreError,
    restore_failed: &Option<Box<StoreError>>,
) -> String {
    match restore_failed {
        None => format!("cannot rename profile `{from}` to `{to}`: {error}; nothing was changed"),
        Some(restore) => format!(
            "cannot rename profile `{from}` to `{to}`: {error}; its new layout was already \
             written and writing the old one back failed: {restore}"
        ),
    }
}

/// A finished apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The fingerprint of the setup the layout was applied to.
    pub fingerprint: Fingerprint,
    /// The layout as applied, by connector.
    pub layout: ResolvedLayout,
    pub saved: SaveResult,
    /// Problems that did not make the apply fail (the record of the apply, a skipped
    /// save), for the caller to report as warnings. Empty when there were none.
    pub problems: Vec<RecordProblem>,
}

/// What [`Engine::apply_matching_gated`] did. Only `Applied` changed the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matched {
    /// The profile `profile`, which matches the setup, was applied. `profile` is `None`
    /// only where a caller wraps an apply of a layout that is no profile.
    Applied {
        profile: Option<String>,
        applied: Applied,
    },
    /// The profile's layout is on screen already (R-DMN-3); no hook ran.
    AlreadyShown { profile: String },
    /// No profile matches the setup and no layout is applied for it; `fallback` says why.
    /// `unreadable` names the profile files that could not be read: one of them may be
    /// this setup's.
    Unknown {
        unreadable: Vec<String>,
        fallback: NoLayout,
    },
    /// No profile matches the setup, and the layout of the preset to use then is on
    /// screen already; no hook ran.
    PresetShown { preset: Preset },
    /// The setup is the one the caller said it last saw; no hook ran.
    SameSetup,
    /// The setup changed while the `pre_apply` hooks ran, so `profile` no longer matched
    /// it and was not applied.
    SetupChanged { profile: String },
    /// Like [`SetupChanged`](Self::SetupChanged), for the preset of an unknown setup.
    SetupChangedBeforePreset { preset: Preset },
}

/// Whether a connected output is enabled, lid or no lid.
pub(crate) fn any_enabled(outputs: &[Output]) -> bool {
    outputs
        .iter()
        .any(|output| output.connection == Connection::Connected && output.current.is_enabled())
}

/// The refusal of the first output in `target` that asks for a mode `outputs` do not offer
/// there.
fn unavailable_mode(outputs: &[Output], target: &ResolvedLayout) -> Option<ApplyError> {
    target.outputs.iter().find_map(|(connector, config)| {
        let mode = config.settings()?.mode;
        let output = outputs
            .iter()
            .find(|output| &output.connector == connector)?;
        (!output.offers(&mode)).then(|| ApplyError::Rejected {
            output: Some(connector.clone()),
            reason: format!("mode {} not offered", mode_text(&mode)),
        })
    })
}

/// `mode` as messages name it.
fn mode_text(mode: &RequestedMode) -> String {
    format!(
        "{}x{}{}{}",
        mode.width,
        mode.height,
        if mode.interlaced { "i" } else { "" },
        mode.refresh
            .map(|rate| format!(" at {} Hz", f64::from(rate.millihertz()) / 1000.0))
            .unwrap_or_default(),
    )
}

/// Logs that the preferred mode of a panel is on screen instead of the stored one, which
/// is all the user hears of it where the daemon applies by itself.
fn log_panel_modes(replaced: &[PanelMode]) {
    for panel in replaced {
        tracing::warn!("{}", RecordProblem::from(panel));
    }
}

/// Why nothing is applied to a setup no profile matches, or whose profile cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoLayout {
    /// `on_unknown_setup = "nothing"`.
    Nothing,
    /// `on_unknown_setup = "chooser"`: the engine applies nothing; opening the chooser is
    /// the daemon's part.
    NoChooser,
    /// A preset is configured, but a profile file cannot be read and might be this
    /// setup's (see [`Matched::Unknown`]).
    UnreadableProfiles,
    /// The preset cannot be generated for this setup.
    PresetRefused { preset: Preset, error: PresetError },
}

/// Which try of the apply for a setup a look makes.
enum Try<'a> {
    /// The first of a look.
    First {
        /// Nothing is applied to these setups.
        unchanged_from: &'a [Fingerprint],
        /// The setup the `pre_apply` hooks ran for already.
        hooked: Option<&'a Fingerprint>,
    },
    /// Another one for this setup, after an apply that failed: the `pre_apply` hooks ran.
    Again(&'a Fingerprint),
}

/// What [`Engine::apply_matching_gated`] sets out to apply.
enum Wanted {
    Profile(String),
    Preset(Preset),
}

/// What [`Engine::apply_matching_gated`] found and did.
#[derive(Debug)]
pub struct MatchAttempt {
    /// The profile of the setup asks for a mode its monitor does not offer, so it was not
    /// applied (SPEC §7 case 5): why. `result` is what the setup got instead.
    pub unavailable: Option<EngineError>,
    /// The setup looked at; `None` if its fingerprint could not be computed.
    pub setup: Option<SeenSetup>,
    /// An apply was started: the gate let it through. An error with this false happened
    /// before anything on screen could change (reading the display or the profiles, the
    /// profile's layout, the gate).
    pub started: bool,
    pub result: Result<Matched, EngineError>,
}

impl MatchAttempt {
    /// The fingerprint of the setup looked at.
    pub fn fingerprint(&self) -> Option<&Fingerprint> {
        self.setup.as_ref().map(|setup| &setup.fingerprint)
    }
}

/// A setup [`Engine::apply_matching_gated`] looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenSetup {
    pub fingerprint: Fingerprint,
    /// The connected connectors, sorted.
    pub connectors: Vec<ConnectorName>,
    /// The saved profile with this fingerprint; `None` also when the profiles could not
    /// be read.
    pub profile: Option<String>,
}

/// The profile of the setup on screen ([`Engine::active_profile`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveProfile {
    pub name: String,
    pub fingerprint: Fingerprint,
    /// Which connector each monitor is on now.
    pub setup: Setup,
    /// The profile's layout.
    pub layout: Layout,
    /// The names of all profiles that could be read, to tell a choice of another profile
    /// from one that is gone.
    pub saved: BTreeSet<String>,
    /// The profile recorded as chosen for this setup, whether or not it is there.
    pub chosen: Option<String>,
    /// How often the user has chosen a profile for this setup; `None` when the file of
    /// choices cannot be read.
    pub times_chosen: Option<i64>,
    /// That count when `chosen` was last recorded without a choice of the user's.
    pub kept_at: i64,
}

/// A problem with the record of an apply under way (the [`ApplyJournal`]) that the engine
/// reports next to what it did, instead of letting it stop the work: the screen comes
/// first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordProblem {
    /// The record could not be read at start: whether an apply was cut short is unknown,
    /// so no layout was taken back; only the check for a dark screen ran.
    #[error("the apply record could not be read: {0}")]
    NotRead(String),
    /// The record could not be removed. The next [`Engine::recover`] finds it; with the
    /// same layout still on screen it drops it, but after a change made outside crabrandr
    /// it would take the screen back to the layout the record names as the one before.
    #[error("the apply record could not be removed: {0}")]
    NotRemoved(String),
    /// The layout was applied but not saved, as profile files could not be read and one
    /// of them might be the profile for this setup; saving could duplicate it. The
    /// message names the files.
    #[error("the layout was applied but not saved: cannot read {0}")]
    NotSaved(String),
    /// The layout was applied, but which profile the user chose could not be written down,
    /// so the next match may take another profile of the setup.
    #[error("the chosen profile was not remembered: {0}")]
    NotRemembered(String),
    /// The internal panel does not offer the mode of the profile, so its preferred mode
    /// was applied (R-PROF-1). The profile is not changed. Nothing to do with the record;
    /// it is reported the same way.
    #[error("{0}")]
    PanelMode(String),
    /// The layout was applied but not saved: the setup has several profiles and which one
    /// is preferred cannot be told (R-PROF-9).
    #[error(
        "the layout was applied but not saved, as this setup has several profiles and {0}; \
         {CHOOSE_FIRST}"
    )]
    Undecided(Fallback),
}

impl From<&PanelMode> for RecordProblem {
    fn from(panel: &PanelMode) -> Self {
        Self::PanelMode(format!(
            "{}: mode {} is not offered, so the panel's preferred mode {} was used; the \
             profile is unchanged",
            panel.output,
            mode_text(&panel.stored),
            mode_text(&panel.used),
        ))
    }
}

/// What the user can do when a save is refused because the preferred profile is unknown.
const CHOOSE_FIRST: &str = "choose one with `crabrandr apply <name>`, then save again (a \
     preferred.toml that cannot be read has to be fixed or removed first)";

/// A trial that is running: applied, not saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialStarted {
    pub fingerprint: Fingerprint,
    pub layout: ResolvedLayout,
    /// The layout before the trial, as its record on disk has it: what a caller keeps for
    /// [`Engine::recover_trial`].
    pub previous: ResolvedLayout,
    /// Stored modes the panel's preferred mode replaces in this trial, so that a caller
    /// can say so at once and not only when the trial is confirmed.
    pub panel_modes: Vec<PanelMode>,
    /// When the trial is reverted unless confirmed before; call [`Engine::poll`] then.
    pub deadline: Instant,
}

/// Why a trial was reverted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevertReason {
    /// [`Engine::revert`] was called.
    Requested,
    /// The confirmation timeout passed.
    Expired,
}

/// How a trial ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrialEnd {
    /// Confirmed: the layout stays and was saved as an apply's would be. A save skipped
    /// because a profile file cannot be read shows as [`SaveResult::Off`], with
    /// [`RecordProblem::NotSaved`] among the problems, as for an apply.
    Confirmed(SaveResult, Vec<RecordProblem>),
    /// The layout before the trial is back.
    Reverted {
        reason: RevertReason,
        /// The record of the trial could not be removed, for the caller to report as a
        /// warning: the revert itself succeeded.
        record_problem: Option<RecordProblem>,
    },
}

/// What [`Engine::recover`] found and did, or, after a failed revert, what the check for a
/// dark screen did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// What the record of an apply under way led to; `None` when there was none, and after
    /// a failed revert.
    pub record: Option<RecordOutcome>,
    /// The output switched on because no connected output was (SPEC §7 case 7), if any.
    pub rescue: Option<Rescue>,
    /// A problem reading or removing the record, reported after the rescue ran.
    pub record_problem: Option<RecordProblem>,
}

/// What a record left by an apply that did not finish led to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    /// The record could not be read, and was removed; the message says why.
    Unreadable(String),
    /// The screen showed the apply's target: it got through.
    TargetShown,
    /// The screen showed the layout before: nothing to do.
    PreviousShown,
    /// The layout before was applied again, with this result. The record stays when
    /// [`recovery::keeps_record`] says so, for the next recovery; the check for a dark
    /// screen runs either way.
    Reapplied(Result<(), ApplyError>),
}

/// An output switched on because no connected output was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rescue {
    pub output: ConnectorName,
    pub result: Result<(), ApplyError>,
}

/// Why the engine did not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// A trial is running; confirm or revert it first. Nothing changed.
    #[error("a trial apply is in progress; confirm or revert it first")]
    TrialInProgress,
    #[error("no trial apply is in progress")]
    NoTrial,
    /// The connected monitors are not those of [`ApplyRequest::expect`]. Nothing changed.
    #[error("the connected monitors changed since the layout was made; nothing was applied")]
    SetupChanged,
    /// The profile or layout to apply could not be read. Nothing changed.
    #[error(transparent)]
    Source(StoreError),
    /// The outputs could not be queried. Nothing changed.
    #[error("cannot query the outputs: {0}")]
    Query(BackendError),
    /// The setup could not be fingerprinted. Nothing changed.
    #[error("cannot fingerprint the setup: {0}")]
    Setup(SetupError),
    /// The layout is not for this setup. Nothing changed.
    #[error(transparent)]
    Resolve(ResolveError),
    /// A gate given to [`Engine::apply_gated`] refused: nothing was applied.
    #[error("the apply was not allowed to start")]
    NotStarted,
    /// The layout was not applied; [`ApplyError`] says what state the screen is in. After
    /// [`ApplyError::RollbackFailed`] the engine ran [`Engine::recover`], and after a
    /// revert that failed otherwise it ran the check for a dark screen (SPEC §7 case 7);
    /// `recovery` is the result. `record_problem` is set when the record could not be
    /// removed afterwards; it never hides the apply error.
    #[error("{error}")]
    Apply {
        error: ApplyError,
        recovery: Option<Box<Result<RecoveryReport, EngineError>>>,
        record_problem: Option<RecordProblem>,
    },
    /// The layout is on screen but could not be saved.
    #[error("the layout was applied but not saved: {0}")]
    Save(StoreError),
    /// The record of the apply under way could not be written (nothing was applied then),
    /// or could not be removed after a confirm. On [`Engine::confirm`] the trial then keeps
    /// running and nothing was saved, so a crash cannot take back a layout reported as
    /// confirmed. Everywhere else a problem with the record is a [`RecordProblem`] reported
    /// next to the result.
    #[error("apply record: {0}")]
    Journal(JournalError),
    /// [`Engine::recover`] settled the record, but the outputs could not be queried again
    /// for the check for a dark screen, so it did not run. `settled` is what the recovery
    /// did before; its `rescue` is `None`.
    #[error("cannot query the outputs to check for a dark screen: {error}")]
    RescueQuery {
        error: BackendError,
        settled: Box<RecoveryReport>,
    },
}

impl EngineError {
    fn apply(error: impl Into<ApplyError>) -> Self {
        Self::Apply {
            error: error.into(),
            recovery: None,
            record_problem: None,
        }
    }
}

/// Applies layouts. One engine per process: it holds the running trial. See the
/// [module docs](self).
pub struct Engine {
    store: ProfileStore,
    journal: ApplyJournal,
    settings: Settings,
    clock: Box<dyn Clock>,
    trial: Trial<PendingTrial>,
    hooks: HookExec,
    /// The setup whose chosen profile was last reported as not followed, and why, so a
    /// look at the same setup does not report it again.
    reported: Option<(Fingerprint, Fallback)>,
}

/// What to save once the apply is done or the trial confirmed.
#[derive(Debug, Clone)]
struct PendingSave {
    wanted: bool,
    /// The profile applied, with its fingerprint, if the source was one.
    source_profile: Option<(String, Fingerprint)>,
    layout: Layout,
    fingerprint: Fingerprint,
    /// The connected monitors, for naming a new profile (R-PROF-6).
    identities: Vec<MonitorIdentity>,
}

/// A layout checked and ready to apply.
struct Prepared {
    previous: ResolvedLayout,
    target: ResolvedLayout,
    save: PendingSave,
    /// The hooks of the profile applied, if the source was one.
    profile_hooks: Option<Hooks>,
    /// The modes of the profile that `target` replaces with the panel's preferred one
    /// (R-PROF-1).
    panel_modes: Vec<PanelMode>,
    /// Why the panel's preferred mode cannot stand in for the stored one; `target` then
    /// still asks for the stored mode and must not be applied.
    unfit: Option<ApplyError>,
}

/// What to do after an apply failed and left the screen in a known state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterFailure {
    /// Nothing: the screen is as it was before the apply (an apply or a trial apply).
    LeaveAsIs,
    /// Light the screen if it is dark: the layout that failed was meant to replace one
    /// that may be gone, such as when a revert fails.
    Rescue,
}

/// What a running trial needs to end.
#[derive(Debug, Clone)]
struct PendingTrial {
    previous: ResolvedLayout,
    save: PendingSave,
    /// Reported when the trial is confirmed.
    panel_modes: Vec<PanelMode>,
}

impl Engine {
    /// An engine for the profile store in `store_root` that keeps its record of applies
    /// under way in `state_dir`. Nothing is read or written until it is used.
    pub fn new(
        store_root: impl AsRef<Path>,
        state_dir: impl AsRef<Path>,
        settings: Settings,
        clock: Box<dyn Clock>,
    ) -> Self {
        Self {
            store: ProfileStore::new(store_root),
            journal: ApplyJournal::new(state_dir),
            settings,
            clock,
            trial: Trial::new(),
            hooks: HookExec::none(),
            reported: None,
        }
    }

    /// An engine as the CLI and the daemon build it: the global hooks and their timeout
    /// from the configuration (`hooks`), run by `runner`. Both use this one function so
    /// that a hook runs on every apply however it was started (R-DMN-4).
    pub fn configured(
        store_root: impl AsRef<Path>,
        state_dir: impl AsRef<Path>,
        settings: Settings,
        clock: Box<dyn Clock>,
        hooks: &HooksConfig,
        runner: Box<dyn ProcessRunner>,
    ) -> Self {
        let global = Hooks {
            pre_apply: hooks.pre_apply.clone(),
            post_apply: hooks.post_apply.clone(),
        };
        let timeout = Duration::from_secs(hooks.hook_timeout_s);
        Self::new(store_root, state_dir, settings, clock)
            .with_hooks(HookExec::new(global, timeout, runner))
    }

    /// Runs `hooks` around every apply and trial apply (R-DMN-4), besides the hooks of the
    /// profile applied. An engine has no global hooks until this is called; outside the
    /// engine's tests, [`configured`](Self::configured) is the way to give it hooks.
    #[must_use]
    fn with_hooks(mut self, hooks: HookExec) -> Self {
        self.hooks = hooks;
        self
    }

    /// Where the record of an apply under way is kept.
    pub fn record_path(&self) -> &std::path::Path {
        self.journal.path()
    }

    /// When the running trial is reverted unless confirmed, or `None` when none runs.
    pub fn trial_deadline(&self) -> Option<Instant> {
        self.trial.deadline()
    }

    /// The fingerprint of the setup on screen; `None` if it cannot be told.
    pub fn setup_fingerprint(
        &self,
        backend: &dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Option<Fingerprint> {
        let outputs = backend.query().ok()?;
        self.fingerprint_of(&outputs, lid)
    }

    /// The fingerprint of the setup `outputs` show; `None` if it cannot be told.
    pub fn fingerprint_of(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
    ) -> Option<Fingerprint> {
        let (setup, _) = fingerprint(outputs, lid, self.settings.lid_aware).ok()?;
        Some(setup.fingerprint)
    }

    /// Whether applied layouts are saved as profiles (`auto_save`, R-PROF-7).
    pub fn auto_save(&self) -> bool {
        self.settings.auto_save
    }

    /// The profile that matches the setup on screen (R-WM-1); `None` when no profile does,
    /// and while a trial runs.
    pub fn active_profile(
        &self,
        backend: &dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<Option<ActiveProfile>, EngineError> {
        if self.trial.is_running() {
            return Ok(None);
        }
        let outputs = backend.query().map_err(EngineError::Query)?;
        let (setup, _) = fingerprint(&outputs, lid, self.settings.lid_aware)?;
        let listing = self.store.profiles().list().map_err(EngineError::Source)?;
        let profile = self
            .store
            .match_setup(
                listing.items.iter().map(|stored| &stored.value),
                &setup.fingerprint,
            )
            .profile;
        Ok(profile.map(|profile| ActiveProfile {
            name: profile.name.clone(),
            fingerprint: setup.fingerprint.clone(),
            setup: setup.setup.clone(),
            layout: profile.layout.clone(),
            chosen: self.store.choice(&setup.fingerprint),
            times_chosen: self.store.times_chosen(&setup.fingerprint),
            kept_at: self.store.kept_at(&setup.fingerprint),
            saved: listing
                .items
                .iter()
                .map(|stored| stored.value.name.clone())
                .collect(),
        }))
    }

    /// Applies the requested layout and saves it per R-PROF-7, running the hooks around
    /// it (R-DMN-4). Refused while a trial runs.
    pub fn apply(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
    ) -> Result<Applied, EngineError> {
        self.apply_gated(backend, request, || Some(()))
    }

    /// [`apply`](Self::apply) with a gate the apply must pass: `gate` is called after the
    /// `pre_apply` hooks and the checks, immediately before the layout is applied, and the
    /// value it returns is held until the layout is applied and saved, then dropped
    /// *before* the `post_apply` hooks run. If it returns `None` nothing is applied and
    /// the result is [`EngineError::NotStarted`].
    ///
    /// This is how the daemon keeps hooks, which may run for the whole of their timeout,
    /// away from the pause permit (R-DMN-5): `gate` takes the permit.
    pub fn apply_gated<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
        gate: impl FnOnce() -> Option<G>,
    ) -> Result<Applied, EngineError> {
        if self.trial.is_running() {
            return Err(EngineError::TrialInProgress);
        }
        let prepared = self.prepare_after_pre_hooks(backend, request)?;
        if let Some(error) = &prepared.unfit {
            return Err(EngineError::apply(error.clone()));
        }
        self.apply_through_gate(backend, request, &prepared, gate)
    }

    /// Applies the profile that matches the setup on screen, or, when none does, what
    /// [`Settings::on_unknown_setup`] says (a preset, R-DMN-2), as the daemon does by
    /// itself on start and on a setup change (R-DMN-1), without saving it. It applies
    /// nothing, and runs no hook, when no profile matches and no preset can be used, when the setup's fingerprint is one of
    /// `unchanged_from` (a layout change, not a setup change, or a setup to keep), when the
    /// layout to apply is already on screen (R-DMN-3), or when `held_back` says the daemon
    /// is paused ([`EngineError::NotStarted`], R-DMN-5). The `pre_apply` hooks may change
    /// the setup: if the fingerprint is not the same afterwards, nothing is applied either
    /// ([`Matched::SetupChanged`], [`Matched::SetupChangedBeforePreset`]). Otherwise it goes on as
    /// [`apply_gated`](Self::apply_gated) does: `gate`, taken right before the apply, is the
    /// real check, as a pause may come while the hooks run. On the setup `hooked` the
    /// `pre_apply` hooks do not run: they did, for an apply that is still to be tried again.
    ///
    /// The attempt carries the setup it looked at, whatever the result, once it got that
    /// far: a caller that compares setups needs it after a failure too. After
    /// [`Matched::SetupChanged`] that is the setup before the hooks: the change is the
    /// caller's to see, so it looks again.
    pub fn apply_matching_gated<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        unchanged_from: &[Fingerprint],
        hooked: Option<&Fingerprint>,
        held_back: impl Fn() -> bool,
        gate: impl FnOnce() -> Option<G>,
    ) -> MatchAttempt {
        let which = Try::First {
            unchanged_from,
            hooked,
        };
        self.try_matching(backend, lid, which, held_back, gate)
    }

    /// Tries once more what [`apply_matching_gated`](Self::apply_matching_gated) failed at on
    /// `setup` with a [retryable](ApplyError::is_retryable) error. To the user it is still
    /// that apply, so its `pre_apply` hooks do not run again; the `post_apply` hooks run when
    /// it works. The profile is read anew. On another setup nothing is applied
    /// ([`Matched::SetupChanged`], [`Matched::SetupChangedBeforePreset`]).
    pub fn retry_matching_gated<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        setup: &Fingerprint,
        held_back: impl Fn() -> bool,
        gate: impl FnOnce() -> Option<G>,
    ) -> MatchAttempt {
        self.try_matching(backend, lid, Try::Again(setup), held_back, gate)
    }

    fn try_matching<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        which: Try<'_>,
        held_back: impl Fn() -> bool,
        gate: impl FnOnce() -> Option<G>,
    ) -> MatchAttempt {
        let mut attempt = MatchAttempt {
            setup: None,
            unavailable: None,
            started: false,
            result: Ok(Matched::SameSetup),
        };
        attempt.result = self.match_and_apply(backend, lid, which, held_back, gate, &mut attempt);
        attempt
    }

    fn match_and_apply<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        which: Try<'_>,
        held_back: impl Fn() -> bool,
        gate: impl FnOnce() -> Option<G>,
        attempt: &mut MatchAttempt,
    ) -> Result<Matched, EngineError> {
        if self.trial.is_running() {
            return Err(EngineError::TrialInProgress);
        }
        let mut outputs = backend.query().map_err(EngineError::Query)?;
        let (setup, _) = fingerprint(&outputs, lid, self.settings.lid_aware)?;
        let fingerprint = setup.fingerprint.clone();
        let mut connectors: Vec<ConnectorName> = outputs
            .iter()
            .filter(|output| output.connection == Connection::Connected)
            .map(|output| output.connector.clone())
            .collect();
        connectors.sort();
        let listing = self.store.profiles().list();
        let profile = listing.as_ref().ok().and_then(|listing| {
            let found = self
                .store
                .match_setup(listing.items.iter().map(|s| &s.value), &fingerprint);
            let name = found.profile.map(|profile| profile.name.clone());
            self.report_fallback(&fingerprint, found.fallback, name.as_deref());
            name
        });
        attempt.setup = Some(SeenSetup {
            fingerprint: fingerprint.clone(),
            connectors,
            profile: profile.clone(),
        });
        if matches!(which, Try::First { unchanged_from, .. } if unchanged_from.contains(&fingerprint))
        {
            return Ok(Matched::SameSetup);
        }
        let listing = listing.map_err(EngineError::Source)?;
        let unreadable: Vec<String> = listing.problems.into_iter().map(|(name, _)| name).collect();
        let mut wanted = match profile {
            Some(profile) => Wanted::Profile(profile),
            None => match self.unknown_setup() {
                Ok(preset) => Wanted::Preset(preset),
                Err(fallback) => {
                    return Ok(Matched::Unknown {
                        unreadable,
                        fallback,
                    });
                }
            },
        };
        let hooks_due = match which {
            Try::First { hooked, .. } => hooked != Some(&fingerprint),
            Try::Again(setup) if *setup == fingerprint => false,
            Try::Again(_) => {
                return Ok(match wanted {
                    Wanted::Profile(profile) => Matched::SetupChanged { profile },
                    Wanted::Preset(preset) => Matched::SetupChangedBeforePreset { preset },
                });
            }
        };
        // Twice at most: a profile that asks for a mode its monitor does not offer gives
        // way to what an unknown setup gets (SPEC §7 case 5).
        loop {
            let mut request = match self.request_for(&wanted, &outputs, lid)? {
                Ok(request) => request,
                Err(unknown) => return Ok(unknown),
            };
            let mut prepared = self.prepare_for(&outputs, &request)?;
            let shown = recovery::shows(&outputs, &prepared.target);
            let run_hooks = hooks_due
                && attempt.unavailable.is_none()
                && self
                    .hooks
                    .has_any(HookEvent::PreApply, prepared.profile_hooks.as_ref());
            // A `pre_apply` hook may add the mode the panel is missing, so its preferred
            // mode on screen is not the answer before the hooks have run.
            let await_hooks = run_hooks && !prepared.panel_modes.is_empty() && !held_back();
            if shown && !await_hooks {
                return Ok(match wanted {
                    Wanted::Profile(profile) => Matched::AlreadyShown { profile },
                    Wanted::Preset(preset) => Matched::PresetShown { preset },
                });
            }
            if held_back() {
                return Err(EngineError::NotStarted);
            }
            let mut now_offered = outputs.clone();
            // Once a look: the preset that stands in for a profile runs none again.
            if run_hooks {
                self.run_hooks(HookEvent::PreApply, &prepared);
                now_offered = backend.query().map_err(EngineError::Query)?;
                let (now, _) = self::fingerprint(&now_offered, lid, self.settings.lid_aware)?;
                if now.fingerprint != fingerprint {
                    return Ok(match wanted {
                        Wanted::Profile(profile) => Matched::SetupChanged { profile },
                        Wanted::Preset(preset) => Matched::SetupChangedBeforePreset { preset },
                    });
                }
                // The hooks may have changed what the monitors offer, or the profile
                // files: a preset is checked and made anew.
                request = match self.request_for(&wanted, &now_offered, lid)? {
                    Ok(request) => request,
                    Err(unknown) => return Ok(unknown),
                };
                prepared = self.prepare_for(&now_offered, &request)?;
                // Still the preferred mode, and it is on screen (R-DMN-3).
                if await_hooks
                    && !prepared.panel_modes.is_empty()
                    && recovery::shows(&now_offered, &prepared.target)
                    && let Wanted::Profile(profile) = &wanted
                {
                    return Ok(Matched::AlreadyShown {
                        profile: profile.clone(),
                    });
                }
            }
            // Checked after the hooks, which may add the mode.
            if let Wanted::Profile(_) = wanted
                && let Some(error) = prepared
                    .unfit
                    .clone()
                    .or_else(|| unavailable_mode(&now_offered, &prepared.target))
            {
                attempt.unavailable = Some(EngineError::apply(error));
                match self.unknown_setup() {
                    Ok(preset) => {
                        wanted = Wanted::Preset(preset);
                        outputs = now_offered;
                        continue;
                    }
                    Err(fallback) => {
                        return Ok(Matched::Unknown {
                            unreadable,
                            fallback,
                        });
                    }
                }
            }
            let mut started = false;
            let gate = || {
                let held = gate();
                started = held.is_some();
                held
            };
            let applied = self.apply_through_gate(backend, &request, &prepared, gate);
            attempt.started = started;
            return Ok(Matched::Applied {
                profile: match wanted {
                    Wanted::Profile(profile) => Some(profile),
                    Wanted::Preset(_) => None,
                },
                applied: applied?,
            });
        }
    }

    /// What a setup without a usable profile gets (R-DMN-2): a preset, or why nothing.
    fn unknown_setup(&self) -> Result<Preset, NoLayout> {
        match self.settings.on_unknown_setup {
            OnUnknownSetup::Preset(preset) => Ok(preset),
            OnUnknownSetup::Nothing => Err(NoLayout::Nothing),
            OnUnknownSetup::Chooser => Err(NoLayout::NoChooser),
        }
    }

    /// Logs that the user's choice for the setup could not be followed, once for each
    /// setup and reason in a row.
    fn report_fallback(
        &mut self,
        fingerprint: &Fingerprint,
        fallback: Option<Fallback>,
        using: Option<&str>,
    ) {
        let found = fallback.map(|fallback| (fingerprint.clone(), fallback));
        if found == self.reported {
            return;
        }
        if let Some((_, fallback)) = &found {
            tracing::warn!(using, "{fallback}");
        }
        self.reported = found;
    }

    /// The name of the profile of the setup with `fingerprint`, as a look would find it now.
    pub fn profile_for(&self, fingerprint: &Fingerprint) -> Option<String> {
        let listing = self.store.profiles().list().ok()?;
        self.store
            .match_setup(listing.items.iter().map(|s| &s.value), fingerprint)
            .profile
            .map(|profile| profile.name.clone())
    }

    /// Writes down that the user's choice for the setup is the profile `name` (R-PROF-9).
    fn remember(&self, fingerprint: &Fingerprint, name: &str) -> Option<RecordProblem> {
        self.store
            .choose(fingerprint, name)
            .err()
            .map(|error| RecordProblem::NotRemembered(error.to_string()))
    }

    /// The apply of what is `wanted` for `outputs`, never saved. `Err` in the `Ok` is the
    /// answer when there is nothing to apply: the preset is refused for these monitors, or
    /// a profile file cannot be read.
    fn request_for(
        &self,
        wanted: &Wanted,
        outputs: &[Output],
        lid: Option<LidReading>,
    ) -> Result<Result<ApplyRequest, Matched>, EngineError> {
        let source = match wanted {
            Wanted::Profile(name) => LayoutSource::Profile(name.clone()),
            Wanted::Preset(preset) => {
                let listing = self.store.profiles().list().map_err(EngineError::Source)?;
                if !listing.problems.is_empty() {
                    return Ok(Err(Matched::Unknown {
                        unreadable: listing.problems.into_iter().map(|(name, _)| name).collect(),
                        fallback: NoLayout::UnreadableProfiles,
                    }));
                }
                let (setup, _) = fingerprint(outputs, lid, self.settings.lid_aware)?;
                // In the order `crabrandr preset` uses: by connector.
                let mut connected: Vec<&Output> = outputs
                    .iter()
                    .filter(|output| output.connection == Connection::Connected)
                    .collect();
                connected.sort_by(|a, b| a.connector.cmp(&b.connector));
                let monitors: Vec<PresetMonitor> = connected
                    .into_iter()
                    .map(|output| PresetMonitor {
                        monitor: setup
                            .setup
                            .monitor_of(&output.connector)
                            .expect("every connected output is in the setup")
                            .clone(),
                        internal: output.connector.is_internal(),
                        modes: output.modes.clone(),
                        preferred_mode: output.preferred_mode,
                    })
                    .collect();
                match preset::generate(*preset, &monitors, lid) {
                    Ok(layout) => LayoutSource::Layout(layout),
                    Err(error) => {
                        return Ok(Err(Matched::Unknown {
                            unreadable: Vec::new(),
                            fallback: NoLayout::PresetRefused {
                                preset: *preset,
                                error,
                            },
                        }));
                    }
                }
            }
        };
        Ok(Ok(ApplyRequest {
            source,
            save: false,
            lid,
            expect: None,
        }))
    }

    /// The end of every gated apply: `gate`, the apply, the `post_apply` hooks.
    fn apply_through_gate<G>(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
        prepared: &Prepared,
        gate: impl FnOnce() -> Option<G>,
    ) -> Result<Applied, EngineError> {
        let Some(held) = gate() else {
            return Err(EngineError::NotStarted);
        };
        let outcome = self.apply_prepared(backend, request, prepared);
        drop(held);
        let applied = match outcome {
            Err(error @ EngineError::Save(_)) => {
                // The layout is on screen, so the hooks that follow an apply run.
                self.run_hooks(HookEvent::PostApply, prepared);
                return Err(error);
            }
            other => other?,
        };
        self.run_hooks(HookEvent::PostApply, prepared);
        Ok(applied)
    }

    fn apply_prepared(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
        prepared: &Prepared,
    ) -> Result<Applied, EngineError> {
        self.execute(backend, RecordKind::Apply, prepared, request.lid)?;
        let record_problem = self.try_forget();
        log_panel_modes(&prepared.panel_modes);
        let (saved, not_saved) = self.save(&prepared.save).map_err(EngineError::Save)?;
        Ok(Applied {
            fingerprint: prepared.save.fingerprint.clone(),
            layout: prepared.target.clone(),
            saved,
            problems: record_problem
                .into_iter()
                .chain(not_saved)
                .chain(prepared.panel_modes.iter().map(RecordProblem::from))
                .collect(),
        })
    }

    /// Checks the request, runs the `pre_apply` hooks, and, if any ran, checks again: a
    /// hook may have changed the screen, and the layout before the apply (what a rollback
    /// returns to) must be the one that is there when the apply starts.
    fn prepare_after_pre_hooks(
        &self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
    ) -> Result<Prepared, EngineError> {
        let prepared = self.prepare(&*backend, request)?;
        if !self
            .hooks
            .has_any(HookEvent::PreApply, prepared.profile_hooks.as_ref())
        {
            return Ok(prepared);
        }
        self.run_hooks(HookEvent::PreApply, &prepared);
        self.prepare(&*backend, request)
    }

    fn run_hooks(&self, event: HookEvent, prepared: &Prepared) {
        let context = HookContext {
            profile: prepared
                .save
                .source_profile
                .as_ref()
                .map(|(name, _)| name.as_str()),
            fingerprint: &prepared.save.fingerprint,
        };
        // Outcomes are logged by the runner; a hook never changes what the apply does.
        let _ = self
            .hooks
            .run(event, prepared.profile_hooks.as_ref(), context);
    }

    /// Applies the requested layout as a trial: nothing is saved until [`confirm`]; it is
    /// taken back by [`revert`] or, once the deadline passed, by [`poll`]. Only one trial
    /// runs at a time. The confirmation timeout is [`Settings::confirm_timeout`].
    ///
    /// [`confirm`]: Self::confirm
    /// [`revert`]: Self::revert
    /// [`poll`]: Self::poll
    pub fn trial_apply(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
    ) -> Result<TrialStarted, EngineError> {
        let timeout = self.settings.confirm_timeout;
        self.trial_apply_for(backend, request, timeout)
    }

    /// [`trial_apply`](Self::trial_apply) with the confirmation timeout given, such as by a
    /// client of the daemon. Shorter values count as [`MIN_CONFIRM_TIMEOUT`].
    pub fn trial_apply_for(
        &mut self,
        backend: &mut dyn DisplayBackend,
        request: &ApplyRequest,
        timeout: Duration,
    ) -> Result<TrialStarted, EngineError> {
        if self.trial.is_running() {
            return Err(EngineError::TrialInProgress);
        }
        let prepared = self.prepare_after_pre_hooks(backend, request)?;
        if let Some(error) = &prepared.unfit {
            return Err(EngineError::apply(error.clone()));
        }
        self.execute(backend, RecordKind::Trial, &prepared, request.lid)?;
        log_panel_modes(&prepared.panel_modes);
        self.run_hooks(HookEvent::PostApply, &prepared);
        let timeout = timeout.max(MIN_CONFIRM_TIMEOUT);
        let previous = prepared.previous.clone();
        let panel_modes = prepared.panel_modes.clone();
        let pending = PendingTrial {
            previous: prepared.previous,
            save: prepared.save,
            panel_modes: prepared.panel_modes,
        };
        let fingerprint = pending.save.fingerprint.clone();
        let deadline = self
            .trial
            .start(self.clock.now(), timeout, pending)
            .map_err(|_: TrialError| EngineError::TrialInProgress)?;
        Ok(TrialStarted {
            fingerprint,
            layout: prepared.target,
            previous,
            panel_modes,
            deadline,
        })
    }

    /// Keeps the running trial's layout and saves it as an apply would. A confirmation at
    /// or after the deadline is too late: the trial is reverted instead.
    ///
    /// If the record of the trial cannot be removed, the trial keeps running, so a crash
    /// cannot take back a layout reported as confirmed.
    ///
    /// `lid` is what the lid source reports now, for the check for a dark screen after a
    /// failed revert ([`revert`](Self::revert)).
    pub fn confirm(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<TrialEnd, EngineError> {
        let now = self.clock.now();
        let Some(deadline) = self.trial.deadline() else {
            return Err(EngineError::NoTrial);
        };
        if now < deadline {
            self.forget()?;
        }
        match self.trial.confirm(now) {
            Ok(pending) => {
                let (saved, not_saved) = self.save(&pending.save).map_err(EngineError::Save)?;
                let problems = not_saved
                    .into_iter()
                    .chain(pending.panel_modes.iter().map(RecordProblem::from))
                    .collect();
                Ok(TrialEnd::Confirmed(saved, problems))
            }
            Err(TrialError::Expired) => {
                let pending = self.trial.poll(now).expect("an expired trial is due");
                self.take_back(backend, pending, RevertReason::Expired, lid)
            }
            Err(TrialError::NoTrial | TrialError::InProgress) => Err(EngineError::NoTrial),
        }
    }

    /// Takes the running trial back: applies the layout from before it again.
    ///
    /// The trial ends whatever happens. If the layout before cannot be applied (say its
    /// monitor was unplugged during the trial), the error says so and the trial layout is
    /// left unsaved; if that leaves no connected output lit, one is switched on as
    /// [`recover`](Self::recover) does, given `lid`, what the lid source reports now. A
    /// revert that succeeded but whose record could not be removed is still
    /// [`TrialEnd::Reverted`], with the [`RecordProblem`] in it.
    pub fn revert(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<TrialEnd, EngineError> {
        let pending = self.trial.revert().map_err(|_| EngineError::NoTrial)?;
        self.take_back(backend, pending, RevertReason::Requested, lid)
    }

    /// Reverts the running trial if its deadline has passed. `Ok(None)` while it has time
    /// left or when none runs. The caller calls this when the timer it armed from
    /// [`trial_deadline`](Self::trial_deadline) fires. A failed revert is handled as in
    /// [`revert`](Self::revert).
    pub fn poll(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<Option<TrialEnd>, EngineError> {
        match self.trial.poll(self.clock.now()) {
            None => Ok(None),
            Some(pending) => self
                .take_back(backend, pending, RevertReason::Expired, lid)
                .map(Some),
        }
    }

    /// Brings the screen into a known, lit state; to be called at start, and with a new
    /// backend after a lost connection during an apply.
    ///
    /// 1. A record of an apply under way is settled by [`recovery::decide`]: an apply whose
    ///    target is on screen counts as done, the layout before on screen as nothing to
    ///    do; otherwise the layout before is applied again. A trial is always taken back.
    ///    An unreadable record is removed. If applying the layout before fails, the record
    ///    stays only when [`recovery::keeps_record`] says the screen is now unknown.
    /// 2. Whatever the record said or the re-apply did, if no connected output is
    ///    enabled, one is switched on ([`recovery::rescue_layout`]): the internal panel at
    ///    its preferred mode unless `lid` says it is closed, else the first connected
    ///    external output. `lid` is what the lid source reports now; `None` (unknown)
    ///    counts as open.
    ///
    /// A running trial ends: its record is taken back with the rest. Nothing is saved.
    pub fn recover(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<RecoveryReport, EngineError> {
        self.recover_with(backend, lid, None)
    }

    /// [`recover`](Self::recover) to take back a trial whose record the caller has a copy
    /// of (`kept`). The record on disk is what counts; `kept` stands in only when that is
    /// lost: gone, not a record this program can use, not a file, or behind a path that
    /// cannot hold one. It is then written back, if it can be, before anything is applied.
    /// A record that cannot be read for another reason may say something newer and may be
    /// read later, so it is not replaced.
    pub fn recover_trial(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        kept: &ApplyRecord,
    ) -> Result<RecoveryReport, EngineError> {
        self.recover_with(backend, lid, Some(kept))
    }

    fn recover_with(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        kept: Option<&ApplyRecord>,
    ) -> Result<RecoveryReport, EngineError> {
        self.trial = Trial::new();
        let outputs = backend.query().map_err(EngineError::Query)?;
        // Problems with the record never stop the rescue below: they are reported with it.
        let mut record_problem = None;
        let mut read = self.journal.read();
        if let Some(kept) = kept
            && self.record_lost(&read)
        {
            tracing::warn!(
                ?read,
                "the trial's record is lost; using the copy kept in memory"
            );
            if let Err(error) = self.journal.write(kept) {
                tracing::warn!(%error, "cannot write the trial's record again");
            }
            read = Ok(Some(kept.clone()));
        }
        let record = match read {
            Ok(None) => None,
            Err(JournalError::Invalid(message)) => {
                record_problem = self.try_forget();
                Some(RecordOutcome::Unreadable(message))
            }
            Err(error) => {
                record_problem = Some(RecordProblem::NotRead(error.to_string()));
                None
            }
            Ok(Some(record)) => Some(match recovery::decide(&record, &outputs) {
                Decision::TargetShown => {
                    record_problem = self.try_forget();
                    RecordOutcome::TargetShown
                }
                Decision::PreviousShown => {
                    record_problem = self.try_forget();
                    RecordOutcome::PreviousShown
                }
                Decision::ReapplyPrevious => {
                    let result = backend.apply(&record.previous);
                    if let Err(error @ ApplyError::Backend(BackendError::ConnectionLost(_))) =
                        &result
                    {
                        // The backend is finished: the record waits for a new one.
                        return Err(EngineError::apply(error.clone()));
                    }
                    if !result.as_ref().is_err_and(recovery::keeps_record) {
                        record_problem = self.try_forget();
                    }
                    RecordOutcome::Reapplied(result)
                }
            }),
        };
        let rescue = match self.rescue(backend, lid) {
            Ok(rescue) => rescue,
            Err(EngineError::Query(error)) => {
                // What was done with the record is not lost with the rescue.
                return Err(EngineError::RescueQuery {
                    error,
                    settled: Box::new(RecoveryReport {
                        record,
                        rescue: None,
                        record_problem,
                    }),
                });
            }
            Err(error) => return Err(error),
        };
        Ok(RecoveryReport {
            record,
            rescue,
            record_problem,
        })
    }

    /// Whether what reading the record gave says it can never tell the layout before.
    fn record_lost(&self, read: &Result<Option<ApplyRecord>, JournalError>) -> bool {
        match read {
            Ok(None) | Err(JournalError::Invalid(_)) => true,
            Ok(Some(_)) => false,
            Err(JournalError::Io { .. }) => match std::fs::metadata(self.journal.path()) {
                Ok(metadata) => !metadata.is_file(),
                Err(error) => error.kind() == std::io::ErrorKind::NotADirectory,
            },
        }
    }

    /// The check for a dark screen (SPEC §7 case 7) as the daemon makes it after a look.
    /// It takes no leave from anyone: it runs while the daemon is paused too (R-DMN-5).
    ///
    /// With `setup_unchanged`, the look saw the setup it had seen before, so whatever is
    /// on screen was put there on that setup, by the user for all the daemon knows: an
    /// output is switched on only if none is enabled at all, a panel behind a closed lid
    /// included.
    pub fn rescue_after_look(
        &mut self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
        setup_unchanged: bool,
    ) -> Result<Option<Rescue>, EngineError> {
        if setup_unchanged {
            let outputs = backend.query().map_err(EngineError::Query)?;
            if any_enabled(&outputs) {
                return Ok(None);
            }
        }
        self.rescue(backend, lid)
    }

    /// Switches off the outputs that are still enabled though disconnected (SPEC §7 case
    /// 12), as the daemon does after a look at a setup that changed and did not get its
    /// layout. It takes no leave from the pause: the daemon holds it back while paused and
    /// makes it on `resume`. Nothing when there is no such output, or when no other output
    /// is lit (the check for a dark screen does it then).
    ///
    /// The answer names the outputs switched off.
    pub fn gone_outputs_off(
        &mut self,
        backend: &mut dyn DisplayBackend,
    ) -> Result<Option<Vec<ConnectorName>>, EngineError> {
        let outputs = backend.query().map_err(EngineError::Query)?;
        let Some((gone, layout)) = recovery::gone_outputs_off(&outputs) else {
            return Ok(None);
        };
        backend.apply(&layout).map_err(EngineError::apply)?;
        Ok(Some(gone))
    }

    /// Queries, and switches one output on if no connected output is (SPEC §7 case 7).
    fn rescue(
        &self,
        backend: &mut dyn DisplayBackend,
        lid: Option<LidReading>,
    ) -> Result<Option<Rescue>, EngineError> {
        let outputs = backend.query().map_err(EngineError::Query)?;
        Ok(recovery::rescue_layout(&outputs, lid).map(|layout| {
            let output = layout
                .outputs
                .keys()
                .next()
                .expect("a rescue layout enables one output")
                .clone();
            Rescue {
                output,
                result: backend.apply(&layout),
            }
        }))
    }

    /// Reads the layout, queries the outputs and checks the layout against them.
    fn prepare(
        &self,
        backend: &dyn DisplayBackend,
        request: &ApplyRequest,
    ) -> Result<Prepared, EngineError> {
        let outputs = backend.query().map_err(EngineError::Query)?;
        self.prepare_for(&outputs, request)
    }

    /// [`prepare`](Self::prepare) for `outputs` queried by the caller.
    fn prepare_for(
        &self,
        outputs: &[Output],
        request: &ApplyRequest,
    ) -> Result<Prepared, EngineError> {
        let (layout, source_profile, profile_hooks) = match &request.source {
            LayoutSource::Profile(name) => {
                let profile = self
                    .store
                    .profiles()
                    .load(name)
                    .map_err(EngineError::Source)?
                    .value;
                (
                    profile.layout,
                    Some((profile.name, profile.fingerprint)),
                    Some(profile.hooks),
                )
            }
            LayoutSource::Unbound(name) => {
                let unbound = self
                    .store
                    .layouts()
                    .load(name)
                    .map_err(EngineError::Source)?
                    .value;
                (unbound.layout, None, None)
            }
            LayoutSource::Layout(layout) => (layout.clone(), None, None),
        };
        let (setup, identities) = fingerprint(outputs, request.lid, self.settings.lid_aware)?;
        if let Some(expect) = &request.expect
            && !setup.setup.monitors().eq(expect.iter())
        {
            return Err(EngineError::SetupChanged);
        }
        let mut target = layout.resolve(&setup.setup).map_err(EngineError::Resolve)?;
        // Only a stored profile: any other layout was made for the monitors at hand.
        let mut panel_modes = Vec::new();
        let mut unfit = None;
        if source_profile.is_some() {
            match panel::use_preferred_modes(outputs, &mut target) {
                Ok(replaced) => panel_modes = replaced,
                Err(panel) => {
                    unfit = Some(ApplyError::Rejected {
                        output: Some(panel.output),
                        reason: format!(
                            "mode {} not offered, and the preferred mode {} does not fit the \
                             layout without changing how the outputs are arranged",
                            mode_text(&panel.stored),
                            mode_text(&panel.preferred),
                        ),
                    });
                }
            }
        }
        target.validate().map_err(EngineError::apply)?;
        if !target.outputs.values().any(OutputConfig::is_enabled) {
            return Err(EngineError::apply(ApplyError::NoEnabledOutput));
        }
        Ok(Prepared {
            previous: recovery::current_layout(outputs),
            target,
            save: PendingSave {
                wanted: request.save,
                source_profile,
                layout,
                fingerprint: setup.fingerprint,
                identities,
            },
            profile_hooks,
            panel_modes,
            unfit,
        })
    }

    /// Records the apply, then applies. On `Ok` the record stays for the caller to remove
    /// (an apply) or keep (a trial).
    fn execute(
        &mut self,
        backend: &mut dyn DisplayBackend,
        kind: RecordKind,
        prepared: &Prepared,
        lid: Option<LidReading>,
    ) -> Result<(), EngineError> {
        let record = ApplyRecord {
            kind,
            previous: prepared.previous.clone(),
            target: prepared.target.clone(),
        };
        self.journal.write(&record).map_err(EngineError::Journal)?;
        let result = backend.apply(&prepared.target);
        self.settle(backend, result, lid, AfterFailure::LeaveAsIs)
    }

    /// Applies the layout from before the trial again and removes the trial's record.
    fn take_back(
        &mut self,
        backend: &mut dyn DisplayBackend,
        pending: PendingTrial,
        reason: RevertReason,
        lid: Option<LidReading>,
    ) -> Result<TrialEnd, EngineError> {
        let result = backend.apply(&pending.previous);
        self.settle(backend, result, lid, AfterFailure::Rescue)?;
        // The layout before is back: a record that stays is a warning, not a failure.
        Ok(TrialEnd::Reverted {
            reason,
            record_problem: self.try_forget(),
        })
    }

    /// Handles a failed apply while its record is in place. When the screen is in a known
    /// state ([`recovery::keeps_record`] is false), with [`AfterFailure::Rescue`] a dark
    /// screen is lit first, then the record is removed; a removal that fails is reported
    /// with the apply error, never instead of it. Otherwise the record stays: after a
    /// failed rollback the engine recovers at once; after a lost connection the backend is
    /// finished and the record waits for [`Engine::recover`] with a new one.
    fn settle(
        &mut self,
        backend: &mut dyn DisplayBackend,
        result: Result<(), ApplyError>,
        lid: Option<LidReading>,
        after: AfterFailure,
    ) -> Result<(), EngineError> {
        let Err(error) = result else {
            return Ok(());
        };
        let (recovery, record_problem) = if !recovery::keeps_record(&error) {
            let recovery = match after {
                AfterFailure::LeaveAsIs => None,
                AfterFailure::Rescue => {
                    Some(self.rescue(backend, lid).map(|rescue| RecoveryReport {
                        record: None,
                        rescue,
                        record_problem: None,
                    }))
                }
            };
            (recovery, self.try_forget())
        } else if matches!(error, ApplyError::RollbackFailed { .. }) {
            (Some(self.recover(backend, lid)), None)
        } else {
            (None, None)
        };
        Err(EngineError::Apply {
            error,
            recovery: recovery.map(Box::new),
            record_problem,
        })
    }

    /// Removes the record of the apply under way.
    fn forget(&self) -> Result<(), EngineError> {
        self.journal.remove().map_err(EngineError::Journal)
    }

    /// Removes the record of the apply under way, giving back what went wrong instead of
    /// failing.
    fn try_forget(&self) -> Option<RecordProblem> {
        self.journal
            .remove()
            .err()
            .map(|error| RecordProblem::NotRemoved(error.to_string()))
    }

    /// Saves `pending.layout` as the profile for its fingerprint (R-PROF-7): into the
    /// profile [`ProfileStore::match_setup`] picks, or a new one named after the monitors
    /// (R-PROF-6). The profile the apply ends in is remembered as the user's choice
    /// (R-PROF-9); a saved profile of this setup applied by name is remembered even with
    /// `auto_save` off, as that writes no profile.
    ///
    /// Like [`Engine::save_current`] it saves nothing while a profile file cannot be read;
    /// that is no failure, so the second value says it, for the caller to report.
    fn save(
        &self,
        pending: &PendingSave,
    ) -> Result<(SaveResult, Option<RecordProblem>), StoreError> {
        if !pending.wanted {
            return Ok((SaveResult::Off, None));
        }
        if let Some((name, fingerprint)) = &pending.source_profile
            && *fingerprint == pending.fingerprint
        {
            let problem = self.remember(fingerprint, name);
            let saved = if self.settings.auto_save {
                SaveResult::Unchanged(name.clone())
            } else {
                SaveResult::Off
            };
            return Ok((saved, problem));
        }
        if !self.settings.auto_save {
            return Ok((SaveResult::Off, None));
        }
        let mut listing = self.store.profiles().list()?;
        if !listing.problems.is_empty() {
            let files: Vec<String> = listing
                .problems
                .iter()
                .map(|(name, _)| format!("{name}.toml"))
                .collect();
            return Ok((
                SaveResult::Off,
                Some(RecordProblem::NotSaved(files.join(", "))),
            ));
        }
        if let Some(fallback) = self.undecided(&listing, &pending.fingerprint) {
            return Ok((SaveResult::Off, Some(RecordProblem::Undecided(fallback))));
        }
        let (kind, name) = self.bind_layout(
            &mut listing,
            &pending.fingerprint,
            &pending.layout,
            &pending.identities,
            None,
            |profiles, stored| profiles.save(stored),
        )?;
        let problem = self.remember(&pending.fingerprint, &name);
        Ok((
            match kind {
                SaveKind::Created => SaveResult::Created(name),
                SaveKind::Replaced => SaveResult::Replaced(name),
                SaveKind::Unchanged => SaveResult::Unchanged(name),
            },
            problem,
        ))
    }

    /// Why no layout may be saved into a profile of the setup with `fingerprint`: the
    /// user's choice cannot be followed and `listing` holds several profiles it could have
    /// been, so the one [`ProfileStore::match_setup`] picks may not be the user's.
    fn undecided(&self, listing: &Listing<Profile>, fingerprint: &Fingerprint) -> Option<Fallback> {
        let several = listing
            .items
            .iter()
            .filter(|stored| stored.value.fingerprint == *fingerprint)
            .nth(1)
            .is_some();
        let found = self
            .store
            .match_setup(listing.items.iter().map(|s| &s.value), fingerprint);
        found.fallback.filter(|_| several)
    }

    /// The step `apply`'s save and [`Engine::save_current`] share: puts `layout` into the
    /// profile of `listing` that [`ProfileStore::match_setup`] picks for `fingerprint`, or, when there
    /// is none, into a new one called `new_name` or, without one, named after `identities`.
    /// `write` writes a replaced profile, so a test can make that fail.
    fn bind_layout(
        &self,
        listing: &mut Listing<Profile>,
        fingerprint: &Fingerprint,
        layout: &Layout,
        identities: &[MonitorIdentity],
        new_name: Option<&str>,
        write: impl FnOnce(&Collection<Profile>, &mut Stored<Profile>) -> Result<(), StoreError>,
    ) -> Result<(SaveKind, String), StoreError> {
        let profiles = self.store.profiles();
        let matched = self
            .store
            .match_setup(
                listing.items.iter().map(|stored| &stored.value),
                fingerprint,
            )
            .profile
            .map(|profile| profile.name.clone());
        let stored = matched.and_then(|name| {
            listing
                .items
                .iter_mut()
                .find(|stored| stored.value.name == name)
        });
        match stored {
            Some(stored) if stored.value.layout == *layout => {
                Ok((SaveKind::Unchanged, stored.value.name.clone()))
            }
            Some(stored) => {
                stored.value.layout = layout.clone();
                write(profiles, stored)?;
                Ok((SaveKind::Replaced, stored.value.name.clone()))
            }
            None => {
                let name = match new_name {
                    Some(name) => name.to_owned(),
                    None => profiles.unique_name(&generated_name(identities))?,
                };
                profiles.create(Profile {
                    name: name.clone(),
                    fingerprint: fingerprint.clone(),
                    layout: layout.clone(),
                    hooks: Hooks::default(),
                })?;
                Ok((SaveKind::Created, name))
            }
        }
    }

    /// Saves the layout the connected `outputs` show as the profile for their setup, as
    /// `crabrandr save` does (R-PROF-7), whatever [`Settings::auto_save`] says. The
    /// profile of the setup, if there is one, gets the layout; without one a new profile
    /// is made. `name` is the new profile's name, or, when the setup has a profile called
    /// otherwise, what it is renamed to; without it the profile keeps its name or gets one
    /// made from the monitors (R-PROF-6). The displays are not touched.
    ///
    /// All or nothing: everything that can be checked is checked first, the layout is
    /// written next and the rename comes last. When the rename fails after the layout was
    /// written, the old layout is written back; [`SaveCurrentError::RenameFailed`] says if
    /// that worked.
    ///
    /// Refused while a record of an apply is in place (an apply under way or cut short,
    /// or a trial): the screen may not be what the user chose. Refused too while a
    /// profile file cannot be read, as it might be the one for this setup.
    pub fn save_current(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        name: Option<&str>,
    ) -> Result<SavedCurrent, SaveCurrentError> {
        self.save_current_with(
            outputs,
            lid,
            name,
            |profiles, stored| profiles.save(stored),
            |profiles, from, to| profiles.rename(from, to),
        )
    }

    /// Saves the layout the connected `outputs` show as the new profile `name` for their
    /// setup, beside any it has already (R-PROF-9, R-GUI-8): no other profile is changed,
    /// and the new one is recorded as the setup's choice, counted once. A profile called
    /// `name` is refused with [`SaveCurrentError::NameTaken`], unless `replace` is set and
    /// it is a profile of this setup: then it alone gets the layout. The displays are not
    /// touched. Refused as [`save_current`](Self::save_current) is while a record of an
    /// apply is in place or a profile file cannot be read.
    pub fn save_current_as(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        name: &str,
        replace: bool,
    ) -> Result<SavedCurrent, SaveCurrentError> {
        match self.journal.path().try_exists() {
            Ok(false) => {}
            Ok(true) => return Err(SaveCurrentError::ApplyRecord),
            Err(error) => return Err(SaveCurrentError::RecordUnknown(error.to_string())),
        }
        let (setup, _) =
            fingerprint(outputs, lid, self.settings.lid_aware).map_err(SaveCurrentError::Setup)?;
        let layout = shown_layout(outputs, &setup.setup);
        if !layout.outputs.values().any(OutputConfig::is_enabled) {
            return Err(SaveCurrentError::NothingOn);
        }
        let profiles = self.store.profiles();
        let mut listing = profiles.list().map_err(SaveCurrentError::Store)?;
        if !listing.problems.is_empty() {
            return Err(SaveCurrentError::Unreadable(
                listing
                    .problems
                    .iter()
                    .map(|(name, _)| format!("{name}.toml"))
                    .collect(),
            ));
        }
        let existing = listing
            .items
            .iter_mut()
            .find(|stored| stored.value.name == name);
        let result = match existing {
            Some(stored) if replace && stored.value.fingerprint == setup.fingerprint => {
                if stored.value.layout == layout {
                    SaveKind::Unchanged
                } else {
                    stored.value.layout = layout;
                    profiles.save(stored).map_err(SaveCurrentError::Store)?;
                    SaveKind::Replaced
                }
            }
            Some(_) => return Err(SaveCurrentError::NameTaken(name.to_owned())),
            None => {
                if profiles.contains(name).map_err(SaveCurrentError::Store)? {
                    return Err(SaveCurrentError::NameTaken(name.to_owned()));
                }
                profiles
                    .create(Profile {
                        name: name.to_owned(),
                        fingerprint: setup.fingerprint.clone(),
                        layout,
                        hooks: Hooks::default(),
                    })
                    .map_err(SaveCurrentError::Store)?;
                SaveKind::Created
            }
        };
        self.remember_saved(&setup.fingerprint, name, Saver::User);
        Ok(SavedCurrent {
            fingerprint: setup.fingerprint,
            result,
            profile: name.to_owned(),
            renamed_from: None,
        })
    }

    /// [`save_current`](Self::save_current) of a layout made outside the daemon, which the
    /// daemon saves by itself (SPEC §7 case 10): the saved profile is recorded as the one
    /// in use for the setup, but as no choice of the user's, so nothing is counted in
    /// `times_chosen` (R-PROF-9). Never renames.
    pub fn save_current_automatically(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
    ) -> Result<SavedCurrent, SaveCurrentError> {
        self.save_layout(
            outputs,
            lid,
            None,
            Saver::Daemon,
            |profiles, stored| profiles.save(stored),
            |profiles, from, to| profiles.rename(from, to),
        )
    }

    /// [`remember`](Self::remember) after [`save_current`](Self::save_current), or, for
    /// the daemon's own save, a record that counts no choice: the profile is written
    /// either way, so a failure is only logged.
    fn remember_saved(&self, fingerprint: &Fingerprint, name: &str, by: Saver) {
        let problem = match by {
            Saver::User => self.remember(fingerprint, name),
            Saver::Daemon => self
                .store
                .keep_choice(fingerprint, name)
                .err()
                .map(|error| RecordProblem::NotRemembered(error.to_string())),
        };
        if let Some(problem) = problem {
            tracing::warn!("{problem}");
        }
    }

    /// [`Engine::save_current`] with the layout write and the rename given, so a test can
    /// make them fail.
    fn save_current_with(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        name: Option<&str>,
        write: impl FnOnce(&Collection<Profile>, &mut Stored<Profile>) -> Result<(), StoreError>,
        rename: impl FnOnce(&Collection<Profile>, &str, &str) -> Result<(), StoreError>,
    ) -> Result<SavedCurrent, SaveCurrentError> {
        self.save_layout(outputs, lid, name, Saver::User, write, rename)
    }

    /// [`Engine::save_current_with`] for the user's save or the daemon's own.
    fn save_layout(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        name: Option<&str>,
        by: Saver,
        write: impl FnOnce(&Collection<Profile>, &mut Stored<Profile>) -> Result<(), StoreError>,
        rename: impl FnOnce(&Collection<Profile>, &str, &str) -> Result<(), StoreError>,
    ) -> Result<SavedCurrent, SaveCurrentError> {
        match self.journal.path().try_exists() {
            Ok(false) => {}
            Ok(true) => return Err(SaveCurrentError::ApplyRecord),
            Err(error) => return Err(SaveCurrentError::RecordUnknown(error.to_string())),
        }
        let (setup, identities) =
            fingerprint(outputs, lid, self.settings.lid_aware).map_err(SaveCurrentError::Setup)?;
        let layout = shown_layout(outputs, &setup.setup);
        if !layout.outputs.values().any(OutputConfig::is_enabled) {
            return Err(SaveCurrentError::NothingOn);
        }
        let profiles = self.store.profiles();
        let mut listing = profiles.list().map_err(SaveCurrentError::Store)?;
        if !listing.problems.is_empty() {
            return Err(SaveCurrentError::Unreadable(
                listing
                    .problems
                    .iter()
                    .map(|(name, _)| format!("{name}.toml"))
                    .collect(),
            ));
        }
        if let Some(fallback) = self.undecided(&listing, &setup.fingerprint) {
            return Err(SaveCurrentError::Undecided(fallback));
        }
        let matched = self
            .store
            .match_setup(
                listing.items.iter().map(|stored| &stored.value),
                &setup.fingerprint,
            )
            .profile
            .map(|profile| (profile.name.clone(), profile.layout.clone()));
        let rename_to = match (&matched, name) {
            (Some((old, _)), Some(new)) if old != new => Some(new),
            _ => None,
        };
        if let Some(name) = name
            && (matched.is_none() || rename_to.is_some())
            && profiles.contains(name).map_err(SaveCurrentError::Store)?
        {
            return Err(SaveCurrentError::NameTaken(name.to_owned()));
        }
        let (kind, bound) = self
            .bind_layout(
                &mut listing,
                &setup.fingerprint,
                &layout,
                &identities,
                name,
                write,
            )
            .map_err(SaveCurrentError::Store)?;
        let (Some(to), Some((from, previous))) = (rename_to, matched) else {
            self.remember_saved(&setup.fingerprint, &bound, by);
            return Ok(SavedCurrent {
                fingerprint: setup.fingerprint,
                result: kind,
                profile: bound,
                renamed_from: None,
            });
        };
        if let Err(error) = rename(profiles, &from, to) {
            let restored = match kind {
                SaveKind::Replaced => profiles
                    .load(&from)
                    .and_then(|mut stored| {
                        stored.value.layout = previous;
                        profiles.save(&mut stored)
                    })
                    .map_err(Box::new)
                    .err(),
                _ => None,
            };
            return Err(SaveCurrentError::RenameFailed {
                from,
                to: to.to_owned(),
                error,
                restore_failed: restored,
            });
        }
        self.remember_saved(&setup.fingerprint, to, by);
        Ok(SavedCurrent {
            fingerprint: setup.fingerprint,
            result: kind,
            profile: to.to_owned(),
            renamed_from: Some(from),
        })
    }
}

/// The layout the connected `outputs` show, by the monitors of `setup`.
fn shown_layout(outputs: &[Output], setup: &Setup) -> Layout {
    Layout {
        outputs: outputs
            .iter()
            .filter(|output| output.connection == Connection::Connected)
            .map(|output| {
                let monitor = setup
                    .monitor_of(&output.connector)
                    .expect("every connected output is in the setup");
                (monitor.clone(), output.current)
            })
            .collect(),
    }
}

/// Who saves the layout on screen: the user (`crabrandr save`, the GUI), whose save is a
/// choice of the profile, or the daemon by itself.
#[derive(Debug, Clone, Copy)]
enum Saver {
    User,
    Daemon,
}

/// The identity of every connected output and the setup's fingerprint.
fn fingerprint(
    outputs: &[Output],
    lid: Option<LidReading>,
    lid_aware: bool,
) -> Result<(SetupFingerprint, Vec<MonitorIdentity>), EngineError> {
    let connected: Vec<&Output> = outputs
        .iter()
        .filter(|output| output.connection == Connection::Connected)
        .collect();
    let identities: Vec<MonitorIdentity> = connected
        .iter()
        .map(|output| {
            identify(
                &output.connector,
                output.edid.as_ref(),
                output.preferred_mode.as_ref(),
                output.connector.is_internal(),
            )
        })
        .collect();
    let setup = SetupFingerprint::compute(
        identities
            .iter()
            .zip(&connected)
            .map(|(identity, output)| (identity.id.clone(), output.connector.clone())),
        LidReading::or_unavailable(lid),
        lid_aware,
    )
    .map_err(EngineError::Setup)?;
    Ok((setup, identities))
}

#[cfg(test)]
mod tests;
