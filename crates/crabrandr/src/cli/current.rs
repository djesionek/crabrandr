//! The setup connected right now, as the commands need it.

use crabrandr_core::{
    backend::DisplayBackend,
    fingerprint::SetupFingerprint,
    identity::identify,
    lid::LidReading,
    model::{Connection, ConnectorName, Fingerprint, MonitorId, OutputConfig, Profile},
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
}

/// The connected monitors and the fingerprint of the setup they make.
#[derive(Debug, Clone)]
pub struct Current {
    pub fingerprint: SetupFingerprint,
    /// Sorted by connector.
    pub monitors: Vec<Connected>,
}

impl Current {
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
            let model = identity.info.and_then(|info| info.model_name);
            found.push((identity.id, output, model));
        }
        let fingerprint = SetupFingerprint::compute(
            found
                .iter()
                .map(|(id, o, _)| (id.clone(), o.connector.clone())),
            LidReading::or_unavailable(lid),
            lid_aware,
        )?;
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
            })
            .collect();
        monitors.sort_by(|a, b| a.connector.cmp(&b.connector));
        Ok(Self {
            fingerprint,
            monitors,
        })
    }
}
