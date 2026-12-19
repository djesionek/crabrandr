//! Layouts by monitor identity, and their resolution to connector names (R-PROF-4).

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use super::{ConnectorName, MonitorId, OutputConfig, Position, Setup};

/// How each monitor is configured, stored by monitor identity (R-PROF-4).
///
/// A layout does not mention connectors, so it still fits when a monitor moves to another
/// port. [`Layout::resolve`] turns it into a [`ResolvedLayout`] for the setup at hand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub outputs: BTreeMap<MonitorId, OutputConfig>,
}

/// A layout for one concrete setup, keyed by connector name: what a display backend
/// applies.
///
/// It lists the outputs it configures. A backend applying it turns every output it does
/// not list off. That includes disconnected outputs that still hold a CRTC, so nothing
/// keeps scanning out to a connector without a monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLayout {
    pub outputs: BTreeMap<ConnectorName, OutputConfig>,
}

/// Why a layout could not be resolved for a setup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("monitor {0} is in the layout but not connected")]
    MonitorNotConnected(MonitorId),
}

/// Why a resolved layout cannot be applied on any display system, whatever its outputs
/// offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// More than one output is primary; names the second, in connector order.
    SeveralPrimaries {
        first: ConnectorName,
        second: ConnectorName,
    },
    /// An enabled output starts left of or above the screen, which begins at 0,0.
    NegativePosition {
        output: ConnectorName,
        position: Position,
    },
}

impl LayoutError {
    /// The output the reason belongs to.
    pub fn output(&self) -> &ConnectorName {
        match self {
            Self::SeveralPrimaries { second, .. } => second,
            Self::NegativePosition { output, .. } => output,
        }
    }

    /// The reason, without the output it belongs to.
    pub fn reason(&self) -> String {
        match self {
            Self::SeveralPrimaries { first, .. } => format!("{first} is primary too"),
            Self::NegativePosition { position, .. } => {
                format!("position {},{} is negative", position.x, position.y)
            }
        }
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.output(), self.reason())
    }
}

impl std::error::Error for LayoutError {}

impl ResolvedLayout {
    /// Checks what no display system can take: more than one primary output, or an
    /// enabled output at a negative position. What depends on the outputs (modes, CRTCs,
    /// screen size) is the backend's to check. Outputs are checked in connector order.
    pub fn validate(&self) -> Result<(), LayoutError> {
        let mut primary: Option<&ConnectorName> = None;
        for (connector, settings) in self
            .outputs
            .iter()
            .filter_map(|(connector, config)| Some((connector, config.settings()?)))
        {
            let position = settings.position;
            if position.x < 0 || position.y < 0 {
                return Err(LayoutError::NegativePosition {
                    output: connector.clone(),
                    position,
                });
            }
            if settings.primary {
                if let Some(first) = primary {
                    return Err(LayoutError::SeveralPrimaries {
                        first: first.clone(),
                        second: connector.clone(),
                    });
                }
                primary = Some(connector);
            }
        }
        Ok(())
    }
}

impl Layout {
    /// Resolves this layout to connector names for `setup` (R-PROF-4).
    ///
    /// Each monitor in the layout gets the configuration the layout gives it, on the
    /// connector it is on in `setup`. Connected monitors the layout does not mention are
    /// disabled, so the result covers every connected output. A monitor in the layout
    /// that is not connected is an error: the layout is not meant for this setup.
    pub fn resolve(&self, setup: &Setup) -> Result<ResolvedLayout, ResolveError> {
        let mut outputs = BTreeMap::new();
        for (monitor, config) in &self.outputs {
            let connector = setup
                .connector_of(monitor)
                .ok_or_else(|| ResolveError::MonitorNotConnected(monitor.clone()))?;
            outputs.insert(connector.clone(), *config);
        }
        for (_, connector) in setup.monitors() {
            outputs
                .entry(connector.clone())
                .or_insert(OutputConfig::Disabled);
        }
        Ok(ResolvedLayout { outputs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LidState, OutputSettings, Position, Reflection, RefreshRate, RequestedMode, Rotation, Scale,
    };

    fn edid_id(digit: char) -> MonitorId {
        format!("edid:{}", digit.to_string().repeat(64))
            .parse()
            .unwrap()
    }

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn enabled(x: i32, primary: bool) -> OutputConfig {
        OutputConfig::Enabled(OutputSettings {
            mode: RequestedMode {
                width: 1920,
                height: 1080,
                refresh: RefreshRate::from_millihertz(60_000),
                interlaced: false,
            },
            position: Position { x, y: 0 },
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary,
        })
    }

    fn setup(monitors: &[(MonitorId, &str)]) -> Setup {
        Setup::new(
            monitors
                .iter()
                .map(|(id, name)| (id.clone(), connector(name))),
            Some(LidState::Open),
        )
        .unwrap()
    }

    /// Laptop panel on the left, one external monitor on the right.
    fn docked_layout() -> Layout {
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0, false)),
                (edid_id('a'), enabled(1920, true)),
            ]
            .into(),
        }
    }

    #[test]
    fn resolves_monitors_to_their_current_connectors() {
        let resolved = docked_layout()
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-1"),
                (edid_id('a'), "DP-1"),
            ]))
            .unwrap();
        assert_eq!(
            resolved.outputs,
            [
                (connector("eDP-1"), enabled(0, false)),
                (connector("DP-1"), enabled(1920, true)),
            ]
            .into()
        );
    }

    #[test]
    fn same_layout_follows_a_monitor_to_another_port() {
        // The external monitor moved from DP-1 to DP-3, and the panel is eDP-2 on this laptop.
        let resolved = docked_layout()
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-2"),
                (edid_id('a'), "DP-3"),
            ]))
            .unwrap();
        assert_eq!(
            resolved.outputs,
            [
                (connector("eDP-2"), enabled(0, false)),
                (connector("DP-3"), enabled(1920, true)),
            ]
            .into()
        );
    }

    #[test]
    fn disables_connected_monitors_the_layout_does_not_mention() {
        let resolved = docked_layout()
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-1"),
                (edid_id('a'), "DP-1"),
                (edid_id('b'), "HDMI-1"),
            ]))
            .unwrap();
        assert_eq!(resolved.outputs.len(), 3);
        assert_eq!(
            resolved.outputs[&connector("HDMI-1")],
            OutputConfig::Disabled
        );
    }

    #[test]
    fn keeps_explicitly_disabled_monitors() {
        let mut layout = docked_layout();
        layout
            .outputs
            .insert(MonitorId::Internal, OutputConfig::Disabled);
        let resolved = layout
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-1"),
                (edid_id('a'), "DP-1"),
            ]))
            .unwrap();
        assert_eq!(
            resolved.outputs[&connector("eDP-1")],
            OutputConfig::Disabled
        );
        assert_eq!(resolved.outputs[&connector("DP-1")], enabled(1920, true));
    }

    #[test]
    fn fails_when_a_layout_monitor_is_not_connected() {
        let result = docked_layout().resolve(&setup(&[(MonitorId::Internal, "eDP-1")]));
        assert_eq!(result, Err(ResolveError::MonitorNotConnected(edid_id('a'))));
    }

    #[test]
    fn valid_layout_passes_validation() {
        let resolved = docked_layout()
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-1"),
                (edid_id('a'), "DP-1"),
            ]))
            .unwrap();
        assert_eq!(resolved.validate(), Ok(()));
        assert_eq!(ResolvedLayout::default().validate(), Ok(()));
    }

    #[test]
    fn several_primaries_are_invalid() {
        let resolved = ResolvedLayout {
            outputs: [
                (connector("DP-1"), enabled(1920, true)),
                (connector("eDP-1"), enabled(0, true)),
            ]
            .into(),
        };
        let error = resolved.validate().unwrap_err();
        assert_eq!(
            error,
            LayoutError::SeveralPrimaries {
                first: connector("DP-1"),
                second: connector("eDP-1"),
            }
        );
        assert_eq!(error.to_string(), "eDP-1: DP-1 is primary too");
    }

    #[test]
    fn negative_position_of_an_enabled_output_is_invalid() {
        let mut resolved = ResolvedLayout {
            outputs: [
                (connector("DP-1"), enabled(-1920, false)),
                (connector("eDP-1"), enabled(0, true)),
            ]
            .into(),
        };
        let error = resolved.validate().unwrap_err();
        assert_eq!(
            error,
            LayoutError::NegativePosition {
                output: connector("DP-1"),
                position: Position { x: -1920, y: 0 },
            }
        );
        assert_eq!(error.to_string(), "DP-1: position -1920,0 is negative");

        resolved
            .outputs
            .insert(connector("DP-1"), OutputConfig::Disabled);
        assert_eq!(resolved.validate(), Ok(()));
    }

    #[test]
    fn layout_round_trips_through_toml_and_json() {
        let mut layout = docked_layout();
        layout.outputs.insert(edid_id('b'), OutputConfig::Disabled);

        let text = toml::to_string(&layout).unwrap();
        assert!(text.contains("[outputs.internal]"), "{text}");
        assert_eq!(toml::from_str::<Layout>(&text).unwrap(), layout);

        let json = serde_json::to_string(&layout).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), layout);
    }

    #[test]
    fn resolved_layout_round_trips_through_json() {
        let resolved = docked_layout()
            .resolve(&setup(&[
                (MonitorId::Internal, "eDP-1"),
                (edid_id('a'), "DP-1"),
            ]))
            .unwrap();
        let json = serde_json::to_string(&resolved).unwrap();
        assert_eq!(
            serde_json::from_str::<ResolvedLayout>(&json).unwrap(),
            resolved
        );
    }
}
