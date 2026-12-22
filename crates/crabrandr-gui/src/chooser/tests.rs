use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use crabrandr::protocol::{Call, Target};
use crabrandr_core::{
    backend::fake::FakeDisplay,
    lid::{LidReading, LidState},
    model::{
        Connection, ConnectorName, Fingerprint, Layout, Mode, Output, OutputConfig, OutputSettings,
        Position, Profile,
    },
};
use iced::{Color, Font, Pixels, Rectangle, futures::StreamExt, keyboard::Modifiers, mouse};
use iced_core::{
    layout::Limits,
    renderer::{Headless, Style},
    widget::Tree,
};
use iced_futures::{boxed_stream, subscription};
use iced_runtime::Action;

use super::*;
use crate::{
    repaint::tests::Surface,
    session::tests::{Harness, TempDir, fake_daemon, harness},
};

const HD: Mode = Mode {
    width: 1920,
    height: 1080,
    refresh: None,
    interlaced: false,
};

fn output(connector: &str, x: i32) -> Output {
    Output {
        connector: ConnectorName::new(connector),
        connection: Connection::Connected,
        modes: vec![HD],
        preferred_mode: Some(HD),
        current: OutputConfig::Enabled(OutputSettings {
            mode: HD.into(),
            position: Position { x, y: 0 },
            rotation: Default::default(),
            reflection: Default::default(),
            scale: Default::default(),
            primary: x == 0,
        }),
        edid: None,
    }
}

/// A panel and a monitor, mirrored, on a fake display.
struct Docked {
    harness: Harness,
    display: FakeDisplay,
}

fn docked() -> Docked {
    let mut harness = harness();
    let display = FakeDisplay::new([output("eDP-1", 0), output("DP-1", 0)]);
    let backend = display.clone();
    harness.session.connect = Box::new(move || Ok(Box::new(backend.backend())));
    Docked { harness, display }
}

impl Docked {
    /// Saves a profile called `name` for the connected setup, or for another one.
    fn profile(&self, name: &str, this_setup: bool) {
        self.profile_of(name, this_setup, Preset::ExtendRight);
    }

    fn profile_of(&self, name: &str, this_setup: bool, preset: Preset) {
        let current = current(&self.harness.session).unwrap();
        let fingerprint = if this_setup {
            current.fingerprint.fingerprint.clone()
        } else {
            Fingerprint::new("0".repeat(64))
        };
        let layout = generate(preset, &current.preset_monitors(), None).unwrap();
        let profile = Profile {
            name: name.to_owned(),
            fingerprint,
            layout,
            hooks: Default::default(),
        };
        ProfileStore::new(&self.harness.session.store_root)
            .profiles()
            .create(profile)
            .unwrap();
    }
}

/// The names of the saved profiles and their layouts.
fn saved(root: &Path) -> Vec<(String, Layout)> {
    ProfileStore::new(root)
        .profiles()
        .list()
        .unwrap()
        .items
        .into_iter()
        .map(|stored| (stored.value.name, stored.value.layout))
        .collect()
}

fn presets(list: &[Preset]) -> impl Iterator<Item = Item> + '_ {
    list.iter().copied().map(Item::Preset)
}

fn expected(profiles: &[&str]) -> Vec<Item> {
    profiles
        .iter()
        .map(|name| Item::Profile((*name).to_owned()))
        .chain(presets(&Preset::ALL))
        .chain([Item::Editor])
        .collect()
}

#[test]
fn without_a_matching_profile_the_presets_and_the_editor_are_listed() {
    let d = docked();
    d.profile("elsewhere", false);
    let choices = choices(&d.harness.session).unwrap();
    assert_eq!(choices.items, expected(&[]));
    assert!(choices.notices.is_empty());
}

#[test]
fn a_matching_profile_comes_first() {
    let d = docked();
    d.profile("desk", true);
    d.profile("elsewhere", false);
    assert_eq!(
        choices(&d.harness.session).unwrap().items,
        expected(&["desk"])
    );
}

#[test]
fn several_matching_profiles_are_listed_by_name() {
    let d = docked();
    d.profile("work", true);
    d.profile("desk", true);
    d.profile("elsewhere", false);
    assert_eq!(
        choices(&d.harness.session).unwrap().items,
        expected(&["desk", "work"])
    );
}

#[test]
fn the_preferred_profile_is_first_so_enter_keeps_the_choice() {
    let d = docked();
    d.profile("desk", true);
    d.profile_of("work", true, Preset::Mirror);
    let store = ProfileStore::new(&d.harness.session.store_root);
    let fingerprint = current(&d.harness.session).unwrap().fingerprint.fingerprint;
    store.choose(&fingerprint, "work").unwrap();

    let choices = choices(&d.harness.session).unwrap();
    assert_eq!(choices.items, expected(&["work", "desk"]));
    let mut chooser = listed(&choices.items);
    let Effect::Apply(item) = chooser.update(Message::Key(Key::Enter)) else {
        panic!("Enter applies the first entry");
    };
    assert_eq!(item, Item::Profile("work".to_owned()));
}

#[test]
fn a_choice_that_cannot_be_followed_is_named() {
    let d = docked();
    d.profile("desk", true);
    let store = ProfileStore::new(&d.harness.session.store_root);
    let fingerprint = current(&d.harness.session).unwrap().fingerprint.fingerprint;
    store.choose(&fingerprint, "gone").unwrap();

    let notices = choices(&d.harness.session).unwrap().notices;

    assert!(
        matches!(&notices[..], [notice] if notice.contains("`gone`")),
        "{notices:?}"
    );
}

#[test]
fn presets_that_do_not_apply_to_the_setup_are_left_out() {
    let mut h = harness();
    let display = FakeDisplay::new([output("eDP-1", 0)]);
    h.session.connect = Box::new(move || Ok(Box::new(display.backend())));
    let items = choices(&h.session).unwrap().items;
    assert!(!items.contains(&Item::Preset(Preset::ExternalOnly)));
    assert!(items.contains(&Item::Preset(Preset::InternalOnly)));
}

#[test]
fn an_unreadable_profile_file_is_named() {
    let d = docked();
    d.profile("desk", true);
    let dir = d.harness.session.store_root.join("profiles");
    std::fs::write(dir.join("broken.toml"), "name = ").unwrap();
    let choices = choices(&d.harness.session).unwrap();
    assert_eq!(choices.items, expected(&["desk"]));
    assert_eq!(
        choices.notices,
        ["cannot read the profile file broken.toml"]
    );
}

#[test]
fn listing_applies_and_saves_nothing() {
    let d = docked();
    choices(&d.harness.session).unwrap();
    assert!(d.display.applied().is_empty());
    assert!(saved(&d.harness.session.store_root).is_empty());
}

fn listed(items: &[Item]) -> Chooser {
    let mut chooser = Chooser::default();
    chooser.update(Message::Listed(Ok(Choices {
        items: items.to_vec(),
        drawings: Vec::new(),
        notices: Vec::new(),
        setup: Fingerprint::new("listed"),
    })));
    chooser
}

fn three() -> Chooser {
    listed(&[
        Item::Profile("desk".to_owned()),
        Item::Preset(Preset::Mirror),
        Item::Editor,
    ])
}

fn press(chooser: &mut Chooser, key: Key) -> Effect {
    chooser.update(Message::Key(key))
}

#[test]
fn arrows_move_the_selection_and_wrap_around() {
    let mut chooser = three();
    for (key, index) in [
        (Key::Down, 1),
        (Key::Down, 2),
        (Key::Down, 0),
        (Key::Up, 2),
        (Key::Up, 1),
    ] {
        assert_eq!(press(&mut chooser, key), Effect::Nothing);
        assert_eq!(chooser.selected(), Some(&chooser.items()[index]), "{key:?}");
    }
}

#[test]
fn a_number_selects_its_entry_without_applying() {
    let mut chooser = three();
    for (number, index) in [(3, 2), (1, 0), (2, 1), (4, 1), (9, 1), (0, 1)] {
        assert_eq!(press(&mut chooser, Key::Number(number)), Effect::Nothing);
        assert_eq!(
            chooser.selected(),
            Some(&chooser.items()[index]),
            "{number}"
        );
    }
}

#[test]
fn enter_takes_the_selected_entry_once() {
    let mut chooser = three();
    assert_eq!(
        press(&mut chooser, Key::Enter),
        Effect::Apply(Item::Profile("desk".to_owned()))
    );
    for key in [Key::Enter, Key::Down, Key::Number(3), Key::Escape] {
        assert_eq!(press(&mut chooser, key), Effect::Nothing, "{key:?}");
    }
    assert_eq!(chooser.update(Message::CloseRequested), Effect::Nothing);

    let mut chooser = three();
    press(&mut chooser, Key::Number(2));
    assert_eq!(
        press(&mut chooser, Key::Enter),
        Effect::Apply(Item::Preset(Preset::Mirror))
    );

    let mut chooser = three();
    press(&mut chooser, Key::Up);
    assert_eq!(press(&mut chooser, Key::Enter), Effect::OpenEditor);
}

#[test]
fn escape_and_closing_close_before_and_after_the_list_arrives() {
    for mut chooser in [Chooser::default(), three()] {
        assert_eq!(press(&mut chooser, Key::Escape), Effect::Close);
        assert_eq!(chooser.update(Message::CloseRequested), Effect::Close);
    }
    let mut chooser = Chooser::default();
    for key in [Key::Enter, Key::Up, Key::Down, Key::Number(1)] {
        assert_eq!(press(&mut chooser, key), Effect::Nothing, "{key:?}");
    }
}

fn arrive(chooser: &mut Chooser) {
    let items = three().items;
    chooser.update(Message::Listed(Ok(Choices {
        items,
        drawings: Vec::new(),
        notices: Vec::new(),
        setup: Fingerprint::new("listed"),
    })));
}

#[test]
fn a_number_typed_while_listing_is_selected_when_the_list_arrives() {
    let mut chooser = Chooser::default();
    for key in [Key::Number(3), Key::Number(2), Key::Enter] {
        assert_eq!(press(&mut chooser, key), Effect::Nothing, "{key:?}");
    }
    arrive(&mut chooser);
    assert_eq!(
        press(&mut chooser, Key::Enter),
        Effect::Apply(Item::Preset(Preset::Mirror))
    );
}

#[test]
fn keys_typed_while_listing_are_replayed_in_order_when_the_list_arrives() {
    let desk = Effect::Apply(Item::Profile("desk".to_owned()));
    let mirror = Effect::Apply(Item::Preset(Preset::Mirror));
    for (keys, effect) in [
        (&[Key::Down][..], mirror.clone()),
        (&[Key::Up], Effect::OpenEditor),
        (&[Key::Number(2), Key::Down], Effect::OpenEditor),
        (&[Key::Down, Key::Down, Key::Up], mirror.clone()),
        (&[Key::Down, Key::Number(1)], desk.clone()),
        // Enter is not kept.
        (&[Key::Down, Key::Enter], mirror),
        (&[Key::Enter], desk),
    ] {
        let mut chooser = Chooser::default();
        for &key in keys {
            assert_eq!(press(&mut chooser, key), Effect::Nothing, "{keys:?}");
        }
        arrive(&mut chooser);
        assert_eq!(press(&mut chooser, Key::Enter), effect, "{keys:?}");
    }

    let mut chooser = Chooser::default();
    press(&mut chooser, Key::Down);
    press(&mut chooser, Key::Number(9));
    arrive(&mut chooser);
    assert_eq!(press(&mut chooser, Key::Enter), Effect::Nothing);
}

#[test]
fn a_number_typed_while_listing_without_an_entry_selects_nothing() {
    for (key, index) in [(Key::Down, 0), (Key::Up, 2), (Key::Number(2), 1)] {
        let mut chooser = Chooser::default();
        press(&mut chooser, Key::Number(4));
        arrive(&mut chooser);
        assert_eq!(chooser.selected(), None);
        assert!(!chooser.screen().lines().iter().any(|l| l.contains('▶')));
        assert_eq!(press(&mut chooser, Key::Enter), Effect::Nothing);
        // A number without an entry changes nothing here either.
        press(&mut chooser, Key::Number(9));
        assert_eq!(press(&mut chooser, Key::Enter), Effect::Nothing);

        press(&mut chooser, key);
        assert_eq!(chooser.selected(), Some(&chooser.items()[index]), "{key:?}");
    }
}

/// Bundled with iced through the dev-only `fira-sans` feature: the text is laid out and drawn
/// the same on every machine, also one without any system font.
const TEST_FONT: Font = Font::with_name("Fira Sans");

/// Where the rows and the lines of head and foot end up, laid out as in the window but
/// without one.
fn fixed_lines(chooser: &Chooser) -> Vec<Rectangle> {
    let window = chooser.size();
    let renderer = iced::Renderer::new(TEST_FONT, Pixels(16.0));
    let mut view = chooser.view();
    let mut tree = Tree::new(view.as_widget());
    let limits = Limits::new(Size::ZERO, window);
    let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
    // The column in the padded container, which lies above the canvas of `repaint::whole`.
    let column = &node.children()[1].children()[0];
    let screen = chooser.screen();
    let lines = column.children();
    // Rows stand for what heads them; under them, how many more there are.
    let above = match chooser.rows().count() {
        0 => screen.head.len(),
        rows => rows + usize::from(screen.more.is_some()),
    };
    assert_eq!(lines.len(), above + 1 + screen.foot.len());
    let offset = iced::Vector::new(column.bounds().x, column.bounds().y);
    lines
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != above)
        .map(|(_, line)| line.bounds() + offset)
        .collect()
}

fn assert_in_view(chooser: &Chooser) {
    let window = chooser.size();
    for line in fixed_lines(chooser) {
        assert!(
            line.height == ROW || line.height == LINE,
            "a line wraps or is squeezed: {line:?}"
        );
        assert!(line.y + line.height <= window.height, "{line:?}");
    }
}

#[test]
fn long_messages_leave_the_rows_and_the_key_hint_in_the_window() {
    let long = "cannot apply the layout: ".repeat(200);
    let items: Vec<Item> = (0..14)
        .map(|n| Item::Profile(format!("{n} {}", "long name ".repeat(20))))
        .collect();
    let mut chooser = Chooser::default();
    chooser.update(Message::Listed(Ok(Choices {
        items,
        drawings: Vec::new(),
        notices: vec![long.clone(); 30],
        setup: Fingerprint::new("listed"),
    })));
    press(&mut chooser, Key::Up);
    press(&mut chooser, Key::Enter);
    assert_eq!(chooser.screen().head.len(), ROWS + 1);
    assert_in_view(&chooser);
    chooser.update(Message::Applied(Err(long.clone())));
    assert_eq!(chooser.screen().head.len(), ROWS);
    assert_in_view(&chooser);

    press(&mut chooser, Key::Enter);
    chooser.update(Message::Applied(Ok(outcome(&[long.as_str(); 30]))));
    assert_eq!(chooser.screen().foot, ["Press Enter or Escape to close."]);
    assert_in_view(&chooser);
}

/// The pixels of the window's content, drawn without a window: one row of RGBA after
/// another.
fn pixels(chooser: &Chooser) -> Vec<u8> {
    let window = chooser.size();
    let mut renderer = iced::Renderer::new(TEST_FONT, Pixels(16.0));
    let mut view = chooser.view();
    let mut tree = Tree::new(view.as_widget());
    let limits = Limits::new(Size::ZERO, window);
    let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
    view.as_widget().draw(
        &tree,
        &mut renderer,
        &Theme::Light,
        &Style {
            text_color: Color::BLACK,
        },
        iced_core::Layout::new(&node),
        mouse::Cursor::Unavailable,
        &Rectangle::with_size(window),
    );
    let size = iced::Size::new(window.width as u32, window.height as u32);
    renderer.screenshot(size, 1.0, Color::WHITE)
}

#[test]
fn long_messages_are_not_drawn_over_the_key_hint() {
    let warned = |warnings: &[&str]| {
        let mut chooser = three();
        press(&mut chooser, Key::Enter);
        chooser.update(Message::Applied(Ok(outcome(warnings))));
        chooser
    };
    // Fewer lines than there is room for, in as many words.
    let short = warned(&["a hook failed ".repeat(30).as_str()]);
    // One warning which wraps into far more lines than there is room for.
    let long = warned(&["|gypsy| ".repeat(2000).as_str()]);
    // From the lower edge of the room for the messages down to the window's.
    // Both in a window as large as the screen has room for.
    let (mut short, mut long) = (short, long);
    (short.room, long.room) = (200.0, 200.0);
    assert_eq!(short.size(), long.size());
    let hint = fixed_lines(&long).pop().unwrap();
    let row = long.size().width as usize * 4;
    let below = (hint.y - style::TIGHT / 2.0).ceil() as usize * row;

    let (short, long) = (pixels(&short), pixels(&long));

    assert!(short[..below] != long[..below], "no text was drawn");
    assert!(short[below..] == long[below..]);
}

fn outcome(warnings: &[&str]) -> ApplyOutcome {
    ApplyOutcome {
        fingerprint: String::new(),
        saved: crabrandr::engine::SaveResult::Off,
        warnings: warnings.iter().map(|w| (*w).to_owned()).collect(),
    }
}

#[test]
fn an_apply_closes_the_popup_unless_there_is_something_to_read() {
    let mut chooser = three();
    press(&mut chooser, Key::Enter);
    assert_eq!(
        chooser.update(Message::Applied(Ok(outcome(&[])))),
        Effect::Close
    );

    for key in [Key::Enter, Key::Escape] {
        let mut chooser = three();
        press(&mut chooser, Key::Enter);
        let message = Message::Applied(Ok(outcome(&["a hook failed"])));
        assert_eq!(chooser.update(message), Effect::Nothing);
        assert!(
            chooser
                .screen()
                .lines()
                .contains(&"a hook failed".to_owned())
        );
        assert_eq!(press(&mut chooser, key), Effect::Close, "{key:?}");
    }
}

#[test]
fn a_failed_choice_is_shown_and_another_can_be_made() {
    for failure in [
        Message::Applied(Err("no such mode".to_owned())),
        Message::EditorStarted(Err("no such mode".to_owned())),
    ] {
        let mut chooser = three();
        press(&mut chooser, Key::Enter);
        assert_eq!(chooser.update(failure), Effect::Nothing);
        assert_eq!(chooser.screen().body, ["no such mode"]);
        press(&mut chooser, Key::Down);
        assert_eq!(
            press(&mut chooser, Key::Enter),
            Effect::Apply(Item::Preset(Preset::Mirror))
        );
        assert!(
            !chooser
                .screen()
                .lines()
                .contains(&"no such mode".to_owned())
        );
    }
}

#[test]
fn a_long_list_scrolls_with_the_selection() {
    let items: Vec<Item> = (0..14).map(|n| Item::Profile(format!("p{n:02}"))).collect();
    let mut chooser = listed(&items);
    assert_eq!(chooser.screen().head.len(), ROWS);
    assert_eq!(chooser.screen().head[0], "▶ 1  Profile: p00");

    press(&mut chooser, Key::Up);
    let lines = chooser.screen().head;
    assert_eq!(lines.len(), ROWS);
    assert_eq!(lines[0], "  5  Profile: p04");
    assert_eq!(lines[ROWS - 1], "▶    Profile: p13");
}

#[test]
fn a_cut_list_says_how_many_rows_are_hidden_above_and_below() {
    // 15 entries with the editor, ten of them shown.
    let mut chooser = full();
    let more = |chooser: &Chooser| chooser.screen().more;
    assert_eq!(more(&chooser).as_deref(), Some("↓ 4 more"));
    assert_in_view(&chooser);
    for _ in 0..ROWS {
        press(&mut chooser, Key::Down);
    }
    assert_eq!(more(&chooser).as_deref(), Some("↑ 1 more · ↓ 3 more"));
    assert_in_view(&chooser);
    for _ in 0..3 {
        press(&mut chooser, Key::Down);
    }
    assert_eq!(more(&chooser).as_deref(), Some("↑ 4 more"));
    // A list that fits has nothing to say, and no line for it.
    assert_eq!(more(&three()), None);
    assert_eq!(
        three().size().height,
        2.0 * style::PAD + 3.0 * (ROW + style::TIGHT)
    );
}

/// A room worked out from a screen and a scale can miss what it is made for by a rounding.
#[test]
fn a_room_a_hair_short_of_a_row_still_shows_it() {
    for rows in LEAST_ROWS..ROWS {
        let mut chooser = full();
        chooser.room = with_messages(rows, true).height - 0.0001;
        assert_eq!(chooser.rows().count(), rows);
        chooser.room = with_messages(rows, true).height - 0.5;
        assert_eq!(chooser.rows().count(), rows - 1);
    }
}

/// Where `task` moves a window that is at `at`.
async fn moved(task: Task<Message>, at: Point) -> Vec<Point> {
    let mut moves = Vec::new();
    let mut tasks = vec![task];
    while let Some(task) = tasks.pop() {
        let Some(mut actions) = iced_runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = actions.next().await {
            use iced_runtime::window::Action as Window;
            match action {
                Action::Window(Window::GetOldest(reply)) => {
                    reply.send(Some(window::Id::unique())).unwrap();
                }
                Action::Window(Window::GetPosition(_, reply)) => reply.send(Some(at)).unwrap(),
                Action::Window(Window::Move(_, to)) => moves.push(to),
                _ => {}
            }
        }
    }
    moves
}

/// i3 centred the small window; with the error of a choice it is higher than what is left
/// below it, so it moves up, and only then (#237).
#[tokio::test]
async fn a_window_that_would_grow_below_its_screen_is_moved_up() {
    let monitor = menu::Rect {
        x: 1920,
        y: 0,
        width: 1366,
        height: 768,
    };
    let place = Place {
        monitor,
        scale: 1.5,
        move_there: false,
    };
    for (top, moves) in [(100.0, false), (600.0, true)] {
        let program = application(
            Err("no session".to_owned()),
            Arc::new(|| Ok(())),
            None,
            Some(place),
        );
        let (mut chooser, _) = program.boot();
        let listed = Message::Listed(Err("it broke, and here is why. ".repeat(12)));
        let task = program.update(&mut chooser, listed);
        let height = chooser.size().height * place.scale;
        let to = moved(task, Point::new(2400.0, top)).await;
        if moves {
            let [to] = to[..] else {
                panic!("{to:?}");
            };
            assert_eq!(to.x, 2400.0);
            assert!(to.y < top && to.y + height <= 768.0, "{to:?} {height}");
        } else {
            assert_eq!(to, [], "at {top}, {height} high");
        }
    }
}

/// i3 opens it on the focused output, the panel behind the closed lid: once open it is moved
/// to the middle of the monitor that can be seen, and otherwise left alone.
#[tokio::test]
async fn an_open_window_is_moved_off_the_panel_behind_a_closed_lid() {
    let monitor = menu::Rect {
        x: 1920,
        y: 100,
        width: 2560,
        height: 1440,
    };
    for move_there in [false, true] {
        let place = Place {
            monitor,
            scale: 1.5,
            move_there,
        };
        let program = application(
            Err("no session".to_owned()),
            Arc::new(|| Ok(())),
            None,
            Some(place),
        );
        let (mut chooser, _) = program.boot();
        let size = chooser.size() * place.scale;
        let task = program.update(&mut chooser, Message::Opened);
        let to = moved(task, Point::new(700.0, 300.0)).await;
        let middle = Point::new(
            1920.0 + ((2560.0 - size.width) / 2.0).floor(),
            100.0 + ((1440.0 - size.height) / 2.0).floor(),
        );
        assert_eq!(to, if move_there { vec![middle] } else { vec![] });
    }
}

#[test]
fn scrolling_and_selecting_leave_nothing_behind() {
    // The ring of the Å reaches above its line box, where the renderer does not expect it.
    let items: Vec<Item> = (0..ROWS + 4)
        .map(|n| match n % 3 {
            0 => Item::Profile("Åre".to_owned()),
            _ => Item::Profile(format!("desk {n}")),
        })
        .collect();
    let mut chooser = listed(&items);
    let size = chooser.size();
    let mut surface = Surface::new(iced::Size::new(size.width as u32, size.height as u32));
    surface.present(chooser.view());

    // Down through the list and past its end to the top again, then back up.
    let keys = [Key::Down; ROWS + 5].into_iter().chain([Key::Up; ROWS + 5]);
    for (step, key) in keys.enumerate() {
        press(&mut chooser, key);
        surface.present(chooser.view());
        let left = surface.leftovers(chooser.view());
        assert_eq!(left, 0, "after step {step}, {key:?}");
    }
}

fn pressed(
    key: Pressed,
    modified_key: Pressed,
    modifiers: Modifiers,
    repeat: bool,
) -> keyboard::Event {
    keyboard::Event::KeyPressed {
        key,
        modified_key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat,
    }
}

fn plain(key: Pressed) -> keyboard::Event {
    pressed(key.clone(), key, Modifiers::empty(), false)
}

fn character(c: &str) -> Pressed {
    Pressed::Character(c.into())
}

#[test]
fn keyboard_events_become_the_choosers_keys() {
    for (named, key) in [
        (Named::ArrowUp, Some(Key::Up)),
        (Named::ArrowDown, Some(Key::Down)),
        (Named::Enter, Some(Key::Enter)),
        (Named::Escape, Some(Key::Escape)),
        (Named::Tab, None),
    ] {
        assert_eq!(key_of(plain(Pressed::Named(named))), key, "{named:?}");
    }
    assert_eq!(key_of(plain(character("1"))), Some(Key::Number(1)));
    assert_eq!(key_of(plain(character("9"))), Some(Key::Number(9)));
    assert_eq!(key_of(plain(character("0"))), None);
    assert_eq!(key_of(plain(character("q"))), None);
    // A layout whose top row types the digit with Shift, with and without it.
    let shifted = pressed(character("&"), character("1"), Modifiers::SHIFT, false);
    assert_eq!(key_of(shifted), Some(Key::Number(1)));
    let with_shift = pressed(character("1"), character("!"), Modifiers::SHIFT, false);
    assert_eq!(key_of(with_shift), Some(Key::Number(1)));
    for modifiers in [Modifiers::CTRL, Modifiers::ALT, Modifiers::LOGO] {
        let enter = Pressed::Named(Named::Enter);
        assert_eq!(
            key_of(pressed(enter.clone(), enter, modifiers, false)),
            None
        );
    }
    let held = |named| {
        let key = Pressed::Named(named);
        key_of(pressed(key.clone(), key, Modifiers::empty(), true))
    };
    assert_eq!(held(Named::Enter), None);
    assert_eq!(held(Named::ArrowDown), Some(Key::Down));
}

/// The popup as iced would run it, on the fake display, counting the editor's starts.
fn program(
    d: Docked,
    starts: &Arc<AtomicUsize>,
) -> (
    Application<impl Program<State = Chooser, Message = Message, Theme = Theme>>,
    FakeDisplay,
    TempDir,
) {
    let Docked { harness, display } = d;
    let Harness { dir, session, .. } = harness;
    let starts = starts.clone();
    let editor: Editor = Arc::new(move || {
        starts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    (
        application(Ok(Arc::new(session)), editor, None, None),
        display,
        dir,
    )
}

/// Runs `task` and everything that follows from it, as the runtime would; whether the
/// program asked to exit.
async fn drive<P>(program: &P, chooser: &mut Chooser, task: Task<Message>) -> bool
where
    P: Program<State = Chooser, Message = Message, Theme = Theme>,
{
    let mut tasks = vec![task];
    let mut exited = false;
    while let Some(task) = tasks.pop() {
        let Some(mut actions) = iced_runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = actions.next().await {
            match action {
                Action::System(iced_runtime::system::Action::GetTheme(reply)) => {
                    reply.send(Appearance::Dark).unwrap();
                }
                Action::Output(message) => tasks.push(Program::update(program, chooser, message)),
                Action::Exit => exited = true,
                // The window is resized to what it shows; see its own test.
                Action::Window(_) => {}
                _ => panic!("unexpected action"),
            }
        }
    }
    exited
}

/// What the runtime does with an event: the subscription turns it into messages.
async fn messages<P>(program: &P, chooser: &Chooser, event: iced::Event) -> Vec<Message>
where
    P: Program<State = Chooser, Message = Message, Theme = Theme>,
{
    let mut messages = Vec::new();
    for recipe in subscription::into_recipes(Program::subscription(program, chooser)) {
        let event = subscription::Event::Interaction {
            window: window::Id::unique(),
            event: event.clone(),
            status: iced::event::Status::Ignored,
        };
        let events = boxed_stream(iced::futures::stream::iter([event]));
        messages.extend(recipe.stream(events).collect::<Vec<_>>().await);
    }
    messages
}

/// Sends a window event through the program; whether it asked to exit.
async fn send<P>(program: &P, chooser: &mut Chooser, event: iced::Event) -> bool
where
    P: Program<State = Chooser, Message = Message, Theme = Theme>,
{
    let mut exited = false;
    for message in messages(program, chooser, event).await {
        let task = Program::update(program, chooser, message);
        exited |= drive(program, chooser, task).await;
    }
    exited
}

fn key_event(named: Named) -> iced::Event {
    iced::Event::Keyboard(plain(Pressed::Named(named)))
}

fn number_event(number: usize) -> iced::Event {
    iced::Event::Keyboard(plain(character(&number.to_string())))
}

#[tokio::test]
async fn cancelling_applies_saves_and_starts_nothing() {
    for cancel in [
        key_event(Named::Escape),
        iced::Event::Window(window::Event::CloseRequested),
    ] {
        let starts = Arc::new(AtomicUsize::new(0));
        let d = docked();
        d.profile("desk", true);
        let root = d.harness.session.store_root.clone();
        let before = saved(&root);
        let (program, display, _dir) = program(d, &starts);
        let (mut chooser, boot) = Program::boot(&program);
        assert!(!drive(&program, &mut chooser, boot).await);
        assert_eq!(chooser.items(), expected(&["desk"]));
        send(&program, &mut chooser, key_event(Named::ArrowDown)).await;

        assert!(
            send(&program, &mut chooser, cancel.clone()).await,
            "{cancel:?}"
        );

        assert!(display.applied().is_empty());
        assert_eq!(saved(&root), before);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn a_pick_after_the_setup_changed_applies_and_saves_nothing() {
    // A saved profile (entry 1) and a preset, after a monitor went away or the lid was shut.
    for (number, shut_lid) in [(1, false), (2, false), (1, true), (2, true)] {
        let starts = Arc::new(AtomicUsize::new(0));
        let mut d = docked();
        let shut = Arc::new(AtomicBool::new(false));
        let lid = shut.clone();
        d.harness.session.lid = Box::new(move || {
            Some(match lid.load(Ordering::Relaxed) {
                true => LidReading::Lid(LidState::Closed),
                false => LidReading::Lid(LidState::Open),
            })
        });
        d.profile("desk", true);
        let root = d.harness.session.store_root.clone();
        let (program, display, _dir) = program(d, &starts);
        let (mut chooser, boot) = Program::boot(&program);
        drive(&program, &mut chooser, boot).await;

        if shut_lid {
            shut.store(true, Ordering::Relaxed);
        } else {
            display.disconnect(&ConnectorName::new("DP-1"));
        }
        send(&program, &mut chooser, number_event(number)).await;
        assert!(!send(&program, &mut chooser, key_event(Named::Enter)).await);

        let case = format!("entry {number}, lid {shut_lid}");
        assert!(display.applied().is_empty(), "{case}");
        assert_eq!(saved(&root).len(), 1, "{case}");
        let body = chooser.screen().body.join(" ");
        assert!(body.contains("the monitors or the lid changed"), "{body}");
    }
}

#[tokio::test]
async fn a_chosen_preset_is_applied_and_saved_as_the_setups_profile() {
    let starts = Arc::new(AtomicUsize::new(0));
    let d = docked();
    let root = d.harness.session.store_root.clone();
    let (program, display, _dir) = program(d, &starts);
    let (mut chooser, boot) = Program::boot(&program);
    drive(&program, &mut chooser, boot).await;
    assert_eq!(
        Program::theme(&program, &chooser, window::Id::unique()),
        Some(Theme::Dark)
    );

    // Two keystrokes: without a profile, "2" is extend left.
    assert!(!send(&program, &mut chooser, number_event(2)).await);
    assert!(send(&program, &mut chooser, key_event(Named::Enter)).await);

    let applied = display.applied();
    assert_eq!(applied.len(), 1);
    let at = |connector: &str| match applied[0].outputs[&ConnectorName::new(connector)] {
        OutputConfig::Enabled(settings) => settings.position.x,
        OutputConfig::Disabled => panic!("{connector} is off"),
    };
    // Extend left: the panel is rightmost.
    assert_eq!((at("eDP-1"), at("DP-1")), (1920, 0));
    assert_eq!(saved(&root).len(), 1);
}

#[tokio::test]
async fn a_chosen_profile_is_applied_and_stays_the_setups_profile() {
    let starts = Arc::new(AtomicUsize::new(0));
    let d = docked();
    d.profile("desk", true);
    let root = d.harness.session.store_root.clone();
    let before = saved(&root);
    let (program, display, _dir) = program(d, &starts);
    let (mut chooser, boot) = Program::boot(&program);
    drive(&program, &mut chooser, boot).await;

    assert!(send(&program, &mut chooser, key_event(Named::Enter)).await);

    assert_eq!(display.applied().len(), 1);
    assert_eq!(saved(&root), before);
}

#[tokio::test]
async fn the_second_matching_profile_chosen_becomes_the_setups_profile() {
    let starts = Arc::new(AtomicUsize::new(0));
    let d = docked();
    d.profile_of("desk", true, Preset::ExtendRight);
    d.profile_of("work", true, Preset::ExtendLeft);
    let root = d.harness.session.store_root.clone();
    let before = saved(&root);
    let fingerprint = current(&d.harness.session).unwrap().fingerprint.fingerprint;
    let (program, display, _dir) = program(d, &starts);
    let (mut chooser, boot) = Program::boot(&program);
    drive(&program, &mut chooser, boot).await;

    send(&program, &mut chooser, number_event(2)).await;
    assert!(send(&program, &mut chooser, key_event(Named::Enter)).await);

    let applied = display.applied();
    assert_eq!(applied.len(), 1);
    // The layout of "work", extend left, not "desk"'s: the panel is rightmost.
    assert!(matches!(
        applied[0].outputs[&ConnectorName::new("eDP-1")],
        OutputConfig::Enabled(settings) if settings.position.x == 1920
    ));
    assert_eq!(saved(&root), before);
    let store = ProfileStore::new(&root);
    let profiles = store.profiles().list().unwrap().items;
    let matched = store.match_setup(profiles.iter().map(|stored| &stored.value), &fingerprint);
    assert_eq!(matched.profile.map(|p| p.name.as_str()), Some("work"));
}

#[tokio::test]
async fn open_editor_starts_the_editor_and_applies_nothing() {
    let starts = Arc::new(AtomicUsize::new(0));
    let d = docked();
    let root = d.harness.session.store_root.clone();
    let (program, display, _dir) = program(d, &starts);
    let (mut chooser, boot) = Program::boot(&program);
    drive(&program, &mut chooser, boot).await;

    send(&program, &mut chooser, key_event(Named::ArrowUp)).await;
    assert!(send(&program, &mut chooser, key_event(Named::Enter)).await);

    assert_eq!(starts.load(Ordering::Relaxed), 1);
    assert!(display.applied().is_empty());
    assert!(saved(&root).is_empty());
}

#[tokio::test]
async fn with_a_daemon_the_choice_goes_to_it_with_saving_asked_for() {
    let d = docked();
    let session = &d.harness.session;
    let calls = fake_daemon(session.socket.as_deref().unwrap(), None);

    apply(session, &Item::Preset(Preset::Mirror)).unwrap();

    assert!(
        matches!(
            calls.lock().unwrap().last(),
            Some(Call::Apply(params))
                if params.save && matches!(params.target, Target::Layout { .. })
        ),
        "{calls:?}"
    );
    assert!(d.display.applied().is_empty());
}

#[test]
fn a_preset_is_made_from_the_monitors_connected_when_it_is_chosen() {
    let d = docked();
    let listed = choices(&d.harness.session).unwrap();
    assert!(listed.items.contains(&Item::Preset(Preset::ExternalOnly)));
    // The monitor is gone before the choice is made.
    let mut h = harness();
    let display = FakeDisplay::new([output("eDP-1", 0)]);
    let backend = display.clone();
    h.session.connect = Box::new(move || Ok(Box::new(backend.backend())));

    let error = apply(&h.session, &Item::Preset(Preset::ExternalOnly)).unwrap_err();

    assert!(format!("{error:#}").contains("external-only"), "{error:#}");
    assert!(display.applied().is_empty());
}

#[tokio::test]
async fn without_a_session_the_reason_and_the_editor_are_shown() {
    let program = application(
        Err("cannot load config.toml".to_owned()),
        Arc::new(|| Ok(())),
        None,
        None,
    );
    let (mut chooser, boot) = Program::boot(&program);
    drive(&program, &mut chooser, boot).await;
    assert_eq!(chooser.items(), [Item::Editor]);
    assert_eq!(chooser.screen().body, ["cannot load config.toml"]);
}

#[test]
fn the_popup_is_drawn_at_the_chosen_scale() {
    let program = scaled(
        Err("no session".to_owned()),
        Arc::new(|| Ok(())),
        None,
        1.25,
        None,
    );
    let (chooser, _) = program.boot();
    let scale = Program::scale_factor(&program, &chooser, window::Id::unique());
    assert_eq!(scale, 1.25);
}

#[test]
fn the_fixed_size_of_the_popup_grows_with_the_scale() {
    // iced scales `size` itself, so the limits are the ones that must follow it.
    let program = scaled(
        Err("no session".to_owned()),
        Arc::new(|| Ok(())),
        None,
        1.5,
        None,
    );
    let settings = Program::window(&program).expect("a window");
    assert_eq!(settings.size, Size::new(420.0, 420.0));
    assert_eq!(settings.min_size, Some(Size::new(630.0, 630.0)));
    assert_eq!(settings.max_size, Some(Size::new(630.0, 630.0)));
}

#[test]
fn the_window_is_one_i3_floats_and_centres() {
    let program = application(
        Err("no session".to_owned()),
        Arc::new(|| Ok(())),
        None,
        None,
    );
    let settings = Program::window(&program).expect("a window");
    // A fixed size floats the window.
    assert!(!settings.resizable);
    assert_eq!(settings.min_size, Some(settings.size));
    assert_eq!(settings.max_size, Some(settings.size));
    // No position of its own: i3 centres it.
    assert!(matches!(settings.position, window::Position::Default));
    assert!(!settings.platform_specific.override_redirect);
    assert_eq!(
        settings.platform_specific.application_id,
        "crabrandr-chooser"
    );
    // Closing is decided by the chooser.
    assert!(!settings.exit_on_close_request);
    assert!(settings.icon.is_some());
    assert_eq!(
        Program::title(&program, &Chooser::default(), window::Id::unique()),
        "crabrandr chooser"
    );
}

#[test]
fn the_editor_is_started_at_the_scale_of_the_popup() {
    let command = editor_command("crabrandr-gui".into(), 1.5);
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["--scale=1.5"]);
}

#[test]
fn the_popup_is_not_larger_than_its_screen() {
    let size = with_messages(ROWS, false);
    let side = size.height;
    let scale = fitted(Some((1366, 768)), size, 4.0);
    assert!(side * scale <= 768.0, "{scale}");
    assert_eq!(fitted(Some((1920, 1080)), size, 1.0), 1.0);
}

/// Where the outputs of a drawing lie against each other: their left edges and widths.
fn across(drawing: &[Drawn]) -> Vec<(i64, i64)> {
    drawing.iter().map(|d| (d.area.x, d.area.w)).collect()
}

#[test]
fn every_entry_has_the_drawing_of_what_it_results_in() {
    let d = docked();
    d.profile("desk", true);
    let choices = choices(&d.harness.session).unwrap();
    assert_eq!(choices.drawings.len(), choices.items.len());
    let of = |item: &Item| {
        let at = choices.items.iter().position(|i| i == item).unwrap();
        let mut drawing = across(&choices.drawings[at]);
        drawing.sort_unstable();
        drawing
    };
    let apart = vec![(0, 1920), (1920, 1920)];
    assert_eq!(of(&Item::Profile("desk".to_owned())), apart);
    assert_eq!(of(&Item::Preset(Preset::ExtendRight)), apart);
    assert_eq!(of(&Item::Preset(Preset::Mirror)), [(0, 1920), (0, 1920)]);
    assert_eq!(of(&Item::Preset(Preset::InternalOnly)), [(0, 1920)]);
    assert_eq!(of(&Item::Editor), []);
}

#[test]
fn the_drawings_tell_the_internal_panel_from_the_other_outputs() {
    let d = docked();
    d.profile("desk", true);
    let choices = choices(&d.harness.session).unwrap();
    let panels = |item: Item| {
        let at = choices.items.iter().position(|i| *i == item).unwrap();
        let mut drawing = choices.drawings[at].clone();
        drawing.sort_by_key(|drawn| drawn.area.x);
        drawing
            .iter()
            .map(|drawn| drawn.internal)
            .collect::<Vec<_>>()
    };
    // The panel is eDP-1: left of the monitor when that is extended to the right.
    assert_eq!(panels(Item::Profile("desk".to_owned())), [true, false]);
    assert_eq!(panels(Item::Preset(Preset::ExtendRight)), [true, false]);
    assert_eq!(panels(Item::Preset(Preset::ExtendLeft)), [false, true]);
    assert_eq!(panels(Item::Preset(Preset::InternalOnly)), [true]);
    assert_eq!(panels(Item::Preset(Preset::ExternalOnly)), [false]);
}

/// The colour in the middle of the drawing of the row at `index`, as the window shows it.
fn drawing_colour(chooser: &Chooser, index: usize) -> [u8; 3] {
    let window = chooser.size();
    let row = fixed_lines(chooser)[index];
    let right = row.x + row.width - style::GAP;
    let at = (
        (right - TILES.width / 2.0) as usize,
        row.center_y() as usize,
    );
    let pixels = pixels(chooser);
    let at = (at.1 * window.width as usize + at.0) * 4;
    [pixels[at], pixels[at + 1], pixels[at + 2]]
}

#[test]
fn the_internal_panel_has_its_own_fill_also_in_the_selected_row() {
    // One output in the drawing, over its whole middle.
    let listed = |internal| {
        let area = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let mut chooser = Chooser::default();
        chooser.update(Message::Listed(Ok(Choices {
            items: vec![Item::Preset(Preset::Mirror), Item::Editor],
            drawings: vec![vec![Drawn { area, internal }], Vec::new()],
            notices: Vec::new(),
            setup: Fingerprint::new("0".repeat(64)),
        })));
        chooser
    };
    let (mut panel, mut external) = (listed(true), listed(false));
    // The row of the drawing selected, then another one.
    for selected in [0, 1] {
        panel.selected = Some(selected);
        external.selected = Some(selected);
        assert_ne!(
            drawing_colour(&panel, 0),
            drawing_colour(&external, 0),
            "with row {selected} selected"
        );
    }
}

#[test]
fn a_drawing_fits_its_room_and_shows_both_outputs_of_a_mirror() {
    let rect = |x, y, w, h| Rect { x, y, w, h };
    for drawing in [
        vec![rect(0, 0, 1920, 1080), rect(1920, 0, 2560, 1440)],
        vec![rect(0, 0, 1080, 1920), rect(0, 1920, 1080, 1920)],
        vec![rect(0, 0, 1920, 1080); 2],
    ] {
        let drawing: Vec<Drawn> = drawing
            .into_iter()
            .map(|area| Drawn {
                area,
                internal: false,
            })
            .collect();
        let tiles = tiles(&drawing, TILES);
        assert_eq!(tiles.len(), 2);
        for (tile, _) in &tiles {
            assert!(tile.x >= 0.0 && tile.y >= 0.0, "{tile:?}");
            assert!(tile.x + tile.width <= TILES.width, "{tile:?}");
            assert!(tile.y + tile.height <= TILES.height, "{tile:?}");
        }
        assert_ne!(tiles[0].0, tiles[1].0, "{drawing:?}");
    }
    assert!(tiles(&[], TILES).is_empty());
}

#[test]
fn a_panel_covered_by_a_larger_output_is_painted_after_it() {
    let drawn = |w, h, internal| Drawn {
        area: Rect { x: 0, y: 0, w, h },
        internal,
    };
    let panel = drawn(1366, 768, true);
    let monitor = drawn(1920, 1080, false);
    for drawing in [[panel, monitor], [monitor, panel]] {
        let order: Vec<Drawn> = tiles(&drawing, TILES)
            .into_iter()
            .map(|(_, drawn)| drawn)
            .collect();
        assert_eq!(order, [monitor, panel]);
    }
}

#[test]
fn the_window_is_as_large_as_what_it_shows() {
    let height = |chooser: &Chooser| chooser.size().height;
    let three = three();
    assert_eq!(
        height(&three),
        2.0 * style::PAD + 3.0 * (ROW + style::TIGHT)
    );

    let many: Vec<Item> = (0..30).map(|n| Item::Profile(format!("{n}"))).collect();
    let full = listed(&many);
    let rows = ROWS as f32 * (ROW + style::TIGHT);
    // And the line that says there are more.
    assert_eq!(height(&full), 2.0 * style::PAD + rows + LINE + style::TIGHT);

    let mut failed = self::three();
    press(&mut failed, Key::Enter);
    assert_eq!(height(&failed), height(&three), "applying changes no size");
    failed.update(Message::Applied(Err("no such mode".to_owned())));
    assert!(height(&failed) > height(&three));
    for line in fixed_lines(&failed) {
        assert!(line.y + line.height <= height(&failed), "{line:?}");
    }

    // Never more than the screen has room for.
    failed.room = 80.0;
    assert_eq!(height(&failed), 80.0);
}

#[test]
fn the_selected_row_is_in_the_accent_colour() {
    let mut chooser = three();
    let image = |chooser: &Chooser| {
        let rows = fixed_lines(chooser);
        let pixels = pixels(chooser);
        let width = chooser.size().width as usize;
        // Inside each row, left of its number.
        rows.iter()
            .map(|row| {
                let at = (row.center_y() as usize * width + row.x as usize + 3) * 4;
                pixels[at..at + 3].to_vec()
            })
            .collect::<Vec<_>>()
    };
    let first = image(&chooser);
    assert_ne!(first[0], first[1]);
    assert_eq!(first[1], first[2]);
    press(&mut chooser, Key::Down);
    let second = image(&chooser);
    assert_eq!(
        second,
        [first[1].clone(), first[0].clone(), first[2].clone()]
    );
}

/// The sizes `task` makes the window.
async fn resized(task: Task<Message>) -> Vec<Size> {
    let mut sizes = Vec::new();
    let Some(mut actions) = iced_runtime::task::into_stream(task) else {
        return sizes;
    };
    while let Some(action) = actions.next().await {
        match action {
            Action::Window(iced_runtime::window::Action::GetOldest(reply)) => {
                reply.send(Some(window::Id::unique())).unwrap();
            }
            Action::Window(iced_runtime::window::Action::Resize(_, size)) => sizes.push(size),
            _ => {}
        }
    }
    sizes
}

#[tokio::test]
async fn the_window_is_resized_when_what_it_shows_asks_for_it() {
    let program = application(
        Err("no session".to_owned()),
        Arc::new(|| Ok(())),
        None,
        None,
    );
    let (mut chooser, _) = program.boot();
    let listed = Message::Listed(Err("it broke".to_owned()));
    let task = program.update(&mut chooser, listed);
    assert_eq!(resized(task).await, [chooser.size()]);
    // A key that changes no size asks for none.
    let task = program.update(&mut chooser, Message::Key(Key::Down));
    assert_eq!(resized(task).await, []);
}

#[test]
fn a_list_read_in_time_sizes_the_window_it_opens_in() {
    let d = docked();
    let session = Ok(Arc::new(d.harness.session));
    let ahead = read_ahead(&session);
    let start = read_first(&session, ahead, Duration::from_secs(10));
    assert!(start.1.is_none());
    let size = start.0.size();
    assert_eq!(start.0.items().len(), Preset::ALL.len() + 1);
    assert!(size.height < UNLISTED, "{size:?}");
    let program = application(
        Err("unused".to_owned()),
        Arc::new(|| Ok(())),
        Some(start),
        None,
    );
    let settings = Program::window(&program).expect("a window");
    assert_eq!(settings.size, size);
    let (chooser, _) = program.boot();
    assert_eq!(chooser.size(), size);
}

#[tokio::test]
async fn a_list_that_takes_long_arrives_in_the_open_window() {
    let mut d = docked();
    let backend = d.display.clone();
    d.harness.session.connect = Box::new(move || {
        std::thread::sleep(Duration::from_millis(300));
        Ok(Box::new(backend.backend()))
    });
    let session = Ok(Arc::new(d.harness.session));
    let start = read_first(&session, read_ahead(&session), Duration::from_millis(1));
    assert!(start.1.is_some());
    assert_eq!(start.0.size(), Size::new(WIDTH, UNLISTED));
    let program = application(session, Arc::new(|| Ok(())), Some(start), None);
    let (mut chooser, task) = program.boot();
    assert!(chooser.items().is_empty());
    drive(&program, &mut chooser, task).await;
    assert_eq!(chooser.items().len(), Preset::ALL.len() + 1);
}

#[test]
fn the_popup_gives_up_rows_before_its_scale() {
    // Three rows and the room for messages fit at this scale; a full list does not.
    let ((chooser, _), scale) = fit(Some((1366, 768)), (full(), None), 2.0);
    assert_eq!(scale, 2.0);
    let rows = chooser.rows().count();
    assert!((LEAST_ROWS..ROWS).contains(&rows), "{rows}");
    assert!(chooser.size().height * scale <= 768.0);
    // Where not even they fit, the scale is lowered, with the list read or not.
    let (_, reading) = mpsc::channel();
    for start in [(full(), None), (Chooser::default(), Some(reading))] {
        let ((chooser, _), scale) = fit(Some((1366, 768)), start, 4.0);
        assert!(scale < 4.0);
        assert!(
            with_messages(LEAST_ROWS, true).height * scale <= 768.0,
            "{scale}"
        );
        assert!(chooser.size().height * scale <= 768.0);
    }
    // A screen of an unknown size takes them all.
    let ((chooser, _), _) = fit(None, (full(), None), 2.0);
    assert_eq!(chooser.rows().count(), ROWS);
}

fn full() -> Chooser {
    let items: Vec<Item> = (0..14).map(|n| Item::Profile(format!("p{n:02}"))).collect();
    listed(&items)
}

/// The height of the room for the messages, laid out as in the window.
fn message_area(chooser: &Chooser) -> f32 {
    let renderer = iced::Renderer::new(TEST_FONT, Pixels(16.0));
    let mut view = chooser.view();
    let mut tree = Tree::new(view.as_widget());
    let limits = Limits::new(Size::ZERO, chooser.size());
    let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let column = &node.children()[1].children()[0];
    // After the rows and the line that says there are more.
    let above = chooser.rows().count() + usize::from(chooser.screen().more.is_some());
    column.children()[above].bounds().height
}

#[test]
fn an_error_after_opening_has_room_on_a_short_screen() {
    let error = "the setup changed since the list was read, nothing applied: ".repeat(8);
    for asked in [1.0, 1.5, 2.0, 3.0, 4.0] {
        let ((mut chooser, _), scale) = fit(Some((1366, 768)), (full(), None), asked);
        press(&mut chooser, Key::Up);
        press(&mut chooser, Key::Enter);
        chooser.update(Message::Applied(Err(error.clone())));
        let area = message_area(&chooser);
        assert!(area >= 100.0, "{area} at {asked}");
        assert!(chooser.size().height * scale <= 768.0, "at {asked}");
        assert_in_view(&chooser);
        // The selection is still among the rows.
        assert!(chooser.rows().any(|entry| entry.selected), "at {asked}");
    }
}
