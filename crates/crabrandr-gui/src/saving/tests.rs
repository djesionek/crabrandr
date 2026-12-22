use crabrandr_core::{
    model::{Connection, ConnectorName, Mode, Output, OutputConfig},
    store::ProfileStore,
};

use super::*;
use crate::session::tests::harness;

fn names(session: &Session) -> Vec<String> {
    let store = ProfileStore::new(&session.store_root);
    let listing = store.profiles().list().unwrap();
    listing.items.into_iter().map(|s| s.value.name).collect()
}

fn hdmi() -> Output {
    let mode = Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    };
    Output {
        connector: ConnectorName::new("HDMI-1"),
        connection: Connection::Connected,
        modes: vec![mode],
        preferred_mode: Some(mode),
        current: OutputConfig::Disabled,
        edid: None,
    }
}

#[test]
fn the_layout_on_screen_is_saved_as_a_new_profile_of_the_setup() {
    let h = harness();

    let outcome = save(&h.session, " desk ", None).unwrap();

    assert_eq!(
        outcome,
        Outcome::Saved(vec![
            "Saved the layout on screen as the new profile `desk` for this setup; it is the one \
             used for it now."
                .to_owned()
        ])
    );
    assert_eq!(names(&h.session), ["desk"]);
    // It is the setup's profile, as after `crabrandr save desk`.
    let listing = crate::profiles::list(&h.session).unwrap();
    assert!(listing.profiles[0].used, "{listing:?}");
    assert!(h.display.applied().is_empty());
}

/// The owner's case (R-GUI-8): the setup has a profile, and the layout on screen is to be
/// another one for it.
#[test]
fn a_setup_with_a_profile_gets_a_second_one_and_the_first_stays() {
    let h = harness();
    save(&h.session, "desk", None).unwrap();
    let desk = std::fs::read(h.session.store_root.join("profiles/desk.toml")).unwrap();

    let outcome = save(&h.session, "home", None).unwrap();

    assert!(matches!(&outcome, Outcome::Saved(lines) if lines[0].contains("new profile `home`")));
    let mut all = names(&h.session);
    all.sort();
    assert_eq!(all, ["desk", "home"]);
    assert_eq!(
        std::fs::read(h.session.store_root.join("profiles/desk.toml")).unwrap(),
        desk
    );
    let listing = crate::profiles::list(&h.session).unwrap();
    let used: Vec<_> = listing
        .profiles
        .iter()
        .filter(|p| p.used)
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(used, ["home"], "{listing:?}");
    assert!(h.display.applied().is_empty());
}

#[test]
fn a_profile_of_the_setup_with_the_name_is_replaced_only_when_that_one_was_agreed_to() {
    let h = harness();
    save(&h.session, "desk", None).unwrap();
    let before = std::fs::read(h.session.store_root.join("profiles/desk.toml")).unwrap();

    for agreed in [None, Some("another")] {
        assert_eq!(
            save(&h.session, "desk", agreed).unwrap(),
            Outcome::Asks("desk".to_owned()),
            "{agreed:?}"
        );
    }
    assert_eq!(
        std::fs::read(h.session.store_root.join("profiles/desk.toml")).unwrap(),
        before
    );
    // Agreeing to replace `desk` lets no other name through.
    let saved = save(&h.session, "home", Some("desk")).unwrap();
    assert!(matches!(&saved, Outcome::Saved(lines) if lines[0].contains("new profile `home`")));

    let outcome = save(&h.session, "desk", Some("desk")).unwrap();

    assert!(
        matches!(&outcome, Outcome::Saved(lines) if lines[0].contains("`desk` holds")),
        "{outcome:?}"
    );
    let mut all = names(&h.session);
    all.sort();
    assert_eq!(all, ["desk", "home"]);
}

#[test]
fn a_name_another_profile_has_is_refused() {
    let h = harness();
    save(&h.session, "desk", None).unwrap();
    h.display.connect(hdmi());

    let error = save(&h.session, "desk", None).unwrap_err();

    assert!(format!("{error:#}").contains("exists already"), "{error:#}");
    assert_eq!(names(&h.session), ["desk"]);
}

#[test]
fn a_name_is_needed() {
    let h = harness();
    let error = save(&h.session, "  ", None).unwrap_err();
    assert!(error.to_string().contains("needs a name"), "{error}");
    assert!(names(&h.session).is_empty());
}

#[test]
fn the_panel_asks_and_agrees_for_that_profile_only() {
    let mut panel = Panel::default();
    assert_eq!(panel.update(Message::Accept, true), None, "not open");
    panel.update(Message::Open, true);
    assert_eq!(panel.update(Message::Accept, true), None, "no name");
    panel.update(Message::Name("home".to_owned()), true);
    assert_eq!(panel.update(Message::Accept, false), None, "not free");

    let asked = panel.update(Message::Accept, true);
    assert_eq!(
        asked,
        Some(Request {
            name: "home".to_owned(),
            replace: None
        })
    );
    assert!(panel.working());
    assert!(!panel.saved(Ok(Outcome::Asks("desk".to_owned()))));
    assert_eq!(panel.asks(), Some("desk"));
    // Another name: the question was of the name before.
    panel.update(Message::Name("desk2".to_owned()), true);
    assert_eq!(panel.asks(), None);
    panel.update(Message::Name("home".to_owned()), true);
    panel.update(Message::Accept, true);
    panel.saved(Ok(Outcome::Asks("desk".to_owned())));

    panel.update(Message::Replace(true), true);
    let agreed = panel.update(Message::Accept, true).unwrap();
    assert_eq!(agreed.replace.as_deref(), Some("desk"));
    panel.saved(Ok(Outcome::Asks("desk".to_owned())));

    // The monitors changed meanwhile: the agreement was for another setup's profile.
    panel.setup_changed();
    let after = panel.update(Message::Accept, true).unwrap();
    assert_eq!(after.replace, None);

    assert!(panel.saved(Ok(Outcome::Saved(vec!["Saved.".to_owned()]))));
    assert!(!panel.is_open());
    assert_eq!(panel.notes(), ["Saved."]);
}
