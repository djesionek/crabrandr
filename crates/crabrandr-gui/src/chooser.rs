//! The chooser popup (R-CHO-2): the matching profiles, the presets and "open editor", picked
//! with the arrow or number keys and Enter. Escape or closing the window changes nothing.
//!
//! [`Chooser::update`] decides what a message does and answers with an [`Effect`]; nothing
//! else applies, saves or starts anything. A chosen layout is applied through the
//! [`Session`] with saving asked for, as the CLI does (R-CHO-4, R-PROF-7).
//!
//! # The size of the window
//!
//! The window is as large as what it shows ([`Chooser::size`]). The list is therefore read
//! before the window opens, on a thread of its own; only one that takes longer than
//! [`LIST_WAIT`] lets the window open without it, to be resized once it arrives.
//!
//! # Floating and centred under i3
//!
//! i3 floats a window whose size hints give the same minimum and maximum size, and centres a
//! floating window that asks for no position. [`window_settings`] asks for exactly that, so
//! no i3 configuration is needed.
//!
//! i3 opens it on the focused output, which can be the laptop's panel while the lid is
//! closed. It is then moved, once open, to the middle of a monitor that can be seen
//! ([`spot`]); i3 takes the focus along.

use std::{
    process::Stdio,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use anyhow::Context;
use crabrandr::{cli::Current, client::ApplyOutcome, engine::LayoutSource};
use crabrandr_core::{
    model::{Fingerprint, Layout, MonitorId},
    preset::{Preset, generate, generate_all},
    store::ProfileStore,
};
use iced::{
    Application, Element, Length, Point, Program, Size, Subscription, Task, Theme,
    futures::channel::oneshot,
    keyboard::{self, Key as Pressed, key::Named},
    system,
    theme::Mode as Appearance,
    widget::{Column, Space, canvas, column, container, row, scrollable, text},
    window,
};

use crate::{
    app::theme_of,
    geometry::Rect,
    icon, repaint, screen,
    session::Session,
    style::{self, Tone},
    tray::menu,
};

/// The most rows shown at once. A longer list scrolls with the selection.
const ROWS: usize = 10;

/// The rows a short screen has to have room for, else the popup is drawn smaller.
const LEAST_ROWS: usize = 3;

/// The height kept free for messages, which may arrive once the window is open: where the
/// screen is short of it, fewer rows are shown.
const MESSAGE_ROOM: f32 = 120.0;

/// The width of the window, in logical pixels.
const WIDTH: f32 = 420.0;
/// Its height while there is no list to fit it to.
const UNLISTED: f32 = 420.0;
/// The height of a row of the list.
const ROW: f32 = 38.0;
/// The height of a line beside the rows: what is said of the list, and the key hint.
const LINE: f32 = 20.0;
/// The room for a row's drawing.
const TILES: Size = Size::new(56.0, 28.0);
/// The most room the errors, notices and warnings take; more of them scroll.
const MESSAGES: f32 = 200.0;
/// The height of a line of a message, and how many characters are taken to go on it: an
/// estimate, on the low side, as a message that turns out longer scrolls.
const MESSAGE_LINE: f32 = 17.0;
const MESSAGE_CHARS: usize = 50;
/// How long the window waits for the list before it opens without it.
const LIST_WAIT: Duration = Duration::from_millis(200);

/// One entry of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A saved profile for the setup connected now.
    Profile(String),
    Preset(Preset),
    Editor,
}

impl Item {
    pub fn label(&self) -> String {
        match self {
            Self::Profile(name) => format!("Profile: {name}"),
            Self::Preset(preset) => match preset {
                Preset::ExtendRight => "Extend right",
                Preset::ExtendLeft => "Extend left",
                Preset::ExtendAbove => "Extend above",
                Preset::Mirror => "Mirror",
                Preset::ExternalOnly => "External only",
                Preset::InternalOnly => "Internal only",
            }
            .to_owned(),
            Self::Editor => "Open editor".to_owned(),
        }
    }
}

/// What a layout covers: the part of the screen of each enabled output.
pub type Drawing = Vec<Drawn>;

/// One output of a [`Drawing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawn {
    pub area: Rect,
    /// It is the laptop's built-in panel (R-PROF-8), which the drawing fills differently.
    pub internal: bool,
}

/// The drawing of `layout`, in which the monitors of `panels` are built-in panels.
fn drawing(layout: &Layout, panels: &[MonitorId]) -> Drawing {
    layout
        .outputs
        .iter()
        .filter_map(|(monitor, config)| Some((monitor, config.settings()?)))
        .map(|(monitor, settings)| {
            let (w, h) = settings.footprint();
            Drawn {
                area: Rect {
                    x: settings.position.x.into(),
                    y: settings.position.y.into(),
                    w,
                    h,
                },
                internal: panels.contains(monitor),
            }
        })
        .collect()
}

/// What there is to choose from, and what the user should know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choices {
    pub items: Vec<Item>,
    /// The arrangement each entry results in, in the order of `items`; empty where none is
    /// known.
    pub drawings: Vec<Drawing>,
    pub notices: Vec<String>,
    /// The setup the list was made for.
    pub setup: Fingerprint,
}

/// The connected setup, read now.
pub(crate) fn current(session: &Session) -> anyhow::Result<Current> {
    let backend = (session.connect)()?;
    Current::read(
        backend.as_ref(),
        (session.lid)(),
        session.settings.lid_aware,
    )
}

/// The profiles of the connected setup, the preferred one first (R-PROF-9) and the others
/// by name, then the presets that apply to it, then the editor. Reads only.
pub fn choices(session: &Session) -> anyhow::Result<Choices> {
    let current = current(session)?;
    let store = ProfileStore::new(&session.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let fingerprint = &current.fingerprint.fingerprint;
    let found = store.match_setup(profiles.items.iter().map(|s| &s.value), fingerprint);
    let preferred = found.profile.map(|profile| profile.name.as_str());
    let mut matching: Vec<_> = profiles
        .items
        .iter()
        .map(|stored| &stored.value)
        .filter(|profile| profile.fingerprint == *fingerprint)
        .collect();
    // Enter takes the first entry: it must not undo the user's choice.
    matching.sort_by_key(|profile| Some(profile.name.as_str()) != preferred);
    let monitors = current.preset_monitors();
    let panels: Vec<MonitorId> = monitors
        .iter()
        .filter(|monitor| monitor.internal)
        .map(|monitor| monitor.monitor.clone())
        .collect();
    let (mut items, mut drawings): (Vec<Item>, Vec<Drawing>) = matching
        .into_iter()
        .map(|profile| {
            (
                Item::Profile(profile.name.clone()),
                drawing(&profile.layout, &panels),
            )
        })
        .unzip();
    for (preset, layout) in generate_all(&monitors, (session.lid)()) {
        if let Ok(layout) = layout {
            items.push(Item::Preset(preset));
            drawings.push(drawing(&layout, &panels));
        }
    }
    items.push(Item::Editor);
    drawings.push(Drawing::new());
    let notices = profiles
        .problems
        .iter()
        .map(|(name, _)| format!("cannot read the profile file {name}.toml"))
        .chain(found.fallback.map(|fallback| fallback.to_string()))
        .collect();
    Ok(Choices {
        items,
        drawings,
        notices,
        setup: current.fingerprint.fingerprint,
    })
}

/// Applies a profile or a preset and saves it for the setup (R-CHO-4). A preset is made
/// from the monitors connected at this moment.
pub fn apply(session: &Session, item: &Item) -> anyhow::Result<ApplyOutcome> {
    let source = match item {
        Item::Profile(name) => LayoutSource::Profile(name.clone()),
        Item::Preset(preset) => {
            let monitors = current(session)?.preset_monitors();
            let layout = generate(*preset, &monitors, (session.lid)())
                .with_context(|| format!("cannot apply the preset `{preset}`"))?;
            LayoutSource::Layout(layout)
        }
        Item::Editor => anyhow::bail!("the editor is not a layout"),
    };
    session.apply(source, true)
}

/// [`apply`] for a pick from a list made for `setup`: nothing is applied once the setup is
/// another one, as the choice was not made for it and would be saved as its profile.
pub(crate) fn apply_listed(
    session: &Session,
    item: &Item,
    setup: &Fingerprint,
) -> anyhow::Result<ApplyOutcome> {
    anyhow::ensure!(
        current(session)?.fingerprint.fingerprint == *setup,
        "the monitors or the lid changed since this list was made, so nothing was applied; \
         close the chooser and open it again"
    );
    apply(session, item)
}

/// A key the chooser acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    /// 1 to 9, the number in front of an entry.
    Number(u8),
    Enter,
    Escape,
}

/// The chooser's key for a keyboard event. Keys held with Ctrl, Alt or the logo key belong
/// to someone else, and a held Enter applies once.
fn key_of(event: keyboard::Event) -> Option<Key> {
    let keyboard::Event::KeyPressed {
        key,
        modified_key,
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    // Some layouts type the digits of the top row only with Shift: either form counts.
    let digit = |key: &Pressed| match key.as_ref() {
        Pressed::Character(c) => c.parse::<u8>().ok().filter(|n| (1..=9).contains(n)),
        _ => None,
    };
    if let Some(number) = digit(&modified_key).or_else(|| digit(&key)) {
        return Some(Key::Number(number));
    }
    match key {
        Pressed::Named(Named::ArrowUp) => Some(Key::Up),
        Pressed::Named(Named::ArrowDown) => Some(Key::Down),
        Pressed::Named(Named::Enter) if !repeat => Some(Key::Enter),
        Pressed::Named(Named::Escape) => Some(Key::Escape),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The answer to the listing at the start.
    Listed(Result<Choices, String>),
    Key(Key),
    /// The window manager asks the window to close.
    CloseRequested,
    Applied(Result<ApplyOutcome, String>),
    EditorStarted(Result<(), String>),
    AppearanceChanged(Appearance),
    /// The window is open: the window manager was asked to show it.
    Opened,
}

/// What [`Chooser::update`] asks to be done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Nothing,
    /// Apply this profile or preset.
    Apply(Item),
    OpenEditor,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Listing,
    Choosing,
    /// An apply or the start of the editor is under way; the window stays until it ends.
    Busy,
    /// Applied, with warnings to read before the window closes.
    Done(Vec<String>),
}

/// One row of the list as the window shows it.
struct Entry<'a> {
    /// The number key that selects it.
    number: Option<usize>,
    label: String,
    selected: bool,
    drawing: &'a [Drawn],
}

/// The text of the window, from top to bottom.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Screen {
    /// The heading or the list, always in view.
    pub head: Vec<String>,
    /// How many rows of the list are not shown above and below, when some are not.
    pub more: Option<String>,
    /// Errors, notices and warnings, as long as they are: cut off where the window's room
    /// for them ends.
    pub body: Vec<String>,
    /// The key hint, always in view.
    pub foot: Vec<String>,
}

impl Screen {
    /// All of it, one line each.
    pub fn lines(self) -> Vec<String> {
        let more = self.more.into_iter().collect();
        [self.head, more, self.body, self.foot].concat()
    }
}

#[derive(Debug)]
pub struct Chooser {
    phase: Phase,
    items: Vec<Item>,
    drawings: Vec<Drawing>,
    /// The most height the screen has room for.
    room: f32,
    /// The setup the list was made for; none before it, or when it could not be read.
    setup: Option<Fingerprint>,
    /// None when a number typed during the listing has no entry: Enter takes nothing.
    selected: Option<usize>,
    /// The arrows and numbers typed before the list was there, in order.
    queued: Vec<Key>,
    notices: Vec<String>,
    /// Why the last choice failed.
    error: Option<String>,
    appearance: Appearance,
}

impl Default for Chooser {
    fn default() -> Self {
        Self {
            phase: Phase::Listing,
            items: Vec::new(),
            drawings: Vec::new(),
            room: f32::INFINITY,
            setup: None,
            selected: Some(0),
            queued: Vec::new(),
            notices: Vec::new(),
            error: None,
            appearance: Appearance::None,
        }
    }
}

impl Chooser {
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// The entry Enter would take.
    pub fn selected(&self) -> Option<&Item> {
        self.items.get(self.selected?)
    }

    pub fn update(&mut self, message: Message) -> Effect {
        match message {
            Message::Listed(listed) => {
                self.phase = Phase::Choosing;
                match listed {
                    Ok(choices) => {
                        self.items = choices.items;
                        self.drawings = choices.drawings;
                        self.notices = choices.notices;
                        self.setup = Some(choices.setup);
                    }
                    // Without a list the editor is still on offer.
                    Err(error) => {
                        self.items = vec![Item::Editor];
                        self.drawings.clear();
                        self.error = Some(error);
                    }
                }
                self.selected = Some(0);
                for key in std::mem::take(&mut self.queued) {
                    match key {
                        // Meant for an entry which is not there: not for the one before.
                        Key::Number(number) => self.selected = self.index_of(number),
                        key => self.move_selection(key),
                    }
                }
                Effect::Nothing
            }
            Message::Key(key) => self.press(key),
            // Closing in the middle of an apply would cut it off.
            Message::CloseRequested if self.phase == Phase::Busy => Effect::Nothing,
            Message::CloseRequested => Effect::Close,
            Message::Applied(Ok(outcome)) if outcome.warnings.is_empty() => Effect::Close,
            Message::Applied(Ok(outcome)) => {
                self.phase = Phase::Done(outcome.warnings);
                Effect::Nothing
            }
            Message::EditorStarted(Ok(())) => Effect::Close,
            Message::Applied(Err(error)) | Message::EditorStarted(Err(error)) => {
                self.phase = Phase::Choosing;
                self.error = Some(error);
                Effect::Nothing
            }
            Message::AppearanceChanged(appearance) => {
                self.appearance = appearance;
                Effect::Nothing
            }
            Message::Opened => Effect::Nothing,
        }
    }

    /// Where the entry with this number in front of it is.
    fn index_of(&self, number: u8) -> Option<usize> {
        let index = usize::from(number).checked_sub(1)?;
        (index < self.items.len()).then_some(index)
    }

    fn press(&mut self, key: Key) -> Effect {
        match (&self.phase, key) {
            (Phase::Busy, _) => {}
            (_, Key::Escape) | (Phase::Done(_), Key::Enter) => return Effect::Close,
            // Typed ahead of the list: kept for when it arrives. Enter is not: nothing is
            // applied which the user has not seen.
            (Phase::Listing, Key::Up | Key::Down | Key::Number(_)) => self.queued.push(key),
            (Phase::Choosing, Key::Up | Key::Down | Key::Number(_)) => self.move_selection(key),
            (Phase::Choosing, Key::Enter) => {
                if let Some(item) = self.selected().cloned() {
                    self.phase = Phase::Busy;
                    self.error = None;
                    return match item {
                        Item::Editor => Effect::OpenEditor,
                        item => Effect::Apply(item),
                    };
                }
            }
            _ => {}
        }
        Effect::Nothing
    }

    /// What an arrow or a number does to the selection.
    fn move_selection(&mut self, key: Key) {
        match key {
            Key::Up => {
                let last = self.items.len().saturating_sub(1);
                let above = self.selected.and_then(|index| index.checked_sub(1));
                self.selected = Some(above.unwrap_or(last));
            }
            Key::Down => {
                let below = self.selected.map_or(0, |index| index + 1);
                self.selected = Some(below % self.items.len().max(1));
            }
            Key::Number(number) => self.selected = self.index_of(number).or(self.selected),
            Key::Enter | Key::Escape => {}
        }
    }

    pub fn theme(&self) -> Theme {
        theme_of(self.appearance)
    }

    /// The rows of the list that are shown; none before there is a list to choose from.
    fn rows(&self) -> impl Iterator<Item = Entry<'_>> {
        let choosing = matches!(self.phase, Phase::Choosing | Phase::Busy);
        let shown = self.shown_rows();
        let first = first_row(self.selected.unwrap_or(0), self.items.len(), shown);
        self.items
            .iter()
            .enumerate()
            .skip(first)
            .take(if choosing { shown } else { 0 })
            .map(|(index, item)| Entry {
                number: (index < 9).then_some(index + 1),
                label: item.label(),
                selected: Some(index) == self.selected,
                drawing: self.drawings.get(index).map_or(&[], Vec::as_slice),
            })
    }

    /// The rows the screen has room for beside [`MESSAGE_ROOM`], between one and [`ROWS`].
    fn shown_rows(&self) -> usize {
        let free = self.room - 2.0 * style::PAD - MESSAGE_ROOM;
        // The hair added keeps a quotient that is whole from being rounded down to one
        // less. The cast saturates: an unknown screen has room for any number.
        let fitting = |free: f32| (((free + 0.001) / (ROW + style::TIGHT)) as usize).clamp(1, ROWS);
        let rows = fitting(free);
        if rows < self.items.len() {
            // A list that is cut takes a line to say so.
            fitting(free - LINE - style::TIGHT)
        } else {
            rows
        }
    }

    /// What says how many rows are hidden, above and below those shown.
    fn more(&self) -> Option<String> {
        let shown = self.shown_rows();
        let hidden = self.items.len().checked_sub(shown).filter(|&n| n > 0)?;
        let above = first_row(self.selected.unwrap_or(0), self.items.len(), shown);
        let below = hidden - above;
        let above = (above > 0).then(|| format!("↑ {above} more"));
        let below = (below > 0).then(|| format!("↓ {below} more"));
        let parts: Vec<String> = above.into_iter().chain(below).collect();
        Some(parts.join(" · "))
    }

    /// What the window shows.
    pub fn screen(&self) -> Screen {
        let mut screen = Screen::default();
        match &self.phase {
            Phase::Listing => screen.head.push("Reading the display…".to_owned()),
            Phase::Done(warnings) => {
                screen.head.push("Applied, with warnings:".to_owned());
                screen.body.clone_from(warnings);
                screen
                    .foot
                    .push("Press Enter or Escape to close.".to_owned());
            }
            Phase::Choosing | Phase::Busy => {
                if self.phase == Phase::Busy {
                    screen.head.push("Applying…".to_owned());
                }
                screen.head.extend(self.rows().map(|entry| {
                    let mark = if entry.selected { '▶' } else { ' ' };
                    let number = entry.number.map_or(" ".to_owned(), |n| n.to_string());
                    format!("{mark} {number}  {}", entry.label)
                }));
                screen.more = self.more();
                screen.body.extend(self.error.iter().cloned());
                screen.body.extend(self.notices.iter().cloned());
            }
        }
        screen
    }

    /// How a message of the body is marked.
    fn tone(&self, index: usize) -> Tone {
        match self.phase {
            Phase::Choosing | Phase::Busy if index == 0 && self.error.is_some() => Tone::Error,
            _ => Tone::Warning,
        }
    }

    /// The size of the window: as large as what it shows, and not larger than the screen
    /// has room for.
    pub fn size(&self) -> Size {
        if self.phase == Phase::Listing {
            return Size::new(WIDTH, UNLISTED.min(self.room));
        }
        let Screen { body, more, .. } = self.screen();
        let rows = self.rows().count();
        // Above the rows: what is said of a list not there yet, or of warnings.
        let lines =
            2 * usize::from(matches!(self.phase, Phase::Done(_))) + usize::from(more.is_some());
        let messages = if body.is_empty() {
            0.0
        } else {
            let height: f32 = body.iter().map(|message| message_height(message)).sum();
            (height + style::TIGHT * body.len() as f32).min(MESSAGES)
        };
        // The room for the messages is there also when it is empty, with its spacing.
        let height = 2.0 * style::PAD
            + rows as f32 * ROW
            + lines as f32 * LINE
            + messages
            + style::TIGHT * (rows + lines) as f32;
        Size::new(WIDTH, height.ceil().min(self.room))
    }

    fn view(&self) -> Element<'_, Message> {
        let Screen {
            head,
            more,
            body,
            foot,
        } = self.screen();
        // One line each, however long, so that their height is known.
        let fixed = |line: String| {
            container(text(line).size(style::BODY).wrapping(text::Wrapping::None))
                .height(LINE)
                .width(Length::Fill)
                .clip(true)
                .into()
        };
        let busy = self.phase == Phase::Busy;
        let rows: Vec<Element<'_, Message>> =
            self.rows().map(|entry| row_of(entry, busy)).collect();
        // With rows, what heads them is said in the selected one.
        let head = if rows.is_empty() { head } else { Vec::new() };
        let messages = body.into_iter().enumerate().map(|(index, message)| {
            container(text(message).size(style::SMALL).width(Length::Fill))
                .padding([4.0, style::GAP])
                .width(Length::Fill)
                .style(style::message(self.tone(index)))
                .into()
        });
        // The body takes what head and foot leave, and scrolls there.
        let body = scrollable(Column::with_children(messages).spacing(style::TIGHT))
            .style(style::scroll)
            .width(Length::Fill)
            .height(Length::Fill);
        let column = column(head.into_iter().map(fixed))
            .extend(rows)
            .extend(more.map(|more| {
                container(text(more).size(style::SMALL).style(style::muted))
                    .height(LINE)
                    .width(Length::Fill)
                    .align_x(iced::Center)
                    .into()
            }))
            .push(body)
            .extend(foot.into_iter().map(fixed))
            .spacing(style::TIGHT);
        let content = container(column)
            .padding(style::PAD)
            .width(Length::Fill)
            .height(Length::Fill);
        // An accent reaches above its line box, where the renderer would not erase it.
        repaint::whole(content)
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            keyboard::listen().filter_map(|event| key_of(event).map(Message::Key)),
            window::close_requests().map(|_| Message::CloseRequested),
            system::theme_changes().map(Message::AppearanceChanged),
            window::open_events().map(|_| Message::Opened),
        ])
    }
}

/// The height a message is taken to need.
fn message_height(message: &str) -> f32 {
    let lines: usize = message
        .split('\n')
        .map(|line| line.chars().count().div_ceil(MESSAGE_CHARS).max(1))
        .sum();
    lines as f32 * MESSAGE_LINE + 8.0
}

/// A row: the number key, the name and the drawing of the arrangement.
fn row_of<'a>(entry: Entry<'a>, busy: bool) -> Element<'a, Message> {
    let Entry {
        number,
        label,
        selected,
        drawing,
    } = entry;
    let number = text(number.map_or(String::new(), |n| n.to_string()))
        .size(style::BODY)
        .width(14);
    let number = if selected {
        number
    } else {
        number.style(style::muted)
    };
    let name = container(
        text(label)
            .size(style::BODY)
            .font(if selected {
                style::BOLD
            } else {
                iced::Font::DEFAULT
            })
            .wrapping(text::Wrapping::None),
    )
    .width(Length::Fill)
    .clip(true);
    let end: Element<'a, Message> = if busy && selected {
        text("Applying…").size(style::SMALL).into()
    } else if drawing.is_empty() {
        Space::new().width(TILES.width).into()
    } else {
        canvas(Tiles { drawing, selected })
            .width(TILES.width)
            .height(TILES.height)
            .into()
    };
    container(
        row![number, name, end]
            .spacing(style::GAP)
            .align_y(iced::Center),
    )
    .padding([0.0, style::GAP])
    .height(ROW)
    .width(Length::Fill)
    .align_y(iced::Center)
    .style(style::entry(selected))
    .into()
}

/// The small drawing of an arrangement.
struct Tiles<'a> {
    drawing: &'a [Drawn],
    selected: bool,
}

/// The outputs of `drawing` in a room of `size`, as large as fits, in the middle. One that
/// covers the same as another before it, as in a mirror, is drawn a little inside it, so
/// that both are seen. They come in the order to paint them in, the larger ones first, so
/// that none hides another which it covers.
fn tiles(drawn: &[Drawn], size: Size) -> Vec<(iced::Rectangle, Drawn)> {
    let drawing: Vec<Rect> = drawn.iter().map(|drawn| drawn.area).collect();
    let x = drawing.iter().map(|r| r.x).min().unwrap_or(0);
    let y = drawing.iter().map(|r| r.y).min().unwrap_or(0);
    let across = drawing.iter().map(|r| r.right() - x).max().unwrap_or(1) as f32;
    let down = drawing.iter().map(|r| r.bottom() - y).max().unwrap_or(1) as f32;
    let scale = ((size.width - 2.0) / across.max(1.0)).min((size.height - 2.0) / down.max(1.0));
    let left = (size.width - across * scale) / 2.0;
    let top = (size.height - down * scale) / 2.0;
    let mut tiles: Vec<_> = drawing
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let below = drawing[..i].iter().filter(|other| *other == r).count();
            let inset = 3.5 * below as f32;
            let tile = iced::Rectangle {
                x: left + (r.x - x) as f32 * scale + inset,
                y: top + (r.y - y) as f32 * scale + inset,
                width: (r.w as f32 * scale - 2.0 * inset).max(1.0),
                height: (r.h as f32 * scale - 2.0 * inset).max(1.0),
            };
            (tile, drawn[i])
        })
        .collect();
    // Stable, so that of equal ones the inset one stays on top.
    tiles.sort_by_key(|(_, drawn)| std::cmp::Reverse(drawn.area.w * drawn.area.h));
    tiles
}

impl canvas::Program<Message> for Tiles<'_> {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &iced::Renderer,
        theme: &Theme,
        bounds: iced::Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let colors = style::of(theme);
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        for (tile, drawn) in tiles(self.drawing, bounds.size()) {
            let (fill, line) = colors.tile(self.selected, drawn.internal);
            let path = canvas::Path::rounded_rectangle(tile.position(), tile.size(), 2.0.into());
            frame.fill(&path, fill);
            frame.stroke(
                &path,
                canvas::Stroke::default().with_color(line).with_width(1.5),
            );
        }
        vec![frame.into_geometry()]
    }
}

/// The first of the `shown` rows, so that `selected` is among them.
fn first_row(selected: usize, len: usize, shown: usize) -> usize {
    selected
        .saturating_sub(shown - 1)
        .min(len.saturating_sub(shown))
}

/// Starts the editor, which is this program without arguments, as a process of its own:
/// it gets an ordinary window, and the popup can close.
pub type Editor = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// The editor's command: at the scale of the popup, the one the user may have asked for on
/// the command line.
fn editor_command(program: std::path::PathBuf, scale: f64) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.arg(format!("--scale={scale}"));
    command
}

fn start_editor(scale: f64) -> Result<(), String> {
    let start = || -> std::io::Result<()> {
        editor_command(std::env::current_exe()?, scale)
            .stdin(Stdio::null())
            .spawn()?;
        Ok(())
    };
    start().map_err(|error| format!("cannot start the editor: {error}"))
}

/// Runs `work` on a thread of its own, so a slow display or daemon does not freeze the
/// window.
pub(crate) async fn blocking<T: Send + 'static>(
    session: Arc<Session>,
    work: impl FnOnce(&Session) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    detached(move || work(&session).map_err(|error| format!("{error:#}")))
        .await
        .unwrap_or_else(|| Err("the task failed".to_owned()))
}

/// What `work` returns, from a thread nothing waits for: the runtime, which waits for its
/// own blocking threads when the window closes, would keep the process alive for one that
/// hangs. `None` if `work` panicked.
pub(crate) async fn detached<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (done, result) = oneshot::channel();
    std::thread::spawn(move || {
        // A window that has gone no longer listens.
        let _ = done.send(work());
    });
    result.await.ok()
}

/// Carries out what [`Chooser::update`] asked for.
fn perform(
    effect: Effect,
    setup: Option<Fingerprint>,
    session: &Result<Arc<Session>, String>,
    editor: &Editor,
) -> Task<Message> {
    match effect {
        Effect::Nothing => Task::none(),
        Effect::Apply(item) => match (session, setup) {
            (Ok(session), Some(setup)) => Task::perform(
                blocking(Arc::clone(session), move |session| {
                    apply_listed(session, &item, &setup)
                }),
                Message::Applied,
            ),
            (Err(error), _) => Task::done(Message::Applied(Err(error.clone()))),
            // Without a list there is only the editor to pick.
            (Ok(_), None) => Task::none(),
        },
        Effect::OpenEditor => Task::done(Message::EditorStarted(editor())),
        Effect::Close => iced::exit(),
    }
}

/// The list, read on a thread of its own, which nothing waits for when the window closes.
type Reading = mpsc::Receiver<Result<Choices, String>>;

/// The list being read since before the window: see [`read_ahead`].
pub struct Ahead(Option<Reading>);

/// Starts to read the list, so that it is there when the window is to be sized: whatever
/// else the start of the program waits for runs beside it.
pub fn read_ahead(session: &Result<Arc<Session>, String>) -> Ahead {
    Ahead(session.as_ref().ok().map(|session| {
        let session = Arc::clone(session);
        let (done, reading) = mpsc::channel();
        std::thread::spawn(move || {
            // A window that has gone no longer listens.
            let _ = done.send(choices(&session).map_err(|error| format!("{error:#}")));
        });
        reading
    }))
}

/// The popup as far as it is known before its window opens: with the list, unless reading it
/// takes longer than `wait` from now; then with what will bring it.
fn read_first(
    session: &Result<Arc<Session>, String>,
    ahead: Ahead,
    wait: Duration,
) -> (Chooser, Option<Reading>) {
    let mut chooser = Chooser::default();
    let listed = match (ahead.0, session) {
        (_, Err(error)) => Err(error.clone()),
        (Some(reading), Ok(_)) => match reading.recv_timeout(wait) {
            Ok(listed) => listed,
            Err(mpsc::RecvTimeoutError::Timeout) => return (chooser, Some(reading)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the task failed".to_owned()),
        },
        (None, Ok(_)) => return (chooser, None),
    };
    chooser.update(Message::Listed(listed));
    (chooser, None)
}

/// What the window starts with.
type Start = (Chooser, Option<Reading>);

/// The state at the start, and what is asked for at once. Without a `start` read before, the
/// list is asked for now.
fn boot(session: &Result<Arc<Session>, String>, start: Option<Start>) -> (Chooser, Task<Message>) {
    let appearance = system::theme().map(Message::AppearanceChanged);
    let (chooser, listed) = match start {
        Some((chooser, None)) => (chooser, Task::none()),
        Some((chooser, Some(reading))) => {
            let listed = Task::perform(detached(move || reading.recv()), |read| {
                Message::Listed(match read {
                    Some(Ok(listed)) => listed,
                    _ => Err("the task failed".to_owned()),
                })
            });
            (chooser, listed)
        }
        None => {
            let listed = match session {
                Ok(session) => {
                    Task::perform(blocking(Arc::clone(session), choices), Message::Listed)
                }
                Err(error) => Task::done(Message::Listed(Err(error.clone()))),
            };
            (Chooser::default(), listed)
        }
    };
    (chooser, Task::batch([appearance, listed]))
}

/// Makes the window of `size` logical pixels, which it was not opened with.
fn resize(size: Size) -> Task<Message> {
    window::oldest().and_then(move |id| {
        Task::batch([
            window::set_min_size(id, Some(size)),
            window::set_max_size(id, Some(size)),
            window::resize(id, size),
        ])
    })
}

/// The window of the popup: small, of a fixed size and with no position of its own, which
/// makes i3 float and centre it (see the module documentation). A request to close arrives
/// as a message, so that it can wait for an apply.
pub fn window_settings(size: Size) -> window::Settings {
    window::Settings {
        size,
        min_size: Some(size),
        max_size: Some(size),
        resizable: false,
        position: window::Position::Default,
        exit_on_close_request: false,
        icon: icon::window_icon(),
        platform_specific: window::settings::PlatformSpecific {
            application_id: "crabrandr-chooser".to_owned(),
            ..Default::default()
        },
        ..window::Settings::default()
    }
}

/// [`window_settings`] for drawing at `scale` (R-GUI-7). iced multiplies the size by the scale
/// itself but passes the limits on as they are, and a window of a fixed size would stay
/// at the unscaled one and cut the popup off.
fn window_settings_at(size: Size, scale: f32) -> window::Settings {
    let settings = window_settings(size);
    window::Settings {
        min_size: settings.min_size.map(|size| size * scale),
        max_size: settings.max_size.map(|size| size * scale),
        ..settings
    }
}

/// The monitor the popup opens on and the scale it is drawn at.
#[derive(Debug, Clone, Copy)]
struct Place {
    monitor: menu::Rect,
    scale: f32,
    /// See [`screen::Spot::move_there`].
    move_there: bool,
}

/// Where the popup belongs. A lid that takes longer than [`LIST_WAIT`] to read counts as
/// unknown, which leaves the popup where the window manager puts it.
pub fn spot(session: &Result<Arc<Session>, String>) -> Option<screen::Spot> {
    screen::spot(|| {
        let session = Arc::clone(session.as_ref().ok()?);
        let (done, reading) = mpsc::channel();
        std::thread::spawn(move || {
            // Too late, nobody listens any more.
            let _ = done.send((session.lid)());
        });
        reading.recv_timeout(LIST_WAIT).ok().flatten()
    })
}

/// Moves the window, `size` logical pixels large, to the middle of its monitor.
fn bring(place: Place, size: Size) -> Task<Message> {
    let (x, y) = screen::centred(place.monitor, size * place.scale);
    window::oldest().and_then(move |id| window::move_to(id, Point::new(x, y)))
}

/// Moves the window up where one of `size` would end below its monitor: it grows downward
/// only, and i3 centred it when it was smaller.
fn lift(place: Place, size: Size) -> Task<Message> {
    let height = size.height * place.scale;
    window::oldest().and_then(move |id| {
        window::position(id).then(move |at| {
            let Some(at) = at else {
                return Task::none();
            };
            match screen::lifted(place.monitor, (at.x, at.y), height) {
                Some(y) => window::move_to(id, Point::new(at.x, y)),
                None => Task::none(),
            }
        })
    })
}

/// Everything iced is told about the popup. Building it opens nothing.
fn application(
    session: Result<Arc<Session>, String>,
    editor: Editor,
    start: Option<Start>,
    place: Option<Place>,
) -> Application<impl Program<State = Chooser, Message = Message, Theme = Theme>> {
    let booted = session.clone();
    let size = start
        .as_ref()
        .map_or_else(|| Chooser::default().size(), |(chooser, _)| chooser.size());
    let start = Mutex::new(start);
    // The size the window has, to tell when what it shows asks for another.
    let shown = Mutex::new(size);
    iced::application(
        move || {
            boot(
                &booted,
                start.lock().ok().and_then(|mut start| start.take()),
            )
        },
        move |chooser: &mut Chooser, message| {
            let opened = matches!(message, Message::Opened);
            let effect = chooser.update(message);
            let task = perform(effect, chooser.setup.clone(), &session, &editor);
            let size = chooser.size();
            let task = match place.filter(|place| opened && place.move_there) {
                Some(place) => Task::batch([bring(place, size), task]),
                None => task,
            };
            match shown.lock() {
                Ok(mut shown) if *shown != size => {
                    *shown = size;
                    let lift = place.map_or_else(Task::none, |place| lift(place, size));
                    Task::batch([lift, resize(size), task])
                }
                _ => task,
            }
        },
        Chooser::view,
    )
    .title("crabrandr chooser")
    .window(window_settings(size))
    .theme(Chooser::theme)
    .style(|_, theme| style::window(theme))
    .subscription(Chooser::subscription)
}

/// [`application`] drawn at `scale` (R-GUI-7), on top of the toolkit's own scale, which is 1.
fn scaled(
    session: Result<Arc<Session>, String>,
    editor: Editor,
    start: Option<Start>,
    scale: f32,
    spot: Option<screen::Spot>,
) -> Application<impl Program<State = Chooser, Message = Message, Theme = Theme>> {
    let size = start
        .as_ref()
        .map_or_else(|| Chooser::default().size(), |(chooser, _)| chooser.size());
    let place = spot.map(|spot| Place {
        monitor: spot.monitor,
        scale,
        move_there: spot.move_there,
    });
    application(session, editor, start, place)
        .window(window_settings_at(size, scale))
        .scale_factor(move |_| scale)
}

/// The scale the popup is drawn at on `screen`: `scale`, or less where a window of `size`
/// would be larger than the screen.
fn fitted(screen: Option<(u32, u32)>, size: Size, scale: f32) -> f32 {
    screen::fixed(screen, size, scale)
}

/// The height of a popup with `rows` rows, the line that says there are more when the list
/// is `cut`, and [`MESSAGE_ROOM`] below them.
fn with_messages(rows: usize, cut: bool) -> Size {
    let rows = rows as f32 * (ROW + style::TIGHT);
    let more = if cut { LINE + style::TIGHT } else { 0.0 };
    Size::new(WIDTH, 2.0 * style::PAD + rows + more + MESSAGE_ROOM)
}

/// The scale of a popup that starts as `start`, and `start` held to the room the screen has
/// for it at that scale. The popup gives up rows before the scale does.
fn fit(screen: Option<(u32, u32)>, mut start: Start, scale: f32) -> (Start, f32) {
    // Without the list yet, any number of rows may follow.
    let rows = if start.1.is_some() {
        LEAST_ROWS
    } else {
        start.0.items.len().min(LEAST_ROWS)
    };
    let cut = start.1.is_some() || rows < start.0.items.len();
    let scale = fitted(screen, with_messages(rows, cut), scale);
    if let Some(screen) = screen {
        start.0.room = screen::room(screen).1 / scale;
    }
    (start, scale)
}

/// Opens the popup, drawn at `scale` or as much of it as `screen` (the size in pixels of
/// the monitor of `spot`) has room for, and runs until it closes. The editor it starts
/// gets `scale` and finds its own room. `ahead` is from [`read_ahead`].
pub fn run(
    session: Result<Arc<Session>, String>,
    scale: f64,
    spot: Option<screen::Spot>,
    ahead: Ahead,
) -> iced::Result {
    let screen = spot.and_then(|spot| screen::size_of(spot.monitor));
    let editor: Editor = Arc::new(move || start_editor(scale));
    let start = read_first(&session, ahead, LIST_WAIT);
    let (start, drawn) = fit(screen, start, scale as f32);
    scaled(session, editor, Some(start), drawn, spot).run()
}

#[cfg(test)]
mod tests;
