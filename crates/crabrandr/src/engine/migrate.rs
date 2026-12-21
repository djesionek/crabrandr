//! ARandR compatibility on the engine's side: what `import` and `export` decide (R-MIG-1 to
//! R-MIG-3). Nothing here touches the display; both only read the outputs the caller
//! queried and, for `import`, write the profile store. A script is parsed, never run.

use crabrandr_core::{
    arandr::{ImportWarning, emit_script, parse_script},
    identity::identify,
    lid::LidReading,
    model::{
        Connection, ConnectorName, Fingerprint, Layout, LayoutError, Output, OutputConfig,
        ResolveError, ResolvedLayout,
    },
    recovery::current_layout,
    store::{Fallback, StoreError, UnboundLayout},
};

use super::{Engine, EngineError, SaveKind, fingerprint};

/// Why one connector kept a script from matching the connected monitors (R-MIG-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmatchedReason {
    /// The script enables it, but nothing is connected to it.
    NotConnected,
    /// A monitor is connected to it, but the script does not mention it.
    NotInScript,
    /// A monitor is connected to it, but no monitor identity could be made for it.
    NoMonitor,
}

impl UnmatchedReason {
    pub fn text(self) -> &'static str {
        match self {
            Self::NotConnected => "enabled in the script but not connected",
            Self::NotInScript => "connected but not in the script",
            Self::NoMonitor => "connected but its monitor cannot be identified",
        }
    }
}

/// Where an imported script ended up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedAs {
    /// The script matches the connected outputs: the layout was saved as the profile for the
    /// current setup.
    Profile {
        fingerprint: Fingerprint,
        /// `Created`; `Replaced` when the setup had a profile whose layout it replaced, or
        /// `Unchanged` when that profile held this layout already.
        result: SaveKind,
        name: String,
    },
    /// The layout was stored unbound, by name: the script does not match the connected
    /// outputs (`unmatched` says which do not), or it does but the setup has the profile
    /// `existing_profile` already and `replace` was not asked for.
    Layout {
        name: String,
        unmatched: Vec<(ConnectorName, UnmatchedReason)>,
        existing_profile: Option<String>,
    },
}

/// What [`Engine::import_script`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    pub stored: ImportedAs,
    /// Lines of the script that were not understood (R-MIG-1). The rest was imported.
    pub warnings: Vec<ImportWarning>,
}

/// Why [`Engine::import_script`] imported nothing. Nothing changed.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("the script configures no enabled output{}", first_warning(.0))]
    NothingOn(Vec<ImportWarning>),
    #[error("the script cannot be applied: {0}")]
    Invalid(LayoutError),
    #[error(transparent)]
    Setup(EngineError),
    #[error("the script is stored as a layout, which needs a name: give one with --name")]
    NameRequired,
    /// Profile files that cannot be read; one might be the profile for this setup.
    #[error(
        "cannot tell which profile belongs to this setup: {} could not be read; fix or remove \
         {} first (see `crabrandr list`)",
        .0.join(", "),
        if .0.len() == 1 { "it" } else { "them" }
    )]
    Unreadable(Vec<String>),
    /// `--replace` with several profiles for the setup and no telling which one is
    /// preferred (R-PROF-9).
    #[error(
        "this setup has several profiles and {0}; choose one with `crabrandr apply <name>`, \
         then import again (a preferred.toml that cannot be read has to be fixed or removed \
         first)"
    )]
    Undecided(Fallback),
    #[error("--replace changes the profile of this setup and cannot be combined with --name")]
    ReplaceWithName,
    #[error("a {kind} called `{name}` exists already; choose another name")]
    NameTaken { kind: &'static str, name: String },
    #[error(transparent)]
    Store(StoreError),
}

fn first_warning(warnings: &[ImportWarning]) -> String {
    match warnings.first() {
        Some(w) => format!(" (line {}: {})", w.line, w.message),
        None => String::new(),
    }
}

fn resolve_message(error: &ResolveError) -> String {
    let ResolveError::MonitorNotConnected(monitor) = error;
    if monitor.is_low_confidence() {
        // An imported script has no EDID: the monitor is known by its connector name alone,
        // which the layout does not keep in a readable form. The full 64-digit id says
        // nothing to the user, so only its start is shown.
        let id = monitor.to_string();
        let short: String = id.chars().take("fallback:".len() + 8).collect();
        format!(
            "the layout is for a monitor known only by its fallback identity ({short}...), \
             and no connected monitor has it; the layout has to be imported again on the \
             machine it is exported on"
        )
    } else {
        format!("the layout is for the monitor {monitor}, which is not connected")
    }
}

/// Why [`Engine::export_script`] wrote nothing.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("no profile or layout named `{0}`; see `crabrandr list`")]
    NotFound(String),
    #[error(transparent)]
    Store(StoreError),
    #[error(transparent)]
    Setup(EngineError),
    /// The layout names a monitor that is not connected, so connectors cannot be named.
    #[error("{}", resolve_message(.0))]
    Resolve(ResolveError),
    /// More than one primary output: a script cannot say that.
    #[error("the layout cannot be written as a script: {0}")]
    Invalid(LayoutError),
}

impl Engine {
    /// Imports the text of an ARandR script (R-MIG-1, R-MIG-3).
    ///
    /// The script matches the connected outputs if every output it enables is connected and
    /// every connected output appears in it, on or off; entries that are off and not
    /// connected are left out. A connected output that has no monitor identity counts as not
    /// matching. A match is bound to the connected monitors and saved as the profile for the
    /// current setup: a new profile (called `name`, or named after the monitors, R-PROF-6).
    /// If the setup has one already, it is left alone and the layout is stored unbound
    /// (`existing_profile` is set), unless `replace` is set: then that profile's layout is
    /// replaced. `replace` with a `name` is refused, as a profile is not renamed here.
    ///
    /// Otherwise the layout is stored unbound under `name`, or `fallback_name` (the
    /// script's file name) without one; connected outputs keep their monitor identity, the
    /// others get the identity of their connector alone, so applying it fails until the
    /// layout is assigned to monitors. A layout or profile of that name is never
    /// overwritten.
    ///
    /// A script that enables no output, or cannot be applied (negative position), is
    /// refused.
    pub fn import_script(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        text: &str,
        name: Option<&str>,
        fallback_name: Option<&str>,
        replace: bool,
    ) -> Result<Imported, ImportError> {
        if replace && name.is_some() {
            return Err(ImportError::ReplaceWithName);
        }
        let parsed = parse_script(text);
        let script = parsed.layout;
        if !script.outputs.values().any(OutputConfig::is_enabled) {
            return Err(ImportError::NothingOn(parsed.warnings));
        }
        script.validate().map_err(ImportError::Invalid)?;
        let (setup, identities) =
            fingerprint(outputs, lid, self.settings.lid_aware).map_err(ImportError::Setup)?;
        let is_connected = |output: &&Output| output.connection == Connection::Connected;
        let mut unmatched = Vec::new();
        for (connector, config) in &script.outputs {
            if config.is_enabled()
                && !outputs
                    .iter()
                    .filter(is_connected)
                    .any(|o| &o.connector == connector)
            {
                unmatched.push((connector.clone(), UnmatchedReason::NotConnected));
            }
        }
        for output in outputs.iter().filter(is_connected) {
            if !script.outputs.contains_key(&output.connector) {
                unmatched.push((output.connector.clone(), UnmatchedReason::NotInScript));
            } else if setup.setup.monitor_of(&output.connector).is_none() {
                unmatched.push((output.connector.clone(), UnmatchedReason::NoMonitor));
            }
        }
        let warnings = parsed.warnings;
        // Connected outputs keep their monitor, the others are known by connector alone.
        let layout = Layout {
            outputs: script
                .outputs
                .iter()
                .filter_map(|(connector, config)| {
                    let id = match setup.setup.monitor_of(connector) {
                        Some(id) => id.clone(),
                        None if !unmatched.is_empty() => {
                            identify(connector, None, None, connector.is_internal()).id
                        }
                        // Off and not connected: no monitor to bind it to.
                        None => return None,
                    };
                    Some((id, *config))
                })
                .collect(),
        };
        let mut existing_profile = None;
        let mut listing = None;
        if unmatched.is_empty() {
            let profiles = self.store.profiles();
            let found = profiles.list().map_err(ImportError::Store)?;
            if !found.problems.is_empty() {
                return Err(ImportError::Unreadable(
                    found
                        .problems
                        .iter()
                        .map(|(name, _)| format!("{name}.toml"))
                        .collect(),
                ));
            }
            let matched = self
                .store
                .match_setup(
                    found.items.iter().map(|stored| &stored.value),
                    &setup.fingerprint,
                )
                .profile;
            let same_layout = matched.is_some_and(|profile| profile.layout == layout);
            if replace
                && !same_layout
                && let Some(fallback) = self.undecided(&found, &setup.fingerprint)
            {
                return Err(ImportError::Undecided(fallback));
            }
            if let (Some(profile), false, false) = (matched, replace, same_layout) {
                existing_profile = Some(profile.name.clone());
            } else {
                listing = Some(found);
            }
        }
        let Some(mut listing) = listing else {
            let name = name
                .or(fallback_name)
                .ok_or(ImportError::NameRequired)?
                .to_owned();
            let layouts = self.store.layouts();
            if layouts.contains(&name).map_err(ImportError::Store)? {
                return Err(ImportError::NameTaken {
                    kind: "layout",
                    name,
                });
            }
            layouts
                .create(UnboundLayout {
                    name: name.clone(),
                    layout,
                })
                .map_err(ImportError::Store)?;
            return Ok(Imported {
                stored: ImportedAs::Layout {
                    name,
                    unmatched,
                    existing_profile,
                },
                warnings,
            });
        };
        let profiles = self.store.profiles();
        if let Some(name) = name
            && self
                .store
                .match_setup(
                    listing.items.iter().map(|stored| &stored.value),
                    &setup.fingerprint,
                )
                .profile
                .is_none()
            && profiles.contains(name).map_err(ImportError::Store)?
        {
            return Err(ImportError::NameTaken {
                kind: "profile",
                name: name.to_owned(),
            });
        }
        let (result, profile) = self
            .bind_layout(
                &mut listing,
                &setup.fingerprint,
                &layout,
                &identities,
                name,
                |profiles, stored| profiles.save(stored),
            )
            .map_err(ImportError::Store)?;
        Ok(Imported {
            stored: ImportedAs::Profile {
                fingerprint: setup.fingerprint,
                result,
                name: profile,
            },
            warnings,
        })
    }

    /// The text of an ARandR script for the layout on screen (`name` is `None`) or for the
    /// profile called `name`, or, when there is none, the unbound layout of that name
    /// (R-MIG-2). A saved layout is written for the connectors its monitors are on now.
    /// Reads only; the displays and the store are not changed.
    pub fn export_script(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        name: Option<&str>,
    ) -> Result<String, ExportError> {
        let layout: ResolvedLayout = match name {
            None => current_layout(outputs),
            Some(name) => {
                let layout = if self
                    .store
                    .profiles()
                    .contains(name)
                    .map_err(ExportError::Store)?
                {
                    self.store
                        .profiles()
                        .load(name)
                        .map_err(ExportError::Store)?
                        .value
                        .layout
                } else if self
                    .store
                    .layouts()
                    .contains(name)
                    .map_err(ExportError::Store)?
                {
                    self.store
                        .layouts()
                        .load(name)
                        .map_err(ExportError::Store)?
                        .value
                        .layout
                } else {
                    return Err(ExportError::NotFound(name.to_owned()));
                };
                let (setup, _) = fingerprint(outputs, lid, self.settings.lid_aware)
                    .map_err(ExportError::Setup)?;
                layout.resolve(&setup.setup).map_err(ExportError::Resolve)?
            }
        };
        layout.validate().map_err(ExportError::Invalid)?;
        Ok(emit_script(&layout))
    }
}
