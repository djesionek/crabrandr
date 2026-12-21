//! The setup connected right now, as the commands need it.

use crabrandr_core::{
    backend::DisplayBackend,
    fingerprint::SetupFingerprint,
    identity::{MonitorIdentity, identify},
    lid::LidReading,
    model::{Connection, ConnectorName, Fingerprint, Mode, MonitorId, OutputConfig, Profile},
    preset::PresetMonitor,
    store::{Stored, match_profile},
};

/// Name of the profile for `fingerprint`, by core's `match_profile` (the first in the
/// listing wins). `status` and `list` both use this, so they always agree.
pub(super) fn matching_profile<'a>(
    profiles: &'a [Stored<Profile>],
    fingerprint: &Fingerprint,
) -> Option<&'a str> {
    match_profile(profiles.iter().map(|stored| &stored.value), fingerprint)
        .map(|profile| profile.name.as_str())
}

/// One connected monitor.
#[derive(Debug, Clone)]
pub struct Connected {
    pub connector: ConnectorName,
    /// The identity in the fingerprint; identical monitors are already told apart.
    pub monitor: MonitorId,
    pub model: Option<String>,
    pub current: OutputConfig,
    /// Every mode the output offers.
    pub modes: Vec<Mode>,
    pub preferred_mode: Option<Mode>,
}

/// The connected monitors and the fingerprint of the setup they make.
#[derive(Debug, Clone)]
pub struct Current {
    pub fingerprint: SetupFingerprint,
    /// Sorted by connector.
    pub monitors: Vec<Connected>,
    /// The identity of every connected monitor, with what the EDID says about it; `save`
    /// names a new profile after them (R-PROF-6).
    pub identities: Vec<MonitorIdentity>,
}

impl Current {
    /// The connected monitors as the presets see them (R-CHO-1).
    pub fn preset_monitors(&self) -> Vec<PresetMonitor> {
        self.monitors
            .iter()
            .map(|connected| PresetMonitor {
                internal: connected.connector.is_internal(),
                monitor: connected.monitor.clone(),
                modes: connected.modes.clone(),
                preferred_mode: connected.preferred_mode,
            })
            .collect()
    }

    pub fn read(
        backend: &dyn DisplayBackend,
        lid: Option<LidReading>,
        lid_aware: bool,
    ) -> anyhow::Result<Self> {
        let outputs = backend.query()?;
        let mut found = Vec::new();
        for output in outputs
            .iter()
            .filter(|o| o.connection == Connection::Connected)
        {
            let identity = identify(
                &output.connector,
                output.edid.as_ref(),
                output.preferred_mode.as_ref(),
                output.connector.is_internal(),
            );
            let model = identity
                .info
                .as_ref()
                .and_then(|info| info.model_name.clone());
            found.push((identity, output, model));
        }
        let fingerprint = SetupFingerprint::compute(
            found
                .iter()
                .map(|(identity, o, _)| (identity.id.clone(), o.connector.clone())),
            LidReading::or_unavailable(lid),
            lid_aware,
        )?;
        let identities = found
            .iter()
            .map(|(identity, ..)| identity.clone())
            .collect();
        let mut monitors: Vec<_> = found
            .into_iter()
            .map(|(_, output, model)| Connected {
                monitor: fingerprint
                    .setup
                    .monitor_of(&output.connector)
                    .expect("every connected output is in the setup")
                    .clone(),
                connector: output.connector.clone(),
                model,
                current: output.current,
                modes: output.modes.clone(),
                preferred_mode: output.preferred_mode,
            })
            .collect();
        monitors.sort_by(|a, b| a.connector.cmp(&b.connector));
        Ok(Self {
            fingerprint,
            monitors,
            identities,
        })
    }
}
