//! The fingerprint of a setup (R-PROF-2, R-PROF-3, SPEC §7 cases 2 and 3).
//!
//! [`SetupFingerprint::compute`] takes the monitors found on each connector and the lid
//! reading, tells identical monitors apart by connector, and hashes the result. The lid is
//! an input: nothing here looks it up.
//!
//! # Stored format
//!
//! A fingerprint is stored in profiles, so the hashed bytes are a contract. It is the
//! lowercase hex SHA-256 (64 digits) of, in order:
//!
//! 1. the ASCII bytes `crabrandr-fingerprint-v1` and a zero byte;
//! 2. the lid part, `lid=` followed by `open`, `closed` or `none`, and a zero byte. `none`
//!    is used when the machine has no lid and when `lid_aware` is off;
//! 3. every monitor identity in its written form (`internal`, `edid:<hash>`,
//!    `fallback:<hash>`), each followed by a zero byte, sorted by those bytes.
//!
//! Connectors are not hashed directly, so the same monitors on other connectors give the
//! same fingerprint, except for the connector-dependent identities below.
//!
//! # Identical monitors (R-PROF-2)
//!
//! When several outputs share one identity (the same monitor model without a serial, or
//! two internal panels), each of them gets the identity `fallback:<hash>` with the hash of
//! the ASCII bytes `duplicate`, a zero byte, the original identity in written form, a zero
//! byte and the connector name. All of them are renamed, not all but one, so the result
//! does not depend on the order the outputs were found in. Such identities, like every
//! `fallback:` identity, depend on connector names; the result says so
//! ([`SetupFingerprint::connector_dependent`]).

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use crate::lid::LidReading;
use crate::model::{ConnectorName, EdidHash, Fingerprint, LidState, MonitorId, Setup, SetupError};

const DOMAIN: &[u8] = b"crabrandr-fingerprint-v1\0";
const DUPLICATE_DOMAIN: &[u8] = b"duplicate\0";

/// A setup with its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFingerprint {
    /// The monitors on their connectors, identical ones already told apart.
    pub setup: Setup,
    pub fingerprint: Fingerprint,
    /// Whether the fingerprint, and a profile stored under it, depends on connector names:
    /// some monitor was told apart from an identical one by its connector, or has a
    /// `fallback:` identity (R-PROF-2).
    pub connector_dependent: bool,
}

impl SetupFingerprint {
    /// Fingerprints the monitors in `monitors`, each given with the connector it is on.
    ///
    /// `lid` is what the lid source reported. It changes the fingerprint only when
    /// `lid_aware` is on and the machine has a lid (R-PROF-3). The returned setup still
    /// records the lid state when `lid_aware` is off.
    ///
    /// Fails only when a connector is listed twice.
    pub fn compute(
        monitors: impl IntoIterator<Item = (MonitorId, ConnectorName)>,
        lid: LidReading,
        lid_aware: bool,
    ) -> Result<Self, SetupError> {
        let monitors: Vec<_> = monitors.into_iter().collect();
        let mut seen: BTreeMap<&MonitorId, usize> = BTreeMap::new();
        for (id, _) in &monitors {
            *seen.entry(id).or_default() += 1;
        }
        let mut connector_dependent = false;
        let resolved: Vec<_> = monitors
            .iter()
            .map(|(id, connector)| {
                let id = if seen[id] > 1 {
                    tell_apart(id, connector)
                } else {
                    id.clone()
                };
                connector_dependent |= id.is_low_confidence();
                (id, connector.clone())
            })
            .collect();
        let actual_lid = match lid {
            LidReading::NoLid => None,
            LidReading::Lid(crate::lid::LidState::Open) => Some(LidState::Open),
            LidReading::Lid(crate::lid::LidState::Closed) => Some(LidState::Closed),
        };
        let setup = Setup::new(resolved, actual_lid)?;
        let fingerprint = fingerprint(&setup, lid_aware);
        Ok(Self {
            setup,
            fingerprint,
            connector_dependent,
        })
    }
}

/// The fingerprint of `setup` in the format documented on this module. The setup's lid
/// state counts only when `lid_aware` is on.
pub fn fingerprint(setup: &Setup, lid_aware: bool) -> Fingerprint {
    let lid: &[u8] = match setup.lid().filter(|_| lid_aware) {
        Some(LidState::Open) => b"open",
        Some(LidState::Closed) => b"closed",
        None => b"none",
    };
    let mut ids: Vec<String> = setup.monitors().map(|(id, _)| id.to_string()).collect();
    ids.sort_unstable();

    let mut hasher = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(b"lid=")
        .chain_update(lid)
        .chain_update([0]);
    for id in &ids {
        hasher = hasher.chain_update(id.as_bytes()).chain_update([0]);
    }
    Fingerprint::new(hex(&hasher.finalize()))
}

fn tell_apart(id: &MonitorId, connector: &ConnectorName) -> MonitorId {
    let digest = Sha256::new()
        .chain_update(DUPLICATE_DOMAIN)
        .chain_update(id.to_string().as_bytes())
        .chain_update([0])
        .chain_update(connector.as_str().as_bytes())
        .finalize();
    let hash = EdidHash::from_hex(&hex(&digest)).expect("SHA-256 hex is 64 lowercase digits");
    MonitorId::Fallback(hash)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lid::LidState as Lid;

    fn edid(digit: char) -> MonitorId {
        format!("edid:{}", digit.to_string().repeat(64))
            .parse()
            .unwrap()
    }

    fn conn(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn compute(
        monitors: &[(MonitorId, &str)],
        lid: LidReading,
        lid_aware: bool,
    ) -> SetupFingerprint {
        SetupFingerprint::compute(
            monitors.iter().map(|(id, c)| (id.clone(), conn(c))),
            lid,
            lid_aware,
        )
        .unwrap()
    }

    #[test]
    fn same_monitors_on_other_connectors_give_the_same_fingerprint() {
        let a = compute(
            &[(edid('a'), "DP-1"), (edid('b'), "HDMI-1")],
            LidReading::NoLid,
            true,
        );
        let b = compute(
            &[(edid('b'), "DP-3"), (edid('a'), "DP-2")],
            LidReading::NoLid,
            true,
        );
        assert_eq!(a.fingerprint, b.fingerprint);
        assert!(!a.connector_dependent && !b.connector_dependent);
    }

    #[test]
    fn different_monitors_give_different_fingerprints() {
        let a = compute(&[(edid('a'), "DP-1")], LidReading::NoLid, true);
        let b = compute(&[(edid('b'), "DP-1")], LidReading::NoLid, true);
        let both = compute(
            &[(edid('a'), "DP-1"), (edid('b'), "DP-2")],
            LidReading::NoLid,
            true,
        );
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, both.fingerprint);
    }

    #[test]
    fn identical_monitors_are_told_apart_by_connector() {
        let a = compute(
            &[(edid('a'), "DP-1"), (edid('a'), "DP-2")],
            LidReading::NoLid,
            true,
        );
        assert!(a.connector_dependent);
        assert_eq!(a.setup.monitors().count(), 2);
        assert!(a.setup.monitors().all(|(id, _)| id.is_low_confidence()));

        // Order of discovery does not matter.
        let swapped = compute(
            &[(edid('a'), "DP-2"), (edid('a'), "DP-1")],
            LidReading::NoLid,
            true,
        );
        assert_eq!(a.fingerprint, swapped.fingerprint);

        // Another pair of connectors is another setup.
        let moved = compute(
            &[(edid('a'), "DP-1"), (edid('a'), "HDMI-1")],
            LidReading::NoLid,
            true,
        );
        assert_ne!(a.fingerprint, moved.fingerprint);

        // The monitors keep distinct identities per connector.
        let ids: Vec<_> = a.setup.monitors().map(|(id, _)| id).collect();
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn a_third_monitor_does_not_hide_the_duplicates() {
        let r = compute(
            &[
                (edid('a'), "DP-1"),
                (edid('b'), "DP-2"),
                (edid('a'), "DP-3"),
            ],
            LidReading::NoLid,
            true,
        );
        assert!(r.connector_dependent);
        assert_eq!(r.setup.connector_of(&edid('b')), Some(&conn("DP-2")));
    }

    #[test]
    fn two_internal_panels_are_told_apart() {
        let r = compute(
            &[
                (MonitorId::Internal, "eDP-1"),
                (MonitorId::Internal, "eDP-2"),
                (edid('a'), "DP-1"),
            ],
            LidReading::Lid(Lid::Open),
            true,
        );
        assert!(r.connector_dependent);
        assert_eq!(r.setup.monitors().count(), 3);
        assert!(r.setup.connector_of(&MonitorId::Internal).is_none());
    }

    #[test]
    fn a_single_internal_panel_stays_portable() {
        let r = compute(
            &[(MonitorId::Internal, "eDP-1")],
            LidReading::Lid(Lid::Open),
            true,
        );
        assert!(!r.connector_dependent);
        let other = compute(
            &[(MonitorId::Internal, "LVDS-1")],
            LidReading::Lid(Lid::Open),
            true,
        );
        assert_eq!(r.fingerprint, other.fingerprint);
    }

    #[test]
    fn fallback_identities_are_connector_dependent() {
        let fallback = MonitorId::Fallback(EdidHash::from_hex(&"c".repeat(64)).unwrap());
        let r = compute(&[(fallback, "DP-1")], LidReading::NoLid, true);
        assert!(r.connector_dependent);
    }

    #[test]
    fn lid_state_counts_only_when_lid_aware() {
        let monitors = [(MonitorId::Internal, "eDP-1"), (edid('a'), "DP-1")];
        let open = LidReading::Lid(Lid::Open);
        let closed = LidReading::Lid(Lid::Closed);

        let aware_open = compute(&monitors, open, true);
        let aware_closed = compute(&monitors, closed, true);
        assert_ne!(aware_open.fingerprint, aware_closed.fingerprint);

        let blind_open = compute(&monitors, open, false);
        let blind_closed = compute(&monitors, closed, false);
        assert_eq!(blind_open.fingerprint, blind_closed.fingerprint);
        assert_eq!(blind_open.setup.lid(), Some(LidState::Open));

        // A lid-blind fingerprint equals the one of a machine without a lid.
        let no_lid = compute(&monitors, LidReading::NoLid, true);
        assert_eq!(blind_open.fingerprint, no_lid.fingerprint);
        assert_ne!(aware_open.fingerprint, no_lid.fingerprint);
    }

    #[test]
    fn a_connector_listed_twice_is_an_error() {
        let result = SetupFingerprint::compute(
            [(edid('a'), conn("DP-1")), (edid('b'), conn("DP-1"))],
            LidReading::NoLid,
            true,
        );
        assert_eq!(result, Err(SetupError::DuplicateConnector(conn("DP-1"))));
    }

    /// The stored format. If this fails, existing profiles stop matching: do not change
    /// the expected values without a format version bump.
    #[test]
    fn stored_format_is_pinned() {
        let manual = |parts: &[&str]| {
            let mut hasher = Sha256::new();
            for part in parts {
                hasher.update(part.as_bytes());
            }
            hex(&hasher.finalize())
        };
        let a = format!("edid:{}", "a".repeat(64));
        let r = compute(
            &[(MonitorId::Internal, "eDP-1"), (edid('a'), "DP-1")],
            LidReading::Lid(Lid::Closed),
            true,
        );
        // Sorted by bytes: `edid:` sorts before `internal`.
        let expected = manual(&[
            "crabrandr-fingerprint-v1\0",
            "lid=closed\0",
            &a,
            "\0",
            "internal\0",
        ]);
        assert_eq!(r.fingerprint.as_str(), expected);
        assert_eq!(
            r.fingerprint.as_str(),
            "3d5bcb633cc8bbec0911d284945f76eb060879cdbf0620724153347f5bcea99b"
        );

        let dup = compute(
            &[(edid('a'), "DP-1"), (edid('a'), "DP-2")],
            LidReading::NoLid,
            false,
        );
        assert_eq!(
            dup.fingerprint.as_str(),
            "7f7dad17d2384614bb14f6da240937a07eea166aecbfcbafd3d5f01ae8859124"
        );
        let ids: Vec<String> = dup.setup.monitors().map(|(id, _)| id.to_string()).collect();
        let expected_ids: Vec<String> = ["DP-1", "DP-2"]
            .iter()
            .map(|c| format!("fallback:{}", manual(&["duplicate\0", &a, "\0", c])))
            .collect();
        for id in &expected_ids {
            assert!(ids.contains(id), "{id} missing from {ids:?}");
        }
    }
}
