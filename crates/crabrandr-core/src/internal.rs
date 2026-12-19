//! Recognising the internal panel of a laptop by its connector (R-PROF-8).

use crate::model::ConnectorName;

/// Connector type prefixes RandR uses for built-in panels: embedded DisplayPort, LVDS and
/// MIPI DSI.
const INTERNAL_PREFIXES: [&str; 3] = ["eDP", "LVDS", "DSI"];

impl ConnectorName {
    /// Whether this connector is the built-in panel of a laptop, judged by connector type
    /// only: `eDP-1`, `LVDS-1`, `DSI-1` and the older spellings without a dash (`eDP1`).
    ///
    /// Names that merely start with the same letters (`DSIX-1`) do not count.
    pub fn is_internal(&self) -> bool {
        let name = self.as_str();
        INTERNAL_PREFIXES.iter().any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                && name[prefix.len()..]
                    .chars()
                    .next()
                    .is_none_or(|next| next == '-' || next.is_ascii_digit())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn internal(name: &str) -> bool {
        ConnectorName::new(name).is_internal()
    }

    #[test]
    fn recognises_edp_lvds_and_dsi() {
        for name in [
            "eDP-1", "eDP-2", "LVDS-1", "DSI-1", "eDP1", "LVDS1", "DSI-2",
        ] {
            assert!(internal(name), "{name} should be internal");
        }
    }

    #[test]
    fn external_connectors_are_not_internal() {
        for name in [
            "DP-1", "HDMI-A-1", "HDMI-1", "VGA-1", "DVI-D-1", "DP-eDP", "USB-C-1",
        ] {
            assert!(!internal(name), "{name} should not be internal");
        }
    }

    #[test]
    fn lookalike_names_are_not_internal() {
        for name in ["", "eDP", "DSIX-1", "LVDSX", "eDPI-1", "-eDP-1", "é"] {
            // A bare type name with no index still names the type.
            let expected = name == "eDP";
            assert_eq!(internal(name), expected, "{name:?}");
        }
    }
}
