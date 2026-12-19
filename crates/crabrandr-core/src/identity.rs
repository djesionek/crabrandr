//! Monitor identity from EDID (R-PROF-1, SPEC §7 case 4).
//!
//! [`parse_edid`] reads the fields we need from the 128-byte EDID base block. [`identify`]
//! turns an output into a [`MonitorIdentity`]: the stored [`MonitorId`] plus how far it can
//! be trusted.
//!
//! Whether an output is the internal panel is decided elsewhere and passed in.

use sha2::{Digest, Sha256};

use crate::model::{ConnectorName, Edid, EdidHash, Mode, MonitorId};

const BLOCK_LEN: usize = 128;
const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
const DESCRIPTORS: [usize; 4] = [54, 72, 90, 108];
const DESCRIPTOR_LEN: usize = 18;
const TAG_SERIAL_TEXT: u8 = 0xff;
const TAG_MODEL_NAME: u8 = 0xfc;

/// Why an EDID could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EdidError {
    #[error("EDID is {0} bytes, shorter than the 128-byte base block")]
    TooShort(usize),
    #[error("EDID does not start with the fixed header")]
    BadHeader,
    #[error("EDID base block checksum is wrong")]
    BadChecksum,
    #[error("EDID manufacturer id is not three letters")]
    BadManufacturer,
}

/// The identifying fields of an EDID base block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdidInfo {
    /// Three-letter PNP manufacturer id, such as `DEL`.
    pub manufacturer: String,
    pub product_code: u16,
    /// The binary serial number of the base block. `None` when it is zero, which is how
    /// monitors say they have none.
    pub serial: Option<u32>,
    /// The serial number from a text descriptor, if the monitor has one.
    pub serial_text: Option<String>,
    /// The model name from its descriptor, if the monitor has one.
    pub model_name: Option<String>,
}

impl EdidInfo {
    /// Whether the monitor reports any serial number. Without one, two monitors of the same
    /// model have identical EDIDs (R-PROF-2).
    pub fn has_serial(&self) -> bool {
        self.serial.is_some() || self.serial_text.is_some()
    }
}

/// Reads the base block of `edid`. Extension blocks are ignored.
pub fn parse_edid(edid: &Edid) -> Result<EdidInfo, EdidError> {
    let bytes = edid.as_bytes();
    let block = bytes
        .get(..BLOCK_LEN)
        .ok_or(EdidError::TooShort(bytes.len()))?;
    if block[..8] != HEADER {
        return Err(EdidError::BadHeader);
    }
    if block.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) != 0 {
        return Err(EdidError::BadChecksum);
    }

    let id = u16::from_be_bytes([block[8], block[9]]);
    let letter = |shift: u32| {
        let value = u8::try_from((id >> shift) & 0x1f).ok()?;
        (1..=26)
            .contains(&value)
            .then(|| char::from(b'A' + value - 1))
    };
    let manufacturer: String = [10, 5, 0]
        .into_iter()
        .map(letter)
        .collect::<Option<_>>()
        .ok_or(EdidError::BadManufacturer)?;

    let serial = u32::from_le_bytes([block[12], block[13], block[14], block[15]]);
    let descriptor_text = |tag: u8| {
        DESCRIPTORS
            .iter()
            .map(|&start| &block[start..start + DESCRIPTOR_LEN])
            .find(|d| d[..3] == [0, 0, 0] && d[3] == tag)
            .map(|d| descriptor_string(&d[5..]))
            .filter(|text| !text.is_empty())
    };

    Ok(EdidInfo {
        manufacturer,
        product_code: u16::from_le_bytes([block[10], block[11]]),
        serial: (serial != 0).then_some(serial),
        serial_text: descriptor_text(TAG_SERIAL_TEXT),
        model_name: descriptor_text(TAG_MODEL_NAME),
    })
}

/// A descriptor's 13 text bytes: ends at a line feed, padded with spaces.
fn descriptor_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(bytes.len());
    bytes[..end]
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                char::from(b)
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// How far a [`MonitorId`] can be trusted to tell the same monitor again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// The internal marker, or the hash of a readable EDID.
    High,
    /// There was no readable EDID: the identity comes from the connector name and the
    /// preferred mode, so it changes if the monitor moves to another connector. Profiles
    /// using it are flagged as low-confidence (SPEC §7 case 4).
    Low,
}

/// The identity of one output and how much to trust it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorIdentity {
    pub id: MonitorId,
    pub confidence: Confidence,
    /// The parsed EDID fields, when the EDID was readable.
    pub info: Option<EdidInfo>,
}

/// Works out which monitor `output` is (R-PROF-1).
///
/// - The internal panel is [`MonitorId::Internal`] whatever its EDID.
/// - Any other monitor with a readable EDID is the hash of the full EDID, extensions
///   included.
/// - Otherwise the identity is a hash of the connector name and preferred mode, with
///   [`Confidence::Low`].
pub fn identify(
    connector: &ConnectorName,
    edid: Option<&Edid>,
    preferred_mode: Option<&Mode>,
    is_internal: bool,
) -> MonitorIdentity {
    let parsed = edid.and_then(|edid| parse_edid(edid).ok().map(|info| (edid, info)));
    if is_internal {
        return MonitorIdentity {
            id: MonitorId::Internal,
            confidence: Confidence::High,
            info: parsed.map(|(_, info)| info),
        };
    }
    match parsed {
        Some((edid, info)) => MonitorIdentity {
            id: MonitorId::Edid(hash(b"edid\0", edid.as_bytes())),
            confidence: Confidence::High,
            info: Some(info),
        },
        None => MonitorIdentity {
            id: MonitorId::Edid(hash(
                b"fallback\0",
                fallback_key(connector, preferred_mode).as_bytes(),
            )),
            confidence: Confidence::Low,
            info: None,
        },
    }
}

fn fallback_key(connector: &ConnectorName, mode: Option<&Mode>) -> String {
    match mode {
        Some(m) => format!(
            "{}\0{}x{}{}@{}",
            connector,
            m.width,
            m.height,
            if m.interlaced { "i" } else { "" },
            m.refresh.millihertz()
        ),
        None => format!("{connector}\0none"),
    }
}

/// SHA-256 of `domain` followed by `data`. The domain keeps a fallback key from ever
/// colliding with the hash of an EDID.
fn hash(domain: &[u8], data: &[u8]) -> EdidHash {
    let digest = Sha256::new()
        .chain_update(domain)
        .chain_update(data)
        .finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    EdidHash::from_hex(&hex).expect("SHA-256 hex is 64 lowercase digits")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RefreshRate;

    /// Builds an EDID 1.4 base block from its layout, with a valid header and checksum.
    struct Fixture {
        manufacturer: &'static str,
        product: u16,
        serial: u32,
        serial_text: Option<&'static str>,
        name: Option<&'static str>,
    }

    impl Fixture {
        fn bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; BLOCK_LEN];
            b[..8].copy_from_slice(&HEADER);
            let m: Vec<u16> = self
                .manufacturer
                .bytes()
                .map(|c| u16::from(c - b'A' + 1))
                .collect();
            b[8..10].copy_from_slice(&(m[0] << 10 | m[1] << 5 | m[2]).to_be_bytes());
            b[10..12].copy_from_slice(&self.product.to_le_bytes());
            b[12..16].copy_from_slice(&self.serial.to_le_bytes());
            b[16] = 12; // week
            b[17] = 33; // year 2023
            b[18] = 1; // EDID 1.4
            b[19] = 4;
            b[20] = 0xa5; // digital input
            let mut slot = 0;
            // First descriptor: a detailed timing placeholder (non-zero pixel clock).
            b[54] = 0x01;
            b[55] = 0x1d;
            slot += 1;
            for (tag, text) in [
                (TAG_SERIAL_TEXT, self.serial_text),
                (TAG_MODEL_NAME, self.name),
            ] {
                if let Some(text) = text {
                    let at = DESCRIPTORS[slot];
                    b[at + 3] = tag;
                    let mut field = [b' '; 13];
                    field[..text.len()].copy_from_slice(text.as_bytes());
                    if text.len() < 13 {
                        field[text.len()] = b'\n';
                    }
                    b[at + 5..at + 18].copy_from_slice(&field);
                    slot += 1;
                }
            }
            b[126] = 0; // no extensions
            let sum = b[..127].iter().fold(0u8, |s, v| s.wrapping_add(*v));
            b[127] = sum.wrapping_neg();
            b
        }

        fn edid(&self) -> Edid {
            Edid::new(self.bytes())
        }
    }

    const FIXTURES: [Fixture; 6] = [
        Fixture {
            manufacturer: "XQA",
            product: 0x1234,
            serial: 0x0001_86a0,
            serial_text: Some("QA123456"),
            name: Some("Quartz 27"),
        },
        Fixture {
            manufacturer: "ZLN",
            product: 0xbeef,
            serial: 0xdead_beef,
            serial_text: None,
            name: Some("Lumen UW34"),
        },
        Fixture {
            manufacturer: "ABC",
            product: 0x0001,
            serial: 0,
            serial_text: None,
            name: Some("Plain 24"),
        },
        Fixture {
            manufacturer: "MMM",
            product: 0xffff,
            serial: 1,
            serial_text: Some("0123456789ABC"),
            name: Some("ThirteenChars"),
        },
        Fixture {
            manufacturer: "QRS",
            product: 0x00ff,
            serial: 0x0a0b_0c0d,
            serial_text: None,
            name: None,
        },
        Fixture {
            manufacturer: "ZZZ",
            product: 0x8000,
            serial: 42,
            serial_text: Some("S/N 7"),
            name: Some("Z-1"),
        },
    ];

    fn mode() -> Mode {
        Mode {
            width: 1920,
            height: 1080,
            refresh: RefreshRate::from_millihertz(60_000).unwrap(),
            interlaced: false,
        }
    }

    #[test]
    fn extracts_all_fields_from_fixtures() {
        let info = parse_edid(&FIXTURES[0].edid()).unwrap();
        assert_eq!(info.manufacturer, "XQA");
        assert_eq!(info.product_code, 0x1234);
        assert_eq!(info.serial, Some(100_000));
        assert_eq!(info.serial_text.as_deref(), Some("QA123456"));
        assert_eq!(info.model_name.as_deref(), Some("Quartz 27"));

        let info = parse_edid(&FIXTURES[1].edid()).unwrap();
        assert_eq!(
            (info.manufacturer.as_str(), info.product_code, info.serial),
            ("ZLN", 0xbeef, Some(0xdead_beef))
        );
        assert_eq!(info.serial_text, None);
        assert_eq!(info.model_name.as_deref(), Some("Lumen UW34"));

        // A 13-character text field has no line feed terminator.
        let info = parse_edid(&FIXTURES[3].edid()).unwrap();
        assert_eq!(info.serial_text.as_deref(), Some("0123456789ABC"));
        assert_eq!(info.model_name.as_deref(), Some("ThirteenChars"));

        let info = parse_edid(&FIXTURES[4].edid()).unwrap();
        assert_eq!(info.model_name, None);
    }

    #[test]
    fn every_fixture_parses_with_its_own_values() {
        for f in &FIXTURES {
            let info = parse_edid(&f.edid()).unwrap();
            assert_eq!(info.manufacturer, f.manufacturer);
            assert_eq!(info.product_code, f.product);
            assert_eq!(info.serial, (f.serial != 0).then_some(f.serial));
            assert_eq!(info.serial_text.as_deref(), f.serial_text);
            assert_eq!(info.model_name.as_deref(), f.name);
        }
    }

    #[test]
    fn fixture_without_serial_reports_none() {
        let info = parse_edid(&FIXTURES[2].edid()).unwrap();
        assert_eq!(info.serial, None);
        assert_eq!(info.serial_text, None);
        assert!(!info.has_serial());
        assert!(parse_edid(&FIXTURES[0].edid()).unwrap().has_serial());
    }

    #[test]
    fn manufacturer_encoding_matches_the_spec_layout() {
        // "ABC" is 1, 2, 3: 00001 00010 00011 = 0x0443, stored big-endian.
        let bytes = FIXTURES[2].bytes();
        assert_eq!(bytes[8..10], [0x04, 0x43]);
        // A hand-assembled id: 0x10AC is D, E, L.
        let mut raw = bytes;
        raw[8] = 0x10;
        raw[9] = 0xac;
        raw[127] = 0;
        let sum = raw[..127].iter().fold(0u8, |s, v| s.wrapping_add(*v));
        raw[127] = sum.wrapping_neg();
        assert_eq!(parse_edid(&Edid::new(raw)).unwrap().manufacturer, "DEL");
    }

    #[test]
    fn rejects_unreadable_edids() {
        let good = FIXTURES[0].bytes();
        assert_eq!(parse_edid(&Edid::new([])), Err(EdidError::TooShort(0)));
        assert_eq!(
            parse_edid(&Edid::new(good[..127].to_vec())),
            Err(EdidError::TooShort(127))
        );
        let mut bad = good.clone();
        bad[1] = 0;
        assert_eq!(parse_edid(&Edid::new(bad)), Err(EdidError::BadHeader));
        let mut bad = good.clone();
        bad[12] ^= 1;
        assert_eq!(parse_edid(&Edid::new(bad)), Err(EdidError::BadChecksum));
        // Manufacturer letter 0 is not a letter; fix the checksum so only that is wrong.
        let mut bad = good;
        bad[9] &= !0x1f;
        bad[127] = 0;
        let sum = bad[..127].iter().fold(0u8, |s, v| s.wrapping_add(*v));
        bad[127] = sum.wrapping_neg();
        assert_eq!(parse_edid(&Edid::new(bad)), Err(EdidError::BadManufacturer));
    }

    #[test]
    fn same_monitor_on_another_connector_keeps_its_identity() {
        let edid = FIXTURES[0].edid();
        let a = identify(
            &ConnectorName::new("DP-1"),
            Some(&edid),
            Some(&mode()),
            false,
        );
        let b = identify(&ConnectorName::new("HDMI-2"), Some(&edid), None, false);
        assert_eq!(a.id, b.id);
        assert_eq!(a.confidence, Confidence::High);
        assert!(matches!(a.id, MonitorId::Edid(_)));
        assert_eq!(a.info.unwrap().model_name.as_deref(), Some("Quartz 27"));
    }

    #[test]
    fn different_monitors_have_different_identities() {
        let c = ConnectorName::new("DP-1");
        let ids: Vec<_> = FIXTURES
            .iter()
            .map(|f| identify(&c, Some(&f.edid()), None, false).id)
            .collect();
        for (i, a) in ids.iter().enumerate() {
            for b in &ids[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn hash_covers_the_whole_edid() {
        let c = ConnectorName::new("DP-1");
        let base = FIXTURES[0].bytes();
        let mut extended = base.clone();
        extended[126] = 1;
        let sum = extended[..127].iter().fold(0u8, |s, v| s.wrapping_add(*v));
        extended[127] = sum.wrapping_neg();
        extended.extend([0x02; 128]);
        let plain = identify(&c, Some(&Edid::new(base)), None, false);
        let ext = identify(&c, Some(&Edid::new(extended)), None, false);
        assert_ne!(plain.id, ext.id);
        assert_eq!(ext.confidence, Confidence::High);
    }

    #[test]
    fn internal_panel_is_generic_whatever_its_edid() {
        let c = ConnectorName::new("eDP-1");
        for f in &FIXTURES[..2] {
            let identity = identify(&c, Some(&f.edid()), None, true);
            assert_eq!(identity.id, MonitorId::Internal);
            assert_eq!(identity.confidence, Confidence::High);
        }
        assert_eq!(identify(&c, None, None, true).id, MonitorId::Internal);
        let garbage = Edid::new([1, 2, 3]);
        assert_eq!(
            identify(&c, Some(&garbage), None, true).id,
            MonitorId::Internal
        );
    }

    #[test]
    fn missing_or_unreadable_edid_gives_a_low_confidence_identity() {
        let c = ConnectorName::new("DP-3");
        let m = mode();
        let missing = identify(&c, None, Some(&m), false);
        assert_eq!(missing.confidence, Confidence::Low);
        assert_eq!(missing.info, None);
        assert!(matches!(missing.id, MonitorId::Edid(_)));

        let garbage = Edid::new(vec![0xaa; 128]);
        let unreadable = identify(&c, Some(&garbage), Some(&m), false);
        assert_eq!(unreadable, missing);

        // Stable for the same connector and mode.
        assert_eq!(identify(&c, None, Some(&m), false), missing);
        // Depends on both connector and preferred mode.
        assert_ne!(
            identify(&ConnectorName::new("DP-4"), None, Some(&m), false).id,
            missing.id
        );
        let other = Mode {
            width: 1280,
            height: 720,
            ..m
        };
        assert_ne!(identify(&c, None, Some(&other), false).id, missing.id);
        assert_ne!(identify(&c, None, None, false).id, missing.id);
        assert_eq!(identify(&c, None, None, false).confidence, Confidence::Low);
    }

    #[test]
    fn fallback_identity_survives_the_string_form() {
        let identity = identify(&ConnectorName::new("DP-3"), None, Some(&mode()), false);
        let text = identity.id.to_string();
        assert_eq!(text.parse::<MonitorId>().unwrap(), identity.id);
    }
}
