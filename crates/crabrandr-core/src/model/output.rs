//! Outputs as the display backend reports them, and the settings of one output (R-X11-1).

use std::fmt;

use serde::{Deserialize, Serialize};

/// The name RandR gives a connector, such as `eDP-1` or `DP-2`.
///
/// A connector name says where a monitor is plugged in, not which monitor it is; identity
/// is [`MonitorId`](super::MonitorId).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectorName(String);

impl ConnectorName {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConnectorName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a monitor is plugged into an output, as RandR reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Connection {
    Connected,
    Disconnected,
    /// The driver cannot tell. RandR reports this for some outputs.
    Unknown,
}

/// A refresh rate, stored in millihertz so that rates compare exactly.
///
/// In JSON and TOML it is written as a number of hertz, for example `59.951`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct RefreshRate(u32);

/// A refresh rate that is zero, negative, not finite or too large.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("invalid refresh rate {0} Hz: must be a positive, finite number")]
pub struct InvalidRefreshRate(pub f64);

impl RefreshRate {
    /// A rate of `millihertz` thousandths of a hertz. Returns `None` for zero.
    pub fn from_millihertz(millihertz: u32) -> Option<Self> {
        (millihertz > 0).then_some(Self(millihertz))
    }

    /// The rate closest to `hz`, to the millihertz.
    pub fn from_hz(hz: f64) -> Result<Self, InvalidRefreshRate> {
        let millihertz = (hz * 1000.0).round();
        if millihertz.is_finite() && millihertz >= 1.0 && millihertz <= f64::from(u32::MAX) {
            // The range check above makes the cast exact.
            Ok(Self(millihertz as u32))
        } else {
            Err(InvalidRefreshRate(hz))
        }
    }

    pub fn millihertz(self) -> u32 {
        self.0
    }

    pub fn hz(self) -> f64 {
        f64::from(self.0) / 1000.0
    }
}

impl TryFrom<f64> for RefreshRate {
    type Error = InvalidRefreshRate;

    fn try_from(hz: f64) -> Result<Self, Self::Error> {
        Self::from_hz(hz)
    }
}

impl From<RefreshRate> for f64 {
    fn from(rate: RefreshRate) -> Self {
        rate.hz()
    }
}

/// A video mode: resolution and refresh rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mode {
    /// Width in pixels, before rotation.
    pub width: u32,
    /// Height in pixels, before rotation.
    pub height: u32,
    pub refresh: RefreshRate,
}

/// Position of an output's top-left corner on the screen, in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

/// Rotation of an output, named as `xrandr --rotate` names it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rotation {
    #[default]
    Normal,
    /// Rotated 90° counter-clockwise.
    Left,
    /// Rotated 180°.
    Inverted,
    /// Rotated 90° clockwise.
    Right,
}

/// Reflection of an output, named as `xrandr --reflect` names it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reflection {
    #[default]
    Normal,
    /// Mirrored along the X axis.
    X,
    /// Mirrored along the Y axis.
    Y,
    /// Mirrored along both axes.
    Xy,
}

/// The RandR scale factor of an output, as `xrandr --scale <x>x<y>` sets it (SPEC §1).
///
/// A factor above 1 shows more of the screen on the output, so `2.0` on a 1920×1080 mode
/// covers 3840×2160 screen pixels. Both factors are positive and finite.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ScaleFactors")]
pub struct Scale {
    x: f64,
    y: f64,
}

/// A scale factor that is zero, negative or not finite.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("invalid scale {x}x{y}: both factors must be positive, finite numbers")]
pub struct InvalidScale {
    pub x: f64,
    pub y: f64,
}

impl Scale {
    /// No scaling.
    pub const ONE: Self = Self { x: 1.0, y: 1.0 };

    pub fn new(x: f64, y: f64) -> Result<Self, InvalidScale> {
        let valid = |f: f64| f.is_finite() && f > 0.0;
        if valid(x) && valid(y) {
            Ok(Self { x, y })
        } else {
            Err(InvalidScale { x, y })
        }
    }

    /// The same factor in both directions.
    pub fn uniform(factor: f64) -> Result<Self, InvalidScale> {
        Self::new(factor, factor)
    }

    pub fn x(self) -> f64 {
        self.x
    }

    pub fn y(self) -> f64 {
        self.y
    }
}

impl Default for Scale {
    fn default() -> Self {
        Self::ONE
    }
}

/// Unchecked form of [`Scale`], used only to validate deserialised values.
#[derive(Deserialize)]
struct ScaleFactors {
    x: f64,
    y: f64,
}

impl TryFrom<ScaleFactors> for Scale {
    type Error = InvalidScale;

    fn try_from(factors: ScaleFactors) -> Result<Self, Self::Error> {
        Self::new(factors.x, factors.y)
    }
}

/// How one enabled output is configured (SPEC §2 "Layout").
///
/// When deserialising, the fields with an obvious default may be left out: rotation and
/// reflection `normal`, scale 1, not primary.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OutputSettings {
    /// Resolution and refresh rate.
    pub mode: Mode,
    pub position: Position,
    #[serde(default)]
    pub rotation: Rotation,
    #[serde(default)]
    pub reflection: Reflection,
    #[serde(default)]
    pub scale: Scale,
    /// Whether this is the RandR primary output.
    #[serde(default)]
    pub primary: bool,
}

/// Whether an output is on, and if so how it is configured.
///
/// Serialised with a `state` field, so it fits a TOML table as well as a JSON object:
/// `{ "state": "disabled" }` or `{ "state": "enabled", "mode": …, "position": … }`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum OutputConfig {
    Disabled,
    Enabled(OutputSettings),
}

impl OutputConfig {
    /// The settings of an enabled output, or `None` if it is disabled.
    pub fn settings(&self) -> Option<&OutputSettings> {
        match self {
            Self::Disabled => None,
            Self::Enabled(settings) => Some(settings),
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }
}

/// The raw EDID block a monitor reports, unparsed.
///
/// Serialised as a lowercase hex string so that state dumps stay readable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Edid(Vec<u8>);

impl Edid {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<Edid> for String {
    fn from(edid: Edid) -> Self {
        edid.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl TryFrom<String> for Edid {
    type Error = String;

    fn try_from(hex: String) -> Result<Self, Self::Error> {
        if !hex.len().is_multiple_of(2) {
            return Err(format!("EDID hex string has odd length {}", hex.len()));
        }
        (0..hex.len())
            .step_by(2)
            .map(|i| {
                hex.get(i..i + 2)
                    .filter(|pair| pair.bytes().all(|b| b.is_ascii_hexdigit()))
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| format!("EDID hex string is not hex at offset {i}"))
            })
            .collect::<Result<Vec<u8>, String>>()
            .map(Self)
    }
}

/// One output as the display backend reports it (R-X11-1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub connector: ConnectorName,
    pub connection: Connection,
    /// Every mode the output offers, each with its refresh rate.
    pub modes: Vec<Mode>,
    /// The mode the monitor prefers, if it names one. It is one of [`Output::modes`].
    pub preferred_mode: Option<Mode>,
    /// What the output shows right now: mode, position, rotation, reflection, scale and
    /// primary flag, or disabled.
    pub current: OutputConfig,
    /// The raw EDID, if the monitor provides a readable one.
    pub edid: Option<Edid>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u32, height: u32, millihertz: u32) -> Mode {
        Mode {
            width,
            height,
            refresh: RefreshRate::from_millihertz(millihertz).unwrap(),
        }
    }

    /// An output with every field of R-X11-1 set to a value other than its default.
    fn full_output() -> Output {
        let preferred = mode(2560, 1440, 59_951);
        Output {
            connector: ConnectorName::new("DP-2"),
            connection: Connection::Connected,
            modes: vec![
                preferred,
                mode(2560, 1440, 143_912),
                mode(1920, 1080, 60_000),
            ],
            preferred_mode: Some(preferred),
            current: OutputConfig::Enabled(OutputSettings {
                mode: mode(2560, 1440, 143_912),
                position: Position { x: 1920, y: -120 },
                rotation: Rotation::Left,
                reflection: Reflection::Xy,
                scale: Scale::new(1.5, 1.25).unwrap(),
                primary: true,
            }),
            edid: Some(Edid::new([0x00, 0xff, 0xff, 0x10])),
        }
    }

    #[test]
    fn output_carries_every_r_x11_1_field() {
        let json = serde_json::to_value(full_output()).unwrap();

        assert_eq!(json["connection"], "connected");
        // Available modes, each with its refresh rate.
        assert_eq!(json["modes"].as_array().unwrap().len(), 3);
        assert_eq!(json["modes"][1]["refresh"], 143.912);
        assert_eq!(json["preferred_mode"]["width"], 2560);
        // Current mode, position, rotation, reflection, scale and primary flag.
        let current = &json["current"];
        assert_eq!(current["state"], "enabled");
        assert_eq!(current["mode"]["height"], 1440);
        assert_eq!(current["mode"]["refresh"], 143.912);
        assert_eq!(current["position"]["x"], 1920);
        assert_eq!(current["position"]["y"], -120);
        assert_eq!(current["rotation"], "left");
        assert_eq!(current["reflection"], "xy");
        assert_eq!(current["scale"]["x"], 1.5);
        assert_eq!(current["scale"]["y"], 1.25);
        assert_eq!(current["primary"], true);
        // Raw EDID.
        assert_eq!(json["edid"], "00ffff10");
    }

    #[test]
    fn output_round_trips_through_json() {
        let output = full_output();
        let json = serde_json::to_string(&output).unwrap();
        assert_eq!(serde_json::from_str::<Output>(&json).unwrap(), output);
    }

    #[test]
    fn disconnected_output_without_edid_round_trips() {
        let output = Output {
            connector: ConnectorName::new("HDMI-1"),
            connection: Connection::Disconnected,
            modes: vec![],
            preferred_mode: None,
            current: OutputConfig::Disabled,
            edid: None,
        };
        let json = serde_json::to_string(&output).unwrap();
        assert_eq!(serde_json::from_str::<Output>(&json).unwrap(), output);
    }

    #[test]
    fn refresh_rate_is_exact_to_the_millihertz() {
        let rate = RefreshRate::from_hz(59.951).unwrap();
        assert_eq!(rate.millihertz(), 59_951);
        assert_eq!(rate.hz(), 59.951);
        assert_eq!(RefreshRate::from_hz(59.9514).unwrap(), rate);
        assert_eq!(serde_json::to_string(&rate).unwrap(), "59.951");
        assert_eq!(
            serde_json::from_str::<RefreshRate>("60")
                .unwrap()
                .millihertz(),
            60_000
        );
    }

    #[test]
    fn refresh_rate_rejects_invalid_values() {
        assert_eq!(RefreshRate::from_millihertz(0), None);
        for hz in [0.0, 0.0004, -60.0, f64::NAN, f64::INFINITY, 5e9] {
            assert!(RefreshRate::from_hz(hz).is_err(), "{hz} accepted");
        }
        assert!(serde_json::from_str::<RefreshRate>("-1").is_err());
    }

    #[test]
    fn scale_rejects_invalid_factors() {
        assert!(Scale::new(0.0, 1.0).is_err());
        assert!(Scale::new(1.0, -2.0).is_err());
        assert!(Scale::uniform(f64::NAN).is_err());
        assert!(serde_json::from_str::<Scale>(r#"{"x": 0, "y": 1}"#).is_err());
        let scale = Scale::uniform(2.0).unwrap();
        assert_eq!((scale.x(), scale.y()), (2.0, 2.0));
    }

    #[test]
    fn output_settings_fill_in_defaults() {
        let settings: OutputSettings = toml::from_str(
            "position = { x = 0, y = 0 }\nmode = { width = 1920, height = 1080, refresh = 60 }",
        )
        .unwrap();
        assert_eq!(settings.rotation, Rotation::Normal);
        assert_eq!(settings.reflection, Reflection::Normal);
        assert_eq!(settings.scale, Scale::ONE);
        assert!(!settings.primary);
    }

    #[test]
    fn output_config_fits_toml() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Doc {
            on: OutputConfig,
            off: OutputConfig,
        }
        let Output { current, .. } = full_output();
        let doc = Doc {
            on: current,
            off: OutputConfig::Disabled,
        };
        let text = toml::to_string(&doc).unwrap();
        assert_eq!(toml::from_str::<Doc>(&text).unwrap(), doc);
        assert!(doc.on.is_enabled());
        assert_eq!(doc.off.settings(), None);
    }

    #[test]
    fn edid_hex_round_trips_and_rejects_bad_input() {
        let edid = Edid::new([0x00, 0xab, 0x7f]);
        let json = serde_json::to_string(&edid).unwrap();
        assert_eq!(json, r#""00ab7f""#);
        assert_eq!(serde_json::from_str::<Edid>(&json).unwrap(), edid);
        assert_eq!(
            serde_json::from_str::<Edid>(r#""00AB""#)
                .unwrap()
                .as_bytes(),
            [0, 0xab]
        );
        for bad in [r#""abc""#, r#""zz""#, r#""+f""#, r#""é0""#] {
            assert!(serde_json::from_str::<Edid>(bad).is_err(), "{bad} accepted");
        }
    }
}
