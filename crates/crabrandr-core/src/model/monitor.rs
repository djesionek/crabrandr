//! Monitor identity (R-PROF-1).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A SHA-256 hash as 64 lowercase hex digits: the stored value of an `edid:` or `fallback:`
/// identity (R-PROF-1). The hashed bytes are a contract, because stored profiles depend on
/// them:
///
/// - `edid:` — SHA-256 of the ASCII bytes `edid`, one zero byte, then the raw EDID exactly as
///   read, every block and no normalisation.
/// - `fallback:` — SHA-256 of the ASCII bytes `fallback`, one zero byte, then
///   `<connector>`, a zero byte, and the preferred mode as `<w>x<h>@<millihertz>` (with `i`
///   after the height if interlaced; without `@<millihertz>` if the mode has no refresh
///   rate) or `none` if there is no preferred mode.
///
/// The fixed prefixes keep the two kinds from colliding. Computing the hash is done by
/// `identity::identify`, not by this type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdidHash(String);

impl EdidHash {
    /// Length of the hex form: 32 bytes of SHA-256, two digits each.
    pub const HEX_LEN: usize = 64;

    /// Accepts exactly [`Self::HEX_LEN`] lowercase hex digits.
    pub fn from_hex(hex: &str) -> Result<Self, ParseMonitorIdError> {
        let valid = hex.len() == Self::HEX_LEN
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if valid {
            Ok(Self(hex.to_owned()))
        } else {
            Err(ParseMonitorIdError::InvalidEdidHash(hex.to_owned()))
        }
    }

    pub fn as_hex(&self) -> &str {
        &self.0
    }
}

/// Which physical monitor something is, independent of the connector it is plugged into
/// (R-PROF-1). Layouts and profiles are stored by this identity (R-PROF-4).
///
/// Written as a string, which is also its JSON and TOML form:
///
/// - `internal` — the internal panel of a laptop (R-PROF-8), whatever its EDID, so that a
///   profile works on any laptop.
/// - `edid:<hash>` — any other monitor, by the [`EdidHash`] of its EDID.
/// - `fallback:<hash>` — a monitor without a usable EDID, by a hash of its connector name
///   and preferred mode. It is the same 64-digit form as an EDID hash. Such an identity
///   is low-confidence (SPEC §7 case 4): it changes when the monitor moves to another
///   connector, see [`MonitorId::is_low_confidence`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum MonitorId {
    Internal,
    Edid(EdidHash),
    Fallback(EdidHash),
}

impl MonitorId {
    const INTERNAL: &'static str = "internal";
    const EDID_PREFIX: &'static str = "edid:";
    const FALLBACK_PREFIX: &'static str = "fallback:";

    /// Whether this identity was not derived from an EDID, so profiles using it are flagged
    /// as low-confidence (SPEC §7 case 4).
    pub fn is_low_confidence(&self) -> bool {
        matches!(self, Self::Fallback(_))
    }
}

impl fmt::Display for MonitorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Internal => f.write_str(Self::INTERNAL),
            Self::Edid(hash) => write!(f, "{}{}", Self::EDID_PREFIX, hash.as_hex()),
            Self::Fallback(hash) => write!(f, "{}{}", Self::FALLBACK_PREFIX, hash.as_hex()),
        }
    }
}

impl FromStr for MonitorId {
    type Err = ParseMonitorIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == Self::INTERNAL {
            Ok(Self::Internal)
        } else if let Some(hex) = s.strip_prefix(Self::EDID_PREFIX) {
            EdidHash::from_hex(hex).map(Self::Edid)
        } else if let Some(hex) = s.strip_prefix(Self::FALLBACK_PREFIX) {
            EdidHash::from_hex(hex).map(Self::Fallback)
        } else {
            Err(ParseMonitorIdError::UnknownForm(s.to_owned()))
        }
    }
}

impl From<MonitorId> for String {
    fn from(id: MonitorId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for MonitorId {
    type Error = ParseMonitorIdError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

/// A string that is not a valid [`MonitorId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseMonitorIdError {
    #[error(
        "unknown monitor identity {0:?}: expected \"internal\", \"edid:<hash>\" or \"fallback:<hash>\""
    )]
    UnknownForm(String),
    #[error("invalid EDID hash {0:?}: expected 64 lowercase hex digits")]
    InvalidEdidHash(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "3f2a5c0e9b1d47e8a6c2f0b9d8e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9";

    #[test]
    fn string_form_round_trips() {
        for text in [
            "internal".to_owned(),
            format!("edid:{HASH}"),
            format!("fallback:{HASH}"),
        ] {
            let id: MonitorId = text.parse().unwrap();
            assert_eq!(id.to_string(), text);
        }
        assert_eq!(
            "internal".parse::<MonitorId>().unwrap(),
            MonitorId::Internal
        );
    }

    #[test]
    fn rejects_malformed_identities() {
        let upper = format!("edid:{}", HASH.to_uppercase());
        let short = format!("edid:{}", &HASH[1..]);
        for text in [
            "",
            "Internal",
            "eDP-1",
            "edid:",
            "fallback:",
            "fallback:00",
            upper.as_str(),
            short.as_str(),
        ] {
            assert!(text.parse::<MonitorId>().is_err(), "{text:?} accepted");
        }
    }

    #[test]
    fn fallback_is_low_confidence_and_distinct_from_edid() {
        let hash = EdidHash::from_hex(HASH).unwrap();
        let fallback = MonitorId::Fallback(hash.clone());
        assert!(fallback.is_low_confidence());
        assert!(!MonitorId::Edid(hash).is_low_confidence());
        assert!(!MonitorId::Internal.is_low_confidence());
        assert_ne!(fallback, format!("edid:{HASH}").parse().unwrap());
        let json = serde_json::to_string(&fallback).unwrap();
        assert_eq!(serde_json::from_str::<MonitorId>(&json).unwrap(), fallback);
    }

    #[test]
    fn serialises_as_its_string_form() {
        let id = MonitorId::Edid(EdidHash::from_hex(HASH).unwrap());
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"edid:{HASH}\""));
        assert_eq!(serde_json::from_str::<MonitorId>(&json).unwrap(), id);
        assert!(serde_json::from_str::<MonitorId>("\"edid:00\"").is_err());
    }
}
