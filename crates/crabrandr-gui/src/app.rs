//! The window: its state, the messages that change it, and how it looks.
//!
//! The light or dark appearance follows the system's preference, which iced reads from the
//! desktop portal (`org.freedesktop.appearance color-scheme`) and reports on changes.
//! Without a preference the window is light.
//!
//! # Applying (R-GUI-3)
//!
//! Apply is a trial apply ([`trial`]): the layout is taken back unless the user keeps it
//! before the countdown ends. Escape takes it back at once, and so does closing the window,
//! which closes once the trial has been kept or taken back; if that hangs, a later close
//! request quits after [`CLOSE_WAIT`]. While a trial runs the editor takes no edits.
//! Failures are shown in a dialog naming the output and the step (R-X11-3, R-Q-6).
//!
//! What the editor holds after a trial: a layout taken back (on request or in time) leaves
//! the edits in the editor, to change and try again; after any other end the monitors are
//! read again, so the editor shows what the screen shows.
//!
//! # Profiles (R-GUI-4)
//!
//! The Profiles button shows the saved profiles ([`profiles`]) in place of the editor.
//! Applying one from there is a trial as above, for the monitors the editor shows. The
//! list is read when it is opened, after each change to it and after a trial that may have
//! changed it.
//!
//! # ARandR scripts (R-GUI-5)
//!
//! The "Import script…" and "Export script…" buttons show the file dialog ([`scripts`]) in
//! place of the editor. Neither changes the screen; what went wrong is a dialog.
//!
//! # A change of the monitors (R-GUI-8)
//!
//! The window follows the display's change events ([`follow`]) and reads the monitors
//! again after each burst of them; only the reading asked for last counts. Edits not
//! applied are kept where they still fit, or set aside until they do ([`Editor::follow`]);
//! what changed and what became of the edits is said under the canvas, without a dialog.
//! While a trial is asked for or runs, nothing of it or of the editor changes: the change is
//! said as one during the trial, that is taken back when the trial ends, and the monitors
//! are read again then; how the trial ended is said only as the daemon or the engine
//! reports it. "Save as new profile…" ([`saving`]) saves the layout on screen as a new
//! profile for the monitors connected now.
//!
//! [`App::update`] decides what a message does and answers with an [`Effect`]; nothing else
//! applies anything.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crabrandr::protocol::Rollback;
use crabrandr_core::model::ConnectorName;
use iced::{
    Application, Element, Length, Program, Subscription, Task, Theme,
    keyboard::{self, Key as Pressed, key::Named},
    system,
    theme::Mode as Appearance,
    widget::{Column, button, center, column, container, opaque, row, scrollable, stack, text},
    window,
};

use crate::{
    chooser::{blocking, detached},
    editor::{self, Dropped, Edit, Editor, Followed, Input, Monitor},
    follow, profiles, repaint, saving, screen, scripts,
    session::{Mode, Session},
    trial::{self, Answer, Control, Ended, Failure, Update},
};

/// What the window knows about where applies go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Checking,
    Ready(Mode),
    /// The reason, one line.
    Failed(String),
}

/// What the user asked of a running trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Keep,
    TakeBack,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The answer to [`probe`].
    Probed(Result<Mode, String>),
    /// The system's light or dark preference, at the start and on every change.
    AppearanceChanged(Appearance),
    /// The connected monitors, read at the start. Every later reading is a
    /// [`Message::Reread`].
    Loaded(Result<Vec<Monitor>, String>),
    /// The pointer on the canvas.
    Canvas(Input),
    /// A choice of output or of one of its settings.
    Setting(Edit),
    /// The Apply button.
    Apply,
    /// What the trial reports.
    Trial(Update),
    /// The Keep or the Take back button.
    Ask(Ask),
    /// The answer to a [`Message::Ask`].
    Answered(Ask, Answer),
    Escape,
    /// The time, while a countdown runs.
    Tick(Instant),
    CloseRequested,
    /// The dialog's button.
    Dismiss,
    /// The Profiles button and the list's Back button.
    ShowProfiles(bool),
    /// The answer to [`profiles::list`].
    Listed(Result<profiles::Listing, String>),
    /// A button or field of the list.
    Profiles(profiles::Message),
    /// The answer to [`profiles::change`].
    Changed(Result<Vec<String>, String>),
    /// The "Import script…" and "Export script…" buttons.
    ShowScripts(scripts::Kind),
    /// A button or field of the file dialog.
    Scripts(scripts::Message),
    /// What the display's change events say (R-GUI-8).
    Follow(follow::Event),
    /// The monitors, read again after a change, by the number of the [`Effect::Reread`]
    /// that asked: only the answer to the last one asked counts.
    Reread(u64, Result<Vec<Monitor>, String>),
    /// A button or field of "Save as new profile…".
    Save(saving::Message),
    /// The answer to [`saving::save`].
    Saved(Result<saving::Outcome, String>),
}

/// What [`App::update`] wants done.
#[derive(Debug)]
pub enum Effect {
    Nothing,
    /// Start a trial of `layout`, made for the monitors `seen`.
    Start {
        seen: Vec<Monitor>,
        layout: crabrandr_core::model::Layout,
    },
    /// Start a trial of a saved profile or layout, with `seen` as the monitors.
    StartSaved {
        seen: Vec<Monitor>,
        entry: profiles::Entry,
    },
    /// What the file dialog wants: a folder read, or a script imported or exported.
    Scripts(scripts::Effect),
    /// Read the profile list.
    List,
    /// Change the saved profiles.
    Change(profiles::Change),
    /// [`Effect::Reread`] and the profile list.
    ReloadAll(u64),
    /// Keep or take back the trial.
    Ask(Ask, Arc<Control>),
    /// Read the monitors again, keeping the edits where they fit (R-GUI-8); the number
    /// goes back with the answer.
    Reread(u64),
    /// Save the layout on screen as a profile (R-GUI-8).
    Save(saving::Request),
    /// Close the window.
    Exit,
    /// Quit without waiting for what still runs.
    Abandon,
}

/// Where the trial is.
#[derive(Debug, Clone)]
pub enum Trial {
    None,
    /// Asked for; no answer yet.
    Starting,
    Running {
        control: Arc<Control>,
        deadline: Instant,
        timeout_secs: u32,
        asked: Option<Ask>,
    },
}

/// A message the user has to dismiss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    pub title: String,
    pub lines: Vec<String>,
}

impl Dialog {
    fn new(title: &str, lines: Vec<String>) -> Self {
        Self {
            title: title.to_owned(),
            lines,
        }
    }
}

#[derive(Debug)]
pub struct App {
    connection: Connection,
    appearance: Appearance,
    editor: Editor,
    /// Why the monitors could not be read.
    unread: Option<String>,
    trial: Trial,
    /// The last time a countdown tick brought.
    now: Instant,
    /// What the last apply led to, one line each.
    outcome: Vec<String>,
    dialog: Option<Dialog>,
    /// The window is to close once no trial runs and no profile is being changed.
    closing: bool,
    /// When closing was first asked for and not done at once.
    close_asked: Option<Instant>,
    /// The window waited [`CLOSE_WAIT`] and said so: the next close request quits.
    overdue: bool,
    /// The trial ended while the window waited to close and Keep was not yet answered: the
    /// answer is waited for, as it may say that the layout was not saved.
    keep_unanswered: Option<bool>,
    /// The list of profiles is shown in place of the editor.
    listing: bool,
    profiles: profiles::Panel,
    /// The file dialog for ARandR scripts, shown in place of the editor while open.
    scripts: scripts::Panel,
    /// What the trial asked for last is of, if it was applied from the list.
    keeping: Option<profiles::Entry>,
    /// Where the display's change events come from; `None` without a session.
    follow: Option<follow::Source>,
    /// Why the display's change events cannot be had, while they cannot.
    unfollowed: Option<String>,
    /// What the last change of the monitors was, and what became of the edits.
    notice: Vec<String>,
    /// What changed of the monitors while a trial was asked for or runs; gone once it ends.
    trial_notice: Vec<String>,
    /// The monitors changed while a trial was asked for or ran: they are read again once
    /// it has ended.
    moved_in_trial: bool,
    /// The monitors were read once: before that, a re-read is the first reading, and
    /// after it the reading made at the start comes too late to count.
    loaded: bool,
    /// The number of the last [`Effect::Reread`] asked for.
    rereads: u64,
    /// "Save as new profile…".
    saving: saving::Panel,
}

impl App {
    /// The state at the start: with a session, waiting for [`probe`]; without one, showing
    /// why there is none.
    pub fn new(session: &Result<Arc<Session>, String>) -> Self {
        let connection = match session {
            Ok(_) => Connection::Checking,
            Err(error) => Connection::Failed(error.clone()),
        };
        Self {
            connection,
            appearance: Appearance::None,
            editor: Editor::default(),
            unread: None,
            trial: Trial::None,
            now: Instant::now(),
            outcome: Vec::new(),
            dialog: None,
            closing: false,
            close_asked: None,
            overdue: false,
            keep_unanswered: None,
            listing: false,
            profiles: profiles::Panel::default(),
            scripts: scripts::Panel::new(
                session
                    .as_ref()
                    .ok()
                    .and_then(|session| session.home.as_deref()),
            ),
            keeping: None,
            follow: session.as_ref().ok().map(|s| follow::Source(Arc::clone(s))),
            unfollowed: None,
            notice: Vec::new(),
            trial_notice: Vec::new(),
            moved_in_trial: false,
            loaded: false,
            rereads: 0,
            saving: saving::Panel::default(),
        }
    }

    pub fn update(&mut self, message: Message) -> Effect {
        match message {
            Message::Probed(Ok(mode)) => self.connection = Connection::Ready(mode),
            Message::Probed(Err(error)) => self.connection = Connection::Failed(error),
            Message::AppearanceChanged(appearance) => self.appearance = appearance,
            // A reading asked for later has arrived already: this one is older.
            Message::Loaded(_) if self.loaded => {}
            Message::Loaded(Ok(monitors)) => self.loaded(monitors),
            Message::Loaded(Err(error)) => self.unread = Some(error),
            // The layout on trial is what the editor shows: it stays as it is.
            Message::Canvas(_) | Message::Setting(_) if self.busy() => {}
            Message::Canvas(input) => self.editor.update(input),
            Message::Setting(edit) => self.editor.edit(edit),
            Message::Apply => return self.apply(),
            Message::Trial(update) => return self.trial_update(update),
            Message::Ask(ask) => return self.ask(ask),
            Message::Escape if self.dialog.is_some() && !self.busy() => self.dialog = None,
            Message::Escape if self.scripts.kind().is_some() => self.scripts.close(),
            // In the list, without a trial: out of the question, then out of the list.
            Message::Escape if self.listing && !self.busy() => {
                if !self.profiles.cancel() {
                    self.listing = false;
                }
            }
            Message::Escape => return self.ask(Ask::TakeBack),
            Message::Answered(ask, answer) => return self.answered(ask, answer),
            Message::Tick(now) => self.tick(now),
            Message::CloseRequested => return self.close(),
            Message::Dismiss => self.dialog = None,
            Message::ShowProfiles(show) => {
                self.listing = show;
                if show {
                    self.profiles.open();
                    return Effect::List;
                }
            }
            Message::Listed(listing) => self.profiles.listed(listing),
            Message::Profiles(message) => return self.profiles_update(message),
            // Opened from the editor's buttons only, which a trial replaces.
            Message::ShowScripts(kind) if !self.busy() && !self.closing && !self.listing => {
                return Effect::Scripts(self.scripts.open(kind));
            }
            Message::ShowScripts(_) => {}
            Message::Scripts(message) => return self.scripts_update(message),
            Message::Changed(result) => {
                self.profiles.changed(result);
                return if self.closing && !self.busy() {
                    Effect::Exit
                } else {
                    Effect::List
                };
            }
            Message::Follow(follow::Event::Following) => self.unfollowed = None,
            Message::Follow(follow::Event::Failed(why)) => self.unfollowed = Some(why),
            Message::Follow(follow::Event::Changed) => return self.reread_effect(),
            // A later reading is on its way.
            Message::Reread(number, _) if number != self.rereads => {}
            Message::Reread(_, Err(error)) => self.unread = Some(error),
            Message::Reread(_, Ok(monitors)) => return self.reread(monitors),
            Message::Save(message) => {
                let free = !self.busy() && !self.closing;
                if let Some(request) = self.saving.update(message, free) {
                    return Effect::Save(request);
                }
            }
            Message::Saved(outcome) => {
                let saved = self.saving.saved(outcome);
                if self.closing && !self.busy() && !self.profiles.working() {
                    return Effect::Exit;
                }
                // A new profile, or another name: the list's marks are of before.
                if saved && self.listing {
                    return Effect::List;
                }
            }
        }
        Effect::Nothing
    }

    /// Asks for the monitors to be read again after a trial, and for the profile list if
    /// it is shown: a kept trial may have saved a profile or changed which one is used.
    fn read_back(&mut self) -> Effect {
        match self.reread_effect() {
            Effect::Reread(number) if self.listing => Effect::ReloadAll(number),
            effect => effect,
        }
    }

    /// Asks for the monitors to be read again.
    fn reread_effect(&mut self) -> Effect {
        self.rereads += 1;
        Effect::Reread(self.rereads)
    }

    /// The first reading of the monitors.
    fn loaded(&mut self, monitors: Vec<Monitor>) {
        self.unread = None;
        self.loaded = true;
        let followed = self.editor.load(monitors);
        if followed.is_news() {
            self.after_change(&followed);
        }
    }

    /// The monitors read again, after the display changed or after a trial (R-GUI-8).
    fn reread(&mut self, monitors: Vec<Monitor>) -> Effect {
        self.unread = None;
        if !self.loaded {
            // Before the first reading arrived: this is the first.
            self.loaded(monitors);
            return Effect::Nothing;
        }
        if self.busy() {
            // The trial and the layout it shows stay as they are; how it ends is said only
            // as it is reported.
            if trial::setup_changed(self.editor.monitors(), &monitors) {
                self.moved_in_trial = true;
                let followed = Followed::between(self.editor.monitors(), &monitors);
                self.trial_notice = vec![format!(
                    "The connected monitors changed during the trial{}. The editor still shows \
                     the layout on trial, made for the monitors before; it shows those \
                     connected then once the trial has ended.",
                    change_parts(&followed)
                        .map(|parts| format!(" ({parts})"))
                        .unwrap_or_default()
                )];
            } else {
                // Back as they were when the trial began.
                self.trial_notice.clear();
            }
            return Effect::Nothing;
        }
        let followed = self.editor.follow(monitors);
        if !followed.is_news() {
            return Effect::Nothing;
        }
        self.after_change(&followed);
        // The marks were of the setup from before.
        if followed.setup_changed && self.listing && !self.closing {
            Effect::List
        } else {
            Effect::Nothing
        }
    }

    /// Says what changed and what became of the edits.
    fn after_change(&mut self, followed: &Followed) {
        if followed.setup_changed {
            self.saving.setup_changed();
        }
        self.notice = change_notice(followed);
    }

    /// The trial has ended or never started: what was said of it is over.
    fn trial_over(&mut self) {
        self.trial = Trial::None;
        self.trial_notice.clear();
    }

    /// Whether a trial is asked for or runs.
    fn busy(&self) -> bool {
        !matches!(self.trial, Trial::None)
    }

    /// Whether a trial can be asked for now.
    fn can_apply(&self) -> bool {
        !self.busy()
            && !self.closing
            && !self.profiles.working()
            && !self.editor.monitors().is_empty()
    }

    fn begin_trial(&mut self) {
        self.trial = Trial::Starting;
        self.keeping = None;
        self.outcome.clear();
        self.notice.clear();
        self.dialog = None;
    }

    fn profiles_update(&mut self, message: profiles::Message) -> Effect {
        // Nothing is changed or applied beside a trial, and no apply without monitors.
        let apply = matches!(message, profiles::Message::Apply(_));
        if self.busy() || self.closing || (apply && !self.can_apply()) {
            return Effect::Nothing;
        }
        match self.profiles.update(message) {
            profiles::Effect::Nothing => Effect::Nothing,
            profiles::Effect::Change(change) => Effect::Change(change),
            profiles::Effect::Apply(entry) => {
                self.begin_trial();
                self.keeping = Some(entry.clone());
                Effect::StartSaved {
                    seen: self.editor.monitors().to_vec(),
                    entry,
                }
            }
        }
    }

    fn scripts_update(&mut self, message: scripts::Message) -> Effect {
        // While the window waits to close, nothing new is started.
        let starts = matches!(message, scripts::Message::Accept);
        if starts && self.closing {
            return Effect::Nothing;
        }
        let finishes = self.scripts.working();
        let effect = self.scripts.update(message);
        if let Some((title, why)) = self.scripts.take_failure() {
            // The window stays, for the failure and the warnings to be read.
            self.keep_open();
            self.show(Dialog::new(title, vec![why]));
        }
        if finishes && !self.scripts.working() && self.closing {
            if !self.scripts.has_warnings() {
                return Effect::Exit;
            }
            // The import went through, but its warnings are to be read: the window stays,
            // and closes when asked anew.
            self.keep_open();
        }
        match effect {
            scripts::Effect::Nothing => Effect::Nothing,
            effect => Effect::Scripts(effect),
        }
    }

    fn apply(&mut self) -> Effect {
        if !self.can_apply() {
            return Effect::Nothing;
        }
        self.begin_trial();
        Effect::Start {
            seen: self.editor.monitors().to_vec(),
            layout: self.editor.layout(),
        }
    }

    fn trial_update(&mut self, update: Update) -> Effect {
        match update {
            Update::SetupChanged(monitors) => {
                self.trial_over();
                self.moved_in_trial = false;
                // The window stays, for this to be read.
                self.keep_open();
                let followed = self.editor.follow(monitors);
                self.after_change(&followed);
                self.dialog = Some(Dialog::new(
                    "Not applied",
                    vec![
                        "The connected monitors changed since they were read: nothing was \
                         applied."
                            .to_owned(),
                        "The editor shows them as they are now; what became of your edits is \
                         said below it."
                            .to_owned(),
                    ],
                ));
                // The marks were of the setup from before.
                if self.listing && !self.closing {
                    return Effect::List;
                }
            }
            Update::Refused(failure) => {
                self.trial_over();
                let moved = std::mem::take(&mut self.moved_in_trial);
                // Even a layout refused unchanged is to be read before the window goes.
                self.keep_open();
                self.dialog = Some(Dialog::new("Apply failed", failure.lines()));
                // After a rollback that failed or a connection lost, the screen may show
                // anything: the editor is to show what it shows.
                let unsure = failure.detail.as_ref().is_some_and(|detail| {
                    matches!(detail.rollback, Rollback::Failed | Rollback::Unknown)
                });
                if unsure {
                    // What was on trial is no edit: the next apply must not send it
                    // again unasked.
                    self.editor.accept();
                    return self.read_back();
                }
                if moved {
                    return self.reread_effect();
                }
            }
            Update::Started {
                control,
                deadline,
                timeout_secs,
                warnings,
            } => {
                self.now = Instant::now();
                self.outcome = warnings;
                let asked = self.closing.then_some(Ask::TakeBack);
                self.trial = Trial::Running {
                    control: Arc::clone(&control),
                    deadline,
                    timeout_secs,
                    asked,
                };
                if let Some(ask) = asked {
                    // The take-back asked only now gets a full wait of its own.
                    self.drop_waiting();
                    self.overdue = false;
                    self.close_asked = Some(self.now);
                    return Effect::Ask(ask, control);
                }
                // The lid may have changed since the list was read, and with it what
                // keeping saves over.
                return if self.keeping.is_some() {
                    Effect::List
                } else {
                    Effect::Nothing
                };
            }
            Update::Ended(ended) => {
                let keeping = matches!(
                    self.trial,
                    Trial::Running {
                        asked: Some(Ask::Keep),
                        ..
                    }
                );
                self.trial_over();
                // Anything but kept or taken back is to be read before the window goes.
                if !matches!(
                    ended,
                    Ended::Confirmed | Ended::Reverted(_) | Ended::TimedOut(_)
                ) {
                    self.keep_open();
                }
                let reload = self.ended(ended);
                if reload {
                    // What the trial showed is no longer an edit, whenever it is read.
                    self.editor.accept();
                }
                let moved = std::mem::take(&mut self.moved_in_trial);
                if self.closing && keeping {
                    self.keep_unanswered = Some(reload);
                    // What was said of waiting for the trial no longer holds; the wait
                    // for the answer begins anew, with its own notice.
                    self.drop_waiting();
                    self.overdue = false;
                    self.close_asked = Some(Instant::now());
                    return Effect::Nothing;
                }
                if !self.closing && reload {
                    return self.read_back();
                }
                // Taken back while the monitors changed: the edits are kept where they fit.
                if !self.closing && moved {
                    return self.reread_effect();
                }
            }
        }
        if self.closing {
            Effect::Exit
        } else {
            Effect::Nothing
        }
    }

    /// Shows how the trial ended; whether the monitors are to be read again. After a
    /// layout taken back the editor keeps the edits; after anything else it is to show
    /// what the screen shows.
    fn ended(&mut self, ended: Ended) -> bool {
        let kept = "Your changes are still in the editor.";
        let status = "`crabrandr status` tells more.";
        let mut warned = Vec::new();
        let (line, dialog, reload) = match ended {
            Ended::Confirmed => ("Kept the new layout.".to_owned(), None, true),
            Ended::Reverted(warnings) => {
                warned = warnings;
                (
                    format!("Taken back: the layout from before is on screen again. {kept}"),
                    None,
                    false,
                )
            }
            Ended::TimedOut(warnings) => {
                warned = warnings;
                (
                    format!("Not kept in time: the layout from before is on screen again. {kept}"),
                    None,
                    false,
                )
            }
            Ended::RevertFailed(why) => {
                let line = "The layout could not be taken back; it is still shown, unsaved.";
                let dialog = Dialog::new("Not taken back", vec![line.to_owned(), why]);
                (line.to_owned(), Some(dialog), true)
            }
            Ended::RevertPending(why) => {
                let line = "The connection to the display was lost while taking the layout \
                            back: what the screen shows is unknown.";
                let dialog = Dialog::new(
                    "Not taken back",
                    vec![
                        line.to_owned(),
                        why,
                        "The layout from before is restored at the next apply or when the \
                         crabrandr daemon starts."
                            .to_owned(),
                    ],
                );
                (line.to_owned(), Some(dialog), true)
            }
            Ended::RevertUnsure(why, record) => {
                let line = "The layout could not be taken back, and what the screen shows now \
                            is not known for sure.";
                let dialog = Dialog::new(
                    "Not taken back",
                    vec![
                        line.to_owned(),
                        why,
                        record_line(record).to_owned(),
                        status.to_owned(),
                    ],
                );
                (line.to_owned(), Some(dialog), true)
            }
            Ended::Unknown => {
                let line = "The daemon ended the trial in a way this version does not know: \
                            whether the layout was kept or taken back is unknown.";
                let dialog = Dialog::new("Trial ended", vec![line.to_owned(), status.to_owned()]);
                (line.to_owned(), Some(dialog), true)
            }
            Ended::Lost(why) => {
                let line = "Lost track of the trial: whether the layout was kept or taken back \
                            is unknown.";
                let dialog = Dialog::new(
                    "Trial lost",
                    vec![
                        format!("The trial could not be followed to its end: {why}"),
                        line.to_owned(),
                        status.to_owned(),
                    ],
                );
                (line.to_owned(), Some(dialog), true)
            }
        };
        // What a running trial needed saying does not outlast it.
        self.outcome.retain(|note| note != trial::NO_DAEMON_NOTE);
        self.outcome.push(line);
        self.outcome.extend(warned);
        if let Some(dialog) = dialog {
            self.show(dialog);
        }
        reload
    }

    /// Opens `dialog`, or adds its lines to the one open: the answer to a request and the
    /// end of the trial may come in either order, and neither may hide the other.
    fn show(&mut self, dialog: Dialog) {
        match &mut self.dialog {
            Some(open) => {
                for line in dialog.lines {
                    if !open.lines.contains(&line) {
                        open.lines.push(line);
                    }
                }
            }
            None => self.dialog = Some(dialog),
        }
    }

    fn ask(&mut self, ask: Ask) -> Effect {
        match &mut self.trial {
            Trial::Running {
                control,
                asked: asked @ None,
                ..
            } => {
                *asked = Some(ask);
                Effect::Ask(ask, Arc::clone(control))
            }
            _ => Effect::Nothing,
        }
    }

    fn answered(&mut self, ask: Ask, answer: Answer) -> Effect {
        match answer {
            Ok(warnings) => self.outcome.extend(warnings),
            // The trial ended before the request arrived: how it ended is said by its end.
            Err(failure)
                if ask == Ask::TakeBack
                    && failure.detail.is_none()
                    && failure.message == trial::ALREADY_ENDED => {}
            Err(failure) => {
                let title = match ask {
                    Ask::Keep => "Not kept",
                    Ask::TakeBack => "Not taken back",
                };
                // The window stays, for the failure to be read.
                self.keep_open();
                self.show(Dialog::new(title, failure.lines()));
            }
        }
        // A request that failed while the trial goes on can be made again.
        if let Trial::Running { asked, .. } = &mut self.trial {
            *asked = None;
        }
        // Set when the trial ended first: whether its end has the monitors read again.
        let Some(reload) = self.keep_unanswered.take() else {
            return Effect::Nothing;
        };
        if self.closing {
            Effect::Exit
        } else if !reload {
            Effect::Nothing
        } else {
            self.read_back()
        }
    }

    /// A request to close: at once without a trial, otherwise once it has ended, which
    /// taking it back brings about. A daemon or a display that hangs may never end it, so
    /// once the window has waited [`CLOSE_WAIT`] and said so, the next request quits.
    fn close(&mut self) -> Effect {
        if self.overdue && self.waits_on_others() {
            return Effect::Abandon;
        }
        self.closing = true;
        self.close_asked.get_or_insert_with(Instant::now);
        match &self.trial {
            Trial::None
                if self.profiles.working()
                    || self.saving.working()
                    || self.scripts.working()
                    || self.keep_unanswered.is_some() =>
            {
                Effect::Nothing
            }
            Trial::None => Effect::Exit,
            Trial::Starting => Effect::Nothing,
            Trial::Running { .. } => self.ask(Ask::TakeBack),
        }
    }

    /// Whether closing waits for something a hung daemon or display can hold up. A change
    /// of profile files is not such a thing, and is waited for.
    fn waits_on_others(&self) -> bool {
        self.busy() || self.keep_unanswered.is_some() || self.scripts.working()
    }

    /// Gives up closing, and with it what was said about waiting for it.
    fn keep_open(&mut self) {
        self.drop_waiting();
        self.closing = false;
        self.close_asked = None;
        self.overdue = false;
    }

    /// Takes the lines of the "Still waiting" notice away, once they no longer hold.
    fn drop_waiting(&mut self) {
        if !self.overdue {
            return;
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.lines.retain(|line| {
                let line = line.as_str();
                !STILL_TRIAL.contains(&line)
                    && !STILL_SCRIPT.contains(&line)
                    && !STILL_KEEP.contains(&line)
            });
            if dialog.lines.is_empty() {
                self.dialog = None;
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        self.now = now;
        let waited = self
            .close_asked
            .is_some_and(|asked| now.saturating_duration_since(asked) >= CLOSE_WAIT);
        if !waited || self.overdue || !self.waits_on_others() {
            return;
        }
        self.overdue = true;
        let lines: &[&str] = if self.busy() {
            &STILL_TRIAL
        } else if self.keep_unanswered.is_some() {
            &STILL_KEEP
        } else {
            &STILL_SCRIPT
        };
        let lines = lines.iter().map(|&line| line.to_owned()).collect();
        self.show(Dialog::new("Still waiting", lines));
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    pub fn trial(&self) -> &Trial {
        &self.trial
    }

    /// Whether the list of profiles is shown.
    pub fn listing(&self) -> bool {
        self.listing
    }

    pub fn profiles(&self) -> &profiles::Panel {
        &self.profiles
    }

    pub fn scripts(&self) -> &scripts::Panel {
        &self.scripts
    }

    pub fn saving(&self) -> &saving::Panel {
        &self.saving
    }

    pub fn dialog(&self) -> Option<&Dialog> {
        self.dialog.as_ref()
    }

    pub fn theme(&self) -> Theme {
        theme_of(self.appearance)
    }

    /// The line the window shows. The daemon is looked for once, so the line says when:
    /// one may start or stop later, and every apply looks again.
    pub fn status_line(&self) -> String {
        match &self.connection {
            Connection::Checking => "Looking for the crabrandr daemon…".to_owned(),
            Connection::Ready(Mode::Daemon) => {
                "At start, the crabrandr daemon was running.".to_owned()
            }
            Connection::Ready(Mode::Direct) => {
                "At start, no crabrandr daemon was running.".to_owned()
            }
            Connection::Failed(error) => error.clone(),
        }
    }

    /// The line next to the Apply button, or the countdown and the buttons of a trial.
    pub fn trial_line(&self) -> String {
        match &self.trial {
            Trial::None => String::new(),
            Trial::Starting => "Applying…".to_owned(),
            Trial::Running {
                asked: Some(Ask::Keep),
                ..
            } => "Keeping the layout…".to_owned(),
            Trial::Running {
                asked: Some(Ask::TakeBack),
                ..
            } => "Taking the layout back…".to_owned(),
            Trial::Running { deadline, .. } => match left(*deadline, self.now) {
                0 => "Time is up: waiting for the layout to be taken back…".to_owned(),
                secs => format!("Keep this layout? It is taken back in {secs} s."),
            },
        }
    }

    /// The text under the canvas.
    pub fn notes(&self) -> Vec<String> {
        let mut notes: Vec<String> = self.unread.iter().cloned().collect();
        notes.extend(self.unfollowed.iter().map(|why| {
            format!(
                "Changes of the monitors are not followed now ({why}); tried again every {} s.",
                follow::RETRY.as_secs()
            )
        }));
        notes.extend(self.trial_notice.iter().cloned());
        notes.extend(self.notice.iter().cloned());
        if let (Trial::Running { .. }, Some(entry)) = (&self.trial, &self.keeping)
            && let Some(note) = self.profiles.keep_note(entry)
        {
            notes.push(format!("Before you choose: {note}."));
        }
        notes.extend(self.outcome.iter().cloned());
        notes.extend(self.editor.notes());
        notes
    }

    fn controls(&self) -> Element<'_, Message> {
        let running = |asked: Option<Ask>| {
            let open = asked.is_none();
            row![
                text(self.trial_line()),
                button("Keep").on_press_maybe(open.then_some(Message::Ask(Ask::Keep))),
                button("Take back (Esc)")
                    .on_press_maybe(open.then_some(Message::Ask(Ask::TakeBack))),
            ]
            .spacing(8)
            .into()
        };
        match &self.trial {
            Trial::None => row![
                button("Apply").on_press_maybe(self.can_apply().then_some(Message::Apply)),
                button("Profiles…").on_press(Message::ShowProfiles(true)),
                button("Import script…").on_press(Message::ShowScripts(scripts::Kind::Import)),
                button("Export script…").on_press(Message::ShowScripts(scripts::Kind::Export)),
                button("Save as new profile…").on_press_maybe(
                    (!self.closing).then_some(Message::Save(saving::Message::Open))
                ),
            ]
            .spacing(8)
            .into(),
            Trial::Starting => text(self.trial_line()).into(),
            Trial::Running { asked, .. } => running(*asked),
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let notes: Vec<Element<'_, Message>> = self
            .notes()
            .into_iter()
            .map(|note| text(note).into())
            .collect();
        let mut column = if self.scripts.kind().is_some() {
            column![self.scripts.view().map(Message::Scripts)]
        } else if self.listing {
            self.list_view()
        } else {
            let column = column![
                text(self.status_line()),
                text("Drag an output to move it. Hold Shift to place it without snapping."),
                self.editor.view().map(Message::Canvas),
                self.editor.panel().map(Message::Setting),
                self.controls(),
            ];
            // Only while there is something to show, so that the canvas keeps the room.
            if self.saving.is_open() || !self.saving.notes().is_empty() {
                column.push(
                    self.saving
                        .view(!self.busy() && !self.closing, self.editor.has_edits())
                        .map(Message::Save),
                )
            } else {
                column
            }
        };
        // Only while there are notes, and no taller than leaves the rest its room: more of
        // them than that scroll.
        if !notes.is_empty() {
            let notes = scrollable(Column::with_children(notes).spacing(8).width(Length::Fill));
            column = column.push(container(notes).max_height(NOTES));
        }
        let column = column.spacing(8);
        let base = container(column).padding(16).center(Length::Fill);
        let view: Element<'_, Message> = match &self.dialog {
            None => base.into(),
            Some(dialog) => {
                let lines = dialog.lines.iter().map(|line| text(line.as_str()).into());
                let body = column![text(dialog.title.as_str()).size(20)]
                    .extend(lines)
                    .push(button("OK").on_press(Message::Dismiss))
                    .spacing(8)
                    .max_width(600);
                let boxed = container(body).padding(16).style(container::bordered_box);
                stack![base, opaque(center(boxed))].into()
            }
        };
        repaint::whole(view)
    }

    /// The list in place of the editor, under the way back and a running trial.
    fn list_view(&self) -> Column<'_, Message> {
        let back = button("Back to the editor").on_press(Message::ShowProfiles(false));
        let mut column = column![back];
        if self.busy() {
            column = column.push(self.controls());
        }
        let free = !self.busy() && !self.closing;
        column.push(self.profiles.view(free).map(Message::Profiles))
    }

    fn subscription(&self) -> Subscription<Message> {
        let waiting = self.closing && !self.overdue && self.waits_on_others();
        let ticks = if waiting || matches!(self.trial, Trial::Running { .. }) {
            iced::time::every(TICK).map(Message::Tick)
        } else {
            Subscription::none()
        };
        Subscription::batch([
            system::theme_changes().map(Message::AppearanceChanged),
            keyboard::listen().filter_map(|event| escape(&event).then_some(Message::Escape)),
            window::close_requests().map(|_| Message::CloseRequested),
            ticks,
            match &self.follow {
                Some(source) => follow::subscription(source).map(Message::Follow),
                None => Subscription::none(),
            },
        ])
    }
}

/// How the monitors changed, as "gone: …; new: …"; `None` when no monitor came, went or
/// changed by itself.
fn change_parts(followed: &Followed) -> Option<String> {
    let mut parts = Vec::new();
    for (list, what) in [
        (&followed.went, "gone"),
        (&followed.came, "new"),
        (&followed.changed, "changed"),
    ] {
        if !list.is_empty() {
            parts.push(format!("{what}: {}", names(list)));
        }
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The line that says how the monitors changed.
fn changed_line(followed: &Followed) -> String {
    match change_parts(followed) {
        None => "The connected monitors changed. The editor shows those connected now.".to_owned(),
        Some(parts) => format!(
            "The connected monitors changed ({parts}). The editor shows those connected now."
        ),
    }
}

fn names(list: &[ConnectorName]) -> String {
    list.iter()
        .map(|c| c.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the window says after the monitors changed, or edits not applied were kept, came
/// back, wait or went (R-GUI-8).
fn change_notice(followed: &Followed) -> Vec<String> {
    let mut lines = Vec::new();
    if followed.setup_changed {
        lines.push(changed_line(followed));
    }
    if !followed.kept.is_empty() {
        lines.push(format!(
            "Your edits of {} are kept, marked and not applied.",
            names(&followed.kept)
        ));
    }
    if !followed.restored.is_empty() {
        lines.push(format!(
            "Your edits of {}, set aside earlier, are back, marked and not applied.",
            names(&followed.restored)
        ));
    }
    // Beside edits of the same output that are kept or back, those waiting are older ones.
    let (older, waiting): (Vec<_>, Vec<_>) = followed
        .waiting
        .iter()
        .cloned()
        .partition(|c| followed.kept.contains(c) || followed.restored.contains(c));
    for (whose, outputs) in [("Your", waiting), ("Your earlier", older)] {
        if !outputs.is_empty() {
            lines.push(format!(
                "{whose} edits of {} stay set aside: they do not fit the monitor as it is \
                 connected now. They come back once it offers what it did, while this window is \
                 open.",
                names(&outputs)
            ));
        }
    }
    if !followed.superseded.is_empty() {
        lines.push(format!(
            "Your earlier edits of {}, set aside, are dropped: those you made since take their \
             place.",
            names(&followed.superseded)
        ));
    }
    let dropped = |why: Dropped| -> Vec<ConnectorName> {
        followed
            .dropped
            .iter()
            .filter(|(_, w)| *w == why)
            .map(|(c, _)| c.clone())
            .collect()
    };
    for (why, line) in [
        (
            Dropped::Gone,
            "are set aside: it is no longer connected. They come back if it is connected \
             again, on any connector, while this window is open.",
        ),
        (
            Dropped::Changed,
            "are set aside: it offers other modes or settings now. They come back once it \
             offers what it did, while this window is open.",
        ),
        (
            Dropped::NothingOn,
            "are dropped: kept, they would leave no output on.",
        ),
    ] {
        let outputs = dropped(why);
        if !outputs.is_empty() {
            lines.push(format!("Your edits of {} {line}", names(&outputs)));
        }
    }
    if followed.setup_changed {
        lines.push(
            "\"Save as new profile…\" saves what is on screen as a new profile for the \
             monitors connected now."
                .to_owned(),
        );
    }
    lines
}

/// How often the countdown is redrawn.
const TICK: Duration = Duration::from_millis(250);

/// How long a window asked to close waits before it offers to quit all the same.
pub const CLOSE_WAIT: Duration = Duration::from_secs(10);

/// Said when the trial has not ended [`CLOSE_WAIT`] after a close request.
const STILL_TRIAL: [&str; 4] = [
    "The trial has not ended: the daemon or the display is slow or does not answer.",
    "Close the window again to quit now.",
    "A daemon takes back a trial that was not kept when its time is up; one that hangs, \
     only once it runs again or at its next start.",
    "Without a daemon, a helper takes such a trial back once this window has quit; if it \
     cannot reach the display, the next apply or daemon start does.",
];

/// The same for a Keep whose answer does not come after the trial has ended.
const STILL_KEEP: [&str; 2] = [
    "The answer to Keep has not come: whether the layout was saved is not known.",
    "Close the window again to quit now.",
];

/// The same for an import or export.
const STILL_SCRIPT: [&str; 2] = [
    "The import or export has not finished: the display may not answer.",
    "Close the window again to quit now; the file may then be missing or incomplete.",
];

/// The most room, in logical pixels, the notes under the canvas take; more of them scroll.
const NOTES: f32 = 64.0;

/// What the dialog says about the record of a trial that leaves the screen unsure.
fn record_line(record: trial::Record) -> &'static str {
    match record {
        trial::Record::Stays => {
            "The record of the trial stays: the next apply or daemon start tries to restore \
             the layout from before it."
        }
        trial::Record::Gone => {
            "No usable record of the trial is left: nothing takes it back later."
        }
        trial::Record::Unknown => {
            "The record of the trial cannot be read: whether a later run takes it back is not \
             known."
        }
    }
}

/// Whole seconds from `now` to `deadline`, rounded up.
fn left(deadline: Instant, now: Instant) -> u64 {
    let left = deadline.saturating_duration_since(now);
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

/// Whether `event` is a press of Escape.
fn escape(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: Pressed::Named(Named::Escape),
            ..
        }
    )
}

/// The theme for the system's preference; light without one.
pub(crate) fn theme_of(appearance: Appearance) -> Theme {
    match appearance {
        Appearance::Dark => Theme::Dark,
        Appearance::Light | Appearance::None => Theme::Light,
    }
}

/// Asks where applies go, on a thread of its own: a daemon that does not answer must not
/// freeze the window.
pub async fn probe(session: Arc<Session>) -> Result<Mode, String> {
    detached(move || session.mode().map_err(|error| format!("{error:#}")))
        .await
        .unwrap_or_else(|| Err("cannot look for the daemon: the task failed".to_owned()))
}

/// The state at the start, and what is asked for at once: the system's light or dark
/// preference and, with a session, where applies go and what is connected.
fn boot(session: &Result<Arc<Session>, String>) -> (App, Task<Message>) {
    let appearance = system::theme().map(Message::AppearanceChanged);
    let asked = match session {
        Ok(session) => Task::batch([
            Task::perform(probe(Arc::clone(session)), Message::Probed),
            Task::perform(blocking(Arc::clone(session), editor::read), Message::Loaded),
        ]),
        Err(_) => Task::none(),
    };
    (App::new(session), Task::batch([appearance, asked]))
}

/// Carries out what [`App::update`] asked for.
fn perform(effect: Effect, session: &Result<Arc<Session>, String>) -> Task<Message> {
    match effect {
        Effect::Nothing => Task::none(),
        Effect::Exit => iced::exit(),
        // Not `iced::exit`: dropping a running trial waits for it, which is what hangs. The
        // helper of an in-process trial sees this process gone and takes it back.
        Effect::Abandon => {
            eprintln!(
                "crabrandr-gui: quit while still waiting; `crabrandr status` tells what \
                 became of the trial"
            );
            std::process::exit(1)
        }
        Effect::Ask(ask, control) => Task::perform(answer(ask, control), move |answer| {
            Message::Answered(ask, answer)
        }),
        Effect::Start { seen, layout } => match session {
            Ok(session) => Task::run(
                trial::start(Arc::clone(session), seen, layout),
                Message::Trial,
            ),
            Err(error) => Task::done(Message::Trial(Update::Refused(Failure::plain(error)))),
        },
        Effect::Reread(number) => match session {
            Ok(session) => {
                Task::perform(blocking(Arc::clone(session), editor::read), move |read| {
                    Message::Reread(number, read)
                })
            }
            Err(_) => Task::none(),
        },
        Effect::Save(saving::Request { name, replace }) => match session {
            Ok(session) => Task::perform(
                blocking(Arc::clone(session), move |session| {
                    saving::save(session, &name, replace.as_deref())
                }),
                Message::Saved,
            ),
            Err(error) => Task::done(Message::Saved(Err(error.clone()))),
        },
        Effect::StartSaved { seen, entry } => match session {
            Ok(session) => Task::run(
                trial::start_source(Arc::clone(session), seen, entry.source()),
                Message::Trial,
            ),
            Err(error) => Task::done(Message::Trial(Update::Refused(Failure::plain(error)))),
        },
        Effect::Scripts(effect) => match session {
            Ok(session) => scripts::perform(effect, session).map(Message::Scripts),
            // Without a session there is no display and no store to reach.
            Err(error) => Task::done(Message::Scripts(effect.refused(error.clone()))),
        },
        Effect::List => match session {
            Ok(session) => Task::perform(
                blocking(Arc::clone(session), profiles::list),
                Message::Listed,
            ),
            Err(error) => Task::done(Message::Listed(Err(error.clone()))),
        },
        Effect::Change(change) => match session {
            Ok(session) => Task::perform(
                blocking(Arc::clone(session), move |session| {
                    profiles::change(session, &change)
                }),
                Message::Changed,
            ),
            Err(error) => Task::done(Message::Changed(Err(error.clone()))),
        },
        Effect::ReloadAll(number) => Task::batch([
            perform(Effect::Reread(number), session),
            perform(Effect::List, session),
        ]),
    }
}

/// Keeps or takes back the trial on a thread of its own: the daemon may take a while.
async fn answer(ask: Ask, control: Arc<Control>) -> Answer {
    detached(move || match ask {
        Ask::Keep => control.confirm(),
        Ask::TakeBack => control.revert(),
    })
    .await
    .unwrap_or_else(|| Err(Failure::plain("the task failed")))
}

/// The main window: closing it is a message, so that a running trial is taken back first.
fn window_settings() -> window::Settings {
    window::Settings {
        exit_on_close_request: false,
        ..window::Settings::default()
    }
}

/// Everything iced is told about the window. Building it opens nothing, so the tests
/// check this wiring itself.
fn application(
    session: Result<Arc<Session>, String>,
) -> Application<impl Program<State = App, Message = Message, Theme = Theme>> {
    let booted = session.clone();
    iced::application(
        move || boot(&booted),
        move |app: &mut App, message| perform(app.update(message), &session),
        App::view,
    )
    .title("crabrandr")
    .window(window_settings())
    .theme(App::theme)
    .subscription(App::subscription)
}

/// [`application`] drawn at `scale` (R-GUI-7), on top of the toolkit's own scale, which is 1.
fn scaled(
    session: Result<Arc<Session>, String>,
    scale: f32,
) -> Application<impl Program<State = App, Message = Message, Theme = Theme>> {
    application(session).scale_factor(move |_| scale)
}

/// The window and the scale it is drawn at on `screen`, which it is not larger than.
fn fitted(screen: Option<(u32, u32)>, scale: f32) -> (window::Settings, f32) {
    let (size, scale) = screen::editor(screen, scale);
    let settings = window::Settings {
        size,
        ..window_settings()
    };
    (settings, scale)
}

/// Opens the window, drawn at `scale` or as much of it as `screen` (the size in pixels of
/// the monitor it opens on) has room for, and runs until it is closed.
pub fn run(
    session: Result<Arc<Session>, String>,
    scale: f64,
    screen: Option<(u32, u32)>,
) -> iced::Result {
    let (window, scale) = fitted(screen, scale as f32);
    scaled(session, scale).window(window).run()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crabrandr_core::model::{
        ConnectorName, EdidHash, Mode as VideoMode, MonitorId, OutputConfig, OutputSettings,
        Position, Reflection, RefreshRate, RequestedMode, Rotation, Scale,
    };
    use iced::{Rectangle, futures::StreamExt, mouse, window};
    use iced_core::{clipboard, layout::Limits, widget::Tree};
    use iced_futures::{boxed_stream, subscription};
    use iced_runtime::{
        Action,
        user_interface::{Cache, UserInterface},
    };

    use super::*;
    use crate::session::tests::{fake_daemon, harness};

    mod following;
    mod managing;
    mod redraw;
    mod scripts;
    mod trial;

    fn started() -> App {
        App::new(&Ok(Arc::new(harness().session)))
    }

    /// Runs the boot tasks as iced's runtime would, answering a request for the system's
    /// preference with `system`; the messages they produce.
    async fn run_boot(task: Task<Message>, system: Appearance) -> Vec<Message> {
        let mut actions = iced_runtime::task::into_stream(task).expect("no boot task");
        let mut messages = Vec::new();
        while let Some(action) = actions.next().await {
            match action {
                Action::System(iced_runtime::system::Action::GetTheme(reply)) => {
                    reply.send(system).unwrap();
                }
                Action::Output(message) => messages.push(message),
                _ => panic!("unexpected boot action"),
            }
        }
        messages
    }

    #[tokio::test]
    async fn at_start_the_window_asks_for_the_preference_and_for_the_daemon() {
        let h = harness();
        fake_daemon(h.session.socket.as_deref().unwrap(), None);
        let program = application(Ok(Arc::new(h.session)));
        let (mut app, task) = program.boot();
        let window = window::Id::unique();
        assert_eq!(Program::theme(&program, &app, window), Some(Theme::Light));

        for message in run_boot(task, Appearance::Dark).await {
            let _ = program.update(&mut app, message);
        }

        assert_eq!(Program::theme(&program, &app, window), Some(Theme::Dark));
        assert_eq!(app.connection(), &Connection::Ready(Mode::Daemon));
    }

    #[test]
    fn the_main_window_is_drawn_at_the_chosen_scale() {
        let program = scaled(Err("no session".to_owned()), 1.5);
        let (app, _) = program.boot();
        assert_eq!(
            Program::scale_factor(&program, &app, window::Id::unique()),
            1.5
        );
    }

    #[test]
    fn the_main_window_is_not_larger_than_its_screen() {
        let (window, scale) = fitted(Some((1366, 768)), 2.0);
        assert!(window.size.width * scale <= 1366.0, "{window:?} {scale}");
        assert!(window.size.height * scale <= 768.0, "{window:?} {scale}");
        // Still a window whose closing is asked about.
        assert!(!window.exit_on_close_request);
        let (window, scale) = fitted(None, 2.0);
        assert_eq!((window.size, scale), (iced::Size::new(1024.0, 768.0), 2.0));
    }

    #[tokio::test]
    async fn without_a_session_only_the_preference_is_asked_for() {
        let program = application(Err("no session".to_owned()));
        let (_, task) = program.boot();
        let messages = run_boot(task, Appearance::Dark).await;
        assert!(
            matches!(messages[..], [Message::AppearanceChanged(Appearance::Dark)]),
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn a_change_of_the_system_preference_changes_the_theme() {
        let program = application(Err("no session".to_owned()));
        let (mut app, _) = program.boot();
        let window = window::Id::unique();

        for (preference, theme) in [
            (Appearance::Dark, Theme::Dark),
            (Appearance::Light, Theme::Light),
        ] {
            // What the runtime does with an event: every recipe gets it as its input.
            let recipes = subscription::into_recipes(Program::subscription(&program, &app));
            let mut messages = Vec::new();
            for recipe in recipes {
                let event = subscription::Event::SystemThemeChanged(preference);
                let events = boxed_stream(iced::futures::stream::iter([event]));
                messages.extend(recipe.stream(events).collect::<Vec<_>>().await);
            }
            assert!(!messages.is_empty(), "nothing listens for {preference:?}");
            for message in messages {
                let _ = program.update(&mut app, message);
            }
            assert_eq!(Program::theme(&program, &app, window), Some(theme));
        }
    }

    const WINDOW: iced::Size = iced::Size::new(1024.0, 768.0);

    /// With a font iced bundles (dev-only `fira-sans` feature), so that the text takes the
    /// same room on every machine.
    fn renderer() -> iced::Renderer {
        iced::Renderer::new(iced::Font::with_name("Fira Sans"), iced::Pixels(16.0))
    }

    /// Where the canvas lies in the window.
    fn canvas_bounds(app: &App) -> Rectangle {
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer(), &limits);
        // What repaints lies under the view; then the status, the hint and the canvas.
        node.children()[1].children()[0].children()[2].bounds()
    }

    fn monitor(connector: &str, x: i32) -> Monitor {
        let id = format!("{x:064x}");
        Monitor {
            connector: ConnectorName::new(connector),
            monitor: MonitorId::Edid(EdidHash::from_hex(&id).unwrap()),
            config: OutputConfig::Enabled(OutputSettings {
                mode: RequestedMode {
                    width: 1920,
                    height: 1080,
                    refresh: None,
                    interlaced: false,
                },
                position: Position { x, y: 0 },
                rotation: Default::default(),
                reflection: Default::default(),
                scale: Default::default(),
                primary: false,
            }),
            modes: vec![VideoMode {
                width: 1920,
                height: 1080,
                refresh: None,
                interlaced: false,
            }],
            preferred_mode: None,
            capabilities: None,
        }
    }

    #[tokio::test]
    async fn at_start_the_monitors_are_read() {
        let program = application(Ok(Arc::new(harness().session)));
        let (mut app, task) = program.boot();
        for message in run_boot(task, Appearance::Light).await {
            let _ = program.update(&mut app, message);
        }
        assert_eq!(app.editor().layout().outputs.len(), 1);
        assert!(app.notes().is_empty());
    }

    /// Through the view and the program, as the runtime does it: the pointer reaches the
    /// canvas widget, and what that publishes goes to the update function.
    #[test]
    fn a_drag_on_the_canvas_moves_that_output_and_changes_nothing_else() {
        let program = application(Err("no session".to_owned()));
        let (mut app, _) = program.boot();
        let monitors = vec![monitor("eDP-1", 0), monitor("DP-1", 1920)];
        let _ = program.update(&mut app, Message::Loaded(Ok(monitors.clone())));
        let loaded = app.editor().layout();
        let (status, notes) = (app.status_line(), app.notes());

        let bounds = canvas_bounds(&app);
        let size = (bounds.width.into(), bounds.height.into());
        let right = app.editor().scene(size).boxes[1].area;
        let from = bounds.position() + (right.center() - iced::Point::ORIGIN);
        // Down and left by its size: it ends below the other one.
        let to = from + iced::Vector::new(-right.width, right.height);
        let button = mouse::Button::Left;
        for (event, at) in [
            (mouse::Event::ButtonPressed(button), from),
            (mouse::Event::CursorMoved { position: to }, to),
            (mouse::Event::ButtonReleased(button), to),
        ] {
            let mut messages = Vec::new();
            let mut renderer = renderer();
            let mut window = UserInterface::build(app.view(), WINDOW, Cache::new(), &mut renderer);
            let _ = window.update(
                &[iced::Event::Mouse(event)],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            drop(window);
            for message in messages {
                let _ = program.update(&mut app, message);
            }
        }

        let mut expected = loaded;
        let moved = expected.outputs.get_mut(&monitors[1].monitor).unwrap();
        let OutputConfig::Enabled(settings) = moved else {
            panic!("{moved:?}");
        };
        settings.position = Position { x: 0, y: 1080 };
        assert_eq!(app.editor().layout(), expected);
        assert_eq!((app.status_line(), app.notes()), (status, notes));
    }

    /// Where a part of the settings lies in the window: `path` leads down from the column
    /// holding the status, the hint, the canvas and the settings.
    fn bounds_of(app: &App, path: &[usize]) -> Rectangle {
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer(), &limits);
        let mut node = &node.children()[1].children()[0];
        let mut origin = node.bounds().position() - iced::Point::ORIGIN;
        for &child in path {
            node = &node.children()[child];
            origin += node.bounds().position() - iced::Point::ORIGIN;
        }
        Rectangle::new(iced::Point::ORIGIN + origin, node.bounds().size())
    }

    /// Hands events to the window as the runtime does, with the pointer at `at`, and the
    /// messages they produce to the update function.
    fn send(app: &mut App, events: &[iced::Event], at: iced::Point) {
        let mut messages = Vec::new();
        let mut renderer = renderer();
        let mut cache = Cache::new();
        for event in events {
            let mut window = UserInterface::build(app.view(), WINDOW, cache, &mut renderer);
            let _ = window.update(
                std::slice::from_ref(event),
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            cache = window.into_cache();
        }
        for message in messages {
            app.update(message);
        }
    }

    fn click(app: &mut App, path: &[usize]) {
        let at = bounds_of(app, path).center();
        let button = mouse::Button::Left;
        send(
            app,
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            at,
        );
    }

    fn configs(app: &App) -> Vec<OutputConfig> {
        let layout = app.editor().layout();
        layout.outputs.into_values().collect()
    }

    #[test]
    fn an_output_that_is_off_is_selected_and_turned_on_in_the_window() {
        let mut app = started();
        let mut off = monitor("DP-1", 1920);
        off.config = OutputConfig::Disabled;
        app.update(Message::Loaded(Ok(vec![monitor("eDP-1", 0), off])));
        // The panel's column: the outputs, then the settings; "Enabled" comes first there.
        let (second, enabled) = ([3, 0, 1], [3, 1, 0]);

        // The only one on: the box is there and does nothing.
        click(&mut app, &enabled);
        assert!(configs(&app)[0].is_enabled());

        click(&mut app, &second);
        click(&mut app, &enabled);
        let on = configs(&app);
        assert_eq!(
            on[1].settings().unwrap().position,
            Position { x: 1920, y: 0 }
        );
        click(&mut app, &enabled);
        assert!(!configs(&app)[1].is_enabled());
    }

    #[test]
    fn a_press_on_the_canvas_selects_that_output() {
        let mut app = started();
        app.update(Message::Loaded(Ok(vec![
            monitor("eDP-1", 0),
            monitor("DP-1", 1920),
        ])));
        let canvas = canvas_bounds(&app);
        let size = (canvas.width.into(), canvas.height.into());
        let right = app.editor().scene(size).boxes[1].area;
        let button = mouse::Button::Left;
        send(
            &mut app,
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            canvas.position() + (right.center() - iced::Point::ORIGIN),
        );
        let scene = app.editor().scene(size);
        assert!(!scene.boxes[0].selected && scene.boxes[1].selected);

        // Its box in the panel turns it off, not the other one.
        click(&mut app, &[3, 1, 0]);
        assert_eq!(configs(&app)[0].settings().map(|s| s.position.x), Some(0));
        assert!(!configs(&app)[1].is_enabled());
    }

    /// Each list and the primary box, through the window: a list takes Ctrl and the wheel
    /// to step to the entry below.
    #[test]
    fn every_setting_in_the_window_reaches_the_selected_output() {
        let mut app = started();
        let mut only = monitor("eDP-1", 0);
        let mode = |width, height, hz: f64| VideoMode {
            width,
            height,
            refresh: Some(RefreshRate::from_hz(hz).unwrap()),
            interlaced: false,
        };
        only.modes = vec![
            mode(1920, 1080, 75.0),
            mode(1920, 1080, 60.0),
            mode(1280, 720, 60.0),
        ];
        let OutputConfig::Enabled(settings) = &mut only.config else {
            panic!();
        };
        settings.mode = mode(1920, 1080, 75.0).into();
        app.update(Message::Loaded(Ok(vec![only])));

        let step = |app: &mut App, item: usize| {
            // The named row: the name, then the list.
            let at = bounds_of(app, &[3, 1, item, 1]).center();
            send(
                app,
                &[
                    iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                        iced::keyboard::Modifiers::COMMAND,
                    )),
                    iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
                    }),
                ],
                at,
            );
        };
        let settings = |app: &App| *configs(app)[0].settings().unwrap();

        step(&mut app, 2);
        assert_eq!(settings(&app).mode, mode(1920, 1080, 60.0).into());
        step(&mut app, 1);
        assert_eq!(settings(&app).mode, mode(1280, 720, 60.0).into());
        step(&mut app, 3);
        assert_eq!(settings(&app).rotation, Rotation::Left);
        step(&mut app, 4);
        assert_eq!(settings(&app).reflection, Reflection::X);
        step(&mut app, 5);
        assert_eq!(settings(&app).scale, Scale::uniform(1.25).unwrap());
        click(&mut app, &[3, 1, 6]);
        assert!(settings(&app).primary);
    }

    #[test]
    fn the_canvas_gets_the_room_the_text_leaves() {
        let mut app = started();
        app.update(Message::Loaded(Err("no RandR".to_owned())));
        let renderer = renderer();
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let rows = node.children()[1].children()[0].children();
        // The status, the hint, the canvas, the settings, the Apply button and the note.
        assert_eq!(rows.len(), 6);
        let canvas = rows[2].bounds();
        assert_eq!(canvas.width, 1024.0 - 32.0);
        assert!(canvas.height > 600.0, "{canvas:?}");
        let note = rows[5].bounds();
        assert!(note.y + note.height <= 768.0 - 32.0, "{note:?}");
    }

    #[test]
    fn many_notes_in_a_small_window_scroll_and_leave_the_canvas_its_room() {
        let small = iced::Size::new(640.0, 480.0);
        let mut app = started();
        app.update(Message::Loaded(Ok(vec![monitor("eDP-1", 0)])));
        app.outcome = (0..30).map(|i| format!("warning {i}")).collect();

        let renderer = renderer();
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, small);
        let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let rows = node.children()[1].children()[0].children();

        let (canvas, notes) = (rows[2].bounds(), rows.last().unwrap().bounds());
        assert!(canvas.height >= 80.0, "{canvas:?}");
        assert!(notes.y + notes.height <= 480.0 - 16.0, "{notes:?}");
    }

    #[test]
    fn monitors_that_cannot_be_read_are_said_so() {
        let mut app = started();
        app.update(Message::Loaded(Err("no RandR".to_owned())));
        assert_eq!(app.notes(), ["no RandR"]);
    }

    #[test]
    fn follows_the_light_or_dark_preference() {
        let mut app = started();
        assert_eq!(app.theme(), Theme::Light);
        for (preference, theme) in [
            (Appearance::Dark, Theme::Dark),
            (Appearance::Light, Theme::Light),
            (Appearance::Dark, Theme::Dark),
            (Appearance::None, Theme::Light),
        ] {
            app.update(Message::AppearanceChanged(preference));
            assert_eq!(app.theme(), theme, "{preference:?}");
        }
    }

    #[test]
    fn shows_where_applies_go_once_known() {
        let mut app = started();
        assert_eq!(app.connection(), &Connection::Checking);

        app.update(Message::Probed(Ok(Mode::Daemon)));
        assert_eq!(app.connection(), &Connection::Ready(Mode::Daemon));
        assert!(
            app.status_line()
                .contains("the crabrandr daemon was running")
        );

        app.update(Message::Probed(Ok(Mode::Direct)));
        assert!(
            app.status_line()
                .contains("no crabrandr daemon was running")
        );

        app.update(Message::Probed(Err("it broke".to_owned())));
        assert_eq!(app.status_line(), "it broke");
    }

    #[test]
    fn a_session_that_could_not_be_built_is_shown() {
        let app = App::new(&Err("cannot load config.toml".to_owned()));
        assert_eq!(app.status_line(), "cannot load config.toml");
    }

    #[tokio::test]
    async fn probe_reports_the_daemon_its_absence_and_why_it_cannot_tell() {
        let h = harness();
        assert_eq!(probe(Arc::new(h.session)).await, Ok(Mode::Direct));

        let h = harness();
        fake_daemon(h.session.socket.as_deref().unwrap(), None);
        assert_eq!(probe(Arc::new(h.session)).await, Ok(Mode::Daemon));

        let h = harness();
        std::fs::set_permissions(h.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = probe(Arc::new(h.session)).await.unwrap_err();
        assert!(error.contains("must be 700"), "{error}");
    }
}
