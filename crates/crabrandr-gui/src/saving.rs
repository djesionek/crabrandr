//! "Save as new profile…" (R-GUI-8): the layout on screen saved as a new profile for the
//! monitors connected now, beside any the setup has already (R-PROF-9), and recorded as the
//! one in use for it, as `crabrandr save` records its profile ([`Engine::save_current_as`]).
//! It changes no display and no other profile.
//!
//! The setup is read once, and the same reading is both checked and saved. A name that a
//! profile of another setup has is refused. A name that a profile of this setup has is
//! asked about: nothing is written until the user has agreed to replace that very profile
//! ([`save`] with `replace`); agreeing to replace one profile never lets another be
//! replaced, such as after the name or the setup changed.

use std::collections::BTreeMap;

use anyhow::Context;
use crabrandr::{
    cli::Current,
    engine::{Engine, SaveKind, SavedCurrent, SystemClock},
};
use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver},
    model::{Capabilities, ConnectorName, Output, ResolvedLayout},
    store::ProfileStore,
};
use iced::{
    Element,
    widget::{Column, button, checkbox, row, text, text_input},
};

use crate::{session::Session, style};

/// What [`save`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Saved; what to tell the user, one line each.
    Saved(Vec<String>),
    /// Nothing written: a profile of this setup has the name, and saving would replace it.
    Asks(String),
}

/// Saves the layout on screen as the new profile `name` for the setup connected now. When
/// a profile of the setup has that name already, it is replaced only if `replace` names
/// it; otherwise nothing is written and it is named back. Blocks.
pub fn save(session: &Session, name: &str, replace: Option<&str>) -> anyhow::Result<Outcome> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "the new profile needs a name");
    let backend = (session.connect)()?;
    let outputs = backend.query().context("cannot read the monitors")?;
    let lid = (session.lid)();
    let current = Current::read(&Read(outputs.clone()), lid, session.settings.lid_aware)?;
    let store = ProfileStore::new(&session.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let of_this_setup = profiles.items.iter().any(|stored| {
        stored.value.name == name && stored.value.fingerprint == current.fingerprint.fingerprint
    });
    let replace = replace == Some(name);
    if of_this_setup && !replace {
        return Ok(Outcome::Asks(name.to_owned()));
    }
    let engine = Engine::new(
        &session.store_root,
        &session.state_dir,
        session.settings.clone(),
        Box::new(SystemClock),
    );
    let saved = engine.save_current_as(&outputs, lid, name, replace)?;
    Ok(Outcome::Saved(lines(&saved)))
}

/// What the user is told of a save.
fn lines(saved: &SavedCurrent) -> Vec<String> {
    let name = &saved.profile;
    vec![match saved.result {
        SaveKind::Created => format!(
            "Saved the layout on screen as the new profile `{name}` for this setup; it is the \
             one used for it now."
        ),
        SaveKind::Replaced => {
            format!("Replaced the layout of profile `{name}` with the one on screen.")
        }
        SaveKind::Unchanged => format!(
            "Profile `{name}` holds the layout on screen already; it is the one used for this \
             setup now."
        ),
    }]
}

/// The outputs as read once, so that what is checked is what is saved.
struct Read(Vec<Output>);

impl DisplayBackend for Read {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        Ok(self.0.clone())
    }

    fn capabilities(&self) -> Result<BTreeMap<ConnectorName, Capabilities>, BackendError> {
        Ok(BTreeMap::new())
    }

    fn apply(&mut self, _: &ResolvedLayout) -> Result<(), ApplyError> {
        Err(ApplyError::Backend(BackendError::Request(
            "a reading applies nothing".to_owned(),
        )))
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        Err(BackendError::Request("a reading has no events".to_owned()))
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The "Save as new profile…" button.
    Open,
    /// The name as typed.
    Name(String),
    /// The box that agrees to replace the profile of this setup that has the name.
    Replace(bool),
    Accept,
    Cancel,
}

/// What [`Panel::update`] wants done: save under `name`, replacing the profile `replace`
/// if it is `name` and a profile of the setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub name: String,
    pub replace: Option<String>,
}

/// The text field, for whoever looks for it by name.
pub const NAME: &str = "profile name";

/// The question under the editor's buttons.
#[derive(Debug, Default)]
pub struct Panel {
    open: bool,
    name: String,
    /// The profile of the setup that has the name, which saving would replace.
    asks: Option<String>,
    /// The user agreed to replace it.
    replace: bool,
    working: bool,
    notes: Vec<String>,
}

impl Panel {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// A save is under way: the window must not close in the middle of it.
    pub fn working(&self) -> bool {
        self.working
    }

    /// The profile saving would replace, once [`save`] has said so.
    pub fn asks(&self) -> Option<&str> {
        self.asks.as_deref()
    }

    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// The setup changed: an agreement to replace its profile was for another one.
    pub fn setup_changed(&mut self) {
        self.asks = None;
        self.replace = false;
    }

    /// `free`: no trial runs and the window is not closing.
    pub fn update(&mut self, message: Message, free: bool) -> Option<Request> {
        if self.working {
            return None;
        }
        match message {
            Message::Open => {
                self.open = true;
                self.notes.clear();
            }
            Message::Name(name) => {
                // The agreement was for the profile of the name before.
                if name.trim() != self.name.trim() {
                    self.setup_changed();
                }
                self.name = name;
            }
            Message::Replace(replace) => self.replace = replace,
            Message::Cancel => {
                self.open = false;
                self.setup_changed();
                self.notes.clear();
            }
            Message::Accept if free && self.open && !self.name.trim().is_empty() => {
                self.working = true;
                self.notes.clear();
                return Some(Request {
                    name: self.name.trim().to_owned(),
                    replace: self.asks.clone().filter(|_| self.replace),
                });
            }
            Message::Accept => {}
        }
        None
    }

    /// The answer to [`save`]; whether it saved.
    pub fn saved(&mut self, outcome: Result<Outcome, String>) -> bool {
        self.working = false;
        match outcome {
            Ok(Outcome::Saved(lines)) => {
                self.open = false;
                self.name.clear();
                self.setup_changed();
                self.notes = lines;
                true
            }
            Ok(Outcome::Asks(profile)) => {
                if self.asks.as_ref() != Some(&profile) {
                    self.replace = false;
                }
                self.asks = Some(profile);
                false
            }
            Err(error) => {
                self.notes = vec![error];
                false
            }
        }
    }

    /// The question; `free` as for [`Panel::update`], `edits` whether the editor holds
    /// edits not applied. What came of it ([`Panel::notes`]) is the window's to show.
    pub fn view(&self, free: bool, edits: bool) -> Element<'_, Message> {
        let free = free && !self.working;
        let mut column = Column::new().spacing(style::GAP);
        column = column.push(
            text(
                "Save the layout on screen as a new profile for the monitors connected now. \
                 Their other profiles stay as they are; the new one is used for them from now \
                 on.",
            )
            .size(style::SMALL),
        );
        if edits {
            column = column.push(
                text("Edits not applied are not part of it: Apply and Keep saves them.")
                    .size(style::SMALL)
                    .style(style::reason),
            );
        }
        if let Some(profile) = &self.asks {
            column = column
                .push(
                    text(format!(
                        "These monitors have a profile called `{profile}` already: replace its \
                         layout with the one on screen, or choose another name."
                    ))
                    .size(style::SMALL)
                    .style(style::reason),
                )
                .push(
                    checkbox(self.replace)
                        .label(format!("Replace the layout of `{profile}`"))
                        .text_size(style::BODY)
                        .style(style::check)
                        .on_toggle_maybe(free.then_some(Message::Replace)),
                );
        }
        let ready = free && !self.name.trim().is_empty() && (self.asks.is_none() || self.replace);
        column
            .push(
                row![
                    text_input("name of the profile", &self.name)
                        .id(NAME)
                        .style(style::input)
                        .size(style::BODY)
                        .on_input_maybe(free.then_some(Message::Name))
                        .on_submit_maybe(ready.then_some(Message::Accept)),
                    button(text("Save").size(style::BODY))
                        .style(style::secondary)
                        .on_press_maybe(ready.then_some(Message::Accept)),
                    button(text("Cancel").size(style::BODY))
                        .style(style::secondary)
                        .on_press_maybe(free.then_some(Message::Cancel)),
                ]
                .spacing(style::GAP),
            )
            .into()
    }
}

#[cfg(test)]
mod tests;
