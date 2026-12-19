//! Writing a value back into the TOML document it was read from, so that comments,
//! formatting and keys the model does not know survive (R-PROF-5).
//!
//! The model types have no catch-all fields. Instead, the keys the model knows are found by
//! reading the old document into the type and writing it out again: a key in the old
//! document that this round trip does not produce is unknown and is left alone. A key the
//! round trip does produce but the new value no longer has was known and is removed.

use serde::{Serialize, de::DeserializeOwned};
use toml_edit::{DocumentMut, Item, TableLike, Value};

/// Renders `value` as TOML text, updating `base` in place of writing a fresh document.
/// An empty `base` gives a plain serialisation.
///
/// The text is read back before it is returned, so a value that would not read again, such
/// as a layout without outputs, is an error here and never a file.
pub(super) fn render<T>(value: &T, base: &DocumentMut) -> Result<String, String>
where
    T: Serialize + DeserializeOwned,
{
    let text = render_unchecked(value, base)?;
    toml_edit::de::from_str::<T>(&text)
        .map_err(|e| format!("the value would not read back: {e}"))?;
    Ok(text)
}

fn render_unchecked<T>(value: &T, base: &DocumentMut) -> Result<String, String>
where
    T: Serialize + DeserializeOwned,
{
    let new = toml_edit::ser::to_document(value).map_err(|e| e.to_string())?;
    if base.as_table().is_empty() {
        return Ok(new.to_string());
    }
    let old_value: T = toml_edit::de::from_document(base.clone()).map_err(|e| e.to_string())?;
    let known = toml_edit::ser::to_document(&old_value).map_err(|e| e.to_string())?;
    let mut out = base.clone();
    merge_tables(
        out.as_table_mut(),
        new.as_table(),
        Some(known.as_table() as &dyn TableLike),
    );
    Ok(out.to_string())
}

fn merge_tables(old: &mut dyn TableLike, new: &dyn TableLike, known: Option<&dyn TableLike>) {
    if let Some(known) = known {
        let removed: Vec<String> = old
            .iter()
            .map(|(key, _)| key.to_owned())
            .filter(|key| !new.contains_key(key) && known.contains_key(key))
            .collect();
        for key in removed {
            old.remove(&key);
        }
    }
    for (key, new_item) in new.iter() {
        match old.get_mut(key) {
            Some(old_item) => merge_items(
                old_item,
                new_item,
                known.and_then(|k| k.get(key)).and_then(Item::as_table_like),
            ),
            // A key the file lacks is only written when it says something the file does not
            // already say: the old value would have been written with it too (a default
            // the editor left out), so leave it out.
            None => {
                let implied = known
                    .and_then(|k| k.get(key))
                    .is_some_and(|k| k.to_string() == new_item.to_string());
                if !implied {
                    old.insert(key, new_item.clone());
                }
            }
        }
    }
}

fn merge_items(old: &mut Item, new: &Item, known: Option<&dyn TableLike>) {
    if let (Some(old_table), Some(new_table)) = (old.as_table_like_mut(), new.as_table_like()) {
        merge_tables(old_table, new_table, known);
        return;
    }
    match (&*old, new) {
        (Item::Value(old_value), Item::Value(new_value)) => {
            if bare(old_value) != bare(new_value) {
                let mut replacement = new_value.clone();
                *replacement.decor_mut() = old_value.decor().clone();
                *old = Item::Value(replacement);
            }
        }
        _ => *old = new.clone(),
    }
}

/// A value's text without the whitespace and comments around it.
fn bare(value: &Value) -> String {
    value.clone().decorated("", "").to_string()
}
