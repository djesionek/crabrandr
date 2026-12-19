//! Profiles: the layout remembered for one setup (SPEC §2 "Profile").

use std::fmt;

use serde::{Deserialize, Serialize};

use super::Layout;

/// A setup's fingerprint (R-PROF-3), as an opaque string.
///
/// Two setups match when their fingerprints are equal. How the value is computed is part
/// of the fingerprint rules, not of this type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Fingerprint(String);

impl Fingerprint {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Commands run before and after a profile is applied (R-DMN-4). Empty by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hooks {
    #[serde(default)]
    pub pre_apply: Vec<String>,
    #[serde(default)]
    pub post_apply: Vec<String>,
}

/// The layout remembered for one setup, identified by the setup's fingerprint.
///
/// The saved window-manager state that SPEC §2 also lists for a profile is defined with
/// the i3 restore, not here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Name shown to the user and used for the profile file (R-PROF-6).
    pub name: String,
    pub fingerprint: Fingerprint,
    pub layout: Layout,
    #[serde(default)]
    pub hooks: Hooks,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Mode, MonitorId, OutputConfig, OutputSettings, Position, RefreshRate};

    fn profile() -> Profile {
        let panel = OutputConfig::Enabled(OutputSettings {
            mode: Mode {
                width: 2880,
                height: 1800,
                refresh: RefreshRate::from_hz(90.0).unwrap(),
            },
            position: Position::default(),
            rotation: Default::default(),
            reflection: Default::default(),
            scale: Default::default(),
            primary: true,
        });
        Profile {
            name: "laptop".to_owned(),
            fingerprint: Fingerprint::new("0123abcd"),
            layout: Layout {
                outputs: [(MonitorId::Internal, panel)].into(),
            },
            hooks: Hooks {
                pre_apply: vec![],
                post_apply: vec!["notify-send applied".to_owned()],
            },
        }
    }

    #[test]
    fn round_trips_through_toml_and_json() {
        let profile = profile();
        let text = toml::to_string(&profile).unwrap();
        assert_eq!(toml::from_str::<Profile>(&text).unwrap(), profile);
        let json = serde_json::to_string(&profile).unwrap();
        assert_eq!(serde_json::from_str::<Profile>(&json).unwrap(), profile);
    }

    #[test]
    fn hooks_are_optional() {
        let text = r#"
            name = "laptop"
            fingerprint = "0123abcd"

            [layout.outputs.internal]
            state = "enabled"
            position = { x = 0, y = 0 }
            mode = { width = 2880, height = 1800, refresh = 90 }
            primary = true
        "#;
        let read: Profile = toml::from_str(text).unwrap();
        assert_eq!(read.hooks, Hooks::default());
        assert_eq!(read.layout, profile().layout);
        assert_eq!(read.fingerprint.as_str(), "0123abcd");
    }
}
