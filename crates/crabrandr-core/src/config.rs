//! The `config.toml` file (SPEC §5). Every key is optional; missing keys, and a missing
//! file, give the defaults.

use std::{fs, io, path::Path};

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::preset::Preset;

/// What to do when the connected setup matches no profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnUnknownSetup {
    /// Show the chooser.
    Chooser,
    /// Apply the preset.
    Preset(Preset),
    /// Leave the layout alone.
    Nothing,
}

/// The `[restore]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreConfig {
    pub workspaces: bool,
    pub windows: bool,
    pub focus: bool,
}

/// The `[hooks]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HooksConfig {
    pub pre_apply: Vec<String>,
    pub post_apply: Vec<String>,
    pub hook_timeout_s: u64,
}

/// The longest a trial apply may wait for its confirmation, in seconds: the largest
/// `confirm_timeout_s` and `timeout_secs` of a `trial_apply` (R-DMN-7).
pub const MAX_CONFIRM_TIMEOUT_S: u64 = 180;

/// The smallest and the largest `gui_scale` (R-GUI-7).
pub const GUI_SCALE_RANGE: std::ops::RangeInclusive<f64> = 0.5..=4.0;

/// The colour of the tray icon unless `tray_icon_color` says another: light grey, for the
/// dark bars of i3bar and most other bars (R-TRAY-3).
pub const DEFAULT_TRAY_ICON_COLOR: [u8; 3] = [0xe8, 0xe8, 0xe8];

/// The whole configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub debounce_ms: u64,
    pub auto_save: bool,
    pub lid_aware: bool,
    pub on_unknown_setup: OnUnknownSetup,
    pub confirm_timeout_s: u64,
    pub tray: bool,
    /// Colour of the tray icon, red, green and blue (R-TRAY-3).
    pub tray_icon_color: [u8; 3],
    /// Desktop notifications for the daemon's failures (R-Q-6).
    pub notifications: bool,
    /// Scale factor of the GUI windows and the tray menu; `None` follows `Xft.dpi` (R-GUI-7).
    pub gui_scale: Option<f64>,
    pub restore: RestoreConfig,
    pub hooks: HooksConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            debounce_ms: 500,
            auto_save: true,
            lid_aware: true,
            on_unknown_setup: OnUnknownSetup::Chooser,
            confirm_timeout_s: 15,
            tray: true,
            tray_icon_color: DEFAULT_TRAY_ICON_COLOR,
            notifications: true,
            gui_scale: None,
            restore: RestoreConfig {
                workspaces: true,
                windows: true,
                focus: true,
            },
            hooks: HooksConfig {
                pre_apply: Vec::new(),
                post_apply: Vec::new(),
                hook_timeout_s: 10,
            },
        }
    }
}

/// Why a config file could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file: {0}")]
    Io(#[from] io::Error),
    #[error("config is not valid TOML: {0}")]
    Syntax(String),
    #[error("invalid value for `{key}`: expected {expected}, found {found}")]
    InvalidValue {
        key: String,
        expected: &'static str,
        found: String,
    },
}

impl Config {
    /// Reads the file at `path`. A missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Parses config text. Missing keys keep their defaults; unknown keys are ignored.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let doc: DocumentMut = text
            .parse()
            .map_err(|e: toml_edit::TomlError| ConfigError::Syntax(e.to_string()))?;
        let root = doc.as_table();
        let mut c = Self::default();

        set_uint(root, "", "debounce_ms", &mut c.debounce_ms)?;
        set_bool(root, "", "auto_save", &mut c.auto_save)?;
        set_bool(root, "", "lid_aware", &mut c.lid_aware)?;
        set_confirm_timeout(root, &mut c.confirm_timeout_s)?;
        set_bool(root, "", "tray", &mut c.tray)?;
        set_tray_icon_color(root, &mut c.tray_icon_color)?;
        set_bool(root, "", "notifications", &mut c.notifications)?;
        set_gui_scale(root, &mut c.gui_scale)?;
        if let Some(item) = root.get("on_unknown_setup") {
            c.on_unknown_setup = parse_on_unknown(item)?;
        }
        if let Some(t) = sub_table(root, "restore")? {
            set_bool(t, "restore.", "workspaces", &mut c.restore.workspaces)?;
            set_bool(t, "restore.", "windows", &mut c.restore.windows)?;
            set_bool(t, "restore.", "focus", &mut c.restore.focus)?;
        }
        if let Some(t) = sub_table(root, "hooks")? {
            set_strings(t, "hooks.", "pre_apply", &mut c.hooks.pre_apply)?;
            set_strings(t, "hooks.", "post_apply", &mut c.hooks.post_apply)?;
            set_uint_min(
                t,
                "hooks.",
                "hook_timeout_s",
                1,
                &mut c.hooks.hook_timeout_s,
            )?;
        }
        Ok(c)
    }
}

fn describe(item: &Item) -> String {
    match item {
        Item::Value(Value::String(s)) => format!("string {:?}", s.value()),
        Item::Value(Value::Integer(i)) => format!("integer {}", i.value()),
        Item::Value(Value::Float(f)) => format!("float {}", f.value()),
        Item::Value(Value::Boolean(b)) => format!("boolean {}", b.value()),
        Item::Value(Value::Array(_)) => "an array".into(),
        Item::Value(_) => "a date/time or inline table".into(),
        Item::Table(_) => "a table".into(),
        _ => "an unsupported value".into(),
    }
}

fn invalid(prefix: &str, name: &str, expected: &'static str, item: &Item) -> ConfigError {
    ConfigError::InvalidValue {
        key: format!("{prefix}{name}"),
        expected,
        found: describe(item),
    }
}

fn sub_table<'a>(root: &'a Table, name: &str) -> Result<Option<&'a Table>, ConfigError> {
    match root.get(name) {
        None => Ok(None),
        Some(item) => item
            .as_table()
            .map(Some)
            .ok_or_else(|| invalid("", name, "a table", item)),
    }
}

fn set_bool(t: &Table, prefix: &str, name: &str, out: &mut bool) -> Result<(), ConfigError> {
    if let Some(item) = t.get(name) {
        *out = item
            .as_bool()
            .ok_or_else(|| invalid(prefix, name, "true or false", item))?;
    }
    Ok(())
}

fn set_uint(t: &Table, prefix: &str, name: &str, out: &mut u64) -> Result<(), ConfigError> {
    set_uint_min(t, prefix, name, 0, out)
}

fn set_uint_min(
    t: &Table,
    prefix: &str,
    name: &str,
    min: u64,
    out: &mut u64,
) -> Result<(), ConfigError> {
    if let Some(item) = t.get(name) {
        let expected = if min == 0 {
            "a non-negative integer"
        } else {
            "an integer of at least 1"
        };
        *out = item
            .as_integer()
            .and_then(|i| u64::try_from(i).ok())
            .filter(|v| *v >= min)
            .ok_or_else(|| invalid(prefix, name, expected, item))?;
    }
    Ok(())
}

fn set_confirm_timeout(t: &Table, out: &mut u64) -> Result<(), ConfigError> {
    let name = "confirm_timeout_s";
    if let Some(item) = t.get(name) {
        *out = item
            .as_integer()
            .and_then(|i| u64::try_from(i).ok())
            .filter(|v| (1..=MAX_CONFIRM_TIMEOUT_S).contains(v))
            .ok_or_else(|| {
                // Keep the number in step with `MAX_CONFIRM_TIMEOUT_S`.
                invalid("", name, "an integer of at least 1 and at most 180", item)
            })?;
    }
    Ok(())
}

fn set_gui_scale(t: &Table, out: &mut Option<f64>) -> Result<(), ConfigError> {
    if let Some(item) = t.get("gui_scale") {
        let value = match item {
            Item::Value(Value::Float(f)) => Some(*f.value()),
            Item::Value(Value::Integer(i)) => Some(*i.value() as f64),
            _ => None,
        };
        *out = Some(
            value
                .filter(|v| GUI_SCALE_RANGE.contains(v))
                .ok_or_else(|| {
                    // Keep the numbers in step with `GUI_SCALE_RANGE`.
                    invalid("", "gui_scale", "a number from 0.5 to 4", item)
                })?,
        );
    }
    Ok(())
}

fn set_tray_icon_color(t: &Table, out: &mut [u8; 3]) -> Result<(), ConfigError> {
    if let Some(item) = t.get("tray_icon_color") {
        *out = item
            .as_str()
            .and_then(parse_color)
            .ok_or_else(|| invalid("", "tray_icon_color", "a colour like \"#e8e8e8\"", item))?;
    }
    Ok(())
}

/// `#rrggbb`, in either case of hex digits.
fn parse_color(text: &str) -> Option<[u8; 3]> {
    let digits = text.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let part = |at: usize| u8::from_str_radix(&digits[at..at + 2], 16).ok();
    Some([part(0)?, part(2)?, part(4)?])
}

fn set_strings(
    t: &Table,
    prefix: &str,
    name: &str,
    out: &mut Vec<String>,
) -> Result<(), ConfigError> {
    const EXPECTED: &str = "an array of strings";
    if let Some(item) = t.get(name) {
        let arr = item
            .as_array()
            .ok_or_else(|| invalid(prefix, name, EXPECTED, item))?;
        *out = arr
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| invalid(prefix, name, EXPECTED, item))?;
    }
    Ok(())
}

fn parse_on_unknown(item: &Item) -> Result<OnUnknownSetup, ConfigError> {
    const EXPECTED: &str = "\"chooser\", \"nothing\" or \"preset:<name>\" with <name> one of \
                            extend-right, extend-left, extend-above, mirror, external-only, \
                            internal-only";
    let s = item
        .as_str()
        .ok_or_else(|| invalid("", "on_unknown_setup", EXPECTED, item))?;
    match s {
        "chooser" => Ok(OnUnknownSetup::Chooser),
        "nothing" => Ok(OnUnknownSetup::Nothing),
        _ => match s.strip_prefix("preset:") {
            Some(name) => name
                .parse()
                .map(OnUnknownSetup::Preset)
                .map_err(|_| invalid("", "on_unknown_setup", EXPECTED, item)),
            None => Err(invalid("", "on_unknown_setup", EXPECTED, item)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_scale_is_unset_by_default_and_read_as_a_number_in_range() {
        assert_eq!(Config::default().gui_scale, None);
        assert_eq!(
            Config::parse("gui_scale = 1.5").unwrap().gui_scale,
            Some(1.5)
        );
        assert_eq!(Config::parse("gui_scale = 2").unwrap().gui_scale, Some(2.0));
        for bad in ["0", "0.4", "4.5", "-1", "\"2\"", "true", "nan"] {
            let e = Config::parse(&format!("gui_scale = {bad}")).unwrap_err();
            assert!(e.to_string().contains("`gui_scale`"), "{bad}: {e}");
        }
    }

    #[test]
    fn tray_icon_color_is_light_grey_by_default_and_read_as_hex() {
        assert_eq!(Config::default().tray_icon_color, [0xe8, 0xe8, 0xe8]);
        assert_eq!(Config::parse("").unwrap().tray_icon_color, [0xe8; 3]);
        let c = Config::parse("tray_icon_color = \"#10Ff80\"").unwrap();
        assert_eq!(c.tray_icon_color, [0x10, 0xff, 0x80]);
        for bad in [
            "\"fff\"",
            "\"#fff\"",
            "\"#12345\"",
            "\"#1234567\"",
            "\"#gg0000\"",
            "\"#é12345\"",
            "16777215",
            "true",
        ] {
            let e = Config::parse(&format!("tray_icon_color = {bad}")).unwrap_err();
            assert!(e.to_string().contains("`tray_icon_color`"), "{bad}: {e}");
        }
    }

    #[test]
    fn empty_text_gives_spec_defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.debounce_ms, 500);
        assert!(c.auto_save && c.lid_aware && c.tray && c.notifications);
        assert_eq!(c.on_unknown_setup, OnUnknownSetup::Chooser);
        assert_eq!(c.confirm_timeout_s, 15);
        assert!(c.restore.workspaces && c.restore.windows && c.restore.focus);
        assert!(c.hooks.pre_apply.is_empty() && c.hooks.post_apply.is_empty());
        assert_eq!(c.hooks.hook_timeout_s, 10);
    }

    #[test]
    fn windows_are_restored_unless_switched_off() {
        assert!(
            Config::parse("[restore]\nfocus = false\n")
                .unwrap()
                .restore
                .windows
        );
        assert!(
            !Config::parse("[restore]\nwindows = false\n")
                .unwrap()
                .restore
                .windows
        );
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = std::env::temp_dir().join("crabrandr-config-test-missing-dir");
        let c = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn load_reads_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-config-load-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "debounce_ms = 100\n").unwrap();
        let c = Config::load(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(c.unwrap().debounce_ms, 100);
    }

    #[test]
    fn missing_keys_keep_defaults() {
        let c =
            Config::parse("tray = false\n[restore]\nfocus = false\n[hooks]\npost_apply = [\"a\"]")
                .unwrap();
        assert!(!c.tray && !c.restore.focus);
        assert!(c.restore.windows);
        assert_eq!(c.hooks.post_apply, ["a"]);
        assert_eq!(c.debounce_ms, 500);
    }

    #[test]
    fn notifications_can_be_disabled() {
        assert!(
            !Config::parse("notifications = false")
                .unwrap()
                .notifications
        );
        assert!(err("notifications = 0").contains("`notifications`"));
    }

    #[test]
    fn on_unknown_setup_variants() {
        let p = |v: &str| {
            Config::parse(&format!("on_unknown_setup = \"{v}\""))
                .unwrap()
                .on_unknown_setup
        };
        assert_eq!(p("nothing"), OnUnknownSetup::Nothing);
        for preset in Preset::ALL {
            assert_eq!(
                p(&format!("preset:{preset}")),
                OnUnknownSetup::Preset(preset)
            );
            // The error message names every preset.
            assert!(err("on_unknown_setup = 1").contains(preset.name()));
        }
    }

    fn err(text: &str) -> String {
        Config::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn invalid_values_name_key_and_accepted_values() {
        let e = err("on_unknown_setup = \"popup\"");
        assert!(
            e.contains("`on_unknown_setup`")
                && e.contains("\"chooser\", \"nothing\" or \"preset:<name>\""),
            "{e}"
        );
        for bad in ["preset:", "preset:mirrored"] {
            let e = err(&format!("on_unknown_setup = \"{bad}\""));
            assert!(e.contains("preset:<name>"), "{e}");
        }
        let e = err("debounce_ms = -5");
        assert!(
            e.contains("`debounce_ms`") && e.contains("non-negative integer"),
            "{e}"
        );
        let e = err("tray = \"yes\"");
        assert!(e.contains("`tray`") && e.contains("true or false"), "{e}");
        let e = err("[restore]\nwindows = 1");
        assert!(e.contains("`restore.windows`"), "{e}");
        let e = err("[hooks]\npre_apply = [1]");
        assert!(
            e.contains("`hooks.pre_apply`") && e.contains("array of strings"),
            "{e}"
        );
        let e = err("confirm_timeout_s = 0");
        assert!(
            e.contains("`confirm_timeout_s`") && e.contains("at least 1"),
            "{e}"
        );
        let e = err("[hooks]\nhook_timeout_s = 0");
        assert!(
            e.contains("`hooks.hook_timeout_s`") && e.contains("at least 1"),
            "{e}"
        );
        let e = err("[hooks]\nhook_timeout_s = -1");
        assert!(
            e.contains("`hooks.hook_timeout_s`") && e.contains("at least 1"),
            "{e}"
        );
        let e = err("[restore]\nworkspaces = \"on\"");
        assert!(e.contains("`restore.workspaces`"), "{e}");
        let e = err("[restore]\nfocus = 0");
        assert!(e.contains("`restore.focus`"), "{e}");
        let e = err("hooks = 3");
        assert!(e.contains("`hooks`") && e.contains("a table"), "{e}");
    }

    #[test]
    fn zero_debounce_is_valid_and_minimum_timeouts_accepted() {
        let c =
            Config::parse("debounce_ms = 0\nconfirm_timeout_s = 1\n[hooks]\nhook_timeout_s = 1")
                .unwrap();
        assert_eq!(
            (c.debounce_ms, c.confirm_timeout_s, c.hooks.hook_timeout_s),
            (0, 1, 1)
        );
    }

    #[test]
    fn confirm_timeout_is_capped() {
        let c = Config::parse("confirm_timeout_s = 180").unwrap();
        assert_eq!(c.confirm_timeout_s, MAX_CONFIRM_TIMEOUT_S);
        for value in ["181", "600"] {
            let e = Config::parse(&format!("confirm_timeout_s = {value}"))
                .unwrap_err()
                .to_string();
            assert!(
                e.contains("`confirm_timeout_s`")
                    && e.contains(&format!("at most {MAX_CONFIRM_TIMEOUT_S}"))
                    && e.contains(value),
                "{e}"
            );
        }
    }

    #[test]
    fn syntax_error_is_reported() {
        assert!(matches!(
            Config::parse("tray = "),
            Err(ConfigError::Syntax(_))
        ));
    }
}
