//! ARandR import and export (R-GUI-5): a file dialog in the window, and the conversion
//! behind it, which is the CLI's (`crabrandr import` and `export`): the engine decides, and
//! the files are read and written by the same functions.
//!
//! The dialog is part of the window, so it needs neither a desktop portal nor a second
//! toolkit. It starts in `~/.screenlayout`, where ARandR keeps its scripts, lists folders
//! and `*.sh` files, and takes a typed path too.
//!
//! [`Panel::update`] decides what a message does and answers with an [`Effect`], which
//! [`perform`] carries out off the UI thread. Nothing here changes the screen.

use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use crabrandr::{
    cli::{read_script_file, write_new_file},
    engine::{Engine, ImportError, ImportedAs, SaveKind, SystemClock},
};
use crabrandr_core::arandr::ImportWarning;
use iced::{
    Element, Length, Task,
    widget::{Column, button, checkbox, column, container, row, scrollable, text, text_input},
};

use crate::{chooser::blocking, session::Session, style};

/// The folder in the home directory where ARandR keeps its scripts.
const ARANDR_FOLDER: &str = ".screenlayout";

/// How many entries of a folder the dialog shows: the view is rebuilt after every message.
const MOST_SHOWN: usize = 500;

/// Which of the two the dialog is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Import,
    Export,
}

/// One thing in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Folder(String),
    Script(String),
}

/// What the dialog can say is in a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub items: Vec<Item>,
    /// Something that may be a folder or a script is not among the items.
    pub unlisted: bool,
}

/// Why nothing was imported or exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub why: String,
    /// What the parser said about the script, when that is why.
    pub warnings: Vec<String>,
}

impl From<anyhow::Error> for Failed {
    fn from(error: anyhow::Error) -> Self {
        Self {
            why: format!("{error:#}"),
            warnings: Vec::new(),
        }
    }
}

/// The lines saying what was done, or why it was not.
pub type Outcome = Result<Vec<String>, Failed>;

#[derive(Debug, Clone)]
pub enum Message {
    /// The path as typed.
    Path(String),
    /// The name for the imported layout as typed.
    Name(String),
    /// The box to replace the layout of the setup's profile.
    Replace(bool),
    /// To the folder around this one.
    Up,
    /// A folder in the list.
    Folder(String),
    /// A script in the list.
    Script(String),
    /// The Import or the Export button.
    Accept,
    /// The way back to the editor.
    Close,
    /// What is in the folder.
    Browsed(PathBuf, Result<Listing, String>),
    /// The answer to an import or an export.
    Done(Outcome),
}

/// What [`Panel::update`] wants done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Nothing,
    /// Read what is in this folder.
    Browse(PathBuf),
    Import {
        script: PathBuf,
        name: Option<String>,
        replace: bool,
    },
    Export {
        file: PathBuf,
        /// Create the folder first if it is missing: it is ARandR's own.
        make_folder: bool,
    },
}

impl Effect {
    /// The answer when the effect cannot be carried out at all.
    pub fn refused(self, why: String) -> Message {
        match self {
            Self::Browse(folder) => Message::Browsed(folder, Err(why)),
            _ => Message::Done(Err(Failed {
                why,
                warnings: Vec::new(),
            })),
        }
    }
}

/// The dialog's state.
#[derive(Debug)]
pub struct Panel {
    /// `None` while the dialog is closed.
    kind: Option<Kind>,
    home: Option<PathBuf>,
    /// The folder shown, kept from one opening to the next.
    folder: PathBuf,
    /// `None` until the folder has been read.
    items: Option<Result<Listing, String>>,
    path: String,
    name: String,
    replace: bool,
    /// An import or export is under way.
    working: bool,
    /// The paths of the import or export asked for, which what is said about it may name.
    asked: Vec<PathBuf>,
    notes: Vec<String>,
    failure: Option<(&'static str, String)>,
}

impl Panel {
    pub fn new(home: Option<&Path>) -> Self {
        Self {
            kind: None,
            home: home.map(Path::to_owned),
            folder: home.map_or_else(|| PathBuf::from("."), |home| home.join(ARANDR_FOLDER)),
            items: None,
            path: String::new(),
            name: String::new(),
            replace: false,
            working: false,
            asked: Vec::new(),
            notes: Vec::new(),
            failure: None,
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        self.kind
    }

    /// An import or export is under way: the window must not close in the middle of it.
    pub fn working(&self) -> bool {
        self.working
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The folder as the dialog names it.
    pub fn folder_shown(&self) -> String {
        shown(self.home.as_deref(), &self.folder)
    }

    pub fn listing(&self) -> Option<&Result<Listing, String>> {
        self.items.as_ref()
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn replace(&self) -> bool {
        self.replace
    }

    /// Whether the notes include a warning of the parser, which the user is to read.
    pub fn has_warnings(&self) -> bool {
        self.notes.iter().any(|note| note.starts_with("Warning: "))
    }

    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// What the list says under its entries, when they are not all there is.
    pub fn list_notes(&self) -> Vec<String> {
        let Some(Ok(listing)) = &self.items else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        let left_out = listing.items.len().saturating_sub(MOST_SHOWN);
        if left_out > 0 {
            notes.push(format!("{left_out} more not shown: type the path."));
        }
        if listing.unlisted {
            notes.push("Some entries could not be listed.".to_owned());
        } else if listing.items.is_empty() {
            notes.push("No folders or scripts here.".to_owned());
        }
        notes
    }

    /// The failure not shown yet, under its title.
    pub fn take_failure(&mut self) -> Option<(&'static str, String)> {
        self.failure.take()
    }

    pub fn open(&mut self, kind: Kind) -> Effect {
        self.kind = Some(kind);
        self.path.clear();
        self.name.clear();
        self.replace = false;
        self.notes.clear();
        self.browse(self.folder.clone())
    }

    /// Closes the dialog, unless an import or export is under way.
    pub fn close(&mut self) {
        if !self.working {
            self.kind = None;
        }
    }

    pub fn update(&mut self, message: Message) -> Effect {
        match message {
            Message::Browsed(folder, items) => {
                // Not of a folder left in the meantime.
                if folder == self.folder {
                    let home = self.home.as_deref();
                    self.items = Some(items.map_err(|why| named(home, &why, &folder)));
                }
            }
            Message::Done(outcome) => self.done(outcome),
            _ if self.working || self.kind.is_none() => {}
            Message::Path(path) => self.path = path,
            Message::Name(name) => self.name = name,
            Message::Replace(replace) => {
                self.replace = replace;
                // A replaced profile keeps its name.
                if replace {
                    self.name.clear();
                }
            }
            Message::Up => {
                // `.` has no folder around it until it is made absolute.
                let here =
                    std::path::absolute(&self.folder).unwrap_or_else(|_| self.folder.clone());
                if let Some(up) = here.parent() {
                    return self.enter(up.to_owned());
                }
            }
            Message::Folder(name) => return self.enter(self.folder.join(name)),
            Message::Script(name) => self.path = name,
            Message::Accept => return self.accept(),
            Message::Close => self.close(),
        }
        Effect::Nothing
    }

    fn browse(&mut self, folder: PathBuf) -> Effect {
        self.folder = folder.clone();
        self.items = None;
        Effect::Browse(folder)
    }

    fn enter(&mut self, folder: PathBuf) -> Effect {
        // A script chosen to be imported is not the one of that name elsewhere. A name to
        // export under stays.
        if self.kind == Some(Kind::Import) && Path::new(&self.path).is_relative() {
            self.path.clear();
        }
        self.browse(folder)
    }

    /// The file the typed path means: `~/` is the home directory, and a relative path is in
    /// the folder shown.
    fn file(&self) -> PathBuf {
        match (self.path.strip_prefix("~/"), &self.home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => self.folder.join(&self.path),
        }
    }

    fn accept(&mut self) -> Effect {
        let Some(kind) = self.kind else {
            return Effect::Nothing;
        };
        if self.path.is_empty() {
            return Effect::Nothing;
        }
        if kind == Kind::Export && !names_a_file(&self.path) {
            let why = "type a file name: the path names a folder, or no file".to_owned();
            self.failure = Some(("Not exported", why));
            return Effect::Nothing;
        }
        self.working = true;
        self.notes.clear();
        match kind {
            Kind::Import => {
                let script = self.file();
                self.asked = vec![script.clone()];
                Effect::Import {
                    script,
                    name: Some(self.name.clone()).filter(|name| !name.is_empty()),
                    replace: self.replace,
                }
            }
            Kind::Export => {
                let mut file = self.file();
                // ARandR lists only `*.sh` files when it opens a layout.
                if !self.path.ends_with(".sh") {
                    file.as_mut_os_string().push(".sh");
                }
                let make_folder = self
                    .home
                    .as_ref()
                    .is_some_and(|home| file.parent() == Some(home.join(ARANDR_FOLDER).as_path()));
                // The file first: the folder is a part of its path.
                let folder = file.parent().filter(|_| make_folder);
                self.asked = [Some(file.as_path()), folder]
                    .into_iter()
                    .flatten()
                    .map(Path::to_owned)
                    .collect();
                Effect::Export { file, make_folder }
            }
        }
    }

    fn done(&mut self, outcome: Outcome) {
        self.working = false;
        // Replacing is asked for anew each time, after a failure too.
        self.replace = false;
        let home = self.home.as_deref();
        let asked = &self.asked;
        let short = |line: &str| {
            asked
                .iter()
                .fold(line.to_owned(), |line, path| named(home, &line, path))
        };
        match outcome {
            Ok(lines) => self.notes = lines.iter().map(|line| short(line)).collect(),
            Err(failed) => {
                let title = match self.kind {
                    Some(Kind::Export) => "Not exported",
                    _ => "Not imported",
                };
                self.failure = Some((title, short(&failed.why)));
                self.notes = failed.warnings;
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let free = !self.working;
        let plain = |label: String| {
            button(text(label).size(style::BODY))
                .padding(BUTTON)
                .style(style::secondary)
        };
        let press = |label: &str, message: Message| {
            plain(label.to_owned()).on_press_maybe(free.then_some(message))
        };
        let (title, verb, hint) = match self.kind {
            Some(Kind::Export) => (
                "Export an ARandR script",
                "Export",
                "Writes the layout on screen, without edits not applied. An existing file is \
                 never overwritten.",
            ),
            _ => (
                "Import an ARandR script",
                "Import",
                "Stores the script's layout. The screen stays as it is.",
            ),
        };
        let note = |line: String| text(line).size(style::SMALL).style(style::muted);
        let mut list = Column::new().spacing(style::TIGHT).width(Length::Fill);
        match &self.items {
            None => list = list.push(note("Reading the folder…".to_owned())),
            Some(Err(error)) => list = list.push(text(error.as_str()).size(style::BODY)),
            Some(Ok(listing)) => {
                for item in listing.items.iter().take(MOST_SHOWN) {
                    list = list.push(match item {
                        Item::Folder(name) => plain(format!("{name}/"))
                            .on_press_maybe(free.then(|| Message::Folder(name.clone()))),
                        // To export, an existing file cannot be chosen.
                        Item::Script(name) => plain(name.clone()).on_press_maybe(
                            (free && self.kind == Some(Kind::Import))
                                .then(|| Message::Script(name.clone())),
                        ),
                    });
                }
                for line in self.list_notes() {
                    list = list.push(note(line));
                }
            }
        }
        let field = |example, value| {
            text_input(example, value)
                .style(style::input)
                .size(style::BODY)
        };
        let folder = row![
            text(format!("Folder: {}", self.folder_shown()))
                .size(style::BODY)
                .wrapping(text::Wrapping::WordOrGlyph)
                .width(Length::Fill),
            press("Up", Message::Up),
        ]
        .spacing(style::GAP)
        .align_y(iced::Center);
        let list = scrollable(container(list).padding(style::GAP))
            .style(style::scroll)
            .height(Length::Fill)
            .width(Length::Fill);
        let mut body = column![
            text(title).size(style::TITLE).font(style::BOLD),
            note(hint.to_owned()),
            folder,
            container(list).style(style::panel(false)),
            field("file name or path", &self.path)
                .on_input_maybe(free.then_some(Message::Path))
                .on_submit_maybe(free.then_some(Message::Accept)),
        ]
        .spacing(style::GAP);
        if self.kind == Some(Kind::Import) {
            body = body
                .push(
                    field("name of the layout (default: the file's name)", &self.name)
                        .on_input_maybe((free && !self.replace).then_some(Message::Name)),
                )
                .push(
                    checkbox(self.replace)
                        .label("Replace the layout of this setup's profile")
                        .text_size(style::BODY)
                        .style(style::check)
                        .on_toggle_maybe(free.then_some(Message::Replace)),
                );
        }
        let accept = (free && !self.path.is_empty()).then_some(Message::Accept);
        body = body.push(
            row![
                button(text(verb).size(style::BODY).font(style::BOLD))
                    .padding(BUTTON)
                    .style(style::primary)
                    .on_press_maybe(accept),
                press("Back to the editor", Message::Close),
            ]
            .spacing(style::GAP),
        );
        if !self.notes.is_empty() {
            let lines = self
                .notes
                .iter()
                .map(|line| text(line.as_str()).size(style::SMALL).into());
            body = body.push(
                scrollable(Column::with_children(lines).spacing(style::TIGHT))
                    .style(style::scroll)
                    .height(Length::Fill),
            );
        }
        body.into()
    }
}

/// The room around a button's label.
const BUTTON: [f32; 2] = [6.0, 12.0];

/// `path` as the dialog names it: the home directory, and what is in it, start with `~`.
fn shown(home: Option<&Path>, path: &Path) -> String {
    // Not the root, which every path starts with.
    let rest = home
        .filter(|home| home.parent().is_some())
        .and_then(|home| path.strip_prefix(home).ok());
    match rest {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `text`, which is about `path`, with that path as [`shown`] names it. Where a path ends
/// in free text cannot be told, so no other path is touched.
fn named(home: Option<&Path>, text: &str, path: &Path) -> String {
    text.replace(&path.display().to_string(), &shown(home, path))
}

/// Whether `typed` can be the name of a new script: not a folder, and not only `.sh` or
/// spaces.
fn names_a_file(typed: &str) -> bool {
    let last = typed.rsplit('/').next().unwrap_or(typed);
    let stem = last.strip_suffix(".sh").unwrap_or(last);
    typed != "~" && !matches!(stem.trim(), "" | "." | "..")
}

/// The folders, but for hidden ones, and the `*.sh` files of `folder`, folders first, each
/// sorted by name. Names that are not UTF-8 and entries that cannot be looked at are left
/// out, and the listing says so.
pub fn browse(folder: &Path) -> anyhow::Result<Listing> {
    let cannot = || format!("cannot read the folder {}", folder.display());
    let (mut folders, mut scripts) = (Vec::new(), Vec::new());
    let mut unlisted = false;
    for entry in fs::read_dir(folder).with_context(cannot)? {
        let entry = entry.with_context(cannot)?;
        // Follows links; a dangling one is neither.
        let found = match fs::metadata(entry.path()) {
            Ok(found) => found,
            Err(error) => {
                unlisted |= error.kind() != ErrorKind::NotFound;
                continue;
            }
        };
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        let folder = found.is_dir() && !bytes.starts_with(b".");
        if !folder && !(found.is_file() && bytes.ends_with(b".sh")) {
            continue;
        }
        match name.into_string() {
            Ok(name) if folder => folders.push(name),
            Ok(name) => scripts.push(name),
            Err(_) => unlisted = true,
        }
    }
    folders.sort();
    scripts.sort();
    let items = folders
        .into_iter()
        .map(Item::Folder)
        .chain(scripts.into_iter().map(Item::Script))
        .collect();
    Ok(Listing { items, unlisted })
}

fn engine(session: &Session) -> Engine {
    Engine::new(
        &session.store_root,
        &session.state_dir,
        session.settings.clone(),
        Box::new(SystemClock),
    )
}

fn warning(warning: &ImportWarning) -> String {
    format!("Warning: line {}: {}", warning.line, warning.message)
}

/// `crabrandr import <script> [--name <name>] [--replace]`, saying what it did. Unlike the
/// command, it reads regular files only: opening a pipe or a terminal can block for ever,
/// and the window waits for the import.
pub fn import(session: &Session, script: &Path, name: Option<&str>, replace: bool) -> Outcome {
    let found =
        fs::metadata(script).with_context(|| format!("cannot read {}", script.display()))?;
    if !found.is_file() {
        return Err(anyhow::anyhow!("{} is not a file", script.display()).into());
    }
    let (text, stem) = read_script_file(script)?;
    let outputs = (session.connect)()?.query().map_err(anyhow::Error::from)?;
    let imported = engine(session)
        .import_script(&outputs, (session.lid)(), &text, name, stem, replace)
        .map_err(|error| Failed {
            why: error.to_string(),
            warnings: match &error {
                ImportError::NothingOn(warnings) => warnings.iter().map(warning).collect(),
                _ => Vec::new(),
            },
        })?;
    let mut lines = vec![match imported.stored {
        ImportedAs::Profile { result, name, .. } => match result {
            SaveKind::Created => {
                format!("Imported the script as the new profile `{name}` for the current setup.")
            }
            SaveKind::Replaced => {
                format!("Replaced the layout of profile `{name}` with the script's.")
            }
            SaveKind::Unchanged => format!("Profile `{name}` holds the script's layout already."),
        },
        ImportedAs::Layout {
            name,
            existing_profile: Some(profile),
            ..
        } => format!(
            "This setup has the profile `{profile}` already, so the script is stored as the \
             unbound layout `{name}`. To replace the profile's layout, tick \"Replace\" and \
             import again."
        ),
        ImportedAs::Layout {
            name, unmatched, ..
        } => {
            let which: Vec<String> = unmatched
                .iter()
                .map(|(connector, reason)| format!("{connector} ({})", reason.text()))
                .collect();
            format!(
                "The script does not match the connected monitors: {}. It is stored as the \
                 unbound layout `{name}`.",
                which.join(", ")
            )
        }
    }];
    lines.extend(imported.warnings.iter().map(warning));
    Ok(lines)
}

/// `crabrandr export -o <file>`: the layout on screen, to a new file.
pub fn export(session: &Session, file: &Path, make_folder: bool) -> Outcome {
    let outputs = (session.connect)()?.query().map_err(anyhow::Error::from)?;
    let script = engine(session)
        .export_script(&outputs, (session.lid)(), None)
        .map_err(anyhow::Error::from)?;
    if make_folder && let Some(folder) = file.parent() {
        fs::create_dir_all(folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
    }
    write_new_file(file, |new| new.write_all(script.as_bytes()))?;
    Ok(vec![format!("Wrote the script to {}.", file.display())])
}

/// Carries out `effect` on a thread of its own.
pub fn perform(effect: Effect, session: &Arc<Session>) -> Task<Message> {
    let session = Arc::clone(session);
    let done = |result: Result<Outcome, String>| {
        Message::Done(result.unwrap_or_else(|why| Err(anyhow::anyhow!(why).into())))
    };
    match effect {
        Effect::Nothing => Task::none(),
        Effect::Browse(folder) => {
            let read = folder.clone();
            Task::perform(blocking(session, move |_| browse(&read)), move |items| {
                Message::Browsed(folder.clone(), items)
            })
        }
        Effect::Import {
            script,
            name,
            replace,
        } => Task::perform(
            blocking(session, move |session| {
                Ok(import(session, &script, name.as_deref(), replace))
            }),
            done,
        ),
        Effect::Export { file, make_folder } => Task::perform(
            blocking(session, move |session| {
                Ok(export(session, &file, make_folder))
            }),
            done,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_home_directory_itself_is_written_as_a_tilde() {
        let home = Some(Path::new("/h/ann"));
        let short = |path| shown(home, Path::new(path));
        assert_eq!(short("/h/ann"), "~");
        assert_eq!(short("/h/ann/a.sh"), "~/a.sh");
        assert_eq!(short("/h/ann/my files (old)"), "~/my files (old)");
        for other in [
            "/h/anna/a.sh",
            "/h/ann.old/a.sh",
            "/h/ann copy",
            "/h/ann copy/a.sh",
            "/h/ann (old)",
            "/h/ann,v/x",
            "/h/ann. old/x",
            "/srv/a b /h/ann",
            "/mnt/h/ann/a.sh",
            "h/ann",
        ] {
            assert_eq!(short(other), other);
        }
        let root = Some(Path::new("/"));
        assert_eq!(shown(root, Path::new("/h/ann")), "/h/ann");
        assert_eq!(shown(None, Path::new("/h/ann")), "/h/ann");
        let slashed = Some(Path::new("/h/ann/"));
        assert_eq!(shown(slashed, Path::new("/h/ann/a")), "~/a");
    }
}
