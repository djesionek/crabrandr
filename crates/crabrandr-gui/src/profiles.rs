//! Profile management (R-GUI-4): the saved profiles, the one the connected setup uses
//! marked, to rename, duplicate, delete and apply, and the unbound layouts, to apply.
//!
//! [`Panel::update`] decides what a message does and answers with an [`Effect`]. A change
//! only touches files ([`crabrandr_core::manage`]); an apply is a trial, which the window
//! runs as it runs the editor's.

use anyhow::Context;
use crabrandr::engine::LayoutSource;
use crabrandr_core::{
    manage::{delete_profile, duplicate_profile, rename_profile},
    store::ProfileStore,
    wm::persist::SnapshotStore,
};
use iced::{
    Element, Length,
    widget::{Column, Space, button, column, container, row, scrollable, text, text_input},
};

use crate::{
    chooser::current,
    session::Session,
    style::{self, Tone},
};

/// One saved profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    /// It is bound to the setup connected now.
    pub this_setup: bool,
    /// It is the one the setup connected now uses (R-PROF-9).
    pub used: bool,
}

impl Row {
    /// What is said of its setup.
    pub fn setup_note(&self) -> Option<&'static str> {
        match (self.used, self.this_setup) {
            (true, _) => Some("matches the current setup"),
            (false, true) => Some("current setup too, not the one used"),
            (false, false) => None,
        }
    }
}

/// What the view lists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    /// Sorted by name.
    pub profiles: Vec<Row>,
    /// The unbound layouts (R-MIG-3), sorted by name.
    pub layouts: Vec<String>,
    /// What keeping a trial of a layout, or of another setup's profile, saves over
    /// (R-PROF-7). `None` when it saves nothing, or that cannot be told.
    pub on_keep: Option<String>,
    /// Files that cannot be read, and why no profile is marked, one line each.
    pub notices: Vec<String>,
}

/// Something in the list that can be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Profile(String),
    Layout(String),
}

impl Entry {
    pub fn source(self) -> LayoutSource {
        match self {
            Self::Profile(name) => LayoutSource::Profile(name),
            Self::Layout(name) => LayoutSource::Unbound(name),
        }
    }
}

/// A change to the saved profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Rename { from: String, to: String },
    Duplicate { from: String, to: String },
    Delete(String),
}

/// Reads the profiles and layouts and marks the profile of the setup connected now. They
/// are listed without a mark when the display cannot be read.
pub fn list(session: &Session) -> anyhow::Result<Listing> {
    let store = ProfileStore::new(&session.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let layouts = store.layouts().list().context("cannot read layouts")?;
    let mut notices: Vec<String> = Vec::new();
    for (kind, problems) in [
        ("profile", &profiles.problems),
        ("layout", &layouts.problems),
    ] {
        notices.extend(
            problems
                .iter()
                .map(|(name, _)| format!("cannot read the {kind} file {name}.toml")),
        );
    }
    let fingerprint = match current(session) {
        Ok(current) => Some(current.fingerprint.fingerprint),
        Err(error) => {
            notices.push(format!("cannot tell the current setup: {error:#}"));
            None
        }
    };
    let mut used = None;
    let mut on_keep = None;
    if let Some(fingerprint) = &fingerprint {
        let found = store.match_setup(profiles.items.iter().map(|s| &s.value), fingerprint);
        used = found.profile.map(|profile| profile.name.clone());
        // As the engine saves: not beside a file it cannot read, nor when a choice that
        // cannot be followed leaves several profiles it could have been.
        let of_setup = profiles
            .items
            .iter()
            .filter(|s| &s.value.fingerprint == fingerprint)
            .count();
        let saves = session.settings.auto_save
            && profiles.problems.is_empty()
            && (found.fallback.is_none() || of_setup <= 1);
        if saves {
            on_keep = Some(match &used {
                Some(used) => format!("keeping it replaces the profile `{used}`"),
                None => "keeping it saves it as a new profile".to_owned(),
            });
        }
        notices.extend(found.fallback.map(|fallback| fallback.to_string()));
    }
    Ok(Listing {
        profiles: profiles
            .items
            .into_iter()
            .map(|stored| Row {
                this_setup: fingerprint.as_ref() == Some(&stored.value.fingerprint),
                used: used.as_ref() == Some(&stored.value.name),
                name: stored.value.name,
            })
            .collect(),
        layouts: layouts
            .items
            .into_iter()
            .map(|stored| stored.value.name)
            .collect(),
        on_keep,
        notices,
    })
}

/// The name of the profile the setup connected now uses (R-PROF-9); `None` when it has none.
pub fn in_use(session: &Session) -> anyhow::Result<Option<String>> {
    let store = ProfileStore::new(&session.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let setup = current(session)?.fingerprint.fingerprint;
    let found = store.match_setup(profiles.items.iter().map(|s| &s.value), &setup);
    Ok(found.profile.map(|profile| profile.name.clone()))
}

/// Carries out `change` on the files; the lines are what the user should know although it
/// was done.
pub fn change(session: &Session, change: &Change) -> anyhow::Result<Vec<String>> {
    let store = ProfileStore::new(&session.store_root);
    let snapshots = SnapshotStore::new(&session.state_dir);
    Ok(match change {
        Change::Rename { from, to } => rename_profile(&store, &snapshots, from, to)?,
        Change::Duplicate { from, to } => duplicate_profile(&store, &snapshots, from, to)?,
        Change::Delete(name) => delete_profile(&store, &snapshots, name)?,
    })
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The Rename, Duplicate and Delete buttons of a profile.
    Rename(String),
    Duplicate(String),
    Delete(String),
    /// The new name as typed.
    Name(String),
    /// Carry out what was asked about.
    Accept,
    Cancel,
    Apply(Entry),
}

/// What [`Panel::update`] wants done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Nothing,
    Change(Change),
    Apply(Entry),
}

/// What is asked about one profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    Rename { from: String, to: String },
    Duplicate { from: String, to: String },
    Delete(String),
}

impl Prompt {
    /// The profile it is about.
    fn about(&self) -> &str {
        match self {
            Self::Rename { from, .. } | Self::Duplicate { from, .. } => from,
            Self::Delete(name) => name,
        }
    }

    fn change(&self) -> Change {
        match self.clone() {
            Self::Rename { from, to } => Change::Rename { from, to },
            Self::Duplicate { from, to } => Change::Duplicate { from, to },
            Self::Delete(name) => Change::Delete(name),
        }
    }
}

/// The view's state.
#[derive(Debug, Default)]
pub struct Panel {
    /// `None` until it has been read.
    listing: Option<Result<Listing, String>>,
    prompt: Option<Prompt>,
    /// A change is being made.
    working: bool,
    /// What the last change led to.
    notes: Vec<String>,
}

impl Panel {
    /// A change is being made: the window must not close in the middle of it.
    pub fn working(&self) -> bool {
        self.working
    }

    pub fn listing(&self) -> Option<&Result<Listing, String>> {
        self.listing.as_ref()
    }

    pub fn prompt(&self) -> Option<&Prompt> {
        self.prompt.as_ref()
    }

    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// What keeping a trial of `entry` saves over, unless it is a profile of the setup
    /// connected, which is only chosen (R-PROF-9).
    pub fn keep_note(&self, entry: &Entry) -> Option<&str> {
        let Some(Ok(listing)) = &self.listing else {
            return None;
        };
        if let Entry::Profile(name) = entry
            && listing
                .profiles
                .iter()
                .any(|r| &r.name == name && r.this_setup)
        {
            return None;
        }
        listing.on_keep.as_deref()
    }

    /// The line under a profile's name, if there is anything to say of it.
    pub fn row_note(&self, profile: &Row) -> Option<String> {
        let keep = self.keep_note(&Entry::Profile(profile.name.clone()));
        let notes: Vec<&str> = profile.setup_note().into_iter().chain(keep).collect();
        (!notes.is_empty()).then(|| notes.join("; "))
    }

    /// Starts the view anew, before it is read again.
    pub fn open(&mut self) {
        self.prompt = None;
        self.notes.clear();
    }

    /// The answer to [`list`].
    pub fn listed(&mut self, listing: Result<Listing, String>) {
        // A question about a profile that is gone has nothing left to ask.
        if let (Ok(listing), Some(prompt)) = (&listing, &self.prompt)
            && !listing.profiles.iter().any(|r| r.name == prompt.about())
        {
            self.prompt = None;
        }
        self.listing = Some(listing);
    }

    /// The answer to [`change`]. After a failure the question stays, to try another name.
    pub fn changed(&mut self, result: Result<Vec<String>, String>) {
        self.working = false;
        match result {
            Ok(notes) => {
                self.prompt = None;
                self.notes = notes;
            }
            Err(error) => self.notes = vec![error],
        }
    }

    /// Escape: drops the question asked. Whether there was one.
    pub fn cancel(&mut self) -> bool {
        !self.working && self.prompt.take().is_some()
    }

    pub fn update(&mut self, message: Message) -> Effect {
        if self.working {
            return Effect::Nothing;
        }
        match message {
            Message::Rename(from) => {
                let to = from.clone();
                self.ask(Prompt::Rename { from, to });
            }
            Message::Duplicate(from) => {
                let to = self.unused(&from);
                self.ask(Prompt::Duplicate { from, to });
            }
            Message::Delete(name) => self.ask(Prompt::Delete(name)),
            Message::Name(name) => {
                if let Some(Prompt::Rename { to, .. } | Prompt::Duplicate { to, .. }) =
                    &mut self.prompt
                {
                    *to = name;
                }
            }
            Message::Accept => {
                if let Some(prompt) = &self.prompt {
                    self.working = true;
                    self.notes.clear();
                    return Effect::Change(prompt.change());
                }
            }
            Message::Cancel => {
                self.prompt = None;
                self.notes.clear();
            }
            Message::Apply(entry) => {
                self.prompt = None;
                self.notes.clear();
                return Effect::Apply(entry);
            }
        }
        Effect::Nothing
    }

    fn ask(&mut self, prompt: Prompt) {
        self.prompt = Some(prompt);
        self.notes.clear();
    }

    /// `name-2`, `name-3` and so on: the first that no listed profile has.
    fn unused(&self, name: &str) -> String {
        let taken = |candidate: &str| match &self.listing {
            Some(Ok(listing)) => listing.profiles.iter().any(|r| r.name == candidate),
            _ => false,
        };
        (2u32..)
            .map(|n| format!("{name}-{n}"))
            .find(|candidate| !taken(candidate))
            .expect("an unused suffix exists")
    }

    /// The list; `free` says that no trial runs, so things can be asked for. In a `compact`
    /// window the buttons of a profile are below its name.
    pub fn view(&self, free: bool, compact: bool) -> Element<'_, Message> {
        let free = free && !self.working;
        let press = move |label, message: Message| {
            button(text(label).size(style::BODY))
                .padding(BUTTON)
                .style(style::secondary)
                .on_press_maybe(free.then_some(message))
        };
        let listing = match &self.listing {
            None => return text("Reading the profiles…").size(style::BODY).into(),
            Some(Err(error)) => return text(error.as_str()).size(style::BODY).into(),
            Some(Ok(listing)) => listing,
        };
        let mut list = Column::new().spacing(style::GAP);
        if listing.profiles.is_empty() {
            list = list.push(text("No profile is saved yet.").size(style::BODY));
        }
        for profile in &listing.profiles {
            let name = &profile.name;
            let mut title = row![
                text(name.as_str())
                    .size(style::TITLE)
                    .font(style::BOLD)
                    .wrapping(text::Wrapping::WordOrGlyph)
            ]
            .spacing(style::GAP)
            .align_y(iced::Center);
            // A long name takes the line, and the mark follows below it.
            if profile.used {
                title = title.push(
                    container(
                        text("In use")
                            .size(style::SMALL)
                            .style(style::mark(Tone::Good)),
                    )
                    .padding([1.0, style::GAP])
                    .style(style::chip(Tone::Good)),
                );
            }
            let mut about = column![title.wrap()].spacing(style::TIGHT);
            if let Some(note) = self.row_note(profile) {
                about = about.push(text(note).size(style::SMALL).style(style::muted));
            }
            let apply = Message::Apply(Entry::Profile(name.clone()));
            // Only the profile in use stands out.
            let apply = if profile.used {
                button(text("Apply").size(style::BODY).font(style::BOLD))
                    .padding(BUTTON)
                    .style(style::primary)
                    .on_press_maybe(free.then_some(apply))
            } else {
                press("Apply", apply)
            };
            let buttons = row![
                apply,
                press("Rename", Message::Rename(name.clone())),
                press("Duplicate", Message::Duplicate(name.clone())),
                // Apart from the others.
                Space::new().width(style::PAD),
                button(text("Delete").size(style::BODY))
                    .padding(BUTTON)
                    .style(style::destructive)
                    .on_press_maybe(free.then(|| Message::Delete(name.clone()))),
            ]
            .spacing(style::GAP)
            .align_y(iced::Center);
            let head: Element<'_, Message> = if compact {
                column![about.width(Length::Fill), buttons.wrap()]
                    .spacing(style::GAP)
                    .into()
            } else {
                row![about.width(Length::Fill), buttons]
                    .spacing(style::PAD)
                    .align_y(iced::Center)
                    .into()
            };
            let mut entry = column![head].spacing(style::GAP);
            if let Some(prompt) = self.prompt.as_ref().filter(|p| p.about() == name) {
                entry = entry.push(question(prompt, free));
            }
            list = list.push(panel(entry, profile.used));
        }
        if !listing.layouts.is_empty() {
            list = list.push(
                text(match &listing.on_keep {
                    Some(note) => format!("Layouts not bound to a setup ({note})"),
                    None => "Layouts not bound to a setup".to_owned(),
                })
                .size(style::SMALL)
                .style(style::muted),
            );
        }
        for name in &listing.layouts {
            let entry = row![
                text(name.as_str())
                    .size(style::BODY)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
                press("Apply", Message::Apply(Entry::Layout(name.clone()))),
            ]
            .spacing(style::PAD)
            .align_y(iced::Center);
            list = list.push(panel(entry, false));
        }
        let lines = self.notes.iter().chain(&listing.notices);
        column![
            scrollable(list)
                .style(style::scroll)
                .spacing(style::TIGHT)
                .height(Length::Fill)
        ]
        .extend(lines.map(|line| text(line.as_str()).size(style::SMALL).into()))
        .push(
            text("The marks are as of when the list was last read.")
                .size(style::SMALL)
                .style(style::muted),
        )
        .spacing(style::GAP)
        .into()
    }
}

/// The room around a button's label.
const BUTTON: [f32; 2] = [6.0, 12.0];

/// One profile or layout of the list.
fn panel<'a>(content: impl Into<Element<'a, Message>>, used: bool) -> Element<'a, Message> {
    container(content)
        .padding(style::PAD)
        .width(Length::Fill)
        .style(style::panel(used))
        .into()
}

fn question(prompt: &Prompt, free: bool) -> Element<'_, Message> {
    let (ask, name, accept) = match prompt {
        Prompt::Rename { from, to } => (format!("Rename `{from}` to"), Some(to), "Rename it"),
        Prompt::Duplicate { from, to } => (format!("Copy `{from}` as"), Some(to), "Copy it"),
        Prompt::Delete(name) => (
            format!("Delete `{name}` for good? The screen stays as it is."),
            None,
            "Delete it",
        ),
    };
    let mut question = column![text(ask).size(style::BODY)].spacing(style::GAP);
    let mut line = row![].spacing(style::GAP);
    if let Some(name) = name {
        line = line.push(
            text_input("name", name)
                .style(style::input)
                .size(style::BODY)
                .on_input_maybe(free.then_some(Message::Name))
                .on_submit_maybe(free.then_some(Message::Accept)),
        );
    }
    let style = if matches!(prompt, Prompt::Delete(_)) {
        style::destructive
    } else {
        style::primary
    };
    line = line
        .push(
            button(text(accept).size(style::BODY))
                .padding(BUTTON)
                .style(style)
                .on_press_maybe(free.then_some(Message::Accept)),
        )
        .push(
            button(text("Cancel").size(style::BODY))
                .padding(BUTTON)
                .style(style::secondary)
                .on_press_maybe(free.then_some(Message::Cancel)),
        );
    question = question.push(line);
    question.into()
}
