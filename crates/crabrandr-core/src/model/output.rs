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
#[error(
    "invalid refresh rate {} Hz: must be a positive number of at most 4294967 Hz",
    compact(*.0)
)]
pub struct InvalidRefreshRate(pub f64);

/// A number for an error message: plain when short, scientific when it would run long.
fn compact(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude == 0.0 || (1e-3..1e7).contains(&magnitude) {
        value.to_string()
    } else {
        format!("{value:e}")
    }
}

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

/// A video mode an output offers: resolution, refresh rate and scan type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mode {
    /// Width in pixels, before rotation.
    pub width: u32,
    /// Height in pixels, before rotation.
    pub height: u32,
    /// The refresh rate, or `None` when the display system reports no timings for the
    /// mode (Xvfb and some virtual outputs report a pixel clock of 0). Left out when
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<RefreshRate>,
    /// Whether the mode is interlaced, so that 1920x1080i and 1920x1080 at the same rate
    /// are different modes. `false` when left out.
    #[serde(default)]
    pub interlaced: bool,
}

/// The mode a layout asks for. Unlike [`Mode`], the refresh rate may be left open.
///
/// ARandR scripts usually name only the resolution (`--mode 1920x1080` without `--rate`),
/// and a layout imported without a setup at hand has no output to take a rate from
/// (R-MIG-1, R-MIG-3). Which of the output's [`Mode`]s a request selects is decided when
/// the layout is applied, against the modes the output offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestedMode {
    /// Width in pixels, before rotation.
    pub width: u32,
    /// Height in pixels, before rotation.
    pub height: u32,
    /// The refresh rate asked for, or `None` if any rate the output offers will do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<RefreshRate>,
    /// Whether an interlaced mode is asked for. `false` when left out.
    #[serde(default)]
    pub interlaced: bool,
}

impl From<Mode> for RequestedMode {
    /// Asks for exactly `mode`, refresh rate included. A mode without a rate asks for any
    /// rate.
    fn from(mode: Mode) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            refresh: mode.refresh,
            interlaced: mode.interlaced,
        }
    }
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

/// One factor of a [`Scale`], stored like RandR's transform entries: as a 16.16 fixed-point
/// number, so a factor read back from RandR, a file or a message compares equal to the one
/// written (R-DMN-3).
///
/// In JSON and TOML it is written as the shortest decimal number (at most 6 places) that
/// reads back to the same value, for example `0.8`. A decimal value is rounded to the
/// nearest 1/65536.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "f64")]
pub struct ScaleFactor(u32);

/// A scale factor that is not positive, not finite or beyond RandR's fixed-point range.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("invalid scale factor {0}: must be a positive number below 32768")]
pub struct InvalidScaleFactor(pub f64);

impl ScaleFactor {
    /// The factor 1, no scaling.
    pub const ONE: Self = Self(Self::FIXED_ONE);

    const FIXED_ONE: u32 = 1 << 16;
    /// RandR's fixed-point values are signed 32-bit numbers.
    const FIXED_MAX: u32 = i32::MAX as u32;

    /// A factor from its 16.16 fixed-point form. Returns `None` for zero and for values
    /// outside RandR's signed 32-bit range.
    pub fn from_fixed(fixed: u32) -> Option<Self> {
        (1..=Self::FIXED_MAX)
            .contains(&fixed)
            .then_some(Self(fixed))
    }

    /// The factor closest to `factor`, to 1/65536.
    pub fn from_f64(factor: f64) -> Result<Self, InvalidScaleFactor> {
        let fixed = (factor * f64::from(Self::FIXED_ONE)).round();
        if fixed.is_finite() && fixed >= 1.0 && fixed <= f64::from(Self::FIXED_MAX) {
            // The range check above makes the cast exact.
            Ok(Self(fixed as u32))
        } else {
            Err(InvalidScaleFactor(factor))
        }
    }

    /// The 16.16 fixed-point form, as RandR transforms carry it.
    pub fn to_fixed(self) -> u32 {
        self.0
    }

    /// The factor as a decimal number. Exact: every 16.16 value fits an `f64`.
    pub fn to_f64(self) -> f64 {
        f64::from(self.0) / f64::from(Self::FIXED_ONE)
    }
}

impl ScaleFactor {
    /// The shortest decimal of at most 6 places that rounds back to this factor. Six places
    /// always suffice: they are finer than half of 1/65536.
    pub(crate) fn to_short_decimal(self) -> f64 {
        (0..=6)
            .filter_map(|places| format!("{:.places$}", self.to_f64()).parse::<f64>().ok())
            .find(|decimal| Self::from_f64(*decimal) == Ok(self))
            .unwrap_or_else(|| self.to_f64())
    }
}

impl Serialize for ScaleFactor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.to_short_decimal())
    }
}

impl TryFrom<f64> for ScaleFactor {
    type Error = InvalidScaleFactor;

    fn try_from(factor: f64) -> Result<Self, Self::Error> {
        Self::from_f64(factor)
    }
}

impl From<ScaleFactor> for f64 {
    fn from(factor: ScaleFactor) -> Self {
        factor.to_f64()
    }
}

/// The RandR scale factor of an output, as `xrandr --scale <x>x<y>` sets it (SPEC §1).
///
/// A factor above 1 shows more of the screen on the output, so `2` on a 1920×1080 mode
/// covers 3840×2160 screen pixels.
///
/// In files it is written as `{ x, y }`; a single number is read as the same factor in
/// both directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct Scale {
    pub x: ScaleFactor,
    pub y: ScaleFactor,
}

impl<'de> Deserialize<'de> for Scale {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ScaleVisitor)
    }
}

/// Reads a single number as a uniform scale, or a table with `x` and `y`. Both paths go
/// through the validating constructors, so a bad factor names itself in the error.
struct ScaleVisitor;

impl<'de> serde::de::Visitor<'de> for ScaleVisitor {
    type Value = Scale;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a scale factor, or a table with `x` and `y` scale factors")
    }

    fn visit_f64<E: serde::de::Error>(self, factor: f64) -> Result<Scale, E> {
        Scale::uniform(factor).map_err(E::custom)
    }

    fn visit_i64<E: serde::de::Error>(self, factor: i64) -> Result<Scale, E> {
        // Beyond 2^53 the cast rounds, but such a value is out of range either way.
        self.visit_f64(factor as f64)
    }

    fn visit_u64<E: serde::de::Error>(self, factor: u64) -> Result<Scale, E> {
        self.visit_f64(factor as f64)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Scale, A::Error> {
        use serde::de::Error;
        let (mut x, mut y) = (None, None);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "x" if x.is_none() => x = Some(map.next_value::<ScaleFactor>()?),
                "y" if y.is_none() => y = Some(map.next_value::<ScaleFactor>()?),
                "x" => return Err(A::Error::duplicate_field("x")),
                "y" => return Err(A::Error::duplicate_field("y")),
                _ => return Err(A::Error::unknown_field(&key, &["x", "y"])),
            }
        }
        Ok(Scale {
            x: x.ok_or_else(|| A::Error::missing_field("x"))?,
            y: y.ok_or_else(|| A::Error::missing_field("y"))?,
        })
    }
}

impl Scale {
    /// No scaling.
    pub const ONE: Self = Self {
        x: ScaleFactor::ONE,
        y: ScaleFactor::ONE,
    };

    /// A scale of `x` horizontally and `y` vertically, each rounded to 1/65536.
    pub fn new(x: f64, y: f64) -> Result<Self, InvalidScaleFactor> {
        Ok(Self {
            x: ScaleFactor::from_f64(x)?,
            y: ScaleFactor::from_f64(y)?,
        })
    }

    /// The same factor in both directions.
    pub fn uniform(factor: f64) -> Result<Self, InvalidScaleFactor> {
        Self::new(factor, factor)
    }
}

impl Default for Scale {
    fn default() -> Self {
        Self::ONE
    }
}

/// How one enabled output is configured (SPEC §2 "Layout").
///
/// When deserialising, the fields with an obvious default may be left out: rotation and
/// reflection `normal`, scale 1, not primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputSettings {
    /// Resolution and, if the layout names one, refresh rate.
    pub mode: RequestedMode,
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

impl OutputSettings {
    /// The screen pixels an output with these settings covers, across and down: its mode,
    /// turned by the rotation, then multiplied by the scale and rounded up, as the X11
    /// backend plans it.
    pub fn footprint(&self) -> (i64, i64) {
        let (mut width, mut height) = (self.mode.width, self.mode.height);
        if matches!(self.rotation, Rotation::Left | Rotation::Right) {
            (width, height) = (height, width);
        }
        let scaled = |pixels: u32, factor: ScaleFactor| {
            let fixed = u64::from(pixels) * u64::from(factor.to_fixed());
            // Below 2^47: a 32-bit size times a 31-bit factor, shifted by 16.
            fixed.div_ceil(1 << 16) as i64
        };
        (scaled(width, self.scale.x), scaled(height, self.scale.y))
    }
}

/// Whether an output is on, and if so how it is configured.
///
/// Serialised with a `state` field, so it fits a TOML table as well as a JSON object:
/// `{ "state": "disabled" }` or `{ "state": "enabled", "mode": …, "position": … }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// A rotation and reflection an output can show together (R-X11-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Orientation {
    pub rotation: Rotation,
    pub reflection: Reflection,
    /// Whether the output can also be scaled while shown this way.
    pub scalable: bool,
}

/// How an output can be turned, mirrored and scaled (R-X11-1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub orientations: Vec<Orientation>,
}

impl Capabilities {
    /// Whether the output can show this rotation and reflection, scaled if `scaled`.
    pub fn supports(&self, rotation: Rotation, reflection: Reflection, scaled: bool) -> bool {
        self.orientations.iter().any(|o| {
            o.rotation == rotation && o.reflection == reflection && (o.scalable || !scaled)
        })
    }
}

/// One output as the display backend reports it (R-X11-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub connector: ConnectorName,
    pub connection: Connection,
    /// Every mode the output offers, each with its refresh rate.
    pub modes: Vec<Mode>,
    /// The mode the monitor prefers, if it names one. It is one of [`Output::modes`].
    pub preferred_mode: Option<Mode>,
    /// What the output shows right now: mode, position, rotation, reflection, scale and
    /// primary flag, or disabled. A backend reports the current mode with its refresh rate.
    pub current: OutputConfig,
    /// The raw EDID, if the monitor provides a readable one.
    pub edid: Option<Edid>,
}

impl Output {
    /// Whether one of [`modes`](Self::modes) matches `requested`: the same size and scan
    /// type, and the same refresh rate if the request names one.
    pub fn offers(&self, requested: &RequestedMode) -> bool {
        self.modes.iter().any(|mode| {
            mode.width == requested.width
                && mode.height == requested.height
                && mode.interlaced == requested.interlaced
                && requested
                    .refresh
                    .is_none_or(|refresh| Some(refresh) == mode.refresh)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u32, height: u32, millihertz: u32) -> Mode {
        Mode {
            width,
            height,
            refresh: Some(RefreshRate::from_millihertz(millihertz).unwrap()),
            interlaced: false,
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
                Mode {
                    interlaced: true,
                    ..mode(1920, 1080, 60_000)
                },
            ],
            preferred_mode: Some(preferred),
            current: OutputConfig::Enabled(OutputSettings {
                mode: mode(2560, 1440, 143_912).into(),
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
        assert_eq!(json["modes"].as_array().unwrap().len(), 4);
        assert_eq!(json["modes"][1]["refresh"], 143.912);
        assert_eq!(json["modes"][2]["interlaced"], false);
        assert_eq!(json["modes"][3]["interlaced"], true);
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
    fn mode_without_rate_leaves_the_rate_out() {
        let without_rate = Mode {
            refresh: None,
            ..mode(1280, 1024, 60_000)
        };
        let json = serde_json::to_string(&without_rate).unwrap();
        assert_eq!(json, r#"{"width":1280,"height":1024,"interlaced":false}"#);
        assert_eq!(serde_json::from_str::<Mode>(&json).unwrap(), without_rate);
        assert_ne!(without_rate, mode(1280, 1024, 60_000));
        assert_eq!(RequestedMode::from(without_rate).refresh, None);
    }

    #[test]
    fn interlaced_and_progressive_modes_differ() {
        let progressive = mode(1920, 1080, 60_000);
        let interlaced = Mode {
            interlaced: true,
            ..progressive
        };
        assert_ne!(progressive, interlaced);
        assert_ne!(
            RequestedMode::from(progressive),
            RequestedMode::from(interlaced)
        );
        // Left out, the flag means progressive.
        let read: Mode =
            serde_json::from_str(r#"{"width": 1920, "height": 1080, "refresh": 60}"#).unwrap();
        assert_eq!(read, progressive);
    }

    #[test]
    fn requested_mode_may_leave_the_refresh_rate_open() {
        // `--mode 1920x1080` without `--rate`, as ARandR writes it.
        let settings: OutputSettings =
            toml::from_str("position = { x = 0, y = 0 }\nmode = { width = 1920, height = 1080 }")
                .unwrap();
        assert_eq!(
            settings.mode,
            RequestedMode {
                width: 1920,
                height: 1080,
                refresh: None,
                interlaced: false,
            }
        );
        let text = toml::to_string(&settings).unwrap();
        assert!(!text.contains("refresh"), "{text}");
        assert_eq!(toml::from_str::<OutputSettings>(&text).unwrap(), settings);
    }

    #[test]
    fn requested_mode_from_a_mode_keeps_its_rate() {
        let requested = RequestedMode::from(mode(2560, 1440, 143_912));
        assert_eq!(requested.refresh.unwrap().millihertz(), 143_912);
        assert_eq!((requested.width, requested.height), (2560, 1440));
        assert!(!requested.interlaced);
    }

    #[test]
    fn scale_rejects_invalid_factors() {
        assert!(Scale::new(0.0, 1.0).is_err());
        assert!(Scale::new(1.0, -2.0).is_err());
        assert!(Scale::uniform(f64::NAN).is_err());
        // Rounds to zero at 1/65536.
        assert!(Scale::uniform(0.000_007).is_err());
        // Beyond RandR's signed 16.16 range.
        assert!(Scale::uniform(32_768.0).is_err());
        assert_eq!(ScaleFactor::from_fixed(0), None);
        assert_eq!(ScaleFactor::from_fixed(1 << 31), None);
        assert!(serde_json::from_str::<Scale>(r#"{"x": 0, "y": 1}"#).is_err());
    }

    #[test]
    fn scale_is_stored_in_randr_fixed_point() {
        let scale = Scale::new(2.0, 1.5).unwrap();
        assert_eq!(scale.x.to_fixed(), 0x0002_0000);
        assert_eq!(scale.y.to_fixed(), 0x0001_8000);
        assert_eq!(Scale::ONE.x, ScaleFactor::from_fixed(0x0001_0000).unwrap());
        // Values closer together than 1/65536 are the same factor.
        assert_eq!(
            ScaleFactor::from_f64(1.1).unwrap(),
            ScaleFactor::from_f64(1.100_001).unwrap()
        );
    }

    #[test]
    fn scale_equality_survives_a_round_trip() {
        // 1.1 has no exact 16.16 form; what is read back must still compare equal.
        let scale = Scale::new(1.1, 1.0 / 3.0).unwrap();
        let json = serde_json::to_string(&scale).unwrap();
        assert_eq!(serde_json::from_str::<Scale>(&json).unwrap(), scale);
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Doc {
            scale: Scale,
        }
        let text = toml::to_string(&Doc { scale }).unwrap();
        assert_eq!(toml::from_str::<Doc>(&text).unwrap().scale, scale);
        // A factor from RandR's fixed point gives the same value.
        let from_randr = ScaleFactor::from_fixed(scale.x.to_fixed()).unwrap();
        assert_eq!(from_randr, scale.x);
        assert_eq!(ScaleFactor::from_f64(from_randr.to_f64()).unwrap(), scale.x);
    }

    #[test]
    fn scale_is_written_as_the_shortest_decimal() {
        let scale = Scale::new(0.8, 1.5).unwrap();
        assert_eq!(
            serde_json::to_string(&scale).unwrap(),
            r#"{"x":0.8,"y":1.5}"#
        );
        assert_eq!(
            serde_json::to_string(&ScaleFactor::from_f64(1.0 / 3.0).unwrap()).unwrap(),
            "0.33333"
        );
        for fixed in (1..200_000).step_by(7) {
            let factor = ScaleFactor::from_fixed(fixed).unwrap();
            let text = serde_json::to_string(&factor).unwrap();
            let places = text.split('.').nth(1).map_or(0, str::len);
            assert!(places <= 6, "{text}");
            assert_eq!(serde_json::from_str::<ScaleFactor>(&text).unwrap(), factor);
        }
    }

    #[test]
    fn scale_accepts_a_single_number() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Doc {
            scale: Scale,
        }
        let doc: Doc = toml::from_str("scale = 1.5").unwrap();
        assert_eq!(doc.scale, Scale::uniform(1.5).unwrap());
        let doc: Doc = toml::from_str("scale = 2").unwrap();
        assert_eq!(doc.scale, Scale::uniform(2.0).unwrap());
        let doc: Doc = toml::from_str("scale = { x = 2, y = 1.5 }").unwrap();
        assert_eq!(doc.scale, Scale::new(2.0, 1.5).unwrap());
        for (text, value) in [
            ("scale = 0", "0"),
            ("scale = -1", "-1"),
            ("scale = 0.0", "0"),
            ("scale = 40000.5", "40000.5"),
            ("scale = { x = 0, y = 1 }", "0"),
            ("scale = { x = 1, y = -2 }", "-2"),
        ] {
            let error = toml::from_str::<Doc>(text).unwrap_err().to_string();
            assert!(error.contains("invalid scale factor"), "{text}: {error}");
            assert!(error.contains(value), "{text}: {error}");
        }
        assert!(toml::from_str::<Doc>("scale = { x = 1 }").is_err());
        let json_error = serde_json::from_str::<Scale>("0").unwrap_err().to_string();
        assert!(
            json_error.contains("invalid scale factor 0"),
            "{json_error}"
        );
    }

    #[test]
    fn refresh_rate_error_names_the_value_compactly() {
        let text = RefreshRate::from_hz(5e9).unwrap_err().to_string();
        assert_eq!(
            text,
            "invalid refresh rate 5e9 Hz: must be a positive number of at most 4294967 Hz"
        );
        assert!(
            RefreshRate::from_hz(-60.0)
                .unwrap_err()
                .to_string()
                .contains("rate -60 Hz")
        );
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
