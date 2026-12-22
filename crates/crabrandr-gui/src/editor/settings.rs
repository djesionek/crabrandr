//! The settings of one output (R-GUI-2): enabled, resolution, refresh rate, rotation,
//! reflection, scale and primary.
//!
//! Only what the output offers is listed, and [`Editor::edit`] ignores anything else. A
//! change of size leaves every other output where it is relative to the rest; the layout
//! is then moved as a whole to start at 0,0, as after a drag. Overlaps and gaps the change
//! makes are reported under the canvas like any other.

use std::{cmp::Reverse, fmt};

use crabrandr_core::model::{
    Mode, OutputConfig, OutputSettings, Position, Reflection, RefreshRate, RequestedMode, Rotation,
    Scale,
};
use iced::{
    Element, Length,
    widget::{Column, button, pick_list, row, text, toggler},
};

use super::{Editor, Input, Monitor, rect};
use crate::style;

/// The scale factors offered, each for both directions.
pub(super) const SCALES: [f64; 8] = [0.5, 0.75, 0.8, 1.0, 1.25, 1.5, 1.75, 2.0];
pub(super) const ROTATIONS: [Rotation; 4] = [
    Rotation::Normal,
    Rotation::Left,
    Rotation::Right,
    Rotation::Inverted,
];
const REFLECTIONS: [Reflection; 4] = [
    Reflection::Normal,
    Reflection::X,
    Reflection::Y,
    Reflection::Xy,
];

/// The size and scan type of a mode: what the resolution list offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
    pub interlaced: bool,
}

impl Resolution {
    fn of(mode: RequestedMode) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            interlaced: mode.interlaced,
        }
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scan = if self.interlaced { "i" } else { "" };
        write!(f, "{}x{}{scan}", self.width, self.height)
    }
}

/// A choice made in the panel. All but [`Edit::Select`] act on the selected output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// Which of the monitors, in the order they were loaded.
    Select(usize),
    Enabled(bool),
    Resolution(Resolution),
    /// `None` leaves the rate to the display system.
    Refresh(Option<RefreshRate>),
    Rotation(Rotation),
    Reflection(Reflection),
    Scale(Scale),
    Primary(bool),
}

/// An entry of a list: the value and how it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Choice<T> {
    value: T,
    label: String,
}

impl<T> fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// How a rate is written: two decimals, three where another of `rates` would read the
/// same (60.000 and 59.999 Hz).
pub(super) fn rate_label(rate: Option<RefreshRate>, rates: &[Option<RefreshRate>]) -> String {
    let Some(rate) = rate else {
        return "Automatic".to_owned();
    };
    let short = |rate: RefreshRate| format!("{:.2}", rate.hz());
    let clash = rates
        .iter()
        .flatten()
        .any(|&other| other != rate && short(other) == short(rate));
    if clash {
        format!("{:.3} Hz", rate.hz())
    } else {
        format!("{} Hz", short(rate))
    }
}

fn rotation_label(rotation: Rotation) -> String {
    match rotation {
        Rotation::Normal => "Normal",
        Rotation::Left => "Left",
        Rotation::Right => "Right",
        Rotation::Inverted => "Inverted",
    }
    .to_owned()
}

fn reflection_label(reflection: Reflection) -> String {
    match reflection {
        Reflection::Normal => "None",
        Reflection::X => "X axis",
        Reflection::Y => "Y axis",
        Reflection::Xy => "Both axes",
    }
    .to_owned()
}

pub(super) fn scale_label(scale: Scale) -> String {
    let factor = |f: f64| format!("{}", (f * 1000.0).round() / 1000.0);
    let (x, y) = (factor(scale.x.to_f64()), factor(scale.y.to_f64()));
    if scale.x == scale.y {
        x
    } else {
        format!("{x}x{y}")
    }
}

impl Monitor {
    pub(super) fn supports(
        &self,
        rotation: Rotation,
        reflection: Reflection,
        scale: Scale,
    ) -> bool {
        self.capabilities
            .as_ref()
            .is_none_or(|able| able.supports(rotation, reflection, scale != Scale::ONE))
    }

    /// Every mode, the preferred one included should the list not have it.
    fn offered(&self) -> impl Iterator<Item = Mode> + '_ {
        self.modes.iter().chain(&self.preferred_mode).copied()
    }

    /// The mode an output is turned on with: the preferred one, else the best one listed,
    /// ranked as the presets rank them.
    pub(super) fn default_mode(&self) -> Option<Mode> {
        self.preferred_mode.or_else(|| {
            self.modes.iter().copied().max_by_key(|mode| {
                let area = u64::from(mode.width) * u64::from(mode.height);
                (!mode.interlaced, area, mode.width, mode.refresh)
            })
        })
    }

    /// The resolutions, largest first.
    pub(super) fn resolutions(&self) -> Vec<Resolution> {
        let mut all: Vec<Resolution> = self
            .offered()
            .map(|mode| Resolution::of(mode.into()))
            .collect();
        all.sort_by_key(|r| {
            let area = u64::from(r.width) * u64::from(r.height);
            (Reverse(area), Reverse(r.width), r.interlaced)
        });
        all.dedup();
        all
    }

    /// The rates of a resolution, highest first; `None` for a mode without one.
    pub(super) fn rates(&self, resolution: Resolution) -> Vec<Option<RefreshRate>> {
        let mut rates: Vec<Option<RefreshRate>> = self
            .offered()
            .filter(|&mode| Resolution::of(mode.into()) == resolution)
            .map(|mode| mode.refresh)
            .collect();
        rates.sort_by_key(|&rate| Reverse(rate));
        rates.dedup();
        rates
    }

    /// The mode for a newly chosen resolution: at the rate it had if that is offered, else
    /// the preferred mode's if it has this size, else the highest.
    pub(super) fn at(
        &self,
        resolution: Resolution,
        had: Option<RefreshRate>,
    ) -> Option<RequestedMode> {
        let rates = self.rates(resolution);
        let preferred = self
            .preferred_mode
            .filter(|&mode| Resolution::of(mode.into()) == resolution)
            .map(|mode| mode.refresh);
        let refresh = if rates.contains(&had) {
            had
        } else {
            preferred.or_else(|| rates.first().copied())?
        };
        Some(RequestedMode {
            width: resolution.width,
            height: resolution.height,
            refresh,
            interlaced: resolution.interlaced,
        })
    }

    pub(super) fn rotations(&self, settings: &OutputSettings) -> Vec<Rotation> {
        ROTATIONS
            .into_iter()
            .filter(|&r| self.supports(r, settings.reflection, settings.scale))
            .collect()
    }

    pub(super) fn reflections(&self, settings: &OutputSettings) -> Vec<Reflection> {
        REFLECTIONS
            .into_iter()
            .filter(|&r| self.supports(settings.rotation, r, settings.scale))
            .collect()
    }

    /// The usual factors the output supports.
    fn usual_scales(&self, settings: &OutputSettings) -> Vec<Scale> {
        SCALES
            .into_iter()
            .filter_map(|factor| Scale::uniform(factor).ok())
            .filter(|&s| self.supports(settings.rotation, settings.reflection, s))
            .collect()
    }

    /// The scale the list shows as current: a usual factor the current scale is within
    /// 1/65536 of on both axes (what a round trip through RandR's fixed point may leave),
    /// else the current scale itself.
    pub(super) fn shown_scale(&self, settings: &OutputSettings) -> Scale {
        let near = |a: u32, b: u32| a.abs_diff(b) <= 1;
        self.usual_scales(settings)
            .into_iter()
            .find(|s| {
                near(s.x.to_fixed(), settings.scale.x.to_fixed())
                    && near(s.y.to_fixed(), settings.scale.y.to_fixed())
            })
            .unwrap_or(settings.scale)
    }

    /// The usual factors, and the current one if it is none of them.
    pub(super) fn scales(&self, settings: &OutputSettings) -> Vec<Scale> {
        let mut scales = self.usual_scales(settings);
        let shown = self.shown_scale(settings);
        if !scales.contains(&shown) {
            scales.push(shown);
            scales.sort_by_key(|s| (s.x, s.y));
        }
        scales
    }
}

impl Editor {
    fn selected(&self) -> Option<&Monitor> {
        self.monitors.get(self.selected)
    }

    /// The selected output and its settings, if it is enabled.
    fn settable(&self) -> Option<(&Monitor, &OutputSettings)> {
        let monitor = self.selected()?;
        Some((monitor, monitor.config.settings()?))
    }

    /// Whether the selected output is the only one left on (R-X11-5).
    fn is_last_enabled(&self) -> bool {
        self.settable().is_some() && self.placed().0.len() == 1
    }

    /// Whether the selected output can be turned on or off.
    pub fn can_toggle(&self) -> bool {
        let Some(monitor) = self.selected() else {
            return false;
        };
        if monitor.config.is_enabled() {
            !self.is_last_enabled()
        } else {
            monitor.default_mode().is_some()
                && monitor.supports(Rotation::Normal, Reflection::Normal, Scale::ONE)
        }
    }

    /// Why the selected output cannot be turned on or off, if it cannot.
    pub(super) fn toggle_blocked(&self) -> Option<&'static str> {
        let monitor = self.selected()?;
        if self.can_toggle() {
            None
        } else if monitor.config.is_enabled() {
            Some("The last enabled output cannot be turned off.")
        } else if monitor.default_mode().is_none() {
            Some("This output offers no mode, so it cannot be turned on.")
        } else {
            Some("No CRTC can drive this output, so it cannot be turned on.")
        }
    }

    /// An output turned on goes to the right of all others, level with the rightmost one,
    /// so it covers none of them and does not start detached.
    fn enable(&self, mode: Mode) -> OutputSettings {
        let rects = self.placed().1;
        let edge = |to: i64| i32::try_from(to).unwrap_or(i32::MAX);
        OutputSettings {
            mode: mode.into(),
            position: Position {
                x: edge(rects.iter().map(|r| r.right()).max().unwrap_or(0)),
                y: edge(
                    rects
                        .iter()
                        .max_by_key(|r| (r.right(), Reverse(r.y)))
                        .map_or(0, |rightmost| rightmost.y),
                ),
            },
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary: false,
        }
    }

    /// The selected output's configuration after `edit`, or `None` if the edit is not one
    /// the panel offers.
    fn changed(&self, edit: Edit) -> Option<OutputConfig> {
        let monitor = self.selected()?;
        if let Edit::Enabled(on) = edit {
            if on == monitor.config.is_enabled() || !self.can_toggle() {
                return None;
            }
            return Some(if on {
                OutputConfig::Enabled(self.enable(monitor.default_mode()?))
            } else {
                OutputConfig::Disabled
            });
        }
        let mut settings = *monitor.config.settings()?;
        match edit {
            Edit::Select(_) | Edit::Enabled(_) => return None,
            Edit::Resolution(resolution) => {
                settings.mode = monitor.at(resolution, settings.mode.refresh)?;
            }
            Edit::Refresh(rate) => {
                let offered = monitor.rates(Resolution::of(settings.mode));
                settings.mode.refresh = offered.contains(&rate).then_some(rate)?;
            }
            Edit::Rotation(to) => {
                settings.rotation = monitor.rotations(&settings).contains(&to).then_some(to)?;
            }
            Edit::Reflection(to) => {
                settings.reflection = monitor.reflections(&settings).contains(&to).then_some(to)?;
            }
            Edit::Scale(to) => {
                settings.scale = monitor.scales(&settings).contains(&to).then_some(to)?;
            }
            Edit::Primary(primary) => settings.primary = primary,
        }
        Some(OutputConfig::Enabled(settings))
    }

    pub fn edit(&mut self, edit: Edit) {
        // A drag that never saw its release.
        self.update(Input::Release);
        if let Edit::Select(monitor) = edit {
            if monitor < self.monitors.len() {
                self.selected = monitor;
            }
            return;
        }
        let Some(config) = self.changed(edit) else {
            return;
        };
        let state = self.state();
        if edit == Edit::Primary(true) {
            for monitor in &mut self.monitors {
                if let OutputConfig::Enabled(settings) = &mut monitor.config {
                    settings.primary = false;
                }
            }
        }
        let before = self.selected().and_then(|m| m.config.settings()).map(rect);
        self.monitors[self.selected].config = config;
        // Only a change of what is covered moves the layout.
        if before != config.settings().map(rect) {
            self.normalize();
        }
        self.step(state, Some(self.selected));
    }

    /// One button per connected output, the disabled ones too: the canvas shows no output
    /// that is off, and of mirrored ones only one can be pressed there.
    pub fn outputs(&self) -> Element<'_, Edit> {
        row(self.monitors.iter().enumerate().map(|(i, monitor)| {
            let mut name = monitor.connector.to_string();
            if !monitor.config.is_enabled() {
                name.push_str(" (off)");
            }
            button(text(name).size(style::SMALL))
                .padding([3, 10])
                .style(style::tab(i == self.selected))
                .on_press(Edit::Select(i))
                .into()
        }))
        .spacing(style::GAP)
        .wrap()
        .vertical_spacing(style::TIGHT)
        .into()
    }

    /// The settings of the selected output: its name and whether it is enabled, then one
    /// row each.
    pub fn settings(&self) -> Element<'_, Edit> {
        let mut panel = Column::new().spacing(style::GAP + 2.0);
        let Some(monitor) = self.selected() else {
            return panel.into();
        };
        panel = panel.push(
            row![
                text(monitor.connector.as_str())
                    .size(style::TITLE)
                    .font(style::BOLD)
                    .width(Length::Fill),
                text("Enabled").size(style::SMALL).style(style::muted),
                toggler(monitor.config.is_enabled())
                    .size(SWITCH)
                    .style(style::switch)
                    .on_toggle_maybe(self.can_toggle().then_some(Edit::Enabled)),
            ]
            .spacing(style::GAP)
            .align_y(iced::Center),
        );
        if let Some(reason) = self.toggle_blocked() {
            panel = panel.push(text(reason).size(style::SMALL).style(style::reason));
        }
        let Some(current) = monitor.config.settings() else {
            return panel.into();
        };
        let resolution = Resolution::of(current.mode);
        let rates = monitor.rates(resolution);
        panel
            .push(list(
                "Resolution",
                monitor.resolutions(),
                resolution,
                |r| r.to_string(),
                Edit::Resolution,
            ))
            .push(list(
                "Rate",
                rates.clone(),
                current.mode.refresh,
                move |rate| rate_label(rate, &rates),
                Edit::Refresh,
            ))
            .push(list(
                "Rotation",
                monitor.rotations(current),
                current.rotation,
                rotation_label,
                Edit::Rotation,
            ))
            .push(list(
                "Reflection",
                monitor.reflections(current),
                current.reflection,
                reflection_label,
                Edit::Reflection,
            ))
            .push(list(
                "Scale",
                monitor.scales(current),
                monitor.shown_scale(current),
                scale_label,
                Edit::Scale,
            ))
            .push(
                row![
                    text("Primary output")
                        .size(style::BODY)
                        .style(style::muted)
                        .width(Length::Fill),
                    toggler(current.primary)
                        .size(SWITCH)
                        .style(style::switch)
                        .on_toggle(Edit::Primary),
                ]
                .spacing(style::GAP)
                .align_y(iced::Center),
            )
            .into()
    }
}

/// The height of a switch.
const SWITCH: f32 = 20.0;
/// The room for the names of the settings, so that the lists line up.
const NAMES: f32 = 80.0;

/// A named drop-down list showing `current`.
fn list<'a, T: Clone + PartialEq + 'a>(
    name: &'a str,
    values: Vec<T>,
    current: T,
    label: impl Fn(T) -> String,
    edit: impl Fn(T) -> Edit + 'a,
) -> Element<'a, Edit> {
    let choice = |value: T| Choice {
        label: label(value.clone()),
        value,
    };
    let selected = choice(current);
    let choices: Vec<Choice<T>> = values.into_iter().map(choice).collect();
    row![
        text(name)
            .size(style::BODY)
            .style(style::muted)
            .width(NAMES),
        pick_list(choices, Some(selected), move |c: Choice<T>| edit(c.value))
            .text_size(style::BODY)
            .style(style::list)
            .menu_style(style::list_menu)
            .width(Length::Fill),
    ]
    .spacing(style::GAP)
    .align_y(iced::Center)
    .into()
}
