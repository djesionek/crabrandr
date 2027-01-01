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

use std::collections::BTreeSet;

use crate::{
    Config, Event,
    assignments::{assigned_workspaces, loaded_texts, word},
};
use crabrandr_core::wm::places::is_assigned;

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
    /// A command of this process runs, whose events are not the user's. Ends with its barrier.
    pub(crate) own: bool,
    /// The workspace of the last event, which created it.
    created: Option<String>,
    /// i3 gave a new output this workspace, and focuses the one before next.
    returning: Option<String>,
}

impl Chosen {
    /// Takes in an event, in the order they come.
    pub(crate) fn hear(&mut self, event: &Event) {
        let (change, current, old) = match event {
            Event::Workspace {
                change,
                current,
                old,
            } => (change.as_str(), current, old),
            Event::Reconnected | Event::Unparsed { .. } => {
                self.missed = true;
                return;
            }
            _ => return,
        };
        let created = self.created.take();
        let returning = self.returning.take();
        let Some(name) = current.as_ref().and_then(|w| w.name.clone()) else {
            return;
        };
        let old = old.as_ref().and_then(|w| w.name.as_ref());
        match change {
            "init" => self.created = Some(name),
            "empty" | "urgent" | "reload" => {}
            // For a new output: the workspace was just created, and none was left for it.
            "focus" if created.as_ref() == Some(&name) && old.is_none() => {
                self.returning = Some(name);
            }
            "focus" if returning.is_some() && returning.as_ref() == old => {}
            _ if self.own => {}
            _ => {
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

#[cfg(test)]
mod tests {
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
        let node = |name: &str| serde_json::json!({"id": 1, "type": "workspace", "name": name});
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
        let mut chosen = Chosen {
            own: true,
            ..Chosen::default()
        };
        chosen.hear(&event("focus", "1", Some("2")));
        chosen.own = false;
        chosen.hear(&event("focus", "2", Some("1")));
        let names = vec!["1".to_owned(), "2".to_owned()];
        assert_eq!(chosen.unchosen(names), ["1"]);
    }
}
