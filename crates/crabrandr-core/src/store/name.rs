//! Profile names: generation from monitor models (R-PROF-6) and validation for use as
//! file names.

use crate::identity::MonitorIdentity;
use crate::model::MonitorId;

use super::StoreError;

/// The longest name the store accepts, in bytes. Leaves room for the extension and for a
/// uniqueness suffix inside the usual 255-byte file name limit.
pub const MAX_NAME_LEN: usize = 200;

/// A name for an automatically created profile, from the models of its monitors
/// (R-PROF-6), such as `laptop+dell-u2720q`.
///
/// The internal panel is `laptop` and comes first. Other monitors follow, sorted by their
/// part so the result does not depend on connector order. A monitor is named by the model
/// name in its EDID, or by manufacturer and product code when it has none, or `monitor`
/// when its EDID was unreadable. Parts are lower case, with every run of characters other
/// than letters and digits turned into a single `-`.
///
/// The result is not checked against existing profiles; see
/// [`Collection::unique_name`](super::Collection::unique_name).
pub fn generated_name(monitors: &[MonitorIdentity]) -> String {
    let mut laptop = false;
    let mut others: Vec<String> = Vec::new();
    for monitor in monitors {
        if monitor.id == MonitorId::Internal {
            laptop = true;
        } else {
            others.push(monitor_part(monitor));
        }
    }
    others.sort();
    let mut parts: Vec<String> = Vec::new();
    if laptop {
        parts.push("laptop".to_owned());
    }
    parts.extend(others);
    if parts.is_empty() {
        return "no-monitors".to_owned();
    }
    let mut name = parts.join("+");
    name.truncate(MAX_NAME_LEN);
    name.trim_end_matches(['-', '+']).to_owned()
}

fn monitor_part(monitor: &MonitorIdentity) -> String {
    let raw = match &monitor.info {
        Some(info) => match info.model_name.as_deref().map(slug) {
            Some(model) if !model.is_empty() => return model,
            _ => format!("{} {:04x}", info.manufacturer, info.product_code),
        },
        None => return "monitor".to_owned(),
    };
    let part = slug(&raw);
    if part.is_empty() {
        "monitor".to_owned()
    } else {
        part
    }
}

/// Lower case ASCII letters and digits; any other run of characters becomes one `-`.
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Checks that `name` can be the stem of a file in the store.
pub(super) fn validate(name: &str) -> Result<(), StoreError> {
    let reason = if name.is_empty() {
        "it is empty"
    } else if name.len() > MAX_NAME_LEN {
        "it is too long"
    } else if name != name.trim() {
        "it starts or ends with whitespace"
    } else if name.starts_with('.') {
        "it starts with a dot"
    } else if name.chars().any(|c| c == '/' || c == '\\') {
        "it contains a path separator"
    } else if name.chars().any(is_invisible) {
        "it contains a control, zero-width or text-direction character"
    } else {
        return Ok(());
    };
    Err(StoreError::InvalidName {
        name: name.to_owned(),
        reason,
    })
}

/// Characters that make a name look different from what it is, or look empty.
///
/// By Unicode general category: control, format (zero-width, bidirectional controls,
/// interlinear annotation, tag characters, and so on), private-use, unassigned, and every
/// space or line or paragraph separator except the plain space. Format characters are a
/// category of their own, so new ones are covered as Unicode adds them.
///
/// A few default-ignorable or blank-looking characters are letters, marks or symbols by
/// category, so they are listed: combining grapheme joiner, Hangul fillers, Mongolian and
/// ordinary variation selectors, Khmer inherent vowels and the braille blank.
fn is_invisible(c: char) -> bool {
    use unicode_general_category::{GeneralCategory as G, get_general_category};
    match get_general_category(c) {
        G::Control
        | G::Format
        | G::Surrogate
        | G::PrivateUse
        | G::Unassigned
        | G::LineSeparator
        | G::ParagraphSeparator => true,
        G::SpaceSeparator => c != ' ',
        _ => matches!(
            c,
            '\u{034f}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{17b4}'
                | '\u{17b5}'
                | '\u{180b}'..='\u{180d}'
                | '\u{180f}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{ffa0}'
                | '\u{e0100}'..='\u{e01ef}'
        ),
    }
}
