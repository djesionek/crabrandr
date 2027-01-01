//! The workspaces an i3 configuration assigns to an output.

use std::borrow::Cow;

use crate::types::Config;

/// The names in the `workspace <name> output <output> …` lines of every loaded file.
pub(crate) fn assigned_workspaces(config: &Config) -> Vec<String> {
    let texts = loaded_texts(config);
    texts.iter().flat_map(|text| assigned_in(text)).collect()
}

/// The text of every loaded file, variables put in.
pub(crate) fn loaded_texts(config: &Config) -> Vec<Cow<'_, str>> {
    if config.included_configs.is_empty() {
        // Before i3 4.20 there is only the text from the disk.
        return vec![with_variables(&config.config).into()];
    }
    let files = config.included_configs.iter();
    files
        .map(|file| file.variable_replaced_contents.as_str().into())
        .collect()
}

fn assigned_in(text: &str) -> Vec<String> {
    // A backslash at the end of a line continues it on the next one.
    let text = text.replace("\\\n", " ");
    text.lines().filter_map(assigned_by).collect()
}

/// The workspace `line` assigns, if it is such a line.
fn assigned_by(line: &str) -> Option<String> {
    let (directive, rest) = word(line)?;
    if !directive.eq_ignore_ascii_case("workspace") {
        return None;
    }
    let (name, rest) = word(rest)?;
    let (output, rest) = word(rest)?;
    (output.eq_ignore_ascii_case("output") && !rest.trim().is_empty()).then_some(name)
}

/// The first word of `text`, in quotes or not, and what follows it. In quotes `\"` stands for
/// a quote.
pub(crate) fn word(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    if let Some(quoted) = text.strip_prefix('"') {
        let mut word = String::new();
        let mut chars = quoted.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => return Some((word, &quoted[at + 1..])),
                '\\' if chars.peek().is_some_and(|(_, next)| *next == '"') => {
                    word.push('"');
                    chars.next();
                }
                _ => word.push(c),
            }
        }
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (end > 0).then(|| (text[..end].to_owned(), &text[end..]))
}

/// `text` with the variables of its `set $name value` lines put in, the longest name first.
fn with_variables(text: &str) -> String {
    let mut variables: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("set")?;
            let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
            let (name, value) = rest.split_once(char::is_whitespace)?;
            name.starts_with('$').then_some((name, value.trim()))
        })
        .collect();
    variables.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let mut text = text.to_owned();
    for (name, value) in variables {
        text = text.replace(name, value);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::IncludedConfig;

    #[test]
    fn finds_the_assigned_workspaces_and_nothing_else() {
        let text = r#"
# workspace 9 output DP-9
workspace 1 output DP-1
  Workspace "2: web \"x\"" OUTPUT DP-1 HDMI-1 primary
workspace 3 gaps inner 10
workspace_layout tabbed
workspace 4 \
    output eDP-1
workspace 5 output
bindsym $mod+6 workspace 6 output
assign [class="Firefox"] output DP-1
workspace "unfinished output DP-1
"#;
        assert_eq!(assigned_in(text), ["1", "2: web \"x\"", "4"]);
    }

    #[test]
    fn variables_are_put_in_where_i3_does_not_do_it() {
        let config = |included_configs| Config {
            config: "set $ws \"1: a\"\nset $ws2 2\nset $left DP-1\n\
                     workspace $ws output $left\nworkspace $ws2 output $left\n"
                .to_owned(),
            included_configs,
        };
        assert_eq!(assigned_workspaces(&config(vec![])), ["1: a", "2"]);

        // i3 4.20 and later: every loaded file, variables put in.
        let file = |text: &str| IncludedConfig {
            variable_replaced_contents: text.to_owned(),
        };
        let files = vec![file("include more\n"), file("workspace 7 output DP-1\n")];
        assert_eq!(assigned_workspaces(&config(files)), ["7"]);
    }
}
