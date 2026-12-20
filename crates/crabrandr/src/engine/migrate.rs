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
    store::{StoreError, UnboundLayout, match_profile},
};

use super::{Engine, EngineError, SaveKind, fingerprint};

/// Where an imported script ended up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedAs {
    /// Its enabled outputs are all connected: the layout was saved as the profile for the
    /// current setup.
    Profile {
        fingerprint: Fingerprint,
        /// `Created`; `Replaced` when the setup had a profile whose layout it replaced, or
        /// `Unchanged` when that profile held this layout already.
        result: SaveKind,
        name: String,
    },
    /// Some enabled output is not connected: the layout was stored unbound, by name.
    Layout { name: String },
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
    #[error(
        "the script does not fit the connected monitors, so it is stored as a layout, which \
         needs a name: give one with --name"
    )]
    NameRequired,
    /// Profile files that cannot be read; one might be the profile for this setup.
    #[error(
        "cannot tell which profile belongs to this setup: {} could not be read; fix or remove \
         {} first (see `crabrandr list`)",
        .0.join(", "),
        if .0.len() == 1 { "it" } else { "them" }
    )]
    Unreadable(Vec<String>),
    #[error(
        "this setup has the profile `{0}` already; import without a name to replace its layout"
    )]
    SetupHasProfile(String),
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
    #[error("cannot name the outputs for the connected monitors: {0}")]
    Resolve(ResolveError),
    /// More than one primary output: a script cannot say that.
    #[error("the layout cannot be written as a script: {0}")]
    Invalid(LayoutError),
}

impl Engine {
    /// Imports the text of an ARandR script (R-MIG-1, R-MIG-3).
    ///
    /// If every enabled output of the script is connected, the layout is bound to the
    /// connected monitors and saved as the profile for the current setup: a new profile
    /// (called `name`, or named after the monitors, R-PROF-6), or, when the setup has one,
    /// that profile with its layout replaced. Giving a `name` then is refused, as it cannot
    /// say which of the two is meant. Otherwise the layout is stored unbound under `name`,
    /// or `fallback_name` (the script's file name) without one; connected outputs keep their
    /// monitor identity, the others get the identity of their connector alone, so applying
    /// it fails until the layout is assigned to monitors. A layout or profile of that
    /// name is never overwritten.
    ///
    /// A script with an output that is disabled and not connected still matches: such an
    /// entry is left out. A script that enables no output, or cannot be applied
    /// (negative position), is refused.
    pub fn import_script(
        &self,
        outputs: &[Output],
        lid: Option<LidReading>,
        text: &str,
        name: Option<&str>,
        fallback_name: Option<&str>,
    ) -> Result<Imported, ImportError> {
        let parsed = parse_script(text);
        let script = parsed.layout;
        if !script.outputs.values().any(OutputConfig::is_enabled) {
            return Err(ImportError::NothingOn(parsed.warnings));
        }
        script.validate().map_err(ImportError::Invalid)?;
        let (setup, identities) =
            fingerprint(outputs, lid, self.settings.lid_aware).map_err(ImportError::Setup)?;
        let connected = |connector: &ConnectorName| {
            outputs
                .iter()
                .any(|o| &o.connector == connector && o.connection == Connection::Connected)
        };
        let fits = script
            .outputs
            .iter()
            .all(|(connector, config)| !config.is_enabled() || connected(connector));
        let warnings = parsed.warnings;
        if !fits {
            let name = name
                .or(fallback_name)
                .ok_or(ImportError::NameRequired)?
                .to_owned();
            let layout = Layout {
                outputs: script
                    .outputs
                    .iter()
                    .map(|(connector, config)| {
                        let id = setup
                            .setup
                            .monitor_of(connector)
                            .cloned()
                            .unwrap_or_else(|| {
                                identify(connector, None, None, connector.is_internal()).id
                            });
                        (id, *config)
                    })
                    .collect(),
            };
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
                stored: ImportedAs::Layout { name },
                warnings,
            });
        }
        let layout = Layout {
            outputs: script
                .outputs
                .iter()
                .filter_map(|(connector, config)| {
                    Some((setup.setup.monitor_of(connector)?.clone(), *config))
                })
                .collect(),
        };
        let profiles = self.store.profiles();
        let mut listing = profiles.list().map_err(ImportError::Store)?;
        if !listing.problems.is_empty() {
            return Err(ImportError::Unreadable(
                listing
                    .problems
                    .iter()
                    .map(|(name, _)| format!("{name}.toml"))
                    .collect(),
            ));
        }
        let matched = match_profile(
            listing.items.iter().map(|stored| &stored.value),
            &setup.fingerprint,
        )
        .map(|profile| profile.name.clone());
        if let (Some(existing), Some(_)) = (matched, name) {
            return Err(ImportError::SetupHasProfile(existing));
        }
        if let Some(name) = name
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
