//! The JSON dump of a [`RandrState`]: the attachment for bug reports and the format of the
//! test fixtures (R-Q-4, SPEC §4.8).
//!
//! The dump holds the raw state exactly as [`translate`](crate::translate) takes it, plus a
//! format number and the crabrandr version. It holds nothing about the machine: no host
//! name, user name, display name or path. What it does hold, the EDID of each monitor,
//! contains the monitor's serial number; [`redact`] removes that.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::state::RandrState;

/// The number of the dump layout. A reader refuses a dump with another number.
pub const FORMAT: u32 = 1;

/// A [`RandrState`] with the header a dump file carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dump {
    pub format: u32,
    /// The crabrandr version that wrote the dump (empty in a hand-built fixture).
    #[serde(default)]
    pub crabrandr: String,
    /// Whether [`redact`] ran over the state.
    #[serde(default)]
    pub redacted: bool,
    pub state: RandrState,
}

/// Why [`parse`] failed.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("not a valid dump: {0}")]
    Json(#[from] serde_json::Error),
    #[error("dump format {found} is not supported (this version reads format {FORMAT})")]
    Format { found: u32 },
}

/// The dump of `state`, as pretty-printed JSON ending in a newline.
pub fn to_json(state: &RandrState, redacted: bool) -> String {
    let dump = Dump {
        format: FORMAT,
        crabrandr: env!("CARGO_PKG_VERSION").to_owned(),
        redacted,
        state: state.clone(),
    };
    let mut json = serde_json::to_string_pretty(&dump).expect("a plain data tree serialises");
    json.push('\n');
    json
}

/// Reads a dump written by [`to_json`] or built by hand.
pub fn parse(json: &str) -> Result<Dump, ParseError> {
    let dump: Dump = serde_json::from_str(json)?;
    if dump.format != FORMAT {
        return Err(ParseError::Format { found: dump.format });
    }
    Ok(dump)
}

const BLOCK: usize = 128;
const SERIAL_NUMBER: std::ops::Range<usize> = 12..16;
const DESCRIPTORS: [usize; 4] = [54, 72, 90, 108];
const DESCRIPTOR_SERIAL_STRING: u8 = 0xFF;
const EXTENSION_COUNT: usize = 126;
const CHECKSUM: usize = 127;

/// A copy of `state` with the serial numbers taken out of every EDID.
///
/// Per EDID: the serial number field and every serial-string descriptor are replaced by a
/// number counted from 1 in order of first appearance, so monitors that differed still
/// differ and monitors that were identical stay identical (they are told apart by
/// that, R-PROF-2). Extension blocks are dropped, because they can carry serial strings
/// too, and the checksum is fixed. Vendor, product code, name and the supported modes stay.
/// An EDID shorter than one block is zeroed.
pub fn redact(state: &RandrState) -> RandrState {
    let mut state = state.clone();
    let mut seen: HashMap<[u8; 4 + 4 * 13], u32> = HashMap::new();
    for output in &mut state.outputs {
        let Some(property) = &mut output.edid else {
            continue;
        };
        let data = &mut property.data;
        if data.len() < BLOCK {
            data.fill(0);
            continue;
        }
        data.truncate(BLOCK);

        let mut key = [0u8; 4 + 4 * 13];
        key[..4].copy_from_slice(&data[SERIAL_NUMBER]);
        for (slot, &at) in DESCRIPTORS.iter().enumerate() {
            if is_serial_descriptor(data, at) {
                key[4 + slot * 13..4 + (slot + 1) * 13].copy_from_slice(&data[at + 5..at + 18]);
            }
        }
        let next = seen.len() as u32 + 1;
        let number = *seen.entry(key).or_insert(next);

        data[SERIAL_NUMBER].copy_from_slice(&number.to_le_bytes());
        for &at in &DESCRIPTORS {
            if is_serial_descriptor(data, at) {
                let text = format!("SERIAL{number}\n");
                let field = &mut data[at + 5..at + 18];
                field.fill(b' ');
                field[..text.len()].copy_from_slice(text.as_bytes());
            }
        }
        data[EXTENSION_COUNT] = 0;
        let sum = data[..CHECKSUM].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        data[CHECKSUM] = 0u8.wrapping_sub(sum);
    }
    state
}

fn is_serial_descriptor(block: &[u8], at: usize) -> bool {
    block[at..at + 3] == [0, 0, 0] && block[at + 3] == DESCRIPTOR_SERIAL_STRING
}

/// Serde adapter: bytes as a lowercase hex string.
pub(crate) mod hex {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Hex(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() % 2 != 0 || !text.is_ascii() {
            return Err(D::Error::custom("expected an even number of hex digits"));
        }
        (0..text.len())
            .step_by(2)
            .map(|at| {
                u8::from_str_radix(&text[at..at + 2], 16)
                    .map_err(|_| D::Error::custom("expected hex digits"))
            })
            .collect()
    }

    struct Hex<'a>(&'a [u8]);

    impl fmt::Display for Hex<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
        }
    }
}

/// Serde adapter: bytes as text, for connector names. Bytes that are not UTF-8 are
/// replaced, as [`translate`](crate::translate) does when it reads the name.
pub(crate) mod text {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&String::from_utf8_lossy(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        Ok(String::deserialize(deserializer)?.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{OutputInfo, Property};

    /// A synthetic EDID base block: made-up vendor, product 0x1234, `serial`, a monitor-name
    /// descriptor and a serial-string descriptor, plus `extensions` zeroed extension blocks.
    pub(crate) fn synthetic_edid(serial: u32, text: &str, extensions: u8) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK];
        block[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        block[8..10].copy_from_slice(&[0x04, 0x43]);
        block[10..12].copy_from_slice(&[0x34, 0x12]);
        block[SERIAL_NUMBER].copy_from_slice(&serial.to_le_bytes());
        block[18] = 1;
        block[19] = 4;
        let mut name = [0x20u8; 18];
        name[..5].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        name[5..13].copy_from_slice(b"TEST 24\n");
        block[54..72].copy_from_slice(&name);
        let mut serial_string = [0x20u8; 18];
        serial_string[..5].copy_from_slice(&[0, 0, 0, DESCRIPTOR_SERIAL_STRING, 0]);
        serial_string[5..5 + text.len()].copy_from_slice(text.as_bytes());
        block[72..90].copy_from_slice(&serial_string);
        block[EXTENSION_COUNT] = extensions;
        let sum = block[..CHECKSUM]
            .iter()
            .fold(0u8, |a, &b| a.wrapping_add(b));
        block[CHECKSUM] = 0u8.wrapping_sub(sum);
        block.extend(std::iter::repeat_n(0x77, usize::from(extensions) * BLOCK));
        block
    }

    fn state_of(edids: Vec<Option<Vec<u8>>>) -> RandrState {
        RandrState {
            outputs: edids
                .into_iter()
                .enumerate()
                .map(|(index, edid)| OutputInfo {
                    id: index as u32 + 1,
                    name: format!("DP-{index}").into_bytes(),
                    edid: edid.map(|data| Property {
                        type_atom: 19,
                        format: 8,
                        data,
                    }),
                    ..OutputInfo::default()
                })
                .collect(),
            ..RandrState::default()
        }
    }

    fn data(state: &RandrState, index: usize) -> &[u8] {
        &state.outputs[index].edid.as_ref().unwrap().data
    }

    #[test]
    fn a_dump_reads_back_as_it_was_written() {
        let state = state_of(vec![Some(synthetic_edid(7, "ABC123", 0)), None]);
        let dump = parse(&to_json(&state, false)).unwrap();
        assert_eq!(dump.state, state);
        assert_eq!(dump.format, FORMAT);
    }

    #[test]
    fn another_format_is_refused() {
        let json =
            r#"{"format": 2, "state": {"outputs": [], "crtcs": [], "modes": [], "primary": 0}}"#;
        assert!(matches!(parse(json), Err(ParseError::Format { found: 2 })));
    }

    #[test]
    fn redaction_removes_the_serial_number_and_string() {
        let state = state_of(vec![Some(synthetic_edid(0xdead_beef, "SECRET99", 0))]);
        let redacted = redact(&state);
        let bytes = data(&redacted, 0);
        assert_eq!(bytes.len(), BLOCK);
        assert!(!bytes.windows(4).any(|w| w == 0xdead_beef_u32.to_le_bytes()));
        assert!(!bytes.windows(8).any(|w| w == b"SECRET99"));
        assert_eq!(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        // Vendor, product and monitor name stay.
        assert_eq!(bytes[8..12], data(&state, 0)[8..12]);
        assert_eq!(bytes[54..72], data(&state, 0)[54..72]);
    }

    #[test]
    fn redaction_drops_extension_blocks() {
        let state = state_of(vec![Some(synthetic_edid(1, "A", 2))]);
        let redacted = redact(&state);
        assert_eq!(data(&redacted, 0).len(), BLOCK);
        assert_eq!(data(&redacted, 0)[EXTENSION_COUNT], 0);
    }

    #[test]
    fn redaction_keeps_identical_monitors_identical_and_others_apart() {
        let state = state_of(vec![
            Some(synthetic_edid(5, "SAME", 0)),
            Some(synthetic_edid(5, "SAME", 0)),
            Some(synthetic_edid(6, "OTHER", 0)),
        ]);
        let redacted = redact(&state);
        assert_eq!(data(&redacted, 0), data(&redacted, 1));
        assert_ne!(data(&redacted, 0), data(&redacted, 2));
    }

    #[test]
    fn redaction_zeroes_a_truncated_edid_and_skips_missing_ones() {
        let state = state_of(vec![Some(vec![1, 2, 3]), None]);
        let redacted = redact(&state);
        assert_eq!(data(&redacted, 0), [0, 0, 0]);
        assert!(redacted.outputs[1].edid.is_none());
    }

    #[test]
    fn a_dump_names_no_host_user_or_path() {
        let json = to_json(
            &redact(&state_of(vec![Some(synthetic_edid(1, "A", 0))])),
            true,
        );
        for needle in ["/home", "/Users", "localhost", ":0"] {
            assert!(!json.contains(needle), "{needle}");
        }
    }
}
