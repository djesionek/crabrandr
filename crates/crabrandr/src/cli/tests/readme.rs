//! The command sequences of the README, run against the fake display: followed as written,
//! they overwrite or lose no profile. The commands are read from the README itself, so a
//! change there is tried here.

use crabrandr_core::{manage::duplicate_profile, wm::persist::SnapshotStore};

use super::*;

const README: &str = include_str!("../../../../../README.md");

/// The text under the heading `## title`, up to the next one.
fn section(title: &str) -> &'static str {
    let start = README.find(&format!("\n## {title}\n")).unwrap() + 1;
    let rest = &README[start..];
    &rest[..rest[1..].find("\n## ").map_or(rest.len(), |end| end + 1)]
}

/// The inline code spans of `text` outside code blocks, in order.
fn spans(text: &str) -> Vec<String> {
    text.split("\n```")
        .step_by(2)
        .flat_map(|prose| prose.split('`').skip(1).step_by(2))
        .map(|span| span.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// Runs a command line of the README, `crabrandr` included.
fn follow(command: &str, display: &FakeDisplay, root: &std::path::Path) -> String {
    let mut words = command.split_whitespace();
    assert_eq!(words.next(), Some("crabrandr"), "{command}");
    let args: Vec<&str> = words.collect();
    let (result, out) = run_cli(&args, display, root, OPEN);
    result.unwrap_or_else(|e| panic!("{command}: {e:#}"));
    out
}

fn layout(root: &std::path::Path, profile: &str) -> Layout {
    ProfileStore::new(root)
        .profiles()
        .load(profile)
        .unwrap_or_else(|e| panic!("profile `{profile}`: {e}"))
        .value
        .layout
}

#[test]
fn first_steps_leave_desk_as_saved() {
    let tmp = TempDir::new();
    let display = desk();
    let section = section("First steps");
    let block = section.split("\n```").nth(1).unwrap();
    let commands: Vec<&str> = block
        .lines()
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|line| line.starts_with("crabrandr "))
        .collect();
    assert!(commands.contains(&"crabrandr save desk"), "{commands:?}");
    assert!(commands.contains(&"crabrandr export desk"), "{commands:?}");
    let mut saved = None;
    let mut script = String::new();
    for command in commands {
        let out = follow(command, &display, &tmp.0);
        match command {
            "crabrandr save desk" => saved = Some(layout(&tmp.0, "desk")),
            "crabrandr export desk" => script = out,
            _ => {}
        }
    }
    assert_eq!(Some(layout(&tmp.0, "desk")), saved);
    assert!(script.contains("--pos 1920x0"), "{script}");
    // `save` under another name renames, which the reader has to know before trying it.
    assert!(section.contains("renames"), "{section}");
}

#[test]
fn the_key_binding_command_for_arandr_scripts_keeps_the_profile() {
    let tmp = TempDir::new();
    let display = desk();
    let script = |x| {
        format!(
            "xrandr --output eDP-1 --mode 1920x1080 --pos 0x0 --output DP-2 --mode 1920x1080 \
             --pos {x}x0\n"
        )
    };
    for (name, x) in [("desk", 1920), ("pres", 0)] {
        let path = tmp.0.join(format!("{name}.sh"));
        fs::write(&path, script(x)).unwrap();
        follow(
            &format!("crabrandr import {} --name {name}", path.display()),
            &display,
            &tmp.0,
        );
    }
    let before = layout(&tmp.0, "desk");

    let section = section("Coming from ARandR");
    let paragraph = &section[section.find("Key bindings").unwrap()..];
    let command = spans(paragraph)
        .into_iter()
        .find(|span| span.starts_with("crabrandr apply "))
        .unwrap();
    follow(&command.replace("<name>", "pres"), &display, &tmp.0);
    assert_eq!(layout(&tmp.0, "desk"), before, "{command}");
}

#[test]
fn the_autorandr_steps_keep_two_profiles_of_one_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let commands: Vec<String> = spans(section("Coming from autorandr"))
        .into_iter()
        .filter(|span| span.starts_with("crabrandr ") || span.starts_with("autorandr "))
        .collect();
    // The daemon would save what autorandr loads over the profile in use, so it is paused
    // first and resumed only at the end.
    assert_eq!(
        commands,
        [
            "crabrandr pause",
            "autorandr --load <profile>",
            "crabrandr save <name>",
            "crabrandr apply <copy>",
            "autorandr --load <profile>",
            "crabrandr save",
            "crabrandr resume",
        ]
    );
    // What `autorandr --load` does to the screen: a change that is not crabrandr's to save.
    let load = |preset: &str| {
        follow(
            &format!("crabrandr preset --no-save {preset}"),
            &display,
            &tmp.0,
        );
    };

    load("extend-right");
    follow(&commands[2].replace("<name>", "extend"), &display, &tmp.0);
    let extend = layout(&tmp.0, "extend");
    // The editor's Profiles > Duplicate.
    duplicate_profile(
        &ProfileStore::new(&tmp.0),
        &SnapshotStore::new(tmp.0.join("state")),
        "extend",
        "mirror",
    )
    .unwrap();
    follow(&commands[3].replace("<copy>", "mirror"), &display, &tmp.0);
    load("mirror");
    follow(&commands[5], &display, &tmp.0);

    assert_eq!(layout(&tmp.0, "extend"), extend);
    assert_ne!(layout(&tmp.0, "mirror"), extend);
}
