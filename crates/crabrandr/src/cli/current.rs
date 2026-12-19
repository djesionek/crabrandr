//! The setup connected right now, as the commands need it.

use crabrandr_core::{
    backend::DisplayBackend,
    fingerprint::SetupFingerprint,
    identity::identify,
    lid::LidReading,
    model::{Connection, ConnectorName, MonitorId, OutputConfig},
};

/// Whether `connector` is a laptop's internal panel, by connector type: eDP, LVDS or DSI
/// (R-PROF-8). RandR names look like `eDP-1` or, with older drivers, `eDP1`.
pub fn is_internal_connector(connector: &ConnectorName) -> bool {
    let name = connector.as_str().to_ascii_lowercase();
    ["edp", "lvds", "dsi"].iter().any(|kind| {
        name.strip_prefix(kind).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        })
    })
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
                is_internal_connector(&output.connector),
            );
            let model = identity.info.and_then(|info| info.model_name);
            found.push((identity.id, output, model));
        }
        let fingerprint = SetupFingerprint::compute(
            found
                .iter()
                .map(|(id, o, _)| (id.clone(), o.connector.clone())),
            lid.unwrap_or(LidReading::NoLid),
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
