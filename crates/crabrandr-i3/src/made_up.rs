//! Which workspaces i3 made by itself.
//!
//! i3 gives an output that has no workspace a new one. Neither its events nor its state say
//! that it was i3: `init` and `focus` come for these as for the ones the user opens. Two
//! things tell them apart:
//!
//! - The name. i3 takes the workspaces of the key bindings of the default mode, in their
//!   order, and after them the lowest free numbers. At a start with two outputs it has made
//!   the first two of these, and an empty workspace of another name was opened by somebody.
//!   Workspaces that the configuration assigns to an output are left out here: i3 uses them
//!   too, but which of them cannot be told.
//! - What happened since. Whatever gets the focus, a move or a new name was chosen by
//!   somebody, except where the event is known to come from i3 itself or from this crate.
//!
//! What the user did before the subscription began cannot be told.
//!
//! In the same way it follows whether somebody uses a workspace that this crate showed
//! ([`Chosen::watch`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Config, Event,
    assignments::{assigned_workspaces, loaded_texts, word},
};
use crabrandr_core::wm::{Unused, WmCommand, places::is_assigned};

/// The names of the first `count` workspaces that i3 makes up with `config`.
pub(crate) fn first_names(config: &Config, count: usize) -> Vec<String> {
    let assigned = assigned_workspaces(config);
    let mut names: Vec<String> = Vec::new();
    let bound = loaded_texts(config)
        .iter()
        .flat_map(|text| bound_workspaces(text))
        .collect::<Vec<_>>();
    let numbers = (1..).map(|n: u32| n.to_string());
    for name in bound.into_iter().chain(numbers) {
        if names.len() >= count {
            break;
        }
        if !names.contains(&name) && !is_assigned(&assigned, &name) {
            names.push(name);
        }
    }
    names
}

/// The workspaces of the key bindings in `text`, outside any block such as `mode`.
fn bound_workspaces(text: &str) -> Vec<String> {
    let text = text.replace("\\\n", " ");
    let mut depth = 0_usize;
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.ends_with('{') {
            depth += 1;
        } else if trimmed.starts_with('}') {
            depth = depth.saturating_sub(1);
        } else if depth == 0 {
            names.extend(bound_by(line));
        }
    }
    names
}

/// The workspace that the binding in `line` shows with its first command, if i3 would take
/// its name.
fn bound_by(line: &str) -> Option<String> {
    let (directive, mut rest) = word(line)?;
    if !["bindsym", "bindcode"].contains(&directive.to_ascii_lowercase().as_str()) {
        return None;
    }
    // Options, then the key.
    loop {
        let (option, after) = word(rest)?;
        rest = after;
        if !option.starts_with("--") {
            break;
        }
    }
    let (command, rest) = word(rest)?;
    if !command.eq_ignore_ascii_case("workspace") {
        return None;
    }
    let mut target = rest.trim_start();
    for skipped in ["--no-auto-back-and-forth", "number"] {
        if let Some((first, after)) = word(target)
            && first.eq_ignore_ascii_case(skipped)
        {
            target = after.trim_start();
        }
    }
    // i3 compares no more than these beginnings.
    let special = ["next", "prev", "back_and_forth", "current"];
    let lower = target.to_ascii_lowercase();
    if special.iter().any(|word| lower.starts_with(word)) {
        return None;
    }
    let name = if target.starts_with('"') {
        word(target)?.0
    } else {
        target.split([',', ';']).next()?.to_owned()
    };
    (!name.is_empty() && !name.starts_with("__")).then_some(name)
}

/// What the events say about who chose which workspace.
#[derive(Debug, Default)]
pub(crate) struct Chosen {
    names: BTreeSet<String>,
    /// Events were missed: anything may have been chosen.
    missed: bool,
    /// The commands of this process that run. Events that they explain are not the user's.
    own: Vec<WmCommand>,
    /// The workspace of the last event, which created it.
    created: Option<String>,
    /// i3 gave a new output this workspace, and focuses the one before next.
    returning: Option<String>,
    /// The workspaces followed for [`unused`](Self::unused) that nobody used, and whether they
    /// were closed since.
    watched: BTreeMap<String, bool>,
    /// Windows that came or were moved, and of which it is not known where to.
    unplaced: BTreeSet<i64>,
    /// The watched workspaces that closed while there were such windows.
    closed_then: BTreeSet<String>,
    /// How many events told of windows that came, went or were moved.
    windows: u64,
    /// The state was read when that many had come, and no barrier has followed.
    read_at: Option<u64>,
}

impl Chosen {
    /// `commands` begin to run.
    pub(crate) fn run(&mut self, commands: &[WmCommand]) {
        self.own = commands.to_vec();
    }

    /// The barrier after the last call has come, and with it all events from before.
    pub(crate) fn caught_up(&mut self) {
        self.own.clear();
        // Nothing happened to a window between the last event heard and the read: it showed
        // where each of them is.
        if self.read_at.take() == Some(self.windows) {
            self.unplaced.clear();
            self.closed_then.clear();
        }
    }

    /// The state is about to be read.
    pub(crate) fn reads(&mut self) {
        self.read_at = Some(self.windows);
    }

    /// The state read has a window on each of `names`.
    pub(crate) fn have_windows<'a>(&mut self, names: impl Iterator<Item = &'a str>) {
        for name in names {
            if self.watched.get(name) == Some(&false) {
                self.choose(name);
            }
        }
    }

    pub(crate) fn watch(&mut self, names: &[String]) {
        for name in names {
            self.watched.remove(name);
            self.closed_then.remove(name);
        }
        let names = self.unchosen(names.to_vec());
        self.watched
            .extend(names.into_iter().map(|name| (name, false)));
    }

    pub(crate) fn unused(&self) -> Unused {
        let those = |closed: bool| {
            let is =
                move |name: &String, c: bool| (c && !self.closed_then.contains(name)) == closed;
            let names = self.watched.iter().filter(move |(name, c)| is(name, **c));
            names.map(|(name, _)| name.clone()).collect()
        };
        Unused {
            open: those(false),
            closed: those(true),
        }
    }

    /// Somebody used the workspace `name`. One that was closed unused before stays that.
    fn choose(&mut self, name: &str) {
        self.names.insert(name.to_owned());
        if self.watched.get(name) == Some(&false) {
            self.watched.remove(name);
        }
    }

    /// Takes in an event, in the order they come.
    pub(crate) fn hear(&mut self, event: &Event) {
        let (change, current, old) = match event {
            Event::Workspace {
                change,
                current,
                old,
            } => (change.as_str(), current, old),
            Event::Window { change, container } => {
                self.hear_window(change, container.id);
                return;
            }
            Event::Reconnected | Event::Unparsed { .. } => {
                self.missed = true;
                self.watched.clear();
                return;
            }
            _ => return,
        };
        let created = self.created.take();
        let returning = self.returning.take();
        let Some((name, output)) = current
            .as_ref()
            .and_then(|w| Some((w.name.clone()?, w.output.as_deref())))
        else {
            return;
        };
        let old = old.as_ref().and_then(|w| w.name.as_ref());
        match change {
            "init" => {
                // Shown by this process, also if it was closed before.
                if self.own.iter().any(|command| shows(command, &name))
                    && let Some(closed) = self.watched.get_mut(&name)
                {
                    *closed = false;
                }
                self.created = Some(name);
            }
            "empty" => {
                if let Some(closed) = self.watched.get_mut(&name) {
                    *closed = true;
                    if !self.unplaced.is_empty() {
                        self.closed_then.insert(name);
                    }
                }
            }
            "urgent" | "reload" => {}
            // For a new output: the workspace was just created, and none was left for it.
            "focus" if created.as_ref() == Some(&name) && old.is_none() => {
                self.returning = Some(name);
            }
            "focus" if returning.is_some() && returning.as_ref() == old => {}
            _ if self.is_own(change, &name, output, old) => {}
            _ => {
                self.choose(&name);
                // It had the focus.
                if let Some(old) = old.filter(|old| self.watched.contains_key(*old)) {
                    self.choose(old);
                }
            }
        }
    }

    /// Whether a command of this process explains the event. Those that focus do so once.
    fn is_own(
        &mut self,
        change: &str,
        name: &str,
        output: Option<&str>,
        old: Option<&String>,
    ) -> bool {
        let explains = |command: &WmCommand| match command {
            WmCommand::FocusOutput { output: to } => {
                change == "focus" && output == Some(to.as_str())
            }
            WmCommand::FocusWorkspace { workspace } => change == "focus" && workspace == name,
            // Focused, moved and focused again; in between its output shows another one.
            WmCommand::MoveWorkspaceToOutput { workspace, .. } => match change {
                "focus" => workspace == name || Some(workspace) == old,
                "move" => workspace == name,
                _ => false,
            },
            WmCommand::MoveWindowToWorkspace { .. } => false,
        };
        let Some(at) = self.own.iter().position(explains) else {
            return false;
        };
        if !matches!(self.own[at], WmCommand::MoveWorkspaceToOutput { .. }) {
            self.own.remove(at);
        }
        true
    }

    /// i3 does not say on which workspace a window is. The next state read shows it. If the
    /// window goes on before that, it may have been on any of them.
    fn hear_window(&mut self, change: &str, id: i64) {
        let known = match change {
            "new" | "move" => self.unplaced.insert(id),
            "close" => !self.unplaced.remove(&id),
            // Then it is on the workspace with the focus.
            "focus" => {
                self.unplaced.remove(&id);
                return;
            }
            _ => return,
        };
        self.windows += 1;
        if !known {
            for name in self.unused().open {
                self.watched.remove(&name);
                self.names.insert(name);
            }
        }
    }

    /// Those of `names` that nobody chose.
    pub(crate) fn unchosen(&self, names: Vec<String>) -> Vec<String> {
        if self.missed {
            return Vec::new();
        }
        let mut names = names;
        names.retain(|name| !self.names.contains(name));
        names
    }
}

/// Whether `command` shows the workspace `name`.
fn shows(command: &WmCommand, name: &str) -> bool {
    match command {
        WmCommand::FocusWorkspace { workspace }
        | WmCommand::MoveWorkspaceToOutput { workspace, .. } => workspace == name,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crabrandr_core::model::ConnectorName;

    use super::*;

    fn config(text: &str) -> Config {
        Config {
            config: text.to_owned(),
            included_configs: Vec::new(),
        }
    }

    fn first(text: &str) -> Vec<String> {
        first_names(&config(text), 4)
    }

    /// Each as i3 4.25.1 named the workspaces of four outputs.
    #[test]
    fn names_are_those_of_the_bindings_and_then_numbers() {
        let text = r#"
set $a "4: web"
bindsym Mod4+Shift+1 move container to workspace number 8
bindsym Mod4+1 workspace number $a
bindsym Mod4+2 workspace "b c"; exec true
bindsym Mod4+3 exec true; workspace 7
bindsym Mod4+4 workspace next
bindsym Mod4+5 workspace --no-auto-back-and-forth 6, exec x
bindsym Mod4+6 workspace back_and_forth
"#;
        assert_eq!(first(text), ["4: web", "b c", "6", "1"]);
        let text = r#"
mode "m" {
bindsym 1 workspace 9
}
bindcode 38 workspace 5
bindsym Mod4+1 workspace 3
bindsym Mod4+Shift+2 workspace 2
bindsym --release Mod4+3 workspace number 6:x y
"#;
        assert_eq!(first(text), ["5", "3", "2", "6:x y"]);
        let text = r#"
bindsym Mod4+2 [class="x"] focus
bindsym Mod4+3 workspace 5
bindsym Mod4+c workspace current
bindsym Mod4+p WORKSPACE 2
# bindsym Mod4+4 workspace 4
"#;
        assert_eq!(first(text), ["5", "2", "1", "3"]);
        // i3 makes `7` for the output it is assigned to; that is not told.
        let text =
            "workspace 7 output m1\nbindsym Mod4+7 workspace 7\nbindsym Mod4+2 workspace 2\n";
        assert_eq!(first(text), ["2", "1", "3", "4"]);
    }

    fn event(change: &str, current: &str, old: Option<&str>) -> Event {
        let node = |name: &str| serde_json::json!({"id": 1, "type": "workspace", "name": name, "output": "there"});
        let body = serde_json::json!({
            "change": change, "current": node(current), "old": old.map(node),
        });
        Event::parse(0x8000_0000, body.to_string().as_bytes()).unwrap()
    }

    fn left(events: &[Event]) -> Vec<String> {
        let mut chosen = Chosen::default();
        events.iter().for_each(|event| chosen.hear(event));
        chosen.unchosen(vec!["1".to_owned(), "2".to_owned(), "3".to_owned()])
    }

    #[test]
    fn what_i3_focuses_for_a_new_output_is_not_chosen() {
        let new_output = [
            event("init", "2", None),
            event("focus", "2", None),
            event("focus", "1", Some("2")),
        ];
        assert_eq!(left(&new_output), ["1", "2", "3"]);
        // Once the focus is back, the next one is somebody's.
        let mut more = new_output.to_vec();
        more.push(event("focus", "2", Some("1")));
        assert_eq!(left(&more), ["1", "3"]);
    }

    #[test]
    fn what_anybody_focuses_moves_or_renames_is_chosen() {
        let opened = [
            event("init", "2", None),
            event("focus", "2", Some("1")),
            event("focus", "3", Some("2")),
        ];
        assert_eq!(left(&opened), ["1"]);
        for change in ["move", "rename", "restored"] {
            assert_eq!(left(&[event(change, "2", None)]), ["1", "3"], "{change}");
        }
        assert_eq!(left(&[event("empty", "2", None)]).len(), 3);
        assert_eq!(left(&[Event::Reconnected]), [] as [&str; 0]);
    }

    #[test]
    fn what_a_command_of_this_process_focuses_is_not_chosen() {
        let mut chosen = Chosen::default();
        chosen.run(&[show("1")]);
        chosen.hear(&event("focus", "1", Some("2")));
        chosen.caught_up();
        chosen.hear(&event("focus", "2", Some("1")));
        let names = vec!["1".to_owned(), "2".to_owned()];
        assert_eq!(chosen.unchosen(names), ["1"]);
    }

    /// Somebody presses a key while a command runs.
    #[test]
    fn what_a_command_does_not_explain_is_chosen() {
        let to = |output: &str| WmCommand::FocusOutput {
            output: ConnectorName::new(output),
        };
        // Each with what is left of `1` to `3`.
        for (command, events, expected) in [
            (
                show("1"),
                vec![event("focus", "2", Some("1"))],
                vec!["1", "3"],
            ),
            (show("1"), vec![event("move", "1", None)], vec!["2", "3"]),
            (
                show("1"),
                vec![
                    event("focus", "1", Some("2")),
                    event("focus", "1", Some("2")),
                ],
                vec!["2", "3"],
            ),
            (
                to("there"),
                vec![event("focus", "1", Some("2"))],
                vec!["1", "2", "3"],
            ),
            (
                to("elsewhere"),
                vec![event("focus", "1", Some("2"))],
                vec!["2", "3"],
            ),
        ] {
            let mut chosen = Chosen::default();
            chosen.run(&[command]);
            events.iter().for_each(|event| chosen.hear(event));
            let names = ["1", "2", "3"].map(str::to_owned).to_vec();
            assert_eq!(chosen.unchosen(names), expected, "{events:?}");
        }
    }

    fn show(name: &str) -> WmCommand {
        WmCommand::FocusWorkspace {
            workspace: name.to_owned(),
        }
    }

    fn window(change: &str, id: i64) -> Event {
        let body = serde_json::json!({"change": change, "container": {"id": id, "type": "con"}});
        Event::parse(0x8000_0003, body.to_string().as_bytes()).unwrap()
    }

    /// `4`, shown by a command, after `events`: "open", "closed" or "used".
    fn after(events: &[Event]) -> (&'static str, Chosen) {
        let mut chosen = Chosen::default();
        chosen.watch(&["4".to_owned()]);
        chosen.run(&[show("4")]);
        chosen.hear(&event("init", "4", None));
        chosen.hear(&event("focus", "4", Some("2")));
        chosen.caught_up();
        events.iter().for_each(|event| chosen.hear(event));
        (fate(&chosen), chosen)
    }

    fn fate(chosen: &Chosen) -> &'static str {
        let Unused { open, closed } = chosen.unused();
        match (open.contains("4"), closed.contains("4")) {
            (true, false) => "open",
            (false, true) => "closed",
            _ => "used",
        }
    }

    #[test]
    fn a_shown_workspace_is_unused_until_somebody_uses_it() {
        let closes = || event("empty", "4", None);
        let opens = || event("focus", "4", Some("9"));
        assert_eq!(after(&[]).0, "open");
        assert_eq!(after(&[event("focus", "9", Some("10"))]).0, "open");
        assert_eq!(after(&[closes()]).0, "closed");
        // The next one of that name is another one.
        assert_eq!(
            after(&[closes(), event("init", "4", None), opens()]).0,
            "closed"
        );
        assert_eq!(after(&[opens(), closes()]).0, "used");
        assert_eq!(
            after(&[event("focus", "9", Some("4"))]).0,
            "used",
            "it had the focus"
        );
        assert_eq!(after(&[event("move", "4", None), closes()]).0, "used");
        assert_eq!(after(&[event("rename", "4", None)]).0, "used");
        assert_eq!(after(&[Event::Reconnected]).0, "used", "events were missed");
        // Shown by a command once more.
        let (_, mut chosen) = after(&[closes()]);
        chosen.run(&[show("4")]);
        chosen.hear(&event("init", "4", None));
        assert_eq!(fate(&chosen), "open");
        // Used before it was watched.
        let mut chosen = Chosen::default();
        chosen.hear(&opens());
        chosen.watch(&["4".to_owned()]);
        assert_eq!(fate(&chosen), "used");
    }

    #[test]
    fn a_window_that_may_have_been_there_uses_it() {
        let closes = || event("empty", "4", None);
        // Opened elsewhere, or not known yet where.
        assert_eq!(after(&[window("new", 7)]).0, "open");
        assert_eq!(
            after(&[window("new", 7), window("focus", 7), window("close", 7)]).0,
            "open"
        );
        assert_eq!(after(&[window("close", 7)]).0, "open");
        // Gone again before anybody saw where it was.
        assert_eq!(after(&[window("new", 7), window("close", 7)]).0, "used");
        assert_eq!(after(&[window("move", 7), window("move", 7)]).0, "used");
        let passes = [window("move", 7), closes(), window("move", 7)];
        assert_eq!(after(&passes).0, "used");

        // A read shows where it is, if nothing came in between.
        for (during, expected) in [(None, "open"), (Some(window("move", 7)), "used")] {
            let (_, mut chosen) = after(&[window("new", 7)]);
            chosen.reads();
            chosen.have_windows(["9"].into_iter());
            during.iter().for_each(|event| chosen.hear(event));
            chosen.caught_up();
            chosen.hear(&window("close", 7));
            assert_eq!(fate(&chosen), expected);
        }
        let (_, mut chosen) = after(&[]);
        chosen.have_windows(["4"].into_iter());
        assert_eq!(fate(&chosen), "used");
        // Closed for certain only once it is known.
        let (fate_then, mut chosen) = after(&[window("new", 7), closes()]);
        assert_eq!(fate_then, "open");
        chosen.reads();
        chosen.caught_up();
        assert_eq!(fate(&chosen), "closed");
    }
}
