//! The JSON dump of a [`RandrState`]: the attachment for bug reports and the format of the
//! test fixtures (R-Q-4, SPEC §4.8).
//!
//! The dump holds the raw state exactly as [`translate`](crate::translate) takes it, plus a
//! format number and the crabrandr version. It holds nothing about the machine: no host
//! name, user name, display name or path. What it does hold, the EDID of each monitor,
//! contains the monitor's serial number; [`redact`] removes that (and, with it, the match
//! between the dump's monitor identities and the live ones).

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::state::RandrState;

/// The number of the dump layout. A reader refuses a dump with another number.
pub const FORMAT: u32 = 2;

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
    /// Free text for people reading the file, such as where a hand-built fixture comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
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
        note: None,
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
const DESCRIPTOR_LEN: usize = 18;
const EXTENSION_COUNT: usize = 126;
const CHECKSUM: usize = 127;

/// Display descriptor tags the EDID standard defines for data that cannot identify a unit:
/// monitor name (0xFC), range limits (0xFD), colour point (0xFB), standard timings (0xFA),
/// colour management data (0xF9), CVT timing codes (0xF8), established timings III (0xF7)
/// and the dummy descriptor (0x10). Every other display descriptor (serial string 0xFF,
/// unspecified text 0xFE, manufacturer-specific 0x00-0x0F, anything undefined) can hold a
/// serial number and is blanked.
const KEPT_TAGS: [u8; 8] = [0xFC, 0xFD, 0xFB, 0xFA, 0xF9, 0xF8, 0xF7, 0x10];

/// A copy of `state` with the serial numbers taken out of every EDID.
///
/// Per EDID, an allow-list: the base block keeps its header, vendor, product code, dates,
/// basic parameters, standard timings, detailed timing descriptors and the display
/// descriptors in [`KEPT_TAGS`]. Any other descriptor becomes a dummy descriptor. Extension
/// blocks are dropped, because they can carry serial strings too, and the checksum is
/// fixed. The serial number field is replaced by a number counted from 1 in order of first
/// appearance of the EDID's serial data, so monitors that differed still differ and
/// monitors that were identical stay identical (R-PROF-2). An EDID shorter than one block
/// is zeroed.
///
/// Redaction changes EDID bytes, and the monitor identity hash (`edid:<hash>`) is computed
/// from them. Identities computed from a redacted dump therefore differ from the ones the
/// live machine computes; a redacted dump reproduces its layout, not its saved profiles.
pub fn redact(state: &RandrState) -> RandrState {
    let mut state = state.clone();
    let mut seen: HashMap<Vec<u8>, u32> = HashMap::new();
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

        let mut key = data[SERIAL_NUMBER].to_vec();
        for &at in &DESCRIPTORS {
            if !is_kept_descriptor(&data[at..at + DESCRIPTOR_LEN]) {
                key.extend_from_slice(&data[at..at + DESCRIPTOR_LEN]);
                let descriptor = &mut data[at..at + DESCRIPTOR_LEN];
                descriptor.fill(0);
                descriptor[3] = 0x10;
            }
        }
        let next = seen.len() as u32 + 1;
        let number = *seen.entry(key).or_insert(next);

        data[SERIAL_NUMBER].copy_from_slice(&number.to_le_bytes());
        data[EXTENSION_COUNT] = 0;
        let sum = data[..CHECKSUM].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        data[CHECKSUM] = 0u8.wrapping_sub(sum);
    }
    state
}

/// A detailed timing descriptor (non-zero pixel clock) or a display descriptor on the
/// allow-list.
fn is_kept_descriptor(descriptor: &[u8]) -> bool {
    descriptor[..2] != [0, 0] || (descriptor[2] == 0 && KEPT_TAGS.contains(&descriptor[3]))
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
    /// descriptor at 54, and `descriptor` (tag, text) at 72, plus `extensions` extension
    /// blocks.
    pub(crate) fn synthetic_edid(
        serial: u32,
        descriptor: Option<(u8, &str)>,
        extensions: u8,
    ) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK];
        block[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        block[8..10].copy_from_slice(&[0x6b, 0x41]);
        block[10..12].copy_from_slice(&[0x34, 0x12]);
        block[SERIAL_NUMBER].copy_from_slice(&serial.to_le_bytes());
        block[16..18].copy_from_slice(&[12, 30]);
        block[18] = 1;
        block[19] = 4;
        put_descriptor(&mut block, 54, 0xFC, "TEST 24");
        if let Some((tag, text)) = descriptor {
            put_descriptor(&mut block, 72, tag, text);
        }
        block[EXTENSION_COUNT] = extensions;
        let sum = block[..CHECKSUM]
            .iter()
            .fold(0u8, |a, &b| a.wrapping_add(b));
        block[CHECKSUM] = 0u8.wrapping_sub(sum);
        block.extend(std::iter::repeat_n(0x77, usize::from(extensions) * BLOCK));
        block
    }

    fn put_descriptor(block: &mut [u8], at: usize, tag: u8, text: &str) {
        let mut descriptor = [0x20u8; DESCRIPTOR_LEN];
        descriptor[..5].copy_from_slice(&[0, 0, 0, tag, 0]);
        descriptor[5..5 + text.len()].copy_from_slice(text.as_bytes());
        descriptor[5 + text.len()] = b'\n';
        block[at..at + DESCRIPTOR_LEN].copy_from_slice(&descriptor);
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
        let state = state_of(vec![
            Some(synthetic_edid(7, Some((0xFF, "ABC123")), 0)),
            None,
        ]);
        let dump = parse(&to_json(&state, false)).unwrap();
        assert_eq!(dump.state, state);
        assert_eq!(dump.format, FORMAT);
    }

    #[test]
    fn another_format_is_refused() {
        let json =
            r#"{"format": 3, "state": {"outputs": [], "crtcs": [], "modes": [], "primary": 0}}"#;
        assert!(matches!(parse(json), Err(ParseError::Format { found: 3 })));
    }

    #[test]
    fn redaction_removes_the_serial_number_and_string() {
        let state = state_of(vec![Some(synthetic_edid(
            0xdead_beef,
            Some((0xFF, "SECRET99")),
            0,
        ))]);
        let redacted = redact(&state);
        let bytes = data(&redacted, 0);
        assert_eq!(bytes.len(), BLOCK);
        assert!(!bytes.windows(4).any(|w| w == 0xdead_beef_u32.to_le_bytes()));
        assert!(!bytes.windows(8).any(|w| w == b"SECRET99"));
        assert_eq!(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        // Vendor, product, dates and monitor name stay.
        assert_eq!(bytes[8..12], data(&state, 0)[8..12]);
        assert_eq!(bytes[16..18], data(&state, 0)[16..18]);
        assert_eq!(bytes[54..72], data(&state, 0)[54..72]);
    }

    #[test]
    fn redaction_blanks_unspecified_text_and_manufacturer_descriptors() {
        for tag in [0xFE, 0x00, 0x05, 0x0F, 0x11, 0xF0, 0xFF] {
            let state = state_of(vec![Some(synthetic_edid(1, Some((tag, "SECRET99")), 0))]);
            let redacted = redact(&state);
            let bytes = data(&redacted, 0);
            assert!(!bytes.windows(8).any(|w| w == b"SECRET99"), "tag {tag:#x}");
            assert_eq!(bytes[72..75], [0, 0, 0], "tag {tag:#x}");
            assert_eq!(bytes[75], 0x10, "tag {tag:#x} is a dummy descriptor now");
        }
    }

    #[test]
    fn redaction_keeps_allowed_descriptors_and_timings() {
        for tag in [0xFC, 0xFD, 0xFB, 0xFA, 0xF9, 0xF8, 0xF7, 0x10] {
            let state = state_of(vec![Some(synthetic_edid(1, Some((tag, "KEEP")), 0))]);
            let redacted = redact(&state);
            assert_eq!(
                data(&redacted, 0)[72..90],
                data(&state, 0)[72..90],
                "tag {tag:#x}"
            );
        }
        // A detailed timing descriptor starts with a non-zero pixel clock.
        let mut edid = synthetic_edid(1, None, 0);
        edid[72..90].copy_from_slice(&[
            0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0, 0, 0, 0, 0, 0,
            0x1e,
        ]);
        let state = state_of(vec![Some(edid)]);
        assert_eq!(data(&redact(&state), 0)[72..90], data(&state, 0)[72..90]);
    }

    #[test]
    fn redaction_drops_extension_blocks() {
        let state = state_of(vec![Some(synthetic_edid(1, None, 2))]);
        let redacted = redact(&state);
        assert_eq!(data(&redacted, 0).len(), BLOCK);
        assert_eq!(data(&redacted, 0)[EXTENSION_COUNT], 0);
    }

    #[test]
    fn redaction_keeps_identical_monitors_identical_and_others_apart() {
        let state = state_of(vec![
            Some(synthetic_edid(5, Some((0xFF, "SAME")), 0)),
            Some(synthetic_edid(5, Some((0xFF, "SAME")), 0)),
            Some(synthetic_edid(6, Some((0xFF, "OTHER")), 0)),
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
            &redact(&state_of(vec![Some(synthetic_edid(1, None, 0))])),
            true,
        );
        for needle in ["/home", "/Users", "localhost", ":0"] {
            assert!(!json.contains(needle), "{needle}");
        }
    }
}
