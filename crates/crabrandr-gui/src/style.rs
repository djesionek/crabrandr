//! How the windows look: colours, spacing, text sizes and the styles made of them, in light
//! and dark. A view takes everything of the kind from here and holds no colour of its own.
//!
//! The theme is only asked whether it is dark ([`of`]); it stays the system's choice
//! ([`crate::app`]). Every text colour has a contrast of at least 4.5:1 on what it is
//! written on, which the tests check for each pair in use ([`Palette::texts`]).

use iced::{
    Background, Border, Color, Font, Theme, border, font,
    widget::{
        button, checkbox, container, overlay::menu, pick_list, scrollable, text, text_input,
        toggler,
    },
};

/// The space around a bar's or panel's content.
pub const PAD: f32 = 12.0;
/// The space between two things side by side or below each other.
pub const GAP: f32 = 8.0;
/// The space between the parts of one thing.
pub const TIGHT: f32 = 4.0;
/// How round the corners are.
pub const RADIUS: f32 = 6.0;

/// The name of what a window or panel is about.
pub const TITLE: f32 = 16.0;
/// Controls and what they are called.
pub const BODY: f32 = 14.0;
/// Hints, messages and marks.
pub const SMALL: f32 = 13.0;

pub const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..Font::DEFAULT
};

/// How serious a message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Warning,
    Error,
}

/// The colours of one appearance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// Behind everything, the canvas included.
    pub window: Color,
    /// Bars and panels.
    pub surface: Color,
    /// The line around a bar or panel.
    pub line: Color,
    /// The dots of the canvas.
    pub grid: Color,
    /// Buttons and lists, at rest and under the pointer.
    pub control: Color,
    pub control_hover: Color,
    pub control_line: Color,
    pub text: Color,
    /// Text that explains, and what cannot be used now.
    pub muted: Color,
    /// Marks the selected output and what is switched on.
    pub accent: Color,
    /// The one button that stands out, at rest and under the pointer.
    pub accent_fill: Color,
    pub accent_hover: Color,
    pub on_accent: Color,
    /// Behind what is selected.
    pub tint: Color,
    /// An output on the canvas.
    pub output: Color,
    pub output_line: Color,
    pub info: Color,
    pub info_tint: Color,
    pub good: Color,
    pub good_tint: Color,
    pub warning: Color,
    pub warning_tint: Color,
    pub danger: Color,
    pub danger_tint: Color,
}

const fn rgb(hex: u32) -> Color {
    const fn part(hex: u32, shift: u32) -> f32 {
        ((hex >> shift) & 0xff) as f32 / 255.0
    }
    Color {
        r: part(hex, 16),
        g: part(hex, 8),
        b: part(hex, 0),
        a: 1.0,
    }
}

pub const DARK: Palette = Palette {
    window: rgb(0x191b21),
    surface: rgb(0x20232b),
    line: rgb(0x2f333e),
    grid: rgb(0x343946),
    control: rgb(0x2c303a),
    control_hover: rgb(0x383d4a),
    control_line: rgb(0x4a5060),
    text: rgb(0xf0f1f4),
    muted: rgb(0xa9aebb),
    accent: rgb(0x5b8def),
    accent_fill: rgb(0x3568cf),
    accent_hover: rgb(0x2c5ab8),
    on_accent: rgb(0xffffff),
    tint: rgb(0x263a5e),
    output: rgb(0x2f3543),
    output_line: rgb(0x69718a),
    info: rgb(0x8fb3f7),
    info_tint: rgb(0x262d3b),
    good: rgb(0x7fd6a4),
    good_tint: rgb(0x22392f),
    warning: rgb(0xf2c063),
    warning_tint: rgb(0x3b3221),
    danger: rgb(0xff8a80),
    danger_tint: rgb(0x452629),
};

pub const LIGHT: Palette = Palette {
    window: rgb(0xf3f4f7),
    surface: rgb(0xffffff),
    line: rgb(0xd5d9e2),
    grid: rgb(0xc9ced9),
    control: rgb(0xeceef3),
    control_hover: rgb(0xdde1ea),
    control_line: rgb(0xb4bac8),
    text: rgb(0x1b1e26),
    muted: rgb(0x555b6b),
    accent: rgb(0x2f66d0),
    accent_fill: rgb(0x2f66d0),
    accent_hover: rgb(0x2554b0),
    on_accent: rgb(0xffffff),
    tint: rgb(0xd5e2fb),
    output: rgb(0xdfe3ec),
    output_line: rgb(0x8089a0),
    info: rgb(0x2b5dbf),
    info_tint: rgb(0xe6ecf8),
    good: rgb(0x1c6640),
    good_tint: rgb(0xdcf2e5),
    warning: rgb(0x7d4a00),
    warning_tint: rgb(0xfdefd2),
    danger: rgb(0xb3261e),
    danger_tint: rgb(0xfbe1df),
};

/// The colours for `theme`.
pub fn of(theme: &Theme) -> &'static Palette {
    if theme.extended_palette().is_dark {
        &DARK
    } else {
        &LIGHT
    }
}

impl Palette {
    /// The colour of a message's mark, and what is behind the message.
    pub fn tone(&self, tone: Tone) -> (Color, Color) {
        match tone {
            Tone::Info => (self.info, self.info_tint),
            Tone::Good => (self.good, self.good_tint),
            Tone::Warning => (self.warning, self.warning_tint),
            Tone::Error => (self.danger, self.danger_tint),
        }
    }

    /// The fill and the line of an output in a drawing of the chooser; `internal` for the
    /// laptop's panel, `selected` for the row in the accent colour.
    pub fn tile(&self, selected: bool, internal: bool) -> (Color, Color) {
        match (selected, internal) {
            (false, false) => (self.output, self.output_line),
            (false, true) => (self.muted, self.muted),
            (true, false) => (self.accent_hover, self.on_accent),
            (true, true) => (self.on_accent, self.on_accent),
        }
    }

    /// Laid over the part two outputs share.
    pub fn overlap(&self) -> Color {
        Color {
            a: 0.36,
            ..self.danger
        }
    }

    /// Every text colour with what it is written on, by name.
    pub fn texts(&self) -> Vec<(&'static str, Color, Color)> {
        let shared = |under| over(self.overlap(), under);
        vec![
            ("text on the window", self.text, self.window),
            ("text on a panel", self.text, self.surface),
            ("hint on the window", self.muted, self.window),
            ("name of a setting", self.muted, self.surface),
            ("button", self.text, self.control),
            ("button under the pointer", self.text, self.control_hover),
            ("button that cannot be used", self.muted, self.control),
            ("Apply", self.on_accent, self.accent_fill),
            ("Apply under the pointer", self.on_accent, self.accent_hover),
            ("selected output or entry", self.text, self.tint),
            ("resolution, selected", self.muted_on_output(), self.tint),
            ("output", self.text, self.output),
            ("resolution", self.muted_on_output(), self.output),
            ("name over an overlap", self.text, shared(self.output)),
            (
                "name over an overlap, selected",
                self.text,
                shared(self.tint),
            ),
            (
                "resolution over an overlap",
                self.muted_on_output(),
                shared(self.output),
            ),
            (
                "resolution over an overlap, selected",
                self.muted_on_output(),
                shared(self.tint),
            ),
            ("typed text", self.text, self.window),
            ("typed text, marked", self.text, self.tint),
            ("example in a text field", self.muted, self.window),
            ("text field that cannot be used", self.muted, self.control),
            ("Primary badge", self.on_accent, self.accent_fill),
            ("message", self.text, self.info_tint),
            ("good news", self.text, self.good_tint),
            ("warning", self.text, self.warning_tint),
            ("error", self.text, self.danger_tint),
            ("mark of a message", self.info, self.info_tint),
            ("mark of good news", self.good, self.good_tint),
            ("mark of a warning", self.warning, self.warning_tint),
            ("mark of an error", self.danger, self.danger_tint),
            ("reason on a panel", self.warning, self.surface),
            ("hint on a panel", self.muted, self.surface),
            ("button that removes", self.danger, self.surface),
            (
                "button that removes, under the pointer",
                self.text,
                self.danger_tint,
            ),
        ]
    }

    /// The lines under an output's name. The fills there leave less room than a panel for
    /// a colour between them and the text.
    pub fn muted_on_output(&self) -> Color {
        Color {
            a: 1.0,
            ..mix(self.text, self.muted, 0.3)
        }
    }
}

fn mix(a: Color, b: Color, part: f32) -> Color {
    over(Color { a: part, ..b }, a)
}

/// What is seen where `top` lies on the opaque `under`.
fn over(top: Color, under: Color) -> Color {
    let part = |top: f32, under: f32, a: f32| top * a + under * (1.0 - a);
    Color {
        r: part(top.r, under.r, top.a),
        g: part(top.g, under.g, top.a),
        b: part(top.b, under.b, top.a),
        a: 1.0,
    }
}

fn outlined(line: Color) -> Border {
    border::rounded(RADIUS).width(1).color(line)
}

/// The whole window, for [`iced::Application::style`]: a widget filling it with a colour
/// is filled anew for every frame of a drag, on top of the clearing that this colours.
pub fn window(theme: &Theme) -> iced::theme::Style {
    let colors = of(theme);
    iced::theme::Style {
        background_color: colors.window,
        text_color: colors.text,
    }
}

/// A bar or panel at the edge of the window.
pub fn surface(theme: &Theme) -> container::Style {
    let colors = of(theme);
    container::Style {
        text_color: Some(colors.text),
        ..container::background(colors.surface)
    }
}

/// The bar while a trial runs.
pub fn trial(theme: &Theme) -> container::Style {
    let colors = of(theme);
    container::Style {
        text_color: Some(colors.text),
        ..container::background(colors.tint)
    }
}

/// A row of the chooser.
pub fn entry(selected: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let colors = of(theme);
        let (fill, text, line) = if selected {
            (colors.accent_fill, colors.on_accent, colors.accent_fill)
        } else {
            (colors.surface, colors.text, colors.line)
        };
        container::Style {
            text_color: Some(text),
            border: outlined(line),
            ..container::background(fill)
        }
    }
}

/// One thing of a list, or a box above the window; `marked` for the one that stands out.
pub fn panel(marked: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let colors = of(theme);
        let line = if marked { colors.accent } else { colors.line };
        container::Style {
            text_color: Some(colors.text),
            border: outlined(line),
            ..container::background(colors.surface)
        }
    }
}

/// A line between two parts of the window.
pub fn line(theme: &Theme) -> container::Style {
    container::background(of(theme).line)
}

/// A short state in a pill.
pub fn chip(tone: Tone) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let (_, tint) = of(theme).tone(tone);
        container::Style {
            text_color: Some(of(theme).text),
            border: border::rounded(99),
            ..container::background(tint)
        }
    }
}

/// A message.
pub fn message(tone: Tone) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let (_, tint) = of(theme).tone(tone);
        container::Style {
            text_color: Some(of(theme).text),
            border: border::rounded(RADIUS),
            ..container::background(tint)
        }
    }
}

/// The mark before a message or in a chip.
pub fn mark(tone: Tone) -> impl Fn(&Theme) -> text::Style {
    move |theme| text::Style {
        color: Some(of(theme).tone(tone).0),
    }
}

pub fn muted(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(of(theme).muted),
    }
}

/// Why something cannot be done, on a panel.
pub fn reason(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(of(theme).warning),
    }
}

fn filled(fill: Color, text_color: Color, border: Border) -> button::Style {
    button::Style {
        background: Some(Background::Color(fill)),
        text_color,
        border,
        ..button::Style::default()
    }
}

/// A button.
pub fn secondary(theme: &Theme, status: button::Status) -> button::Style {
    let colors = of(theme);
    let (fill, text) = match status {
        button::Status::Active => (colors.control, colors.text),
        button::Status::Hovered | button::Status::Pressed => (colors.control_hover, colors.text),
        button::Status::Disabled => (colors.control, colors.muted),
    };
    filled(fill, text, outlined(colors.line))
}

/// The one button of a view that stands out.
pub fn primary(theme: &Theme, status: button::Status) -> button::Style {
    let colors = of(theme);
    let fill = match status {
        button::Status::Active => colors.accent_fill,
        button::Status::Hovered | button::Status::Pressed => colors.accent_hover,
        button::Status::Disabled => return secondary(theme, status),
    };
    filled(fill, colors.on_accent, outlined(fill))
}

/// A button that removes something for good.
pub fn destructive(theme: &Theme, status: button::Status) -> button::Style {
    let colors = of(theme);
    let (fill, text) = match status {
        button::Status::Active => (colors.surface, colors.danger),
        button::Status::Hovered | button::Status::Pressed => (colors.danger_tint, colors.text),
        button::Status::Disabled => return secondary(theme, status),
    };
    filled(fill, text, outlined(colors.line))
}

/// A box to tick.
pub fn check(theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let colors = of(theme);
    let (ticked, disabled) = match status {
        checkbox::Status::Active { is_checked } | checkbox::Status::Hovered { is_checked } => {
            (is_checked, false)
        }
        checkbox::Status::Disabled { is_checked } => (is_checked, true),
    };
    let (fill, line, label) = match (disabled, ticked) {
        (true, _) => (colors.control, colors.control_line, colors.muted),
        (false, true) => (colors.accent_fill, colors.accent_fill, colors.text),
        (false, false) => (colors.window, colors.muted, colors.text),
    };
    checkbox::Style {
        background: fill.into(),
        icon_color: if disabled {
            colors.muted
        } else {
            colors.on_accent
        },
        border: border::rounded(TIGHT).width(1).color(line),
        text_color: Some(label),
    }
}

/// One of several of which one is selected.
pub fn tab(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let colors = of(theme);
        if selected {
            filled(colors.tint, colors.text, outlined(colors.accent))
        } else {
            secondary(theme, status)
        }
    }
}

pub fn switch(theme: &Theme, status: toggler::Status) -> toggler::Style {
    let colors = of(theme);
    let (toggler::Status::Active { is_toggled }
    | toggler::Status::Hovered { is_toggled }
    | toggler::Status::Disabled { is_toggled }) = status;
    let disabled = matches!(status, toggler::Status::Disabled { .. });
    let (track, edge, knob) = match (disabled, is_toggled) {
        (true, true) => (colors.tint, colors.control_line, colors.muted),
        (true, false) => (colors.control, colors.control_line, colors.control_line),
        (false, true) => (colors.accent, colors.accent, colors.on_accent),
        (false, false) => (colors.control, colors.muted, colors.muted),
    };
    toggler::Style {
        background: track.into(),
        background_border_width: 1.0,
        background_border_color: edge,
        foreground: knob.into(),
        foreground_border_width: 0.0,
        foreground_border_color: Color::TRANSPARENT,
        text_color: None,
        border_radius: None,
        padding_ratio: 0.15,
    }
}

pub fn list(theme: &Theme, status: pick_list::Status) -> pick_list::Style {
    let colors = of(theme);
    let (fill, line) = match status {
        pick_list::Status::Active => (colors.control, colors.control_line),
        pick_list::Status::Hovered => (colors.control_hover, colors.control_line),
        pick_list::Status::Opened { .. } => (colors.control, colors.accent),
    };
    pick_list::Style {
        text_color: colors.text,
        placeholder_color: colors.muted,
        handle_color: colors.muted,
        background: fill.into(),
        border: outlined(line),
    }
}

/// A text field on a panel.
pub fn input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let colors = of(theme);
    let (fill, line, value) = match status {
        text_input::Status::Active => (colors.window, colors.control_line, colors.text),
        text_input::Status::Hovered => (colors.window, colors.muted, colors.text),
        text_input::Status::Focused { .. } => (colors.window, colors.accent, colors.text),
        text_input::Status::Disabled => (colors.control, colors.control_line, colors.muted),
    };
    text_input::Style {
        background: fill.into(),
        border: outlined(line),
        icon: colors.muted,
        placeholder: colors.muted,
        value,
        selection: colors.tint,
    }
}

/// What a [`list`] opens.
pub fn list_menu(theme: &Theme) -> menu::Style {
    let colors = of(theme);
    menu::Style {
        background: colors.control.into(),
        border: outlined(colors.control_line),
        text_color: colors.text,
        selected_text_color: colors.text,
        selected_background: colors.tint.into(),
        ..menu::default(theme)
    }
}

pub fn scroll(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let colors = of(theme);
    let rail = |held: bool| scrollable::Rail {
        background: None,
        border: Border::default(),
        scroller: scrollable::Scroller {
            background: if held {
                colors.muted.into()
            } else {
                colors.control_line.into()
            },
            border: border::rounded(RADIUS),
        },
    };
    let held = match status {
        scrollable::Status::Active { .. } => false,
        scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered: held,
            ..
        }
        | scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged: held,
            ..
        } => held,
    };
    scrollable::Style {
        vertical_rail: rail(held),
        horizontal_rail: rail(false),
        ..scrollable::default(theme, status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_text_can_be_read_in_both_themes() {
        for (name, palette) in [("dark", DARK), ("light", LIGHT)] {
            for (what, text, under) in palette.texts() {
                let contrast = text.relative_contrast(under);
                assert!(contrast >= 4.5, "{name}, {what}: {contrast:.2}");
            }
        }
    }

    #[test]
    fn a_text_field_can_be_read_in_every_state() {
        use text_input::Status;
        for theme in [Theme::Dark, Theme::Light] {
            for status in [
                Status::Active,
                Status::Hovered,
                Status::Focused { is_hovered: false },
                Status::Disabled,
            ] {
                let field = input(&theme, status);
                let Background::Color(fill) = field.background else {
                    panic!("{field:?}");
                };
                for (what, text, under) in [
                    ("typed", field.value, fill),
                    ("marked", field.value, field.selection),
                    ("example", field.placeholder, fill),
                ] {
                    let contrast = text.relative_contrast(under);
                    assert!(
                        contrast >= 4.5,
                        "{theme:?}, {status:?}, {what}: {contrast:.2}"
                    );
                }
            }
        }
    }

    /// What marks a state without text needs 3:1 against what it lies on.
    #[test]
    fn the_marks_on_the_canvas_are_told_apart_in_both_themes() {
        for (name, colors) in [("dark", DARK), ("light", LIGHT)] {
            for (what, mark) in [
                ("selected", colors.accent),
                ("flagged", colors.danger),
                ("output", colors.output_line),
            ] {
                let contrast = mark.relative_contrast(colors.window);
                assert!(contrast >= 3.0, "{name}, {what}: {contrast:.2}");
            }
        }
    }

    #[test]
    fn the_internal_panel_is_told_from_the_others_in_every_row() {
        for (name, colors) in [("dark", DARK), ("light", LIGHT)] {
            for (selected, row) in [(false, colors.surface), (true, colors.accent_fill)] {
                let (internal, _) = colors.tile(selected, true);
                let (external, _) = colors.tile(selected, false);
                for (what, under) in [("the other fill", external), ("the row", row)] {
                    let contrast = internal.relative_contrast(under);
                    assert!(
                        contrast >= 3.0,
                        "{name}, selected: {selected}, {what}: {contrast:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_colours_follow_the_theme() {
        assert_eq!(of(&Theme::Dark), &DARK);
        assert_eq!(of(&Theme::Light), &LIGHT);
    }
}
