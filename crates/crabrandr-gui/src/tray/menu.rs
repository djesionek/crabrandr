//! The tray menu without its window: the entries of R-TRAY-1, moving through them, and
//! where on the screen the menu goes.

use crate::chooser::{Choices, Item};

/// What the daemon said when the menu was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Daemon {
    /// No daemon runs, or it cannot be used.
    Absent,
    Running {
        paused: bool,
    },
}

/// What picking an entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A profile or a preset, applied as the chooser applies it.
    Apply(Item),
    /// `pause` (true) or `resume`.
    SetPaused(bool),
    OpenEditor,
}

/// One row. A row without an action is only read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub label: String,
    pub action: Option<Action>,
    /// A line is drawn above this row.
    pub separated: bool,
}

impl Entry {
    fn text(label: impl Into<String>, action: Option<Action>) -> Self {
        Self {
            label: label.into(),
            action,
            separated: false,
        }
    }
}

/// How many characters of a message go on one row.
const ROW: usize = 56;

/// `text` as rows that are only read, broken between words so that all of it shows.
pub fn note(text: &str) -> Vec<Entry> {
    let mut rows: Vec<String> = vec![String::new()];
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        let row = rows.last_mut().expect("never empty");
        if !row.is_empty() && row.chars().count() + 1 + word.len() > ROW {
            rows.push(String::new());
        }
        // A word longer than a row, such as a path, is cut.
        while word.len() > ROW {
            let rest = word.split_off(ROW);
            *rows.last_mut().expect("never empty") = word.into_iter().collect();
            rows.push(String::new());
            word = rest;
        }
        let row = rows.last_mut().expect("never empty");
        if !row.is_empty() {
            row.push(' ');
        }
        row.extend(word);
    }
    rows.into_iter().map(|row| Entry::text(row, None)).collect()
}

/// How many saved profiles the menu lists. Each row is 24 px high, and a menu taller than
/// the monitor is cut off at its bottom, where pause and the editor are; the chooser lists
/// them all.
const MAX_PROFILES: usize = 12;

/// The menu of R-TRAY-1: the name of the setup's profile, the presets, the saved profiles
/// for this setup, pause or resume, and the editor. `busy` says that an apply of this tray is
/// still running: nothing else is applied then.
pub fn entries(choices: &Result<Choices, String>, daemon: &Daemon, busy: bool) -> Vec<Entry> {
    let items = choices.as_ref().map_or(&[][..], |c| &c.items[..]);
    // The chooser lists the setup's preferred profile first.
    let current = items.iter().find_map(|item| match item {
        Item::Profile(name) => Some(name.as_str()),
        _ => None,
    });
    let header = match current {
        // The one the setup prefers, which is not always the layout on screen.
        Some(name) => format!("Profile of this setup: {name}"),
        None => "No profile for this setup".to_owned(),
    };
    let mut entries = match choices {
        // Why there is no list; the daemon's entry and the editor are still there.
        Err(error) => note(error),
        Ok(_) => vec![Entry::text(header, None)],
    };
    let apply = |item: &Item| (!busy).then(|| Action::Apply(item.clone()));

    let mut group = |group: Vec<Entry>| {
        for (index, mut entry) in group.into_iter().enumerate() {
            entry.separated = index == 0;
            entries.push(entry);
        }
    };
    group(
        items
            .iter()
            .filter(|item| matches!(item, Item::Preset(_)))
            .map(|item| Entry::text(item.label(), apply(item)))
            .collect(),
    );
    let profiles: Vec<Entry> = items
        .iter()
        .filter_map(|item| match item {
            Item::Profile(name) => Some(Entry::text(name.clone(), apply(item))),
            _ => None,
        })
        .collect();
    let hidden = profiles.len().saturating_sub(MAX_PROFILES);
    let mut shown: Vec<Entry> = profiles.into_iter().take(MAX_PROFILES).collect();
    if hidden > 0 {
        shown.push(Entry::text(
            format!("… and {hidden} more: the chooser lists all"),
            None,
        ));
    }
    group(shown);
    let (label, action) = match daemon {
        Daemon::Running { paused: true } => ("Resume daemon", Some(Action::SetPaused(false))),
        Daemon::Running { paused: false } => ("Pause daemon", Some(Action::SetPaused(true))),
        Daemon::Absent => ("Pause daemon", None),
    };
    group(vec![
        Entry::text(label, action),
        Entry::text("Open editor", Some(Action::OpenEditor)),
    ]);
    entries
}

/// The row the keyboard goes to from `selected`, `down` or up, past the rows without an
/// action; around at the ends.
pub fn step(entries: &[Entry], selected: Option<usize>, down: bool) -> Option<usize> {
    let count = entries.len();
    let start = selected.unwrap_or(if down { count.checked_sub(1)? } else { 0 });
    (1..=count)
        .map(|n| {
            if down {
                (start + n) % count
            } else {
                (start + count - n % count) % count
            }
        })
        .find(|&index| entries[index].action.is_some())
}

/// A rectangle in root window pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }
}

/// The monitor of `monitors` that holds the centre of `icon`; the first one when none does.
pub fn monitor_of(icon: Rect, monitors: &[Rect]) -> Option<Rect> {
    let (x, y) = (icon.x + icon.width / 2, icon.y + icon.height / 2);
    monitors
        .iter()
        .find(|monitor| monitor.contains(x, y))
        .or_else(|| monitors.first())
        .copied()
}

/// The top left corner of a menu of `width` by `height` for the icon at `icon`, inside
/// `monitor`: below the icon and starting at its left edge; above it when there is no room
/// below, and ending at its right edge when there is none to the right. A menu larger than
/// the monitor starts at the monitor's top left.
pub fn place(icon: Rect, width: i32, height: i32, monitor: Rect) -> (i32, i32) {
    let right = monitor.x + monitor.width;
    let bottom = monitor.y + monitor.height;
    let x = if icon.x + width <= right {
        icon.x
    } else {
        icon.x + icon.width - width
    };
    let y = if icon.y + icon.height + height <= bottom {
        icon.y + icon.height
    } else {
        icon.y - height
    };
    (
        x.min(right - width).max(monitor.x),
        y.min(bottom - height).max(monitor.y),
    )
}
