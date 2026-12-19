//! Turns RandR notifications into core [`BackendEvent`]s (R-X11-4). Pure: no connection
//! involved.
//!
//! RandR names outputs and CRTCs by id, and an output change carries the new connection
//! state but not the old one. So translation works against [`Outputs`]: what the
//! subscription knows of every output, read from the server once and kept current by the
//! events themselves.
//!
//! | RandR notification | Reported as |
//! |---|---|
//! | output change, connection state became connected | [`BackendEvent::Connected`] |
//! | output change, connection state left connected | [`BackendEvent::Disconnected`] |
//! | any other output change (CRTC, mode, rotation, primary, mode list, …) | [`BackendEvent::Changed`] |
//! | CRTC change (mode, position, rotation, transform) | [`BackendEvent::Changed`] for every output that CRTC drives |
//! | `EDID` property changed or deleted | [`BackendEvent::Changed`] |
//! | any other output property | nothing: backlight and the like say nothing about the layout |
//! | resource change: outputs or CRTCs came or went | re-read, then [`diff`] |
//! | screen change: screen size or rotation | re-read, then [`diff`] |
//! | an output the subscription does not know | re-read, then [`diff`] |
//!
//! A screen change belongs to no output, and the core has no event for the screen as a
//! whole. The server sends one ahead of the output and CRTC notifications of every
//! configuration change, so it reports nothing by itself: it makes the subscription read
//! the outputs again, and [`diff`] reports outputs that came or went, changed connection
//! state or moved to another CRTC since the subscription last knew them. A change of the
//! screen size alone, such as `xrandr --fb`, therefore reports nothing: no output came,
//! went or changed CRTC. Mode, position and rotation changes are not compared; they arrive
//! through their own CRTC notifications.

use std::collections::BTreeMap;

use crabrandr_core::backend::BackendEvent;
use crabrandr_core::model::{Connection, ConnectorName};
use x11rb::protocol::{Event, randr};

use crate::state::RandrState;
use crate::translate;

/// What the subscription knows of one output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownOutput {
    pub name: ConnectorName,
    pub connection: Connection,
    /// The CRTC driving the output, or 0 if none does.
    pub crtc: u32,
}

/// Every output of the screen by RandR id.
pub type Outputs = BTreeMap<u32, KnownOutput>;

/// What one RandR event means.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Translation {
    /// The events to report, in order.
    pub events: Vec<BackendEvent>,
    /// The event cannot be told from what the subscription knows, or says that outputs
    /// came or went: read the outputs again and report what [`diff`] finds.
    pub reread: bool,
}

/// The outputs of a state read from the server.
pub fn known_outputs(state: &RandrState) -> Outputs {
    state
        .outputs
        .iter()
        .map(|output| {
            let known = KnownOutput {
                name: ConnectorName::new(String::from_utf8_lossy(&output.name)),
                connection: translate::connection(output.connection),
                crtc: output.crtc,
            };
            (output.id, known)
        })
        .collect()
}

/// Translates `event` and brings `outputs` up to date with it.
///
/// `edid_atom` is the atom of the `EDID` output property. The subscription interns it
/// when it starts, so it exists even before any output has an EDID.
pub fn translate(outputs: &mut Outputs, edid_atom: u32, event: &Event) -> Translation {
    match event {
        Event::RandrScreenChangeNotify(_) => reread(),
        Event::RandrNotify(notify) => match notify.sub_code {
            randr::Notify::CRTC_CHANGE => {
                let crtc = notify.u.as_cc().crtc;
                let events = outputs
                    .values()
                    .filter(|output| crtc != 0 && output.crtc == crtc)
                    .map(|output| BackendEvent::Changed(output.name.clone()))
                    .collect();
                Translation {
                    events,
                    reread: false,
                }
            }
            randr::Notify::OUTPUT_CHANGE => {
                let change = notify.u.as_oc();
                let Some(known) = outputs.get_mut(&change.output) else {
                    return reread();
                };
                let connection = translate::connection(change.connection.into());
                let event = transition(&known.name, known.connection, connection)
                    .unwrap_or_else(|| BackendEvent::Changed(known.name.clone()));
                known.connection = connection;
                known.crtc = change.crtc;
                report(event)
            }
            randr::Notify::OUTPUT_PROPERTY => {
                let property = notify.u.as_op();
                if property.atom != edid_atom {
                    return Translation::default();
                }
                match outputs.get(&property.output) {
                    Some(known) => report(BackendEvent::Changed(known.name.clone())),
                    None => reread(),
                }
            }
            randr::Notify::RESOURCE_CHANGE => reread(),
            _ => Translation::default(),
        },
        _ => Translation::default(),
    }
}

/// What changed from `old` to `new`, two reads of the outputs.
///
/// Outputs that went away come first, as [`BackendEvent::Disconnected`]; then outputs that
/// appeared, as [`BackendEvent::Connected`], whatever their connection state, as
/// [`BackendEvent`] documents; then outputs whose connection state or CRTC changed. An
/// output whose id now carries another name counts as gone and appeared.
pub fn diff(old: &Outputs, new: &Outputs) -> Vec<BackendEvent> {
    let same = |id: &u32, name: &ConnectorName| new.get(id).is_some_and(|n| &n.name == name);
    let was = |id: &u32, name: &ConnectorName| old.get(id).is_some_and(|o| &o.name == name);

    let gone = old
        .iter()
        .filter(|(id, output)| !same(id, &output.name))
        .map(|(_, output)| BackendEvent::Disconnected(output.name.clone()));
    let appeared = new
        .iter()
        .filter(|(id, output)| !was(id, &output.name))
        .map(|(_, output)| BackendEvent::Connected(output.name.clone()));
    let changed = new.iter().filter_map(|(id, output)| {
        let before = old.get(id).filter(|before| before.name == output.name)?;
        transition(&output.name, before.connection, output.connection).or_else(|| {
            (before.crtc != output.crtc || before.connection != output.connection)
                .then(|| BackendEvent::Changed(output.name.clone()))
        })
    });
    gone.chain(appeared).chain(changed).collect()
}

/// [`BackendEvent::Connected`] or [`BackendEvent::Disconnected`] when the connection state
/// enters or leaves [`Connection::Connected`].
fn transition(name: &ConnectorName, before: Connection, after: Connection) -> Option<BackendEvent> {
    match (
        before == Connection::Connected,
        after == Connection::Connected,
    ) {
        (false, true) => Some(BackendEvent::Connected(name.clone())),
        (true, false) => Some(BackendEvent::Disconnected(name.clone())),
        _ => None,
    }
}

fn report(event: BackendEvent) -> Translation {
    Translation {
        events: vec![event],
        reread: false,
    }
}

fn reread() -> Translation {
    Translation {
        events: Vec::new(),
        reread: true,
    }
}

#[cfg(test)]
mod tests {
    use x11rb::protocol::{render, xproto};

    use super::*;
    use crate::state::OutputInfo;

    const EDID: u32 = 300;
    const DP1: u32 = 70;
    const HDMI1: u32 = 71;
    const CRTC_A: u32 = 60;
    const CRTC_B: u32 = 61;

    fn name(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn known(output: &str, connection: Connection, crtc: u32) -> KnownOutput {
        KnownOutput {
            name: name(output),
            connection,
            crtc,
        }
    }

    /// DP-1 connected on CRTC A, HDMI-1 disconnected and off.
    fn laptop() -> Outputs {
        Outputs::from([
            (DP1, known("DP-1", Connection::Connected, CRTC_A)),
            (HDMI1, known("HDMI-1", Connection::Disconnected, 0)),
        ])
    }

    fn notify(sub_code: randr::Notify, data: randr::NotifyData) -> Event {
        Event::RandrNotify(randr::NotifyEvent {
            response_type: 89,
            sub_code,
            sequence: 7,
            u: data,
        })
    }

    fn output_change(output: u32, crtc: u32, connection: randr::Connection) -> Event {
        notify(
            randr::Notify::OUTPUT_CHANGE,
            randr::OutputChange {
                timestamp: 1000,
                config_timestamp: 900,
                window: 1,
                output,
                crtc,
                mode: if crtc == 0 { 0 } else { 5 },
                rotation: randr::Rotation::ROTATE0,
                connection,
                subpixel_order: render::SubPixel::UNKNOWN,
            }
            .into(),
        )
    }

    fn crtc_change(crtc: u32) -> Event {
        notify(
            randr::Notify::CRTC_CHANGE,
            randr::CrtcChange {
                timestamp: 1000,
                window: 1,
                crtc,
                mode: 5,
                rotation: randr::Rotation::ROTATE90,
                x: 1920,
                y: 0,
                width: 1080,
                height: 1920,
            }
            .into(),
        )
    }

    fn property_change(output: u32, atom: u32, status: xproto::Property) -> Event {
        notify(
            randr::Notify::OUTPUT_PROPERTY,
            randr::OutputProperty {
                window: 1,
                output,
                atom,
                timestamp: 1000,
                status,
            }
            .into(),
        )
    }

    fn resource_change() -> Event {
        notify(
            randr::Notify::RESOURCE_CHANGE,
            randr::ResourceChange {
                timestamp: 1000,
                window: 1,
            }
            .into(),
        )
    }

    fn screen_change() -> Event {
        Event::RandrScreenChangeNotify(randr::ScreenChangeNotifyEvent {
            response_type: 88,
            rotation: randr::Rotation::ROTATE0,
            sequence: 7,
            timestamp: 1000,
            config_timestamp: 900,
            root: 1,
            request_window: 1,
            size_id: 0,
            subpixel_order: render::SubPixel::UNKNOWN,
            width: 3840,
            height: 1080,
            mwidth: 1016,
            mheight: 286,
        })
    }

    fn events(events: Vec<BackendEvent>) -> Translation {
        Translation {
            events,
            reread: false,
        }
    }

    #[test]
    fn plugging_a_monitor_in_is_connected() {
        let mut outputs = laptop();
        let event = output_change(HDMI1, 0, randr::Connection::CONNECTED);
        assert_eq!(
            translate(&mut outputs, EDID, &event),
            events(vec![BackendEvent::Connected(name("HDMI-1"))])
        );
        assert_eq!(outputs[&HDMI1].connection, Connection::Connected);
    }

    #[test]
    fn unplugging_a_monitor_is_disconnected() {
        let mut outputs = laptop();
        let event = output_change(DP1, CRTC_A, randr::Connection::DISCONNECTED);
        assert_eq!(
            translate(&mut outputs, EDID, &event),
            events(vec![BackendEvent::Disconnected(name("DP-1"))])
        );
        assert_eq!(outputs[&DP1].connection, Connection::Disconnected);
    }

    #[test]
    fn unknown_connection_state_counts_as_not_connected() {
        let mut outputs = laptop();
        let unknown = output_change(DP1, CRTC_A, randr::Connection::UNKNOWN);
        assert_eq!(
            translate(&mut outputs, EDID, &unknown),
            events(vec![BackendEvent::Disconnected(name("DP-1"))])
        );
        let disconnected = output_change(DP1, CRTC_A, randr::Connection::DISCONNECTED);
        assert_eq!(
            translate(&mut outputs, EDID, &disconnected),
            events(vec![BackendEvent::Changed(name("DP-1"))])
        );
    }

    #[test]
    fn an_output_change_without_plugging_is_changed_and_tracks_the_crtc() {
        let mut outputs = laptop();
        let event = output_change(DP1, CRTC_B, randr::Connection::CONNECTED);
        assert_eq!(
            translate(&mut outputs, EDID, &event),
            events(vec![BackendEvent::Changed(name("DP-1"))])
        );
        assert_eq!(outputs[&DP1].crtc, CRTC_B);
        assert_eq!(
            translate(&mut outputs, EDID, &crtc_change(CRTC_B)),
            events(vec![BackendEvent::Changed(name("DP-1"))])
        );
    }

    #[test]
    fn a_crtc_change_is_changed_for_every_output_it_drives() {
        let mut outputs = laptop();
        outputs.insert(80, known("eDP-1", Connection::Connected, CRTC_A));
        outputs.insert(81, known("DP-2", Connection::Connected, CRTC_B));
        assert_eq!(
            translate(&mut outputs, EDID, &crtc_change(CRTC_A)),
            events(vec![
                BackendEvent::Changed(name("DP-1")),
                BackendEvent::Changed(name("eDP-1")),
            ])
        );
    }

    #[test]
    fn a_crtc_that_drives_no_output_reports_nothing() {
        let mut outputs = laptop();
        assert_eq!(
            translate(&mut outputs, EDID, &crtc_change(CRTC_B)),
            Translation::default()
        );
        assert_eq!(outputs, laptop());
    }

    #[test]
    fn an_edid_change_is_changed() {
        let mut outputs = laptop();
        for status in [xproto::Property::NEW_VALUE, xproto::Property::DELETE] {
            assert_eq!(
                translate(&mut outputs, EDID, &property_change(HDMI1, EDID, status)),
                events(vec![BackendEvent::Changed(name("HDMI-1"))])
            );
        }
    }

    #[test]
    fn other_properties_report_nothing() {
        let mut outputs = laptop();
        let backlight = property_change(DP1, EDID + 1, xproto::Property::NEW_VALUE);
        assert_eq!(
            translate(&mut outputs, EDID, &backlight),
            Translation::default()
        );
    }

    #[test]
    fn what_the_subscription_cannot_tell_asks_for_a_reread() {
        let unknown_output = output_change(99, 0, randr::Connection::CONNECTED);
        let unknown_edid = property_change(99, EDID, xproto::Property::NEW_VALUE);
        for event in [
            screen_change(),
            resource_change(),
            unknown_output,
            unknown_edid,
        ] {
            let mut outputs = laptop();
            assert_eq!(
                translate(&mut outputs, EDID, &event),
                Translation {
                    events: vec![],
                    reread: true
                },
                "{event:?}"
            );
            assert_eq!(outputs, laptop(), "{event:?}");
        }
    }

    #[test]
    fn other_events_report_nothing() {
        let mut outputs = laptop();
        let provider = notify(
            randr::Notify::PROVIDER_CHANGE,
            randr::ProviderChange {
                timestamp: 1000,
                window: 1,
                provider: 3,
            }
            .into(),
        );
        assert_eq!(
            translate(&mut outputs, EDID, &provider),
            Translation::default()
        );
        let core = Event::MapNotify(xproto::MapNotifyEvent::default());
        assert_eq!(translate(&mut outputs, EDID, &core), Translation::default());
    }

    #[test]
    fn diff_reports_outputs_that_went_appeared_and_changed() {
        let old = laptop();
        let mut new = laptop();
        new.remove(&HDMI1);
        new.insert(90, known("DP-1-1", Connection::Connected, 0));
        new.insert(91, known("DP-1-2", Connection::Disconnected, 0));
        new.get_mut(&DP1).unwrap().crtc = CRTC_B;
        assert_eq!(
            diff(&old, &new),
            vec![
                BackendEvent::Disconnected(name("HDMI-1")),
                BackendEvent::Connected(name("DP-1-1")),
                BackendEvent::Connected(name("DP-1-2")),
                BackendEvent::Changed(name("DP-1")),
            ]
        );
    }

    #[test]
    fn diff_reports_plugging_and_connection_changes() {
        let old = laptop();
        let mut new = laptop();
        new.get_mut(&HDMI1).unwrap().connection = Connection::Connected;
        new.get_mut(&DP1).unwrap().connection = Connection::Disconnected;
        assert_eq!(
            diff(&old, &new),
            vec![
                BackendEvent::Disconnected(name("DP-1")),
                BackendEvent::Connected(name("HDMI-1")),
            ]
        );
        new.get_mut(&HDMI1).unwrap().connection = Connection::Unknown;
        new.get_mut(&DP1).unwrap().connection = Connection::Connected;
        assert_eq!(
            diff(&old, &new),
            vec![BackendEvent::Changed(name("HDMI-1"))]
        );
    }

    #[test]
    fn diff_of_equal_reads_is_empty() {
        assert_eq!(diff(&laptop(), &laptop()), vec![]);
    }

    #[test]
    fn a_reused_id_with_a_new_name_is_gone_and_appeared() {
        let old = laptop();
        let mut new = laptop();
        new.get_mut(&HDMI1).unwrap().name = name("DP-2");
        assert_eq!(
            diff(&old, &new),
            vec![
                BackendEvent::Disconnected(name("HDMI-1")),
                BackendEvent::Connected(name("DP-2")),
            ]
        );
    }

    #[test]
    fn known_outputs_come_from_a_read_state() {
        let state = RandrState {
            outputs: vec![
                OutputInfo {
                    id: DP1,
                    name: b"DP-1".to_vec(),
                    connection: 0,
                    crtc: CRTC_A,
                    ..OutputInfo::default()
                },
                OutputInfo {
                    id: HDMI1,
                    name: b"HDMI-1".to_vec(),
                    connection: 1,
                    crtc: 0,
                    ..OutputInfo::default()
                },
            ],
            ..RandrState::default()
        };
        assert_eq!(known_outputs(&state), laptop());
    }
}
