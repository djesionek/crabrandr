//! "Save as new profile…" (R-GUI-8): the layout on screen saved as a profile for the
//! monitors connected now, by the step `crabrandr save <name>` takes
//! ([`Engine::save_current`], R-PROF-7). It changes no display.
//!
//! The setup is read once, and the same reading is both saved and checked for a profile
//! of its own: should the setup have one, saving would put the layout into that profile
//! and give it the new name, so nothing is written until the user has agreed to that for
//! this very profile ([`save`] with `replace`). Agreeing to replace one profile never
//! lets another be replaced, such as after the setup changed.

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

use crate::session::Session;

/// What [`save`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Saved; what to tell the user, one line each.
    Saved(Vec<String>),
    /// Nothing written: the setup has this profile, which saving would replace and rename.
    Asks(String),
}

/// Saves the layout on screen as the profile `name` for the setup connected now. When the
/// setup has a profile already, that is done only if `replace` names it; otherwise
/// nothing is written and the profile is named back. Blocks.
pub fn save(session: &Session, name: &str, replace: Option<&str>) -> anyhow::Result<Outcome> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "the new profile needs a name");
    let backend = (session.connect)()?;
    let outputs = backend.query().context("cannot read the monitors")?;
    let lid = (session.lid)();
    let current = Current::read(&Read(outputs.clone()), lid, session.settings.lid_aware)?;
    let store = ProfileStore::new(&session.store_root);
    let profiles = store.profiles().list().context("cannot read profiles")?;
    let used = store
        .match_setup(
            profiles.items.iter().map(|s| &s.value),
            &current.fingerprint.fingerprint,
        )
        .profile
        .map(|profile| profile.name.clone());
    if let Some(used) = used
        && replace != Some(used.as_str())
    {
        return Ok(Outcome::Asks(used));
    }
    let engine = Engine::new(
        &session.store_root,
        &session.state_dir,
        session.settings.clone(),
        Box::new(SystemClock),
    );
    let saved = engine.save_current(&outputs, lid, Some(name))?;
    Ok(Outcome::Saved(lines(&saved)))
}

/// What the user is told of a save, as `crabrandr save` tells it.
fn lines(saved: &SavedCurrent) -> Vec<String> {
    let name = &saved.profile;
    let mut lines = Vec::new();
    if let Some(old) = &saved.renamed_from {
        lines.push(format!("Renamed profile `{old}` to `{name}`."));
    }
    lines.push(match saved.result {
        SaveKind::Created => {
            format!("Saved the layout on screen as the new profile `{name}` for this setup.")
        }
        SaveKind::Replaced => {
            format!("Replaced the layout of profile `{name}` with the one on screen.")
        }
        SaveKind::Unchanged => format!("Profile `{name}` holds the layout on screen already."),
    });
    lines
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
    /// The box that agrees to replace the setup's profile.
    Replace(bool),
    Accept,
    Cancel,
}

/// What [`Panel::update`] wants done: save under `name`, replacing the profile `replace`
/// if the setup has that one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub name: String,
    pub replace: Option<String>,
}

/// The question under the editor's buttons.
#[derive(Debug, Default)]
pub struct Panel {
    open: bool,
    name: String,
    /// The setup's profile, which saving would replace.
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
            Message::Name(name) => self.name = name,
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
    /// edits not applied.
    pub fn view(&self, free: bool, edits: bool) -> Element<'_, Message> {
        let free = free && !self.working;
        let mut column = Column::new().spacing(8);
        if !self.open {
            return column
                .extend(self.notes.iter().map(|n| text(n.as_str()).into()))
                .into();
        }
        column = column.push(text(
            "Save the layout on screen as a profile for the monitors connected now, as \
             `crabrandr save` does.",
        ));
        if edits {
            column = column.push(text(
                "Edits not applied are not part of it: Apply and Keep saves them.",
            ));
        }
        if let Some(profile) = &self.asks {
            column = column
                .push(text(format!(
                    "These monitors have the profile `{profile}` already: saving puts the \
                     layout on screen into it and gives it the name below."
                )))
                .push(
                    checkbox(self.replace)
                        .label(format!("Replace the layout of `{profile}`"))
                        .on_toggle_maybe(free.then_some(Message::Replace)),
                );
        }
        let ready = free && !self.name.trim().is_empty() && (self.asks.is_none() || self.replace);
        column = column.push(
            row![
                text_input("name of the profile", &self.name)
                    .on_input_maybe(free.then_some(Message::Name))
                    .on_submit_maybe(ready.then_some(Message::Accept)),
                button("Save").on_press_maybe(ready.then_some(Message::Accept)),
                button("Cancel").on_press_maybe(free.then_some(Message::Cancel)),
            ]
            .spacing(8),
        );
        column
            .extend(self.notes.iter().map(|n| text(n.as_str()).into()))
            .into()
    }
}

#[cfg(test)]
mod tests;
