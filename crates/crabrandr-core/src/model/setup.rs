//! The set of monitors connected right now (SPEC §2 "Setup").

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{ConnectorName, MonitorId};

/// Whether a laptop's lid is open. Lid state comes from logind, not from RandR (R-PROF-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LidState {
    Open,
    Closed,
}

/// The monitors connected right now, each on its connector, plus the lid state on laptops.
///
/// Every monitor identity and every connector appears at most once. Two monitors that
/// would share an identity must be told apart (R-PROF-2) before a setup is built from them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SetupFields")]
pub struct Setup {
    monitors: BTreeMap<MonitorId, ConnectorName>,
    /// `None` when the machine has no lid.
    lid: Option<LidState>,
}

/// Why a [`Setup`] could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetupError {
    #[error("monitor {0} is connected more than once")]
    DuplicateMonitor(MonitorId),
    #[error("connector {0} carries more than one monitor")]
    DuplicateConnector(ConnectorName),
}

impl Setup {
    /// A setup of the given monitors, each on its connector.
    pub fn new(
        monitors: impl IntoIterator<Item = (MonitorId, ConnectorName)>,
        lid: Option<LidState>,
    ) -> Result<Self, SetupError> {
        let mut by_monitor = BTreeMap::new();
        for (monitor, connector) in monitors {
            if by_monitor.values().any(|c| c == &connector) {
                return Err(SetupError::DuplicateConnector(connector));
            }
            if by_monitor.contains_key(&monitor) {
                return Err(SetupError::DuplicateMonitor(monitor));
            }
            by_monitor.insert(monitor, connector);
        }
        Ok(Self {
            monitors: by_monitor,
            lid,
        })
    }

    /// The connected monitors and their connectors, ordered by monitor identity.
    pub fn monitors(&self) -> impl Iterator<Item = (&MonitorId, &ConnectorName)> {
        self.monitors.iter()
    }

    /// The connector `monitor` is on, or `None` if it is not connected.
    pub fn connector_of(&self, monitor: &MonitorId) -> Option<&ConnectorName> {
        self.monitors.get(monitor)
    }

    /// The monitor on `connector`, or `None` if no monitor of this setup is on it.
    pub fn monitor_of(&self, connector: &ConnectorName) -> Option<&MonitorId> {
        self.monitors
            .iter()
            .find_map(|(monitor, c)| (c == connector).then_some(monitor))
    }

    pub fn lid(&self) -> Option<LidState> {
        self.lid
    }
}

/// Unchecked form of [`Setup`], used only to validate deserialised values.
#[derive(Deserialize)]
struct SetupFields {
    monitors: BTreeMap<MonitorId, ConnectorName>,
    lid: Option<LidState>,
}

impl TryFrom<SetupFields> for Setup {
    type Error = SetupError;

    fn try_from(fields: SetupFields) -> Result<Self, Self::Error> {
        Self::new(fields.monitors, fields.lid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edid_id(digit: char) -> MonitorId {
        format!("edid:{}", digit.to_string().repeat(64))
            .parse()
            .unwrap()
    }

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    #[test]
    fn looks_up_connector_by_monitor() {
        let setup = Setup::new(
            [
                (MonitorId::Internal, connector("eDP-1")),
                (edid_id('a'), connector("DP-2")),
            ],
            Some(LidState::Open),
        )
        .unwrap();
        assert_eq!(setup.connector_of(&edid_id('a')), Some(&connector("DP-2")));
        assert_eq!(
            setup.connector_of(&MonitorId::Internal),
            Some(&connector("eDP-1"))
        );
        assert_eq!(setup.connector_of(&edid_id('b')), None);
        assert_eq!(setup.monitor_of(&connector("DP-2")), Some(&edid_id('a')));
        assert_eq!(
            setup.monitor_of(&connector("eDP-1")),
            Some(&MonitorId::Internal)
        );
        assert_eq!(setup.monitor_of(&connector("HDMI-1")), None);
        assert_eq!(setup.monitors().count(), 2);
        assert_eq!(setup.lid(), Some(LidState::Open));
    }

    #[test]
    fn rejects_a_monitor_twice() {
        let result = Setup::new(
            [
                (edid_id('a'), connector("DP-1")),
                (edid_id('a'), connector("DP-2")),
            ],
            None,
        );
        assert_eq!(result, Err(SetupError::DuplicateMonitor(edid_id('a'))));
    }

    #[test]
    fn rejects_a_connector_twice() {
        let result = Setup::new(
            [
                (edid_id('a'), connector("DP-1")),
                (edid_id('b'), connector("DP-1")),
            ],
            None,
        );
        assert_eq!(
            result,
            Err(SetupError::DuplicateConnector(connector("DP-1")))
        );
    }

    #[test]
    fn round_trips_through_json_and_validates_on_read() {
        let setup = Setup::new(
            [
                (MonitorId::Internal, connector("eDP-1")),
                (edid_id('a'), connector("DP-2")),
            ],
            Some(LidState::Closed),
        )
        .unwrap();
        let json = serde_json::to_string(&setup).unwrap();
        assert_eq!(serde_json::from_str::<Setup>(&json).unwrap(), setup);

        let shared_connector = json.replace("eDP-1", "DP-2");
        assert!(serde_json::from_str::<Setup>(&shared_connector).is_err());
    }

    #[test]
    fn lid_may_be_absent() {
        let setup: Setup = serde_json::from_str(r#"{"monitors": {"internal": "eDP-1"}}"#).unwrap();
        assert_eq!(setup.lid(), None);
    }
}
